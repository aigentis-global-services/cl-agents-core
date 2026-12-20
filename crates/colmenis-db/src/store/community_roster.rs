//! Colmenis addition (not part of upstream block/buzz): deployment-operator
//! writes to a community's relay roster, and the community-guest role.
//!
//! BuilderLab keeps `relay_members` in step with its own community
//! membership through `/operator/members/upsert` and `/operator/members/remove`.
//! Each write records the Keycloak subject of the person or service account
//! that made it (`created_by`, `updated_by`).
//!
//! **Community guest** (`relay_members.role = 'guest'`) is a restricted
//! community member: it reads and writes only the channels where it is an
//! explicit channel member. It is not the **channel guest**
//! ([`colmenis_core::channel::MemberRole::Guest`], `channel_members.role`),
//! which is a read-only role inside one channel (announce channels). A
//! community guest added to a channel gets whatever channel role the adder
//! picks, `member` by default, and posts with it.

use std::str::FromStr;

use colmenis_core::CommunityId;
use colmenis_datastore_tracing::datastore_span;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::Result;
use crate::relay_members::{commit_membership_write, MembershipWrite};
use crate::{observability, Db};

/// The `relay_members.role` of a community guest.
pub const COMMUNITY_GUEST_ROLE: &str = "guest";

/// A role the operator roster routes may grant. `owner` is not one: ownership
/// moves only through `/operator/communities/transfer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorRosterRole {
    /// Community admin.
    Admin,
    /// Community member.
    Member,
    /// Community guest: explicit channel memberships only.
    Guest,
}

impl OperatorRosterRole {
    /// The `relay_members.role` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
            Self::Guest => COMMUNITY_GUEST_ROLE,
        }
    }
}

impl FromStr for OperatorRosterRole {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "admin" => Ok(Self::Admin),
            "member" => Ok(Self::Member),
            "guest" => Ok(Self::Guest),
            other => Err(format!("unsupported roster role: {other:?}")),
        }
    }
}

/// What an operator roster upsert did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorUpsert {
    /// The key was not on the roster and now holds the role.
    Created,
    /// The key held another role, now replaced.
    Updated {
        /// The role it held before.
        previous_role: String,
    },
    /// The key already held the role. Nothing was written.
    Unchanged,
    /// The key is the community owner. Nothing was written.
    IsOwner,
}

/// Add `pubkey` to `community`'s roster with `role`, or change its role, on
/// behalf of the Keycloak subject `actor`.
///
/// Runs under community write admission, so a community that is deleted or being
/// deleted refuses with [`crate::DbError::AccessDenied`].
/// The row is locked first, so concurrent upserts of one key serialize. A new
/// admin or member gets the default-channel work that kind:9030 records; a
/// guest never does, and a key that becomes a guest drops any pending work so
/// it is never auto-joined to open channels.
pub async fn upsert_relay_member_as_operator(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &str,
    role: OperatorRosterRole,
    actor: Uuid,
    relay_keypair: &nostr::Keys,
) -> Result<MembershipWrite<OperatorUpsert>> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        observability::WriterOperation::Authorization,
    )
    .await?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT role FROM relay_members WHERE community_id = $1 AND pubkey = $2 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;
    let outcome = match current {
        None => {
            let pending = (role != OperatorRosterRole::Guest).then(Uuid::new_v4);
            sqlx::query(
                "INSERT INTO relay_members \
                 (community_id, pubkey, role, added_by, auto_join_pending, created_by, updated_by) \
                 VALUES ($1, $2, $3, NULL, $4, $5, $5)",
            )
            .bind(community.as_uuid())
            .bind(pubkey)
            .bind(role.as_str())
            .bind(pending)
            .bind(actor)
            .execute(tx.conn())
            .await?;
            OperatorUpsert::Created
        }
        Some(current) if current == "owner" => OperatorUpsert::IsOwner,
        Some(current) if current == role.as_str() => OperatorUpsert::Unchanged,
        Some(previous_role) => {
            sqlx::query(
                "UPDATE relay_members SET role = $3, updated_at = now(), updated_by = $4, \
                 auto_join_pending = CASE WHEN $3 = 'guest' THEN NULL ELSE auto_join_pending END \
                 WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(community.as_uuid())
            .bind(pubkey)
            .bind(role.as_str())
            .bind(actor)
            .execute(tx.conn())
            .await?;
            OperatorUpsert::Updated { previous_role }
        }
    };
    let changed = matches!(
        outcome,
        OperatorUpsert::Created | OperatorUpsert::Updated { .. }
    );
    commit_membership_write(tx, outcome, changed, relay_keypair).await
}

