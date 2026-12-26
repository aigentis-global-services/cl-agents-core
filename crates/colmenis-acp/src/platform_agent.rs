//! Colmenis addition (COL-451): settings that let the agent runtime run a
//! platform-managed agent, one that serves a list of people wherever it is and
//! nobody else.
//!
//! All four are optional environment variables and off when unset:
//!
//! - `COLMENIS_ACP_ALLOWLIST_IN_DMS=true`: in mode `allowlist`, the allowlist
//!   also admits people in DMs, not only the owner and the owner's agents.
//! - `COLMENIS_ACP_HOME_CHANNELS=<uuid>,…`: outside DMs, only events from these
//!   channels are handled; the rest are dropped, whoever writes.
//! - `COLMENIS_ACP_REFUSAL_MESSAGE=<text>`: a person the author gate refuses who
//!   mentions the agent (or writes to it in a DM) gets this text once per person
//!   and conversation, as a reply, without a model turn.
//! - `COLMENIS_ACP_FIXED_REPLY=<text>`: every admitted message addressed to the
//!   agent is answered with this text, without a model turn.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use uuid::Uuid;

/// Most remembered refusals; the set is cleared when it would grow past this.
const MAX_REMEMBERED_REFUSALS: usize = 10_000;
/// The chat message kind people address agents with.
const KIND_CHAT_MESSAGE: u16 = 9;

/// The platform-agent settings of this process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlatformSettings {
    pub(crate) allowlist_in_dms: bool,
    /// `None`: every channel. `Some`: only these (an empty set: none).
    pub(crate) home_channels: Option<HashSet<Uuid>>,
    pub(crate) refusal: Option<String>,
    pub(crate) fixed_reply: Option<String>,
}

fn text(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

impl PlatformSettings {
    /// Reads the settings through `get` (the environment in production).
    pub(crate) fn parse(get: impl Fn(&str) -> Option<String>) -> Self {
        let allowlist_in_dms = get("COLMENIS_ACP_ALLOWLIST_IN_DMS").is_some_and(|value| {
            matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1")
        });
        // A malformed id is ignored: the set only narrows, so this fails closed.
        let home_channels = text(get("COLMENIS_ACP_HOME_CHANNELS")).map(|value| {
            value
                .split(',')
                .filter_map(|id| Uuid::parse_str(id.trim()).ok())
                .collect()
        });
        Self {
            allowlist_in_dms,
            home_channels,
            refusal: text(get("COLMENIS_ACP_REFUSAL_MESSAGE")),
            fixed_reply: text(get("COLMENIS_ACP_FIXED_REPLY")),
        }
    }

    /// Whether an event of `channel` may be handled: DMs always, other
    /// channels when they are home channels (or no home channels are set).
    pub(crate) fn handles(&self, channel: Uuid, is_dm: bool) -> bool {
        is_dm
            || self
                .home_channels
                .as_ref()
                .is_none_or(|home| home.contains(&channel))
    }
}

/// This process's settings, read from the environment once.
pub(crate) fn settings() -> &'static PlatformSettings {
    static SETTINGS: OnceLock<PlatformSettings> = OnceLock::new();
    SETTINGS.get_or_init(|| PlatformSettings::parse(|name| std::env::var(name).ok()))
}

/// Whether `event` is a chat message addressed to the agent: in a DM, or
/// mentioning the agent's key.
pub(crate) fn addressed_to(event: &nostr::Event, agent_pubkey_hex: &str, is_dm: bool) -> bool {
    event.kind.as_u16() == KIND_CHAT_MESSAGE
        && (is_dm
            || crate::queue::parse_thread_tags(event)
                .mentioned_pubkeys
                .iter()
                .any(|pubkey| pubkey == agent_pubkey_hex))
}

/// The conversation an event belongs to: its channel and thread root.
fn conversation(channel: Uuid, event: &nostr::Event) -> String {
    let root = crate::queue::parse_thread_tags(event)
        .root_event_id
        .unwrap_or_default();
    format!("{channel}:{root}")
}

fn remember(seen: &mut HashSet<String>, key: String) -> bool {
    if seen.contains(&key) {
        return false;
    }
    if seen.len() >= MAX_REMEMBERED_REFUSALS {
        seen.clear();
    }
    seen.insert(key)
}

/// Whether `author` has not been refused in this conversation yet; records it.
pub(crate) fn first_refusal(author: &str, channel: Uuid, event: &nostr::Event) -> bool {
    static REFUSED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let key = format!("{author}:{}", conversation(channel, event));
    let mut seen = REFUSED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    remember(&mut seen, key)
}

