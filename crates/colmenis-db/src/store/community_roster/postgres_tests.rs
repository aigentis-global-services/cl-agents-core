//! Colmenis addition: operator roster writes and community-guest reads.

use super::{OperatorRosterRole, OperatorUpsert, RoleChange};
use crate::relay_members::{OwnerQuotaPolicy, PreviousOwnerRole, TransferResult};
use crate::Db;
use colmenis_core::channel::{ChannelType, ChannelVisibility};
use colmenis_core::CommunityId;
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    db: Db,
    pool: PgPool,
    relay: Keys,
    owner: Keys,
    community: CommunityId,
}

impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB");
        if std::env::var("COLMENIS_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            crate::migration::run_migrations(&pool)
                .await
                .expect("migrate test DB");
        }
        let community = CommunityId::from_uuid(Uuid::new_v4());
        sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
            .bind(community.as_uuid())
            .bind(format!("roster-{}.example", community.as_uuid().simple()))
            .execute(&pool)
            .await
            .expect("insert community");
        let fixture = Self {
            db: Db::from_pool(pool.clone()),
            pool,
            relay: Keys::generate(),
            owner: Keys::generate(),
            community,
        };
        let _ = fixture
            .db
            .bootstrap_owner(
                community,
                &fixture.owner.public_key().to_hex(),
                &fixture.relay,
            )
            .await
            .expect("bootstrap owner");
        fixture
    }

    async fn upsert(
        &self,
        keys: &Keys,
        role: OperatorRosterRole,
        actor: Uuid,
    ) -> crate::relay_members::MembershipWrite<OperatorUpsert> {
        self.db
            .upsert_relay_member_as_operator(
                self.community,
                &keys.public_key().to_hex(),
                role,
                actor,
                &self.relay,
            )
            .await
            .expect("operator upsert")
    }

    /// `(role, created_by, updated_by, auto_join_pending is set)`.
    async fn row(&self, keys: &Keys) -> Option<(String, Option<Uuid>, Option<Uuid>, bool)> {
        sqlx::query_as(
            "SELECT role, created_by, updated_by, auto_join_pending IS NOT NULL \
             FROM relay_members WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(self.community.as_uuid())
        .bind(keys.public_key().to_hex())
        .fetch_optional(&self.pool)
        .await
        .expect("read roster row")
    }

    async fn open_channel(&self, name: &str) -> Uuid {
        self.channel(name, ChannelType::Stream, ChannelVisibility::Open)
            .await
    }

    async fn channel(
        &self,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
    ) -> Uuid {
        self.db
            .create_channel(
                self.community,
                &format!("{name}-{}", Uuid::new_v4().simple()),
                channel_type,
                visibility,
                None,
                &self.owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    async fn join(&self, channel: Uuid, keys: &Keys) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(self.community.as_uuid())
        .bind(channel)
        .bind(keys.public_key().to_bytes().as_slice())
        .execute(&self.pool)
        .await
        .expect("join channel");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_upsert_creates_a_guest_with_its_actor_and_no_default_channel_work() {
    let f = Fixture::new().await;
    let guest = Keys::generate();
    let actor = Uuid::new_v4();

    let write = f.upsert(&guest, OperatorRosterRole::Guest, actor).await;

    assert_eq!(write.outcome, OperatorUpsert::Created);
    assert!(write.snapshot.is_some(), "a change commits a NIP-43 list");
    assert_eq!(
        f.row(&guest).await,
        Some(("guest".to_owned(), Some(actor), Some(actor), false))
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_upsert_of_a_member_records_default_channel_work() {
    let f = Fixture::new().await;
    let member = Keys::generate();
    let actor = Uuid::new_v4();

    let write = f.upsert(&member, OperatorRosterRole::Member, actor).await;

    assert_eq!(write.outcome, OperatorUpsert::Created);
    assert_eq!(
        f.row(&member).await,
        Some(("member".to_owned(), Some(actor), Some(actor), true))
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_upsert_is_idempotent_and_changes_roles_with_the_new_actor() {
    let f = Fixture::new().await;
    let key = Keys::generate();
    let creator = Uuid::new_v4();
    let _ = f.upsert(&key, OperatorRosterRole::Member, creator).await;

    let again = f
        .upsert(&key, OperatorRosterRole::Member, Uuid::new_v4())
        .await;
    assert_eq!(again.outcome, OperatorUpsert::Unchanged);
    assert!(again.snapshot.is_none(), "no change, no list");
    assert_eq!(
        f.row(&key).await,
        Some(("member".to_owned(), Some(creator), Some(creator), true))
    );

    let editor = Uuid::new_v4();
    let demoted = f.upsert(&key, OperatorRosterRole::Guest, editor).await;
    assert_eq!(
        demoted.outcome,
        OperatorUpsert::Updated {
            previous_role: "member".to_owned()
        }
    );
    assert!(demoted.snapshot.is_some());
    // A guest never gets the default channels: pending work is dropped.
    assert_eq!(
        f.row(&key).await,
        Some(("guest".to_owned(), Some(creator), Some(editor), false))
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_upsert_never_changes_the_owner() {
    let f = Fixture::new().await;

    let write = f
        .upsert(&f.owner, OperatorRosterRole::Admin, Uuid::new_v4())
        .await;

    assert_eq!(write.outcome, OperatorUpsert::IsOwner);
    assert!(write.snapshot.is_none());
    assert_eq!(f.row(&f.owner).await.expect("owner row").0, "owner");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_upsert_refuses_a_community_being_deleted() {
    let f = Fixture::new().await;
    sqlx::query("UPDATE communities SET deletion_state = 'fenced' WHERE id = $1")
        .bind(f.community.as_uuid())
        .execute(&f.pool)
        .await
        .expect("fence community");

    let refused =
        f.db.upsert_relay_member_as_operator(
            f.community,
            &Keys::generate().public_key().to_hex(),
            OperatorRosterRole::Guest,
            Uuid::new_v4(),
            &f.relay,
        )
        .await;

    assert!(
        matches!(refused, Err(crate::DbError::AccessDenied(_))),
        "{refused:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_reads_only_the_channels_it_is_a_member_of() {
    let f = Fixture::new().await;
    let guest = Keys::generate();
    let member = Keys::generate();
    let _ = f
        .upsert(&guest, OperatorRosterRole::Guest, Uuid::new_v4())
        .await;
    let _ = f
        .upsert(&member, OperatorRosterRole::Member, Uuid::new_v4())
        .await;
    let open = f.open_channel("open").await;
    let shared = f.open_channel("shared").await;
    let system = f
        .channel("system", ChannelType::System, ChannelVisibility::Open)
        .await;
    f.join(shared, &guest).await;
    let guest_key = guest.public_key().to_bytes();
    let member_key = member.public_key().to_bytes();

    let guest_set =
        f.db.get_member_channels_read_at(f.community, &guest_key)
            .await
            .expect("guest member channels")
            .value;
    assert!(guest_set.community_guest);
    assert_eq!(guest_set.implicit, vec![shared]);
    let member_set =
        f.db.get_member_channels_read_at(f.community, &member_key)
            .await
            .expect("member channels")
            .value;
    assert!(!member_set.community_guest);

    let guest_access =
        f.db.get_accessible_channel_ids(f.community, &guest_key)
            .await
            .expect("guest access");
    assert_eq!(guest_access, vec![shared]);
    let member_access =
        f.db.get_accessible_channel_ids(f.community, &member_key)
            .await
            .expect("member access");
    assert!(member_access.contains(&open) && member_access.contains(&shared));

    // The channel list (`GET /api/channels` and similar) follows the same rule.
    let listed = |rows: Vec<crate::channel_members::AccessibleChannel>| {
        rows.into_iter()
            .map(|row| row.channel.id)
            .collect::<Vec<_>>()
    };
    let guest_listed = listed(
        f.db.get_accessible_channels(f.community, &guest_key, None, None)
            .await
            .expect("guest channel list"),
    );
    assert_eq!(guest_listed, vec![shared]);
    let member_listed = listed(
        f.db.get_accessible_channels(f.community, &member_key, None, None)
            .await
            .expect("member channel list"),
    );
    assert!(member_listed.contains(&open) && member_listed.contains(&shared));

    // Named-only channels (system ones) and named unlisted open channels:
    // only membership counts for a guest.
    let guest_named =
        f.db.get_readable_named_only_channels(f.community, &guest_key, &[system, open])
            .await
            .expect("guest named-only");
    assert!(guest_named.is_empty(), "{guest_named:?}");
    let member_named =
        f.db.get_readable_named_only_channels(f.community, &member_key, &[system])
            .await
            .expect("member named-only");
    assert!(member_named.iter().any(|channel| channel.id == system));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_cannot_admit_agents_through_owner_delegation() {
    let f = Fixture::new().await;
    let guest = Keys::generate();
    let member = Keys::generate();
    let _ = f
        .upsert(&guest, OperatorRosterRole::Guest, Uuid::new_v4())
        .await;
    let _ = f
        .upsert(&member, OperatorRosterRole::Member, Uuid::new_v4())
        .await;

    for (keys, delegates) in [(&guest, false), (&member, true), (&f.owner, true)] {
        assert_eq!(
            f.db.is_delegating_relay_member(f.community, &keys.public_key().to_hex())
                .await
                .expect("delegation read"),
            delegates
        );
    }
    assert!(!f
        .db
        .is_delegating_relay_member(f.community, &Keys::generate().public_key().to_hex())
        .await
        .expect("stranger read"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn transfer_can_keep_the_former_owner_as_admin_and_records_the_actor() {
    let f = Fixture::new().await;
    let steward = Keys::generate();
    let actor = Uuid::new_v4();

    let write =
        f.db.transfer_ownership_as(
            f.community,
            &steward.public_key().to_hex(),
            &f.owner.public_key().to_hex(),
            PreviousOwnerRole::Admin,
            Some(actor),
            OwnerQuotaPolicy::Enforce,
            &f.relay,
        )
        .await
        .expect("transfer");

    assert_eq!(
        write.outcome,
        TransferResult::Transferred {
            previous_owner: Some(f.owner.public_key().to_hex())
        }
    );
    let steward_row = f.row(&steward).await.expect("steward row");
    assert_eq!(
        (steward_row.0.as_str(), steward_row.1, steward_row.2),
        ("owner", Some(actor), Some(actor))
    );
    let former = f.row(&f.owner).await.expect("former owner row");
    assert_eq!((former.0.as_str(), former.2), ("admin", Some(actor)));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn transfer_still_demotes_the_former_owner_to_member_by_default() {
    let f = Fixture::new().await;
    let steward = Keys::generate();

    let write =
        f.db.transfer_ownership(
            f.community,
            &steward.public_key().to_hex(),
            &f.owner.public_key().to_hex(),
            &f.relay,
        )
        .await
        .expect("transfer");

    assert!(matches!(write.outcome, TransferResult::Transferred { .. }));
    let former = f.row(&f.owner).await.expect("former owner row");
    assert_eq!((former.0.as_str(), former.2), ("member", None));
}

/// Make `owner` the owner of `count` other communities.
async fn own_communities(f: &Fixture, owner: &Keys, count: usize) {
    for _ in 0..count {
        let community = Uuid::new_v4();
        sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("owned-{}.example", community.simple()))
            .execute(&f.pool)
            .await
            .expect("insert community");
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'owner')",
        )
        .bind(community)
        .bind(owner.public_key().to_hex())
        .execute(&f.pool)
        .await
        .expect("insert owner row");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_exempt_transfer_ignores_the_owner_quota_and_the_default_keeps_it() {
    let f = Fixture::new().await;
    let steward = Keys::generate();
    own_communities(
        &f,
        &steward,
        crate::relay_members::MAX_LIFETIME_COMMUNITIES_PER_OWNER as usize,
    )
    .await;
    let transfer = |policy| {
        let db = f.db.clone();
        let steward = steward.public_key().to_hex();
        let owner = f.owner.public_key().to_hex();
        let relay = f.relay.clone();
        let community = f.community;
        async move {
            db.transfer_ownership_as(
                community,
                &steward,
                &owner,
                PreviousOwnerRole::Admin,
                None,
                policy,
                &relay,
            )
            .await
            .expect("transfer")
            .outcome
        }
    };

    assert_eq!(
        transfer(OwnerQuotaPolicy::Enforce).await,
        TransferResult::LimitReached
    );
    assert!(matches!(
        transfer(OwnerQuotaPolicy::Exempt).await,
        TransferResult::Transferred { .. }
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_exempt_create_ignores_the_owner_quota_and_the_default_keeps_it() {
    let f = Fixture::new().await;
    let steward = Keys::generate();
    own_communities(
        &f,
        &steward,
        crate::relay_members::MAX_LIFETIME_COMMUNITIES_PER_OWNER as usize,
    )
    .await;
    let create = |policy| {
        let db = f.db.clone();
        let steward = steward.public_key().to_hex();
        let relay = f.relay.clone();
        async move {
            db.create_community_with_owner_and_nip_fi_policy_as(
                &format!("steward-{}.example", Uuid::new_v4().simple()),
                &steward,
                &[],
                false,
                policy,
                &relay,
            )
            .await
            .expect("create")
            .outcome
        }
    };

    assert!(matches!(
        create(OwnerQuotaPolicy::Enforce).await,
        crate::CreateCommunityWithOwnerResult::LimitReached
    ));
    assert!(matches!(
        create(OwnerQuotaPolicy::Exempt).await,
        crate::CreateCommunityWithOwnerResult::Created(_)
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_peers_are_the_members_of_its_channels() {
    let f = Fixture::new().await;
    let guest = Keys::generate();
    let peer = Keys::generate();
    let stranger = Keys::generate();
    let _ = f
        .upsert(&guest, OperatorRosterRole::Guest, Uuid::new_v4())
        .await;
    let shared = f.open_channel("shared").await;
    let other = f.open_channel("other").await;
    f.join(shared, &guest).await;
    f.join(shared, &peer).await;
    f.join(other, &stranger).await;
    // A removed membership shares nothing.
    let gone = Keys::generate();
    f.join(shared, &gone).await;
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(f.community.as_uuid())
    .bind(shared)
    .bind(gone.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("remove");

    let mut peers =
        f.db.community_guest_peers(f.community, &guest.public_key().to_bytes())
            .await
            .expect("peers");
    peers.sort();
    let mut expected = vec![
        guest.public_key().to_bytes().to_vec(),
        peer.public_key().to_bytes().to_vec(),
        // The channel creator is its owner member.
        f.owner.public_key().to_bytes().to_vec(),
    ];
    expected.sort();
    assert_eq!(peers, expected);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_role_change_applies_only_from_the_allowed_roles() {
    let f = Fixture::new().await;
    let member = Keys::generate();
    let admin = Keys::generate();
    let _ = f
        .upsert(&member, OperatorRosterRole::Member, Uuid::new_v4())
        .await;
    let _ = f
        .upsert(&admin, OperatorRosterRole::Admin, Uuid::new_v4())
        .await;
    let change = |keys: &Keys, role: &'static str, from: &'static [&'static str]| {
        let db = f.db.clone();
        let pubkey = keys.public_key().to_hex();
        let relay = f.relay.clone();
        let community = f.community;
        async move {
            db.update_relay_member_role_from(community, &pubkey, role, from, &relay)
                .await
                .expect("role change")
                .outcome
        }
    };
    const ADMIN_MAY_CHANGE: &[&str] = &["member", "guest"];

    assert_eq!(
        change(&member, "guest", ADMIN_MAY_CHANGE).await,
        RoleChange::Updated {
            previous_role: "member".into()
        }
    );
    let row = f.row(&member).await.expect("row");
    assert_eq!((row.0.as_str(), row.2, row.3), ("guest", None, false));
    assert_eq!(
        change(&member, "member", ADMIN_MAY_CHANGE).await,
        RoleChange::Updated {
            previous_role: "guest".into()
        }
    );
    assert_eq!(
        change(&member, "member", ADMIN_MAY_CHANGE).await,
        RoleChange::Unchanged
    );
    assert_eq!(
        change(&admin, "guest", ADMIN_MAY_CHANGE).await,
        RoleChange::NotAllowed {
            current_role: "admin".into()
        }
    );
    assert_eq!(
        change(&f.owner, "guest", &["admin", "member", "guest"]).await,
        RoleChange::NotAllowed {
            current_role: "owner".into()
        }
    );
    assert_eq!(
        change(&Keys::generate(), "guest", ADMIN_MAY_CHANGE).await,
        RoleChange::NotFound
    );
}