/// SQL predicate: the key bound as `$pubkey_param` (32 bytes) is a community
/// guest of the community bound as `$community_param`.
pub(crate) fn is_community_guest_sql(community_param: &str, pubkey_param: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM relay_members rm \
         WHERE rm.community_id = {community_param} \
           AND rm.pubkey = encode({pubkey_param}, 'hex') \
           AND rm.role = '{COMMUNITY_GUEST_ROLE}')"
    )
}

/// Whether `pubkey` (32 bytes) is a community guest of `community`, on the
/// caller's connection.
pub(crate) async fn is_community_guest_on(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey: &[u8],
) -> Result<bool> {
    let sql = format!("SELECT {}", is_community_guest_sql("$1", "$2"));
    // Built only from constants.
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(pubkey)
        .fetch_one(conn)
        .await?)
}

/// Whether `pubkey` (64-char hex) is on `community`'s roster with a role that
/// may admit its agents through owner delegation (NIP-OA or an agent
/// assertion): any role but guest. Read from the writer.
pub async fn is_delegating_relay_member(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &str,
) -> Result<bool> {
    let mut conn =
        observability::acquire_writer(pool, observability::WriterOperation::Authorization).await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM relay_members \
         WHERE community_id = $1 AND pubkey = $2 AND role <> 'guest')",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .fetch_one(&mut *conn)
    .await?)
}

/// Outcome of [`update_relay_member_role_from`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleChange {
    /// The role changed from `previous_role`.
    Updated {
        /// The role the key held before.
        previous_role: String,
    },
    /// The key already held the role.
    Unchanged,
    /// The key holds `current_role`, which the caller may not change.
    NotAllowed {
        /// The key's role.
        current_role: String,
    },
    /// The key is not on the roster.
    NotFound,
}

/// Change `pubkey`'s role in `community` to `new_role`, only while it holds
/// one of `from_roles`; the owner row never changes. Used by kind:9032, where
/// an admin may move keys between `member` and `guest` and the owner may
/// also change admins (Colmenis addition). A key that becomes a guest drops
/// its pending default-channel work. `updated_by` is cleared: a Nostr-signed
/// change has no Keycloak subject.
pub async fn update_relay_member_role_from(
    pool: &PgPool,
    community: CommunityId,
    pubkey: &str,
    new_role: &str,
    from_roles: &[&str],
    relay_keypair: &nostr::Keys,
) -> Result<MembershipWrite<RoleChange>> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        observability::WriterOperation::Authorization,
    )
    .await?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT role FROM relay_members WHERE community_id = $1 AND pubkey = $2 FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;
    let outcome = match current {
        None => RoleChange::NotFound,
        Some(current) if current == "owner" || !from_roles.contains(&current.as_str()) => {
            RoleChange::NotAllowed {
                current_role: current,
            }
        }
        Some(current) if current == new_role => RoleChange::Unchanged,
        Some(previous_role) => {
            sqlx::query(
                "UPDATE relay_members SET role = $3, updated_at = now(), updated_by = NULL, \
                 auto_join_pending = CASE WHEN $3 = 'guest' THEN NULL ELSE auto_join_pending END \
                 WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(community.as_uuid())
            .bind(pubkey)
            .bind(new_role)
            .execute(tx.conn())
            .await?;
            RoleChange::Updated { previous_role }
        }
    };
    let changed = matches!(outcome, RoleChange::Updated { .. });
    commit_membership_write(tx, outcome, changed, relay_keypair).await
}