/// Where a reply to `event` goes: its thread when it is in one, else a new
/// thread under it outside DMs, else the DM itself.
fn reply_thread(event: &nostr::Event, is_dm: bool) -> crate::queue::ThreadTags {
    let parsed = crate::queue::parse_thread_tags(event);
    if parsed.root_event_id.is_some() || is_dm {
        return crate::queue::ThreadTags {
            root_event_id: parsed.root_event_id,
            parent_event_id: parsed.parent_event_id,
            mentioned_pubkeys: Vec::new(),
        };
    }
    let id = event.id.to_hex();
    crate::queue::ThreadTags {
        root_event_id: Some(id.clone()),
        parent_event_id: Some(id),
        mentioned_pubkeys: Vec::new(),
    }
}

/// Posts `text` as the agent's reply to `event`, in the background and best
/// effort: a failure is logged and never stops the listener.
pub(crate) fn reply(
    rest_client: &crate::relay::RestClient,
    channel: Uuid,
    event: &nostr::Event,
    is_dm: bool,
    text: &str,
) {
    let rest_client = rest_client.clone();
    let thread_tags = reply_thread(event, is_dm);
    let text = text.to_owned();
    tokio::spawn(async move {
        crate::pool::post_failure_notice(&rest_client, channel, &thread_tags, &text).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(pairs: &[(&str, &str)]) -> PlatformSettings {
        let values: HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        PlatformSettings::parse(|name| values.get(name).cloned())
    }

    #[test]
    fn unset_settings_change_nothing() {
        let settings = parse(&[]);
        assert_eq!(settings, PlatformSettings::default());
        assert!(settings.handles(Uuid::new_v4(), false));
    }

    #[test]
    fn home_channels_narrow_channels_but_never_dms() {
        let home = Uuid::new_v4();
        let settings = parse(&[
            ("COLMENIS_ACP_HOME_CHANNELS", &format!("{home}, not-a-uuid")),
            ("COLMENIS_ACP_ALLOWLIST_IN_DMS", "TRUE"),
            (
                "COLMENIS_ACP_REFUSAL_MESSAGE",
                "  Solo atiendo a administradores.  ",
            ),
            ("COLMENIS_ACP_FIXED_REPLY", "   "),
        ]);
        assert!(settings.allowlist_in_dms);
        assert!(settings.handles(home, false));
        assert!(!settings.handles(Uuid::new_v4(), false));
        assert!(settings.handles(Uuid::new_v4(), true));
        assert_eq!(
            settings.refusal.as_deref(),
            Some("Solo atiendo a administradores.")
        );
        assert_eq!(settings.fixed_reply, None);
    }

    #[test]
    fn only_malformed_home_channels_handle_no_channel() {
        let settings = parse(&[("COLMENIS_ACP_HOME_CHANNELS", "nope")]);
        assert!(!settings.handles(Uuid::new_v4(), false));
    }

    #[test]
    fn a_refusal_is_remembered_once() {
        let mut seen = HashSet::new();
        assert!(remember(&mut seen, "a:c".to_owned()));
        assert!(!remember(&mut seen, "a:c".to_owned()));
        assert!(remember(&mut seen, "b:c".to_owned()));
    }

    fn event(tags: Vec<nostr::Tag>, kind: u16) -> nostr::Event {
        nostr::EventBuilder::new(nostr::Kind::Custom(kind), "hola")
            .tags(tags)
            .sign_with_keys(&nostr::Keys::generate())
            .expect("sign")
    }

    #[test]
    fn messages_are_addressed_by_mention_or_dm() {
        let agent = nostr::Keys::generate().public_key().to_hex();
        let mention = nostr::Tag::parse(["p", agent.as_str()]).expect("tag");
        assert!(addressed_to(
            &event(vec![mention.clone()], 9),
            &agent,
            false
        ));
        assert!(!addressed_to(&event(vec![], 9), &agent, false));
        assert!(addressed_to(&event(vec![], 9), &agent, true));
        assert!(!addressed_to(&event(vec![mention], 7), &agent, false));
    }

    #[test]
    fn top_level_messages_get_a_thread_reply_and_dms_stay_flat() {
        let message = event(vec![], 9);
        let thread = reply_thread(&message, false);
        assert_eq!(thread.root_event_id, Some(message.id.to_hex()));
        assert_eq!(thread.parent_event_id, Some(message.id.to_hex()));
        assert_eq!(reply_thread(&message, true).root_event_id, None);
    }
}
