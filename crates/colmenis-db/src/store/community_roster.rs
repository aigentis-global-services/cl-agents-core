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

impl Db {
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
