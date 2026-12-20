//! Colmenis addition: the community-global events a community guest
//! (`relay_members.role = 'guest'`) may read.
//!
//! Channel events reach a guest only through its channel memberships (see
//! [`crate::state::AppState::get_channel_access_cached`]). Community-global
//! events (no channel) would otherwise show it the whole community: the
//! member list (kind:13534), member added/removed announcements
//! (kind:8000/8001) and every member's profile. A guest reads instead only
//! global events written by itself or by a key that shares at least one
//! active channel with it (its *peers*), and relay-signed global events whose
//! subjects (`p` tags and a pubkey `d` tag) are all peers.
//!
//! Every read surface resolves a [`GuestGlobalScope`] once per request with
//! [`guest_global_scope`] and passes each global event through
//! [`GuestGlobalScope::allows`]. Counts leave global events out for a guest
//! instead, because a count cannot be post-filtered.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use colmenis_core::kind::{KIND_NIP43_MEMBERSHIP_LIST, KIND_NIP43_MEMBER_ADDED};
use colmenis_core::CommunityId;
use uuid::Uuid;

use crate::state::AppState;

/// kind:8001, the NIP-43 member-removed announcement.
const KIND_NIP43_MEMBER_REMOVED: u32 = KIND_NIP43_MEMBER_ADDED + 1;

/// Global kinds a guest never reads: they describe the whole roster.
const ROSTER_KINDS: [u32; 3] = [
    KIND_NIP43_MEMBERSHIP_LIST,
    KIND_NIP43_MEMBER_ADDED,
    KIND_NIP43_MEMBER_REMOVED,
];

/// How long a guest's peer set is reused. A channel change for the guest
/// itself clears it on the pod that made it; elsewhere a peer gained or lost
/// shows within this time.
const PEERS_MAX_AGE: Duration = Duration::from_secs(10);

type PeerKey = (CommunityId, Vec<u8>);

fn peer_cache() -> &'static moka::sync::Cache<PeerKey, Arc<HashSet<Vec<u8>>>> {
    static CACHE: OnceLock<moka::sync::Cache<PeerKey, Arc<HashSet<Vec<u8>>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        moka::sync::Cache::builder()
            .max_capacity(10_000)
            .time_to_live(PEERS_MAX_AGE)
            .build()
    })
}

fn has_guests_cache() -> &'static moka::sync::Cache<CommunityId, bool> {
    static CACHE: OnceLock<moka::sync::Cache<CommunityId, bool>> = OnceLock::new();
    CACHE.get_or_init(|| {
        moka::sync::Cache::builder()
            .max_capacity(100_000)
            .time_to_live(HAS_GUESTS_MAX_AGE)
            .build()
    })
}

/// How long "this community has no guests" is reused. Live fan-out to a
/// community without guests (every community until an operator grants the
/// role) pays no per-recipient check.
const HAS_GUESTS_MAX_AGE: Duration = Duration::from_secs(5);

/// Whether `community` has any community guest. A failed read answers no for
/// [`HAS_GUESTS_MAX_AGE`]: a database outage must not stop global events for
/// every reader. During one, a guest may read global events past its peers
/// for that long; a "yes" read before it stays cached for its lifetime.
async fn community_has_guests(state: &AppState, community: CommunityId) -> bool {
    if let Some(has) = has_guests_cache().get(&community) {
        return has;
    }
    match state.db.community_has_guests(community).await {
        Ok(has) => {
            has_guests_cache().insert(community, has);
            has
        }
        Err(error) => {
            // Cached like an answer, so fan-out does not wait on the pool for
            // every global event while the database is unreachable.
            tracing::warn!(%community, %error, "community guest presence read failed");
            has_guests_cache().insert(community, false);
            false
        }
    }
}

/// Forget on this pod whether `community` has guests, after a roster change.
pub(crate) fn forget_has_guests(community: CommunityId) {
    has_guests_cache().invalidate(&community);
}

/// Drop `guest`'s cached peers on this pod, after one of its channel
/// memberships changed.
pub(crate) fn forget_peers(community: CommunityId, guest: &[u8]) {
    peer_cache().invalidate(&(community, guest.to_vec()));
}

/// What one community guest may read of the community-global events.
#[derive(Debug, Clone)]
pub(crate) struct GuestGlobalScope {
    reader: Vec<u8>,
    relay: Vec<u8>,
    peers: Arc<HashSet<Vec<u8>>>,
}

impl GuestGlobalScope {
    /// A scope that admits only the reader's own global events: used when
    /// the peer set cannot be read, so a failure hides events.
    fn own_only(reader: &[u8], relay: &[u8]) -> Self {
        Self {
            reader: reader.to_vec(),
            relay: relay.to_vec(),
            peers: Arc::new(HashSet::new()),
        }
    }

    fn known(&self, pubkey: &[u8]) -> bool {
        pubkey == self.reader.as_slice() || self.peers.contains(pubkey)
    }

