//! Colmenis addition (not part of upstream aigentis-global-services/cl-agents-core): deployment-operator
//! reads and removals of channel memberships across communities.
//!
//! An organization's admin panel lists the channels a key (typically an agent
//! a person runs on their desktop) belongs to, with its message counts, and can
//! remove the key from one channel. These helpers serve the relay's
//! `/operator/members/activity` and `/operator/channel-members/remove` routes.
//! They are operator-plane reads: callers gate them on deployment-level
//! operator auth. Every tenant table is reached through a `community_id`-led
//! key, one community at a time.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::Db;
use colmenis_core::CommunityId;
use colmenis_datastore_tracing::datastore_span;

/// Message kinds counted as a key's messages: stream messages (kinds 9 and
/// 40002), forum posts and forum comments (the operator-listener mention kinds).
pub const MEMBER_ACTIVITY_MESSAGE_KINDS: [i32; 4] = [9, 40002, 45001, 45003];

/// One active channel membership of a key, with the key's messages in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberChannelActivity {
    /// Host of the community the channel belongs to.
    pub community_host: String,
    /// Channel id (unique within its community).
    pub channel_id: Uuid,
    /// Channel name.
    pub channel_name: String,
    /// The key's channel role.
    pub role: String,
    /// When the key joined the channel.
    pub joined_at: DateTime<Utc>,
    /// The key's messages in the channel that are not deleted.
    pub messages: i64,
    /// The key's latest such message in the channel.
    pub last_message_at: Option<DateTime<Utc>>,
}

/// Activity summary for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberActivity {
    /// The key (32 bytes).
    pub pubkey: Vec<u8>,
    /// Display name from the key's most recently updated profile.
    pub display_name: Option<String>,
    /// The key's latest event of any kind, in any community.
    pub last_event_at: Option<DateTime<Utc>>,
    /// Active memberships in channels that are not deleted, in active
    /// communities: most recent message first (keys without messages last,
    /// newest join first), at most the requested limit.
    pub channels: Vec<MemberChannelActivity>,
    /// Whether the key has more memberships than `channels` lists.
    pub channels_truncated: bool,
}

impl MemberActivity {
    /// The key's messages over the listed channels.
    #[must_use]
    pub fn messages(&self) -> i64 {
        self.channels.iter().map(|channel| channel.messages).sum()
    }
}

/// Outcome of [`Db::remove_channel_member_as_operator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorChannelRemoval {
    /// The active membership was removed.
    Removed,
    /// The key had no active membership. `removed_by` is who removed its
    /// latest membership row, if one exists.
    NotMember {
        /// Remover of the key's removed membership row, if any.
        removed_by: Option<Vec<u8>>,
    },
    /// The key is the channel's only owner; nothing changed.
    LastOwner,
}

/// Outcome of [`Db::put_channel_member_as_operator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorChannelPut {
    /// The key had no active membership and now has one.
    Added,
    /// The key's active role changed from `previous_role`.
    Updated {
        /// The role it held before.
        previous_role: String,
    },
    /// The key already held the role; nothing changed.
    Unchanged,
    /// The key is the channel's only owner; nothing changed.
    LastOwner,
}

const MEMBER_CHANNELS_SQL: &str = r#"
WITH keys AS (
    SELECT DISTINCT unnest($1::bytea[]) AS pubkey
),
memberships AS (
    SELECT c.id AS community_id, c.host, cm.pubkey, cm.channel_id,
           cm.role::text AS role, cm.joined_at, ch.name
    FROM communities c
    CROSS JOIN keys k
    JOIN channel_members cm
      ON cm.community_id = c.id AND cm.pubkey = k.pubkey AND cm.removed_at IS NULL
    JOIN channels ch
      ON ch.community_id = c.id AND ch.id = cm.channel_id AND ch.deleted_at IS NULL
    WHERE c.archived_at IS NULL AND c.deleted_at IS NULL AND c.deletion_state = 'active'
),
member_communities AS (
    SELECT DISTINCT community_id, pubkey FROM memberships
),
stats AS (
    SELECT mc.community_id, mc.pubkey, s.channel_id, s.messages, s.last_message_at
    FROM member_communities mc
    CROSS JOIN LATERAL (
        SELECT e.channel_id, count(*) AS messages, max(e.created_at) AS last_message_at
        FROM events e
        WHERE e.community_id = mc.community_id
          AND e.pubkey = mc.pubkey
          AND e.kind = ANY($2)
          AND e.deleted_at IS NULL
          AND e.channel_id IS NOT NULL
        GROUP BY e.channel_id
    ) s
),
ranked AS (
    SELECT m.host, m.pubkey, m.channel_id, m.name, m.role, m.joined_at,
           COALESCE(s.messages, 0) AS messages, s.last_message_at,
           row_number() OVER (
               PARTITION BY m.pubkey
               ORDER BY s.last_message_at DESC NULLS LAST, m.joined_at DESC,
                        m.host, m.channel_id
           ) AS rank
    FROM memberships m
    LEFT JOIN stats s
      ON s.community_id = m.community_id AND s.pubkey = m.pubkey
     AND s.channel_id = m.channel_id
)
SELECT host, pubkey, channel_id, name, role, joined_at, messages, last_message_at, rank
FROM ranked
WHERE rank <= $3
ORDER BY pubkey, rank
"#;