/// Keys that share at least one active channel membership with `guest` (32
/// bytes) in `community`, `guest` included: the keys whose profiles and other
/// community-global events a community guest may read. At most
/// [`MAX_GUEST_PEERS`] keys; a larger set is cut, which hides events rather
/// than showing them.
pub async fn community_guest_peers(
    pool: &PgPool,
    community: CommunityId,
    guest: &[u8],
) -> Result<Vec<Vec<u8>>> {
    let mut conn =
        observability::acquire_writer(pool, observability::WriterOperation::Authorization).await?;
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT peer.pubkey FROM channel_members mine \
         JOIN channels c ON c.community_id = mine.community_id AND c.id = mine.channel_id \
              AND c.deleted_at IS NULL \
         JOIN channel_members peer ON peer.community_id = mine.community_id \
              AND peer.channel_id = mine.channel_id AND peer.removed_at IS NULL \
         WHERE mine.community_id = $1 AND mine.pubkey = $2 AND mine.removed_at IS NULL \
         LIMIT $3",
    )
    .bind(community.as_uuid())
    .bind(guest)
    .bind(MAX_GUEST_PEERS)
    .fetch_all(&mut *conn)
    .await?)
}

/// Whether `community` has any community guest on its roster.
pub async fn community_has_guests(pool: &PgPool, community: CommunityId) -> Result<bool> {
    let mut conn =
        observability::acquire_writer(pool, observability::WriterOperation::Authorization).await?;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM relay_members WHERE community_id = $1 AND role = 'guest')",
    )
    .bind(community.as_uuid())
    .fetch_one(&mut *conn)
    .await?)
}

/// Most keys [`community_guest_peers`] returns.
pub const MAX_GUEST_PEERS: i64 = 10_000;

impl Db {
    /// See [`update_relay_member_role_from`].
    #[datastore_span(name = "update_relay_member_role_from", system = "postgresql")]
    pub async fn update_relay_member_role_from(
        &self,
        community: CommunityId,
        pubkey: &str,
        new_role: &str,
        from_roles: &[&str],
        relay_keypair: &nostr::Keys,
    ) -> Result<MembershipWrite<RoleChange>> {
        update_relay_member_role_from(
            &self.pool,
            community,
            pubkey,
            new_role,
            from_roles,
            relay_keypair,
        )
        .await
    }

    /// See [`community_has_guests`].
    #[datastore_span(name = "community_has_guests", system = "postgresql")]
    pub async fn community_has_guests(&self, community: CommunityId) -> Result<bool> {
        community_has_guests(&self.pool, community).await
    }

    /// See [`community_guest_peers`].
    #[datastore_span(name = "community_guest_peers", system = "postgresql")]
    pub async fn community_guest_peers(
        &self,
        community: CommunityId,
        guest: &[u8],
    ) -> Result<Vec<Vec<u8>>> {
        community_guest_peers(&self.pool, community, guest).await
    }

    /// See [`upsert_relay_member_as_operator`].
    #[datastore_span(name = "upsert_relay_member_as_operator", system = "postgresql")]
    pub async fn upsert_relay_member_as_operator(
        &self,
        community: CommunityId,
        pubkey: &str,
        role: OperatorRosterRole,
        actor: Uuid,
        relay_keypair: &nostr::Keys,
    ) -> Result<MembershipWrite<OperatorUpsert>> {
        upsert_relay_member_as_operator(&self.pool, community, pubkey, role, actor, relay_keypair)
            .await
    }

    /// See [`is_delegating_relay_member`].
    #[datastore_span(name = "is_delegating_relay_member", system = "postgresql")]
    pub async fn is_delegating_relay_member(
        &self,
        community: CommunityId,
        pubkey: &str,
    ) -> Result<bool> {
        is_delegating_relay_member(&self.pool, community, pubkey).await
    }
}

#[cfg(test)]
mod postgres_tests;

#[cfg(test)]
mod tests {
    use super::OperatorRosterRole;

    #[test]
    fn operator_roster_roles_parse_only_admin_member_and_guest() {
        assert_eq!(
            "admin".parse::<OperatorRosterRole>(),
            Ok(OperatorRosterRole::Admin)
        );
        assert_eq!(
            "member".parse::<OperatorRosterRole>(),
            Ok(OperatorRosterRole::Member)
        );
        assert_eq!(
            "guest".parse::<OperatorRosterRole>(),
            Ok(OperatorRosterRole::Guest)
        );
        assert!("owner".parse::<OperatorRosterRole>().is_err());
        assert!("Guest".parse::<OperatorRosterRole>().is_err());
        assert!("".parse::<OperatorRosterRole>().is_err());
    }
}
