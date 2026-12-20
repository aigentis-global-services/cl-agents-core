//! Instruction access through channel membership (`--respond-to-channels`).
//!
//! Whoever is currently a member of a listed channel, and is not an agent, may
//! instruct this agent inside that channel. Two relay reads decide it: the
//! channel's member list (kind 39002) and the author's profile (kind 0).
//! Anything other than exactly one well-formed event of each refuses.
//!
//! The member list is asked for, and accepted, only under the relay's own key:
//! NIP-29 has clients check these events against the NIP-11 `self` key, and a
//! list signed with an earlier relay key is not current.
//!
//! The author gate runs inline in the listener, before mention matching, so
//! both reads are cached for [`TTL`], failures included. A busy listed channel
//! costs one member-list read per [`TTL`], not one per message.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use colmenis_core::channel::{channel_type_from_group_state_tags, MemberRole};
use colmenis_core::kind::{KIND_NIP29_GROUP_MEMBERS, KIND_PROFILE};
use nostr::{Alphabet, Event, Filter, Kind, PublicKey, SingleLetterTag};
use serde_json::Value;
use uuid::Uuid;

use crate::relay::RestClient;

/// How long an answer is reused, counted from before its read started. A
/// change of membership must take effect within 10 seconds; half of that
/// leaves room for the relay to publish the new list.
const TTL: Duration = Duration::from_secs(5);
/// Longest wait for one read. The listener handles no other event meanwhile.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Most channels, and most authors, remembered at once.
const CACHE_CAP: usize = 256;

/// The human members of a channel, or `None` when its list is unusable.
type Members = Option<Arc<HashSet<PublicKey>>>;

/// Decides access through the configured channels.
pub(crate) struct ChannelAccess {
    channels: HashSet<Uuid>,
    ttl: Duration,
    members: ShortCache<Uuid, Members>,
    people: ShortCache<PublicKey, bool>,
}

