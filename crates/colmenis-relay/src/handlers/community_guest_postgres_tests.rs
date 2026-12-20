//! Colmenis addition: what a community guest (`relay_members.role = 'guest'`)
//! may publish and read. A guest reads and writes only channels it is an
//! explicit member of, and cannot create, join or discover others or open
//! direct messages.

use std::sync::Arc;

use colmenis_core::TenantContext;
use colmenis_db::community_roster::OperatorRosterRole;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, http_auth, state};
use crate::handlers::ingest::{ingest_event, IngestError, IngestResult, COMMUNITY_GUEST_DENIED};
use crate::state::AppState;

struct Fixture {
    state: Arc<AppState>,
    tenant: TenantContext,
    owner: Keys,
    guest: Keys,
    member: Keys,
    /// An open channel the guest is not in.
    open: Uuid,
    /// An open channel the owner added the guest to.
    shared: Uuid,
}

impl Fixture {
    async fn new() -> Self {
        let state = state().await;
        let tenant = community(&state, "community-guest").await;
        let (owner, guest, member) = (Keys::generate(), Keys::generate(), Keys::generate());
        for (keys, role) in [
            (&guest, OperatorRosterRole::Guest),
            (&member, OperatorRosterRole::Member),
        ] {
            let _ = state
                .db
                .upsert_relay_member_as_operator(
                    tenant.community(),
                    &keys.public_key().to_hex(),
                    role,
                    Uuid::new_v4(),
                    &state.relay_keypair,
                )
                .await
                .expect("roster upsert");
        }
        let open = create_channel(&state, &tenant, &owner, &[]).await;
        let shared = create_channel(&state, &tenant, &owner, &[]).await;
        let fixture = Self {
            state,
            tenant,
            owner,
            guest,
            member,
            open,
            shared,
        };
        let added = fixture
            .submit(
                &fixture.owner,
                9000,
                vec![
                    vec!["h".into(), shared.to_string()],
                    vec!["p".into(), fixture.guest.public_key().to_hex()],
                ],
            )
            .await;
        accepted(added, "owner adds the guest");
        fixture
    }

    async fn submit(
        &self,
        actor: &Keys,
        kind: u16,
        tags: Vec<Vec<String>>,
    ) -> Result<IngestResult, IngestError> {
        let tags: Vec<Tag> = tags
            .into_iter()
            .map(|tag| Tag::parse(tag).expect("tag"))
            .chain([Tag::parse(["client", &Uuid::new_v4().to_string()]).expect("tag")])
            .collect();
        let event = EventBuilder::new(Kind::Custom(kind), "hello")
            .tags(tags)
            .sign_with_keys(actor)
            .expect("sign");
        ingest_event(&self.state, &self.tenant, event, http_auth(actor)).await
    }

    async fn post(&self, actor: &Keys, channel: Uuid) -> Result<IngestResult, IngestError> {
        self.submit(actor, 9, vec![vec!["h".into(), channel.to_string()]])
            .await
    }
}

fn accepted(result: Result<IngestResult, IngestError>, what: &str) {
    if let Err(error) = result {
        panic!("{what}: {error:?}");
    }
}

fn rejected(result: Result<IngestResult, IngestError>, reason: &str) {
    match result {
        Err(IngestError::Rejected(message)) => {
            assert!(message.contains(reason), "{message:?} lacks {reason:?}");
        }
        other => panic!(
            "expected a rejection with {reason:?}, got {:?}",
            other.map(|_| ())
        ),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_posts_only_where_it_is_a_member() {
    let f = Fixture::new().await;

    let shared = f.post(&f.guest, f.shared).await;
    accepted(shared, "guest posts in its channel");
    rejected(
        f.post(&f.guest, f.open).await,
        "restricted: not a channel member",
    );
    // A member who is not in the open channel still may: the open fallback
    // is unchanged for everyone else.
    let member = f.post(&f.member, f.open).await;
    accepted(member, "member posts in an open channel");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_cannot_create_join_or_open_direct_messages() {
    let f = Fixture::new().await;

    let new_channel = Uuid::new_v4().to_string();
    rejected(
        f.submit(
            &f.guest,
            9007,
            vec![
                vec!["h".into(), new_channel.clone()],
                vec!["name".into(), format!("guest-{new_channel}")],
            ],
        )
        .await,
        COMMUNITY_GUEST_DENIED,
    );
    rejected(
        f.submit(&f.guest, 9021, vec![vec!["h".into(), f.open.to_string()]])
            .await,
        COMMUNITY_GUEST_DENIED,
    );
    rejected(
        f.submit(
            &f.guest,
            41010,
            vec![vec!["p".into(), f.member.public_key().to_hex()]],
        )
        .await,
        COMMUNITY_GUEST_DENIED,
    );
    // Self-adding through kind:9000 is refused at the channel gate.
    rejected(
        f.submit(
            &f.guest,
            9000,
            vec![
                vec!["h".into(), f.open.to_string()],
                vec!["p".into(), f.guest.public_key().to_hex()],
            ],
        )
        .await,
        "restricted: not a channel member",
    );
    assert!(!f
        .state
        .db
        .is_member(
            f.tenant.community(),
            f.open,
            &f.guest.public_key().to_bytes()
        )
        .await
        .expect("membership read"));

    // A member may still open a direct message with the guest.
    let dm = f
        .submit(
            &f.member,
            41010,
            vec![vec!["p".into(), f.guest.public_key().to_hex()]],
        )
        .await;
    accepted(dm, "member opens a DM with a guest");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_reads_only_its_member_channels() {
    let f = Fixture::new().await;
    let guest = f.guest.public_key().to_bytes();
    let member = f.member.public_key().to_bytes();

    assert!(f
        .state
        .is_community_guest(f.tenant.community(), &guest)
        .await
        .expect("guest read"));
    assert!(!f
        .state
        .is_community_guest(f.tenant.community(), &member)
        .await
        .expect("member read"));

    let guest_access = f
        .state
        .get_channel_access_cached(f.tenant.community(), &guest)
        .await
        .expect("guest access");
    assert_eq!(guest_access.implicit, vec![f.shared]);
    let member_access = f
        .state
        .get_channel_access_cached(f.tenant.community(), &member)
        .await
        .expect("member access");
    assert!(member_access.implicit.contains(&f.open));
    assert!(member_access.implicit.contains(&f.shared));
}
