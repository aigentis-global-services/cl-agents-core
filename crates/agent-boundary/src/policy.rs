//! What the service signs. The rules for login proofs are those of
//! `docs/local-credential-provider.md`; nobody is there to approve sensitive
//! kinds, so they are signed and logged like the rest.

use colmenis_cli::desktop_provider::provider_relay_url;
use nostr::UnsignedEvent;
use url::Url;

/// How old or early a login proof may be.
const FRESH_SECS: u64 = 60;
/// How far ahead any event may be dated.
const AHEAD_SECS: u64 = 15 * 60;
/// Binds a key to an account of the identity server.
const IDENTITY_BINDING: u16 = 24243;

/// The only value of tag `name`, or `None` when it is missing or repeated.
fn only<'a>(event: &'a UnsignedEvent, name: &str) -> Option<&'a str> {
    let mut values = event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag.first().is_some_and(|first| first == name));
    let value = values.next()?.get(1)?;
    values.next().is_none().then_some(value)
}

fn http_origin(relay: &str) -> Option<url::Origin> {
    let mut url = Url::parse(relay).ok()?;
    let scheme = if url.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    url.set_scheme(scheme).ok()?;
    Some(url.origin())
}

/// Whether kind 22242, 27235 and 24242 proofs are for `relay` and nowhere else.
fn bound(event: &UnsignedEvent, relay: &str) -> Option<bool> {
    let text = |name| only(event, name);
    Some(match event.kind.as_u16() {
        22242 => {
            text("challenge").is_some()
                && text("relay")
                    .and_then(|url| provider_relay_url(url).ok())
                    .as_deref()
                    == Some(relay)
        }
        27235 => {
            text("method").is_some()
                && text("u")
                    .and_then(|url| Url::parse(url).ok())
                    .is_some_and(|url| {
                        url.username().is_empty()
                            && url.password().is_none()
                            && Some(url.origin()) == http_origin(relay)
                    })
        }
        24242 => {
            matches!(text("t"), Some("upload" | "get"))
                && text("server")
                    == Some(colmenis_core::tenant::relay_url_authority(relay).as_str())
                && text("expiration")
                    .and_then(|at| at.parse::<u64>().ok())
                    .is_some_and(|at| at <= event.created_at.as_secs() + FRESH_SECS)
        }
        _ => return None,
    })
}

/// Why `event` is not signed, if it is not. `relay` is in bound form
/// ([`provider_relay_url`]).
pub(crate) fn refusal(event: &UnsignedEvent, relay: &str, now: u64) -> Option<&'static str> {
    let at = event.created_at.as_secs();
    if event.kind.as_u16() == IDENTITY_BINDING {
        return Some("an agent does not bind its key to an account");
    }
    match bound(event, relay) {
        Some(false) => Some("login proofs are signed only for this agent's relay"),
        Some(true) if at.abs_diff(now) > FRESH_SECS => Some("the login proof is not dated now"),
        None if at > now + AHEAD_SECS => Some("the event is dated too far ahead"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    const NOW: u64 = 1_800_000_000;
    const RELAY: &str = "wss://acme.relay.example/";

    fn refused(kind: u16, at: u64, tags: &[&[&str]]) -> bool {
        let event = EventBuilder::new(Kind::from(kind), "")
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
            )
            .custom_created_at(Timestamp::from(at))
            .build(Keys::generate().public_key());
        refusal(&event, RELAY, NOW).is_some()
    }

    #[test]
    fn login_proofs_are_for_this_relay_only_and_fresh() {
        let expiry = (NOW + 60).to_string();
        let late = (NOW + 61).to_string();
        let good: [(u16, &[&[&str]]); 4] = [
            (
                22242,
                &[&["relay", "wss://acme.relay.example"], &["challenge", "c"]],
            ),
            (
                27235,
                &[
                    &["u", "https://acme.relay.example/git/a?b"],
                    &["method", "GET"],
                ],
            ),
            (
                24242,
                &[
                    &["t", "get"],
                    &["server", "acme.relay.example"],
                    &["expiration", &expiry],
                ],
            ),
            (
                24242,
                &[
                    &["t", "upload"],
                    &["server", "acme.relay.example"],
                    &["expiration", &expiry],
                ],
            ),
        ];
        for (kind, tags) in good {
            assert!(!refused(kind, NOW, tags), "{kind} {tags:?}");
            assert!(refused(kind, NOW - 61, tags), "stale {kind}");
            assert!(refused(kind, NOW + 61, tags), "early {kind}");
        }
        let bad: [(u16, &[&[&str]]); 13] = [
            (
                22242,
                &[&["relay", "wss://other.relay.example"], &["challenge", "c"]],
            ),
            (22242, &[&["relay", "wss://acme.relay.example"]]),
            (
                22242,
                &[
                    &["relay", "wss://acme.relay.example"],
                    &["relay", "wss://other.relay.example"],
                    &["challenge", "c"],
                ],
            ),
            // The grant exchange of the identity server.
            (
                27235,
                &[
                    &[
                        "u",
                        "https://builderlab.example/api/goose/v1/nip-fi/agent-assertion",
                    ],
                    &["method", "POST"],
                ],
            ),
            (
                27235,
                &[&["u", "http://acme.relay.example/"], &["method", "GET"]],
            ),
            (
                27235,
                &[
                    &["u", "https://acme.relay.example:8443/"],
                    &["method", "GET"],
                ],
            ),
            (
                27235,
                &[
                    &["u", "https://acme.relay.example@evil.example/"],
                    &["method", "GET"],
                ],
            ),
            (
                27235,
                &[&["u", "https://a@acme.relay.example/"], &["method", "GET"]],
            ),
            (27235, &[&["u", "https://acme.relay.example/"]]),
            (
                24242,
                &[
                    &["t", "get"],
                    &["server", "evil.example"],
                    &["expiration", &expiry],
                ],
            ),
            (
                24242,
                &[
                    &["t", "delete"],
                    &["server", "acme.relay.example"],
                    &["expiration", &expiry],
                ],
            ),
            (
                24242,
                &[
                    &["t", "get"],
                    &["server", "acme.relay.example"],
                    &["expiration", &late],
                ],
            ),
            (24242, &[&["t", "get"], &["server", "acme.relay.example"]]),
        ];
        for (kind, tags) in bad {
            assert!(refused(kind, NOW, tags), "{kind} {tags:?}");
        }
    }

    #[test]
    fn other_events_are_signed_unless_dated_ahead_or_an_identity_binding() {
        assert!(!refused(9, NOW, &[&["h", "channel"]]));
        assert!(!refused(5, NOW - 1_000_000, &[]));
        assert!(!refused(9, NOW + 900, &[]));
        assert!(refused(9, NOW + 901, &[]));
        assert!(refused(24243, NOW, &[]));
    }
}
