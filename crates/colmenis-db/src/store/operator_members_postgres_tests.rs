//! Colmenis addition: operator member activity and operator channel removal.

use super::{MemberActivity, OperatorChannelPut, OperatorChannelRemoval};
use crate::{Db, DbError};
use colmenis_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use colmenis_core::CommunityId;
use nostr::Keys;
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    db: Db,
    pool: PgPool,
    owner: Keys,
    now: u64,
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
        Self {
            db: Db::from_pool(pool.clone()),
            pool,
            owner: Keys::generate(),
            now: chrono::Utc::now().timestamp().unsigned_abs(),
        }
    }

    async fn community(&self) -> (CommunityId, String) {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let host = format!("activity-{}.example", community.as_uuid().simple());
        sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
            .bind(community.as_uuid())
            .bind(&host)
            .execute(&self.pool)
            .await
            .expect("insert community");
        (community, host)
    }

    /// An open stream owned by `owner`.
    async fn channel(&self, community: CommunityId, name: &str) -> Uuid {
        self.db
            .create_channel(
                community,
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &self.owner.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    async fn join(&self, community: CommunityId, channel: Uuid, keys: &Keys, role: MemberRole) {
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, $4::member_role)",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(keys.public_key().to_bytes().as_slice())
        .bind(role.to_string())
        .execute(&self.pool)
        .await
        .expect("join channel");
    }

    /// Store an event of `kind` by `keys`, `ago` seconds before now.
    async fn post(
        &self,
        community: CommunityId,
        channel: Uuid,
        keys: &Keys,
        kind: u16,
        ago: u64,
    ) -> nostr::Event {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), Uuid::new_v4().to_string())
            .custom_created_at(nostr::Timestamp::from(self.now - ago))
            .sign_with_keys(keys)
            .expect("sign event");
        crate::test_support::insert_historical_event(&self.pool, community, &event, channel).await;
        event
    }

    async fn activity(&self, keys: &[&Keys], max_channels: usize) -> Vec<MemberActivity> {
        let pubkeys: Vec<Vec<u8>> = keys
            .iter()
            .map(|keys| keys.public_key().to_bytes().to_vec())
            .collect();
        self.db
            .member_activity(&pubkeys, max_channels)
            .await
            .expect("member activity")
    }

    fn at(&self, ago: u64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(i64::try_from(self.now - ago).expect("secs"), 0)
            .expect("timestamp")
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_activity_lists_live_memberships_with_message_counts() {
    let fx = Fixture::new().await;
    let agent = Keys::generate();
    let (community, host) = fx.community().await;
    let busy = fx.channel(community, "busy").await;
    let quiet = fx.channel(community, "quiet").await;
    let left = fx.channel(community, "left").await;
    let gone = fx.channel(community, "gone").await;
    for channel in [busy, quiet, left, gone] {
        fx.join(community, channel, &agent, MemberRole::Bot).await;
    }

    // Two messages count; a deleted one and a reaction do not.
    fx.post(community, busy, &agent, 9, 300).await;
    fx.post(community, busy, &agent, 40002, 200).await;
    let deleted = fx.post(community, busy, &agent, 9, 150).await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(deleted.id.as_bytes().as_slice())
        .execute(&fx.pool)
        .await
        .expect("delete event");
    fx.post(community, busy, &agent, 7, 100).await;
    // Messages in a channel the key left or that was deleted are not listed.
    fx.post(community, left, &agent, 9, 50).await;
    fx.post(community, gone, &agent, 9, 50).await;
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community.as_uuid())
    .bind(left)
    .execute(&fx.pool)
    .await
    .expect("leave channel");
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(gone)
        .execute(&fx.pool)
        .await
        .expect("delete channel");
    // An archived community is not listed either.
    let (archived, _) = fx.community().await;
    let archived_channel = fx.channel(archived, "archived").await;
    fx.join(archived, archived_channel, &agent, MemberRole::Member)
        .await;
    sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
        .bind(archived.as_uuid())
        .execute(&fx.pool)
        .await
        .expect("archive community");
    sqlx::query("INSERT INTO users (community_id, pubkey, display_name) VALUES ($1, $2, $3)")
        .bind(community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .bind("Build agent")
        .execute(&fx.pool)
        .await
        .expect("insert profile");

    let stranger = Keys::generate();
    let activity = fx.activity(&[&stranger, &agent], 50).await;
    assert_eq!(activity.len(), 2);
    assert_eq!(
        activity[0].pubkey,
        stranger.public_key().to_bytes().to_vec()
    );
    assert!(activity[0].channels.is_empty());
    assert_eq!(activity[0].last_event_at, None);
    assert_eq!(activity[0].display_name, None);

    let agent_activity = &activity[1];
    assert_eq!(agent_activity.display_name.as_deref(), Some("Build agent"));
    // The latest event of any kind, deleted or not, in any community.
    assert_eq!(agent_activity.last_event_at, Some(fx.at(50)));
    assert!(!agent_activity.channels_truncated);
    let names: Vec<&str> = agent_activity
        .channels
        .iter()
        .map(|channel| channel.channel_name.as_str())
        .collect();
    assert_eq!(names, ["busy", "quiet"]);
    let busy_row = &agent_activity.channels[0];
    assert_eq!(busy_row.community_host, host);
    assert_eq!(busy_row.channel_id, busy);
    assert_eq!(busy_row.role, "bot");
    assert_eq!(busy_row.messages, 2);
    assert_eq!(busy_row.last_message_at, Some(fx.at(200)));
    assert_eq!(agent_activity.channels[1].messages, 0);
    assert_eq!(agent_activity.channels[1].last_message_at, None);
    assert_eq!(agent_activity.messages(), 2);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_activity_truncates_channels_newest_message_first() {
    let fx = Fixture::new().await;
    let agent = Keys::generate();
    let (community, _) = fx.community().await;
    let mut channels = Vec::new();
    for (index, ago) in [(0, 400), (1, 100), (2, 300)] {
        let channel = fx.channel(community, &format!("channel-{index}")).await;
        fx.join(community, channel, &agent, MemberRole::Member)
            .await;
        fx.post(community, channel, &agent, 9, ago).await;
        channels.push(channel);
    }

    let activity = fx.activity(&[&agent, &agent], 2).await;
    for entry in &activity {
        assert!(entry.channels_truncated);
        let ids: Vec<Uuid> = entry.channels.iter().map(|c| c.channel_id).collect();
        assert_eq!(ids, [channels[1], channels[2]]);
        // The total covers the listed channels only.
        assert_eq!(entry.messages(), 2);
    }
    let all = fx.activity(&[&agent], 3).await;
    assert!(!all[0].channels_truncated);
    assert_eq!(all[0].channels.len(), 3);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_removal_kicks_members_but_keeps_the_last_owner() {
    let fx = Fixture::new().await;
    let relay = Keys::generate();
    let relay_key = relay.public_key().to_bytes().to_vec();
    let agent = Keys::generate();
    let (community, _) = fx.community().await;
    let channel = fx.channel(community, "general").await;
    fx.join(community, channel, &agent, MemberRole::Bot).await;
    let remove = |keys: &Keys| {
        let pubkey = keys.public_key().to_bytes().to_vec();
        let relay_key = relay_key.clone();
        let db = fx.db.clone();
        async move {
            db.remove_channel_member_as_operator(community, channel, &pubkey, &relay_key)
                .await
        }
    };

    assert_eq!(
        remove(&agent).await.expect("remove agent"),
        OperatorChannelRemoval::Removed
    );
    assert!(!fx
        .db
        .is_member(community, channel, &agent.public_key().to_bytes())
        .await
        .expect("is member"));
    assert_eq!(
        remove(&agent).await.expect("remove again"),
        OperatorChannelRemoval::NotMember {
            removed_by: Some(relay_key.clone())
        }
    );
    assert_eq!(
        remove(&Keys::generate()).await.expect("remove stranger"),
        OperatorChannelRemoval::NotMember { removed_by: None }
    );

    // The creator is the only owner.
    assert_eq!(
        remove(&fx.owner).await.expect("remove owner"),
        OperatorChannelRemoval::LastOwner
    );
    assert!(fx
        .db
        .is_member(community, channel, &fx.owner.public_key().to_bytes())
        .await
        .expect("owner stays"));
    // With a second owner, an owner can be removed.
    let co_owner = Keys::generate();
    fx.join(community, channel, &co_owner, MemberRole::Owner)
        .await;
    assert_eq!(
        remove(&fx.owner).await.expect("remove owner"),
        OperatorChannelRemoval::Removed
    );

    // Unknown and deleted channels are refused.
    let result = fx
        .db
        .remove_channel_member_as_operator(
            community,
            Uuid::new_v4(),
            &co_owner.public_key().to_bytes(),
            &relay_key,
        )
        .await;
    assert!(
        matches!(result, Err(DbError::ChannelNotFound(_))),
        "{result:?}"
    );
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(channel)
        .execute(&fx.pool)
        .await
        .expect("delete channel");
    let result = remove(&co_owner).await;
    assert!(
        matches!(result, Err(DbError::ChannelNotFound(_))),
        "{result:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn operator_put_adds_private_channel_members_idempotently() {
    let fx = Fixture::new().await;
    let relay = Keys::generate();
    let relay_key = relay.public_key().to_bytes().to_vec();
    let (community, _) = fx.community().await;
    let channel = fx
        .db
        .create_channel(
            community,
            "private",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &fx.owner.public_key().to_bytes(),
            None,
        )
        .await
        .expect("create private channel")
        .id;
    let guest = Keys::generate();
    let guest_key = guest.public_key().to_bytes().to_vec();
    let put = |pubkey: Vec<u8>, role: MemberRole| {
        let relay_key = relay_key.clone();
        let db = fx.db.clone();
        async move {
            db.put_channel_member_as_operator(community, channel, &pubkey, role, &relay_key)
                .await
        }
    };

    // The relay key is no channel member, yet the operator adds to a
    // private channel.
    assert_eq!(
        put(guest_key.clone(), MemberRole::Member)
            .await
            .expect("add"),
        OperatorChannelPut::Added
    );
    assert!(fx
        .db
        .is_member(community, channel, &guest_key)
        .await
        .expect("is member"));
    assert_eq!(
        put(guest_key.clone(), MemberRole::Member)
            .await
            .expect("again"),
        OperatorChannelPut::Unchanged
    );
    assert_eq!(
        put(guest_key.clone(), MemberRole::Guest)
            .await
            .expect("role"),
        OperatorChannelPut::Updated {
            previous_role: "member".into()
        }
    );
    // A removed membership comes back.
    fx.db
        .remove_channel_member_as_operator(community, channel, &guest_key, &relay_key)
        .await
        .expect("remove");
    assert_eq!(
        put(guest_key.clone(), MemberRole::Member)
            .await
            .expect("re-add"),
        OperatorChannelPut::Added
    );

    // The last owner keeps its role; the operator never grants owner.
    assert_eq!(
        put(
            fx.owner.public_key().to_bytes().to_vec(),
            MemberRole::Member
        )
        .await
        .expect("demote owner"),
        OperatorChannelPut::LastOwner
    );
    let result = put(guest_key.clone(), MemberRole::Owner).await;
    assert!(matches!(result, Err(DbError::InvalidData(_))), "{result:?}");

    // Archived channels take no new members; unknown channels are refused.
    sqlx::query("UPDATE channels SET archived_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(channel)
        .execute(&fx.pool)
        .await
        .expect("archive");
    let result = put(
        Keys::generate().public_key().to_bytes().to_vec(),
        MemberRole::Member,
    )
    .await;
    assert!(
        matches!(result, Err(DbError::AccessDenied(_))),
        "{result:?}"
    );
    let result = fx
        .db
        .put_channel_member_as_operator(
            community,
            Uuid::new_v4(),
            &guest_key,
            MemberRole::Member,
            &relay_key,
        )
        .await;
    assert!(
        matches!(result, Err(DbError::ChannelNotFound(_))),
        "{result:?}"
    );
}