    /// Whether the guest may read `event`, stored in `channel_id`. Channel
    /// events pass: channel access decides them.
    pub(crate) fn allows(&self, event: &nostr::Event, channel_id: Option<Uuid>) -> bool {
        if channel_id.is_some() {
            return true;
        }
        if ROSTER_KINDS.contains(&u32::from(event.kind.as_u16())) {
            return false;
        }
        let author = event.pubkey.to_bytes();
        if author.as_slice() == self.relay.as_slice() {
            return event_subjects(event).all(|subject| self.known(&subject));
        }
        self.known(&author)
    }
}

/// The 32-byte keys a relay-signed event is about: its `p` tags and a `d`
/// tag that holds a hex pubkey.
fn event_subjects(event: &nostr::Event) -> impl Iterator<Item = Vec<u8>> + '_ {
    event.tags.iter().filter_map(|tag| {
        let values = tag.as_slice();
        match values.first().map(String::as_str) {
            Some("p") | Some("d") => values
                .get(1)
                .filter(|value| value.len() == 64)
                .and_then(|value| hex::decode(value).ok()),
            _ => None,
        }
    })
}

/// `reader`'s [`GuestGlobalScope`] in `community`, or `None` when the reader
/// is not a community guest. The guest check reads the reader's cached
/// channel access, which every request path has already resolved. A failed read fails closed: the reader is
/// treated as a guest with no peers.
pub(crate) async fn guest_global_scope(
    state: &AppState,
    community: CommunityId,
    reader: &[u8],
) -> Option<GuestGlobalScope> {
    let relay = state.relay_keypair.public_key().to_bytes();
    match state.is_community_guest(community, reader).await {
        Ok(false) => return None,
        Ok(true) => {}
        Err(error) => {
            tracing::warn!(%community, %error, "community guest check failed; hiding global events");
            return Some(GuestGlobalScope::own_only(reader, &relay));
        }
    }
    let key = (community, reader.to_vec());
    if let Some(peers) = peer_cache().get(&key) {
        return Some(GuestGlobalScope {
            reader: reader.to_vec(),
            relay: relay.to_vec(),
            peers,
        });
    }
    match state.db.community_guest_peers(community, reader).await {
        Ok(peers) => {
            let peers = Arc::new(peers.into_iter().collect::<HashSet<_>>());
            peer_cache().insert(key, peers.clone());
            Some(GuestGlobalScope {
                reader: reader.to_vec(),
                relay: relay.to_vec(),
                peers,
            })
        }
        Err(error) => {
            tracing::warn!(%community, %error, "community guest peers read failed; hiding global events");
            Some(GuestGlobalScope::own_only(reader, &relay))
        }
    }
}

/// [`guest_global_scope`] for live fan-out, which checks many recipients
/// whose access may not be cached: a community with no guests answers
/// `None` for all of them from one cached read.
pub(crate) async fn fanout_guest_scope(
    state: &AppState,
    community: CommunityId,
    reader: &[u8],
) -> Option<GuestGlobalScope> {
    if !community_has_guests(state, community).await {
        return None;
    }
    guest_global_scope(state, community, reader).await
}

/// Whether `scope` (from [`guest_global_scope`]) admits `event`; `None`
/// admits everything.
pub(crate) fn admits(
    scope: Option<&GuestGlobalScope>,
    event: &nostr::Event,
    channel_id: Option<Uuid>,
) -> bool {
    scope.is_none_or(|scope| scope.allows(event, channel_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn event(keys: &Keys, kind: u16, tags: Vec<Vec<String>>) -> nostr::Event {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags.into_iter().map(|tag| Tag::parse(tag).expect("tag")))
            .sign_with_keys(keys)
            .expect("sign")
    }

    #[test]
    fn a_guest_reads_global_events_of_itself_and_its_peers_only() {
        let [guest, peer, stranger, relay] = std::array::from_fn(|_| Keys::generate());
        let scope = GuestGlobalScope {
            reader: guest.public_key().to_bytes().to_vec(),
            relay: relay.public_key().to_bytes().to_vec(),
            peers: Arc::new(HashSet::from([peer.public_key().to_bytes().to_vec()])),
        };
        let profile = |keys: &Keys| event(keys, 0, vec![]);
        let about = |keys: &Keys| {
            event(
                &relay,
                30382,
                vec![vec!["d".into(), keys.public_key().to_hex()]],
            )
        };

        assert!(scope.allows(&profile(&guest), None));
        assert!(scope.allows(&profile(&peer), None));
        assert!(!scope.allows(&profile(&stranger), None));
        assert!(scope.allows(&about(&peer), None));
        assert!(!scope.allows(&about(&stranger), None));
        for kind in [13534, 8000, 8001] {
            assert!(!scope.allows(&event(&relay, kind, vec![]), None), "{kind}");
        }
        // Channel events are left to channel access.
        assert!(scope.allows(&profile(&stranger), Some(Uuid::new_v4())));
        assert!(admits(None, &profile(&stranger), None));
    }
}