impl ChannelAccess {
    pub(crate) fn new(channels: HashSet<Uuid>) -> Self {
        Self {
            channels,
            ttl: TTL,
            members: ShortCache::default(),
            people: ShortCache::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_ttl_for_test(&mut self, ttl: Duration) {
        self.ttl = ttl;
    }

    /// Whether `author` may instruct the agent in `channel` as its member.
    ///
    /// `channel` must be the channel of the subscription that delivered the
    /// event. The caller has already excluded DMs.
    pub(crate) async fn admits(
        &self,
        channel: Uuid,
        author: &str,
        relay_self: Option<&str>,
        rest: &RestClient,
    ) -> bool {
        if !self.channels.contains(&channel) {
            return false;
        }
        let Some(relay_self) = relay_self.and_then(|key| PublicKey::from_hex(key).ok()) else {
            tracing::warn!(%channel, "relay identity unknown: no access through channel membership");
            return false;
        };
        let Ok(author) = PublicKey::from_hex(author) else {
            return false;
        };
        let is_member = self
            .human_members(channel, relay_self, rest)
            .await
            .is_some_and(|members| members.contains(&author));
        is_member && self.is_person(author, rest).await
    }

    async fn human_members(
        &self,
        channel: Uuid,
        relay_self: PublicKey,
        rest: &RestClient,
    ) -> Members {
        if let Some(members) = self.members.get(&channel, self.ttl) {
            return members;
        }
        let read_at = Instant::now();
        let filter = Filter::new()
            .kind(Kind::Custom(KIND_NIP29_GROUP_MEMBERS as u16))
            .author(relay_self)
            .custom_tags(
                SingleLetterTag::lowercase(Alphabet::D),
                [channel.to_string()],
            );
        let members = match query_one(rest, filter).await {
            Ok(event) => parse_members(&event, channel, relay_self),
            Err(error) => Err(error),
        }
        .inspect_err(|error| {
            tracing::warn!(%channel, %error, "channel member list unusable: no access through it");
        })
        .ok()
        .map(Arc::new);
        self.members
            .insert(channel, read_at, self.ttl, members.clone());
        members
    }

    /// Whether the author's profile shows a person. An agent names its owner
    /// there in an `auth` tag (NIP-OA). Any such tag refuses, also one that
    /// does not verify: that is no evidence of a person.
    async fn is_person(&self, author: PublicKey, rest: &RestClient) -> bool {
        if let Some(verdict) = self.people.get(&author, self.ttl) {
            return verdict;
        }
        let read_at = Instant::now();
        let filter = Filter::new().kind(Kind::Metadata).author(author);
        let verdict = match query_one(rest, filter).await {
            Ok(event) if is_valid(&event, KIND_PROFILE, author) => !event
                .tags
                .iter()
                .any(|tag| tag.as_slice().first().is_some_and(|name| name == "auth")),
            Ok(_) => {
                tracing::warn!(%author, "invalid profile: no access through channel membership");
                false
            }
            Err(error) => {
                tracing::warn!(%author, %error, "profile unusable: no access through channel membership");
                false
            }
        };
        self.people.insert(author, read_at, self.ttl, verdict);
        verdict
    }
}

/// Read the single event `filter` selects.
async fn query_one(rest: &RestClient, filter: Filter) -> Result<Event, String> {
    let response = tokio::time::timeout(QUERY_TIMEOUT, rest.query(&[filter]))
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|error| error.to_string())?;
    let Value::Array(events) = response else {
        return Err("the response is not a list".into());
    };
    let count = events.len();
    let Ok([event]) = <[Value; 1]>::try_from(events) else {
        return Err(format!("{count} events instead of one"));
    };
    serde_json::from_value(event).map_err(|error| error.to_string())
}

fn is_valid(event: &Event, kind: u32, author: PublicKey) -> bool {
    u32::from(event.kind.as_u16()) == kind && event.pubkey == author && event.verify().is_ok()
}

/// The human members in a kind 39002 event: its `["p", key, "", role]` tags
/// except role `bot` and roles this version does not know. A DM has none.
fn parse_members(
    event: &Event,
    channel: Uuid,
    relay_self: PublicKey,
) -> Result<HashSet<PublicKey>, String> {
    if !is_valid(event, KIND_NIP29_GROUP_MEMBERS, relay_self) {
        return Err("not a member list signed by the relay".into());
    }
    let tags = || event.tags.iter().map(|tag| tag.as_slice());
    let named: Vec<_> = tags()
        .filter(|tag| tag.first().is_some_and(|name| name == "d"))
        .filter_map(|tag| tag.get(1))
        .collect();
    if named != [&channel.to_string()] {
        return Err("it describes another channel".into());
    }
    if channel_type_from_group_state_tags(event.tags.iter()) == Some("dm") {
        return Err("the channel is a DM".into());
    }

    let mut seen = HashSet::new();
    let mut people = HashSet::new();
    for tag in tags().filter(|tag| tag.first().is_some_and(|name| name == "p")) {
        let [_, key, _, role] = tag else {
            return Err("malformed member".into());
        };
        let key = PublicKey::from_hex(key).map_err(|error| format!("malformed member: {error}"))?;
        if !seen.insert(key) {
            return Err("a member appears twice".into());
        }
        if MemberRole::from_str(role).is_ok_and(|role| role != MemberRole::Bot) {
            people.insert(key);
        }
    }
    Ok(people)
}

/// A bounded cache whose entries serve only for a given time.
struct ShortCache<K, V>(Mutex<HashMap<K, (Instant, V)>>);

impl<K, V> Default for ShortCache<K, V> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Copy + Eq + Hash, V: Clone> ShortCache<K, V> {
    fn get(&self, key: &K, ttl: Duration) -> Option<V> {
        let entries = self.0.lock().ok()?;
        let (read_at, value) = entries.get(key)?;
        (read_at.elapsed() < ttl).then(|| value.clone())
    }

    /// Remember `value`, dropping expired entries and, at capacity, the oldest.
    fn insert(&self, key: K, read_at: Instant, ttl: Duration, value: V) {
        let Ok(mut entries) = self.0.lock() else {
            return;
        };
        entries.retain(|_, (read_at, _)| read_at.elapsed() < ttl);
        if entries.len() >= CACHE_CAP && !entries.contains_key(&key) {
            let oldest = entries
                .iter()
                .min_by_key(|(_, (read_at, _))| *read_at)
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            }
        }
        entries.insert(key, (read_at, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_is_bounded_and_drops_the_oldest() {
        let cache = ShortCache::default();
        let start = Instant::now();
        let ttl = Duration::from_secs(3600);
        for key in 0..=CACHE_CAP {
            cache.insert(key, start + Duration::from_nanos(key as u64), ttl, ());
        }
        assert_eq!(cache.0.lock().unwrap().len(), CACHE_CAP);
        assert!(cache.get(&0, ttl).is_none());
        assert!(cache.get(&CACHE_CAP, ttl).is_some());
        assert!(cache.get(&CACHE_CAP, Duration::ZERO).is_none());
    }

    #[test]
    fn answers_are_reused_for_at_most_ten_seconds() {
        assert!(TTL <= Duration::from_secs(10));
    }
}
