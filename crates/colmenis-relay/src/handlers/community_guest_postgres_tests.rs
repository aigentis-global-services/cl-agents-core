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
use crate::handlers::ingest::{
    ingest_event, IngestAuth, IngestError, IngestResult, COMMUNITY_GUEST_DENIED,
};
use crate::state::AppState;

struct Fixture {
    state: Arc<AppState>,
    tenant: TenantContext,
    owner: Keys,
    guest: Keys,
    member: Keys,
    /// A community admin.
    admin: Keys,
    /// An open channel the guest is not in.
    open: Uuid,
    /// An open channel the owner added the guest to.
    shared: Uuid,
}

impl Fixture {
    async fn new() -> Self {
        Self::build(state().await).await
    }

    /// A fixture on a relay with `COLMENIS_COMMUNITY_GUESTS=true`.
    async fn with_guests() -> Self {
        Self::build(
            crate::state::tests::test_state_configured(|config| config.community_guests = true)
                .await,
        )
        .await
    }

    async fn build(state: Arc<AppState>) -> Self {
        let tenant = community(&state, "community-guest").await;
        let (owner, guest, member, admin) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        for (keys, role) in [
            (&guest, OperatorRosterRole::Guest),
            (&member, OperatorRosterRole::Member),
            (&admin, OperatorRosterRole::Admin),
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
            admin,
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
        let auth = match http_auth(actor) {
            // Roster commands (kind:9030-9032) need admin:users.
            IngestAuth::Http {
                pubkey,
                mut scopes,
                auth_method,
            } => {
                scopes.push(colmenis_auth::Scope::AdminUsers);
                IngestAuth::Http {
                    pubkey,
                    scopes,
                    auth_method,
                }
            }
            other => other,
        };
        ingest_event(&self.state, &self.tenant, event, auth).await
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

impl Fixture {
    /// The roster role of `keys`, if any.
    async fn roster_role(&self, keys: &Keys) -> Option<String> {
        self.state
            .db
            .get_relay_member(self.tenant.community(), &keys.public_key().to_hex())
            .await
            .expect("roster read")
            .map(|member| member.role)
    }

    async fn change_role(
        &self,
        actor: &Keys,
        target: &Keys,
        role: &str,
    ) -> Result<IngestResult, IngestError> {
        self.submit(
            actor,
            9032,
            vec![
                vec!["p".into(), target.public_key().to_hex()],
                vec!["role".into(), role.into()],
            ],
        )
        .await
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_reads_global_events_of_its_channel_peers_only() {
    let f = Fixture::new().await;
    let community = f.tenant.community();
    let profile = |keys: &Keys| {
        EventBuilder::new(Kind::Metadata, "{}")
            .sign_with_keys(keys)
            .expect("sign")
    };
    let relay_list = EventBuilder::new(Kind::Custom(13534), "")
        .sign_with_keys(&f.state.relay_keypair)
        .expect("sign");

    let scope = crate::community_guest::guest_global_scope(
        &f.state,
        community,
        &f.guest.public_key().to_bytes(),
    )
    .await
    .expect("a guest has a scope");
    // The owner shares the guest's channel; the member shares none.
    assert!(scope.allows(&profile(&f.owner), None));
    assert!(scope.allows(&profile(&f.guest), None));
    assert!(!scope.allows(&profile(&f.member), None));
    assert!(!scope.allows(&relay_list, None));

    // Everyone else reads every global event.
    assert!(crate::community_guest::guest_global_scope(
        &f.state,
        community,
        &f.member.public_key().to_bytes(),
    )
    .await
    .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_admin_removes_and_changes_community_guests() {
    let f = Fixture::with_guests().await;

    // member -> guest -> member, by an admin.
    accepted(
        f.change_role(&f.admin, &f.member, "guest").await,
        "admin makes a guest",
    );
    assert_eq!(f.roster_role(&f.member).await.as_deref(), Some("guest"));
    assert!(f
        .state
        .is_community_guest(f.tenant.community(), &f.member.public_key().to_bytes())
        .await
        .expect("guest read"));
    accepted(
        f.change_role(&f.admin, &f.member, "member").await,
        "admin makes a member",
    );
    assert_eq!(f.roster_role(&f.member).await.as_deref(), Some("member"));
    // Same role again is a no-op.
    accepted(f.change_role(&f.admin, &f.member, "member").await, "no-op");

    // An admin neither grants admin nor changes another admin.
    let other_admin = Keys::generate();
    let _ = f
        .state
        .db
        .upsert_relay_member_as_operator(
            f.tenant.community(),
            &other_admin.public_key().to_hex(),
            OperatorRosterRole::Admin,
            Uuid::new_v4(),
            &f.state.relay_keypair,
        )
        .await
        .expect("second admin");
    rejected(
        f.change_role(&f.admin, &f.member, "admin").await,
        "only owner can grant admin",
    );
    rejected(
        f.change_role(&f.admin, &other_admin, "member").await,
        "admins can only change members and guests",
    );
    // A member changes nothing.
    rejected(
        f.change_role(&f.member, &f.guest, "member").await,
        "must be admin or owner",
    );

    // An admin removes a guest.
    accepted(
        f.submit(
            &f.admin,
            9031,
            vec![vec!["p".into(), f.guest.public_key().to_hex()]],
        )
        .await,
        "admin removes a guest",
    );
    assert_eq!(f.roster_role(&f.guest).await, None);
    // But still no other admin.
    rejected(
        f.submit(
            &f.admin,
            9031,
            vec![vec!["p".into(), other_admin.public_key().to_hex()]],
        )
        .await,
        "admins can only remove members and guests",
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn no_one_makes_a_community_guest_while_guests_are_off() {
    let f = Fixture::new().await;

    rejected(
        f.change_role(&f.admin, &f.member, "guest").await,
        "community guests are disabled",
    );
    assert_eq!(f.roster_role(&f.member).await.as_deref(), Some("member"));
    // A guest that exists may still become a member.
    accepted(
        f.change_role(&f.admin, &f.guest, "member").await,
        "guest to member",
    );
}