const MEMBER_PROFILE_SQL: &str = r#"
WITH keys AS (
    SELECT DISTINCT unnest($1::bytea[]) AS pubkey
)
SELECT k.pubkey,
       (SELECT max(latest.created_at)
        FROM communities c
        CROSS JOIN LATERAL (
            SELECT max(e.created_at) AS created_at
            FROM events e
            WHERE e.community_id = c.id AND e.pubkey = k.pubkey
        ) latest) AS last_event_at,
       (SELECT u.display_name
        FROM communities c
        JOIN users u ON u.community_id = c.id AND u.pubkey = k.pubkey
        WHERE u.display_name IS NOT NULL AND u.display_name <> ''
        ORDER BY u.updated_at DESC, c.id
        LIMIT 1) AS display_name
FROM keys k
"#;

/// See [`Db::member_activity`].
pub async fn member_activity(
    pool: &PgPool,
    pubkeys: &[Vec<u8>],
    max_channels: usize,
) -> Result<Vec<MemberActivity>> {
    if pubkeys.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let mut activity: Vec<MemberActivity> = pubkeys
        .iter()
        .map(|pubkey| MemberActivity {
            pubkey: pubkey.clone(),
            display_name: None,
            last_event_at: None,
            channels: Vec::new(),
            channels_truncated: false,
        })
        .collect();
    let index = |pubkey: &[u8], activity: &[MemberActivity]| {
        activity.iter().position(|entry| entry.pubkey == pubkey)
    };

    // One more than the limit tells whether the list was truncated.
    let limit = i64::try_from(max_channels).unwrap_or(i64::MAX - 1) + 1;
    let rows = sqlx::query(MEMBER_CHANNELS_SQL)
        .bind(pubkeys)
        .bind(&MEMBER_ACTIVITY_MESSAGE_KINDS[..])
        .bind(limit)
        .fetch_all(&mut *connection)
        .await?;
    for row in rows {
        let pubkey: Vec<u8> = row.try_get("pubkey")?;
        let Some(position) = index(&pubkey, &activity) else {
            continue;
        };
        let entry = &mut activity[position];
        if entry.channels.len() >= max_channels {
            entry.channels_truncated = true;
            continue;
        }
        entry.channels.push(MemberChannelActivity {
            community_host: row.try_get("host")?,
            channel_id: row.try_get("channel_id")?,
            channel_name: row.try_get("name")?,
            role: row.try_get("role")?,
            joined_at: row.try_get("joined_at")?,
            messages: row.try_get("messages")?,
            last_message_at: row.try_get("last_message_at")?,
        });
    }

    let rows = sqlx::query(MEMBER_PROFILE_SQL)
        .bind(pubkeys)
        .fetch_all(&mut *connection)
        .await?;
    for row in rows {
        let pubkey: Vec<u8> = row.try_get("pubkey")?;
        let Some(position) = index(&pubkey, &activity) else {
            continue;
        };
        activity[position].last_event_at = row.try_get("last_event_at")?;
        activity[position].display_name = row.try_get("display_name")?;
    }
    // Duplicate request keys share one summary.
    for position in 0..activity.len() {
        if let Some(first) = index(&activity[position].pubkey, &activity) {
            if first != position {
                activity[position] = activity[first].clone();
            }
        }
    }
    Ok(activity)
}

/// See [`Db::remove_channel_member_as_operator`].
pub async fn remove_channel_member_as_operator(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    removed_by: &[u8],
) -> Result<OperatorChannelRemoval> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    // First statement: serialize with every other membership writer on this
    // channel, as the kick paths do.
    crate::channel_members::acquire_channel_membership_lock(tx.conn(), community_id, channel_id)
        .await?;

    let channel_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL)",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_one(tx.conn())
    .await?;
    if !channel_exists {
        return Err(DbError::ChannelNotFound(channel_id));
    }

    let member = sqlx::query(
        "SELECT role::text AS role, removed_at, removed_by FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;
    let Some(member) = member else {
        return Ok(OperatorChannelRemoval::NotMember { removed_by: None });
    };
    let removed_at: Option<DateTime<Utc>> = member.try_get("removed_at")?;
    if removed_at.is_some() {
        return Ok(OperatorChannelRemoval::NotMember {
            removed_by: member.try_get("removed_by")?,
        });
    }
    let role: String = member.try_get("role")?;
    if role == "owner" {
        let owners: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND role = 'owner' \
               AND removed_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .fetch_one(tx.conn())
        .await?;
        if owners <= 1 {
            return Ok(OperatorChannelRemoval::LastOwner);
        }
    }

    sqlx::query(
        "UPDATE channel_members \
         SET removed_at = clock_timestamp(), sync_modified_at = clock_timestamp(), removed_by = $1 \
         WHERE community_id = $2 AND channel_id = $3 AND pubkey = $4 AND removed_at IS NULL",
    )
    .bind(removed_by)
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .execute(tx.conn())
    .await?;
    crate::dm::release_dm_identity(tx.conn(), community_id, channel_id, pubkey).await?;
    tx.commit().await?;
    Ok(OperatorChannelRemoval::Removed)
}

/// See [`Db::put_channel_member_as_operator`].
pub async fn put_channel_member_as_operator(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    role: colmenis_core::channel::MemberRole,
    invited_by: &[u8],
) -> Result<OperatorChannelPut> {
    use colmenis_core::channel::MemberRole;
    if !matches!(
        role,
        MemberRole::Admin | MemberRole::Member | MemberRole::Guest
    ) {
        return Err(DbError::InvalidData(format!(
            "operator channel role must be admin, member or guest, got {role}"
        )));
    }
    if pubkey.len() != 32 {
        return Err(DbError::InvalidData(format!(
            "pubkey must be 32 bytes, got {}",
            pubkey.len()
        )));
    }
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    // First statement: serialize with every other membership writer on this
    // channel, as the member-put and kick paths do.
    crate::channel_members::acquire_channel_membership_lock(tx.conn(), community_id, channel_id)
        .await?;

    let channel = sqlx::query(
        "SELECT channel_type::text AS channel_type, archived_at FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?
    .ok_or(DbError::ChannelNotFound(channel_id))?;
    let channel_type: String = channel.try_get("channel_type")?;
    if channel_type == "dm" {
        return Err(DbError::AccessDenied(
            "direct message membership is fixed".to_string(),
        ));
    }
    let archived: Option<DateTime<Utc>> = channel.try_get("archived_at")?;

    let current: Option<String> = sqlx::query_scalar(
        "SELECT role::text FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;
    let outcome = match current.as_deref() {
        Some(current) if current == role.as_str() => return Ok(OperatorChannelPut::Unchanged),
        Some("owner") => {
            let owners: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM channel_members \
                 WHERE community_id = $1 AND channel_id = $2 AND role = 'owner' \
                   AND removed_at IS NULL",
            )
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .fetch_one(tx.conn())
            .await?;
            if owners <= 1 {
                return Ok(OperatorChannelPut::LastOwner);
            }
            OperatorChannelPut::Updated {
                previous_role: "owner".to_string(),
            }
        }
        Some(previous) => OperatorChannelPut::Updated {
            previous_role: previous.to_string(),
        },
        None if archived.is_some() => {
            return Err(DbError::AccessDenied("channel is archived".to_string()));
        }
        None => OperatorChannelPut::Added,
    };
    // Same upsert as the member-put path: a removed row comes back active.
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by) \
         VALUES ($1, $2, $3, $4::member_role, $5) \
         ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET \
             sync_modified_at = CASE WHEN channel_members.removed_at IS NOT NULL \
                 THEN clock_timestamp() ELSE channel_members.sync_modified_at END, \
             removed_at = NULL, \
             removed_by = NULL, \
             role = EXCLUDED.role",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .bind(role.as_str())
    .bind(invited_by)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

impl Db {
    /// Add `pubkey` to a channel with `role` (admin, member or guest), or
    /// change its role, on the deployment operator's authority: no actor role
    /// check and any visibility, but never a DM, never a new member of an
    /// archived channel, and never the demotion of the channel's last owner.
    /// `invited_by` (the relay key) is recorded on a new row.
    ///
    /// Returns `Err(DbError::ChannelNotFound)` when the channel does not
    /// exist or is deleted.
    #[datastore_span(name = "put_channel_member_as_operator", system = "postgresql")]
    pub async fn put_channel_member_as_operator(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        pubkey: &[u8],
        role: colmenis_core::channel::MemberRole,
        invited_by: &[u8],
    ) -> Result<OperatorChannelPut> {
        put_channel_member_as_operator(
            &self.pool,
            community_id,
            channel_id,
            pubkey,
            role,
            invited_by,
        )
        .await
    }

    /// Activity of each key in `pubkeys`, one entry per key in input order:
    /// its active channel memberships across active communities (at most
    /// `max_channels`, most recent message first), its message counts, its
    /// latest event and its display name.
    #[datastore_span(name = "member_activity", system = "postgresql")]
    pub async fn member_activity(
        &self,
        pubkeys: &[Vec<u8>],
        max_channels: usize,
    ) -> Result<Vec<MemberActivity>> {
        member_activity(&self.pool, pubkeys, max_channels).await
    }

    /// Remove `pubkey` from a channel on the deployment operator's authority,
    /// as a moderation kick does: no actor role check, but the channel's last
    /// owner is never removed. `removed_by` is recorded on the row.
    ///
    /// Returns `Err(DbError::ChannelNotFound)` when the channel does not
    /// exist or is deleted.
    #[datastore_span(name = "remove_channel_member_as_operator", system = "postgresql")]
    pub async fn remove_channel_member_as_operator(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        pubkey: &[u8],
        removed_by: &[u8],
    ) -> Result<OperatorChannelRemoval> {
        remove_channel_member_as_operator(&self.pool, community_id, channel_id, pubkey, removed_by)
            .await
    }
}

#[cfg(test)]
#[path = "operator_members_postgres_tests.rs"]
mod postgres_tests;
