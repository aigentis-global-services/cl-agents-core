//! Colmenis addition (not part of upstream aigentis-global-services/cl-agents-core): operator views and
//! removals of channel memberships across communities, and operator writes
//! to a community's relay roster.
//!
//! An organization's admin panel shows the keys its people run as agents on
//! their desktops: the channels each key is in, with its message counts, and
//! lets an admin remove a key from a channel. The panel's backend calls these
//! routes with the deployment operator's NIP-98 signature, like the other
//! `/operator/*` routes. A removal is an operator kick: it bypasses the
//! actor's channel role, keeps the channel's last owner, and has the live
//! effects of a moderation kick.
//!
//! BuilderLab keeps each community's roster (`relay_members`) in step with
//! its own community membership through `/operator/members/upsert` and
//! `/operator/members/remove`, including the community `guest` role (see
//! [`colmenis_db::community_roster`]). Those routes name the Keycloak subject
//! that acted in the `x-colmenis-actor` header; the relay records it.

use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use colmenis_audit::{AuditAction, NewAuditEntry};
use colmenis_db::community_roster::{OperatorRosterRole, OperatorUpsert};
use colmenis_db::operator_members::{MemberActivity, OperatorChannelPut, OperatorChannelRemoval};
use colmenis_db::relay_members::RemoveResult;

const ACTIVITY_PATH: &str = "/operator/members/activity";
const REMOVE_PATH: &str = "/operator/channel-members/remove";
const CHANNEL_UPSERT_PATH: &str = "/operator/channel-members/upsert";
const ROSTER_UPSERT_PATH: &str = "/operator/members/upsert";
const ROSTER_REMOVE_PATH: &str = "/operator/members/remove";
/// The header naming the Keycloak subject (a UUID) on whose behalf
/// BuilderLab calls an operator route.
pub(super) const ACTOR_HEADER: &str = "x-colmenis-actor";
/// Most keys one activity request may name.
const MAX_ACTIVITY_PUBKEYS: usize = 100;
/// Most channels listed per key.
const MAX_ACTIVITY_CHANNELS: usize = 50;

type Error = (StatusCode, Json<Value>);

fn invalid_request(message: &str) -> Error {
    coded_api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// Operator auth with a stable code on the not-an-operator refusal. Returns
/// the operator key that signed the request.
async fn authorize(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    path: &str,
    body: &[u8],
) -> Result<nostr::PublicKey, Error> {
    authorize_operator_request(state, slot, headers, "POST", path, None, Some(body))
        .await
        .map_err(|(status, Json(mut body))| {
            if status == StatusCode::FORBIDDEN {
                body["code"] = "not_operator".into();
            }
            (status, Json(body))
        })
}

/// The Keycloak subject in [`ACTOR_HEADER`]. Exactly one value that parses
/// as a UUID; `None` when the header is absent and not `required`. Errors
/// carry the stable code `actor_required` or `invalid_actor`.
pub(super) fn colmenis_actor(headers: &HeaderMap, required: bool) -> Result<Option<Uuid>, Error> {
    let mut values = headers.get_all(ACTOR_HEADER).iter();
    let invalid = || {
        coded_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_actor",
            "x-colmenis-actor must be one Keycloak subject UUID",
        )
    };
    match (values.next(), values.next()) {
        (None, _) if required => Err(coded_api_error(
            StatusCode::BAD_REQUEST,
            "actor_required",
            "x-colmenis-actor is required",
        )),
        (None, _) => Ok(None),
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(|value| Uuid::parse_str(value.trim()).ok())
            .map(Some)
            .ok_or_else(invalid),
        (Some(_), Some(_)) => Err(invalid()),
    }
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityRequest {
    pubkeys: Vec<String>,
}

/// Parse 1 to 100 distinct hex keys, in request order.
fn activity_pubkeys(request: &ActivityRequest) -> Result<Vec<Vec<u8>>, Error> {
    if request.pubkeys.is_empty() || request.pubkeys.len() > MAX_ACTIVITY_PUBKEYS {
        return Err(invalid_request(&format!(
            "pubkeys must hold 1 to {MAX_ACTIVITY_PUBKEYS} keys"
        )));
    }
    let mut pubkeys: Vec<Vec<u8>> = Vec::with_capacity(request.pubkeys.len());
    for value in &request.pubkeys {
        let pubkey = validate_pubkey_hex(value)
            .and_then(|hex| hex::decode(hex).ok())
            .ok_or_else(|| invalid_request("invalid pubkey: expected 64-char hex pubkey"))?;
        if pubkeys.contains(&pubkey) {
            return Err(invalid_request("duplicate pubkey"));
        }
        pubkeys.push(pubkey);
    }
    Ok(pubkeys)
}

fn activity_json(member: &MemberActivity) -> Value {
    let mut entry = serde_json::json!({
        "pubkey": hex::encode(&member.pubkey),
        "messages": member.messages(),
        "channels": member.channels.iter().map(|channel| {
            let mut row = serde_json::json!({
                "community_host": channel.community_host,
                "channel_id": channel.channel_id.to_string(),
                "channel_name": channel.channel_name,
                "role": channel.role,
                "joined_at": timestamp(channel.joined_at),
                "messages": channel.messages,
            });
            if let Some(at) = channel.last_message_at {
                row["last_message_at"] = timestamp(at).into();
            }
            row
        }).collect::<Vec<_>>(),
        "channels_truncated": member.channels_truncated,
    });
    if let Some(name) = &member.display_name {
        entry["display_name"] = name.clone().into();
    }
    if let Some(at) = member.last_event_at {
        entry["last_event_at"] = timestamp(at).into();
    }
    entry
}

/// `POST /operator/members/activity`: for each requested key, in request
/// order, its current memberships in live channels of active communities
/// (most recent message first, at most 50), its message counts (kinds 9,
/// 40002, 45001 and 45003, not deleted), its latest event and its display
/// name. Read only. Errors carry a stable `code`: `not_operator` or
/// `invalid_request` (no keys, more than 100, a malformed or repeated key).
pub async fn member_activity(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let _ = authorize(&state, &slot, &headers, ACTIVITY_PATH, &body).await?;
    let request: ActivityRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid member-activity JSON: {e}")))?;
    let pubkeys = activity_pubkeys(&request)?;
    let members = state
        .db
        .member_activity(&pubkeys, MAX_ACTIVITY_CHANNELS)
        .await
        .map_err(|e| internal_error(&format!("member activity: {e}")))?;
    Ok(Json(serde_json::json!({
        "members": members.iter().map(activity_json).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveRequest {
    community_host: String,
    channel_id: Uuid,
    pubkey: String,
}

/// Apply a kick's live effects after an operator removal, or again for a
/// retry of one whose effects failed.
async fn apply_removal_effects(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<(), Error> {
    crate::handlers::side_effects::apply_kick_live_side_effects(tenant, state, channel_id, pubkey)
        .await
        .map_err(|error| {
            tracing::warn!(
                community = %tenant.community(),
                channel = %channel_id,
                %error,
                "operator channel removal committed; live effects pending"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "membership removed; live effects pending — retry this request",
                    "code": "propagation_pending",
                    "status": "removed",
                })),
            )
        })
}

/// `POST /operator/channel-members/remove`: remove a key from a channel as an
/// operator kick (`removed_by` is the relay key) and apply the kick's live
/// effects: membership cache invalidation on every pod, subscription
/// eviction, workflow disable, discovery roster refresh and the removal
/// notice. Returns `{"status": "removed" | "not_member"}`. A repeated request
/// for a key the relay removed re-applies the live effects, so a retry after
/// `propagation_pending` converges. Errors carry a stable `code`:
/// `not_operator`, `invalid_request`, `actor_required` (only with
/// `COLMENIS_REQUIRE_OPERATOR_ACTOR=true`), `invalid_actor`,
/// `community_not_found`, `community_not_served`, `channel_not_found`,
/// `last_owner` or `propagation_pending`.
pub async fn remove_channel_member(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, REMOVE_PATH, &body).await?;
    // Colmenis addition: optional unless COLMENIS_REQUIRE_OPERATOR_ACTOR,
    // because the route predates the header and BuilderLab calls it without one.
    let actor = colmenis_actor(&headers, state.config.require_operator_actor)?;
    let request: RemoveRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid channel-member removal JSON: {e}")))?;
    let pubkey = validate_pubkey_hex(&request.pubkey)
        .and_then(|hex| hex::decode(hex).ok())
        .ok_or_else(|| invalid_request("invalid pubkey: expected 64-char hex pubkey"))?;
    let host = normalize_candidate_host(&request.community_host)
        .map_err(|msg| invalid_request(&format!("invalid community_host: {msg}")))?;
    let not_found = || {
        coded_api_error(
            StatusCode::NOT_FOUND,
            "community_not_found",
            "community not found",
        )
    };
    // Archived, deleted and deleting communities do not resolve.
    let community = state
        .db
        .lookup_community_by_host(&host)
        .await
        .map_err(|e| internal_error(&format!("channel-member removal host lookup: {e}")))?
        .ok_or_else(not_found)?;
    if !crate::single_community::serves_host(&state.config, &community.host) {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "community_not_served",
            "community is not served in single-community mode",
        ));
    }
    slot.in_community(community.id);
    let tenant = TenantContext::resolved(community.id, &community.host);
    let relay_key = state.relay_keypair.public_key().to_bytes();
    let removal = state
        .db
        .remove_channel_member_as_operator(community.id, request.channel_id, &pubkey, &relay_key)
        .await
        .map_err(|error| match error {
            colmenis_db::DbError::ChannelNotFound(_) => coded_api_error(
                StatusCode::NOT_FOUND,
                "channel_not_found",
                "channel not found",
            ),
            // The community's deletion fence landed after the lookup.
            colmenis_db::DbError::AccessDenied(_) => not_found(),
            error => internal_error(&format!("channel-member removal: {error}")),
        })?;
    let status = match removal {
        OperatorChannelRemoval::LastOwner => {
            return Err(coded_api_error(
                StatusCode::CONFLICT,
                "last_owner",
                "cannot remove the channel's last owner — transfer ownership first",
            ));
        }
        OperatorChannelRemoval::Removed => {
            crate::community_guest::forget_peers(community.id, &pubkey);
            audit_roster_change(
                &state,
                &tenant,
                AuditAction::MemberRemoved,
                &operator,
                &hex::encode(&pubkey),
                serde_json::json!({
                    "scope": "channel",
                    "channel_id": request.channel_id.to_string(),
                    "actor": actor.map(|actor| actor.to_string()),
                }),
            )
            .await;
            apply_removal_effects(&state, &tenant, request.channel_id, &pubkey).await?;
            tracing::info!(
                community = %community.id,
                channel = %request.channel_id,
                "operator removed a channel member"
            );
            "removed"
        }
        OperatorChannelRemoval::NotMember { removed_by } => {
            if removed_by.as_deref() == Some(relay_key.as_slice()) {
                apply_removal_effects(&state, &tenant, request.channel_id, &pubkey).await?;
            }
            "not_member"
        }
    };
    Ok(Json(serde_json::json!({ "status": status })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelUpsertRequest {
    community_host: String,
    channel_id: Uuid,
    pubkey: String,
    #[serde(default)]
    role: Option<String>,
}

/// The live effects of an operator channel add or role change: fresh access
/// on every pod, then, for an add, the `member_joined` kind:40099, the
/// member-added kind:44100; and in both cases kind:39000/39002. Only the
/// cache invalidation matters for access; the rest is best effort.
pub(super) async fn apply_channel_put_effects(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel_id: Uuid,
    pubkey: &[u8],
    added: bool,
) {
    use crate::handlers::side_effects as effects;
    state.invalidate_membership(tenant, channel_id, pubkey);
    crate::community_guest::forget_peers(tenant.community(), pubkey);
    let relay_key = state.relay_keypair.public_key().to_bytes();
    if added {
        let target = hex::encode(pubkey);
        if let Err(error) = effects::emit_system_message(
            tenant,
            state,
            channel_id,
            serde_json::json!({
                "type": "member_joined",
                "actor": hex::encode(relay_key),
                "target": target,
            }),
            chrono::Utc::now(),
        )
        .await
        {
            tracing::warn!(channel = %channel_id, %error, "operator add: system message failed");
        }
        if let Err(error) = effects::emit_membership_notification(
            tenant,
            state,
            channel_id,
            pubkey,
            &relay_key,
            colmenis_core::kind::KIND_MEMBER_ADDED_NOTIFICATION,
        )
        .await
        {
            tracing::warn!(channel = %channel_id, %error, "operator add: notification failed");
        }
    }
    if let Err(error) = effects::emit_group_discovery_events(tenant, state, channel_id).await {
        tracing::warn!(channel = %channel_id, %error, "operator add: discovery events failed");
    }
}

/// `POST /operator/channel-members/upsert`: add `pubkey` to a channel of any
/// visibility with `role` (`admin`, `member` (default) or `guest`, the
/// read-only channel role), or change its role, on the operator's authority.
/// Requires `x-colmenis-actor`. BuilderLab grants community guests their
/// channels with it. Returns `{"status": "added" | "updated" | "unchanged",
/// "community_host", "channel_id", "pubkey", "role", "previous_role"?}`.
/// Errors carry a stable `code`: `not_operator`, `actor_required`,
/// `invalid_actor`, `invalid_request`, `community_not_found`,
/// `community_not_served`, `not_member` (the key has no roster row),
/// `channel_not_found`, `channel_refused` (a DM, or a new member of an
/// archived channel) or `last_owner`.
pub async fn upsert_channel_member(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    use colmenis_core::channel::MemberRole;
    let operator = authorize(&state, &slot, &headers, CHANNEL_UPSERT_PATH, &body).await?;
    let actor = colmenis_actor(&headers, true)?.expect("required actor");
    let request: ChannelUpsertRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid channel-member upsert JSON: {e}")))?;
    let pubkey_hex = roster_pubkey(&request.pubkey)?;
    let role = match request.role.as_deref() {
        None | Some("member") => MemberRole::Member,
        Some("admin") => MemberRole::Admin,
        Some("guest") => MemberRole::Guest,
        Some(_) => return Err(invalid_request("role must be admin, member or guest")),
    };
    let tenant = served_community(&state, &slot, &request.community_host).await?;
    let pubkey = hex::decode(&pubkey_hex).map_err(|_| invalid_request("invalid pubkey"))?;
    // A channel grant needs a roster row first: without one the key has no
    // community access for the channel to extend.
    if state
        .db
        .get_relay_member(tenant.community(), &pubkey_hex)
        .await
        .map_err(|e| internal_error(&format!("channel-member upsert roster read: {e}")))?
        .is_none()
    {
        return Err(coded_api_error(
            StatusCode::CONFLICT,
            "not_member",
            "the key is not on the community roster: upsert it with /operator/members/upsert first",
        ));
    }
    let relay_key = state.relay_keypair.public_key().to_bytes();
    let outcome = state
        .db
        .put_channel_member_as_operator(
            tenant.community(),
            request.channel_id,
            &pubkey,
            role,
            &relay_key,
        )
        .await
        .map_err(|error| match error {
            colmenis_db::DbError::ChannelNotFound(_) => coded_api_error(
                StatusCode::NOT_FOUND,
                "channel_not_found",
                "channel not found",
            ),
            colmenis_db::DbError::AccessDenied(reason)
                if reason == "channel is archived" || reason.contains("direct message") =>
            {
                coded_api_error(StatusCode::CONFLICT, "channel_refused", &reason)
            }
            // The community's deletion fence landed after the lookup.
            colmenis_db::DbError::AccessDenied(_) => community_not_found(),
            error => internal_error(&format!("channel-member upsert: {error}")),
        })?;
    let (status, previous_role) = match outcome {
        OperatorChannelPut::LastOwner => {
            return Err(coded_api_error(
                StatusCode::CONFLICT,
                "last_owner",
                "cannot demote the channel's last owner",
            ));
        }
        OperatorChannelPut::Unchanged => ("unchanged", None),
        OperatorChannelPut::Added => ("added", None),
        OperatorChannelPut::Updated { previous_role } => ("updated", Some(previous_role)),
    };
    if status != "unchanged" {
        audit_roster_change(
            &state,
            &tenant,
            AuditAction::MemberAdded,
            &operator,
            &pubkey_hex,
            serde_json::json!({
                "scope": "channel",
                "channel_id": request.channel_id.to_string(),
                "role": role.as_str(),
                "previous_role": previous_role,
                "actor": actor.to_string(),
            }),
        )
        .await;
        apply_channel_put_effects(
            &state,
            &tenant,
            request.channel_id,
            &pubkey,
            status == "added",
        )
        .await;
    }
    let mut response = serde_json::json!({
        "status": status,
        "community_host": tenant.host(),
        "channel_id": request.channel_id.to_string(),
        "pubkey": pubkey_hex,
        "role": role.as_str(),
    });
    if let Some(previous_role) = previous_role {
        response["previous_role"] = previous_role.into();
    }
    Ok(Json(response))
}

/// The active, served community at `community_host`, entered into the access
/// log. Archived, deleted and deleting communities do not resolve.
pub(super) async fn served_community(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    community_host: &str,
) -> Result<TenantContext, Error> {
    let host = normalize_candidate_host(community_host)
        .map_err(|msg| invalid_request(&format!("invalid community_host: {msg}")))?;
    let community = state
        .db
        .lookup_community_by_host(&host)
        .await
        .map_err(|e| internal_error(&format!("roster host lookup: {e}")))?
        .ok_or_else(community_not_found)?;
    if !crate::single_community::serves_host(&state.config, &community.host) {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "community_not_served",
            "community is not served in single-community mode",
        ));
    }
    slot.in_community(community.id);
    Ok(TenantContext::resolved(community.id, &community.host))
}

fn community_not_found() -> Error {
    coded_api_error(
        StatusCode::NOT_FOUND,
        "community_not_found",
        "community not found",
    )
}

fn owner_role() -> Error {
    coded_api_error(
        StatusCode::CONFLICT,
        "owner_role",
        "the community owner changes only through /operator/communities/transfer",
    )
}

/// A 64-char hex key, lowercased.
fn roster_pubkey(value: &str) -> Result<String, Error> {
    validate_pubkey_hex(value)
        .map(|hex| hex.to_ascii_lowercase())
        .ok_or_else(|| invalid_request("invalid pubkey: expected 64-char hex pubkey"))
}

/// Record a roster change in the community's audit chain, best effort, as
/// every other audit entry is: `actor_pubkey` is the operator key that signed
/// the request and `detail.actor` the Keycloak subject it acted for.
pub(super) async fn audit_roster_change(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    action: AuditAction,
    operator: &nostr::PublicKey,
    pubkey: &str,
    detail: Value,
) {
    let Some(audit_tx) = &state.audit_tx else {
        return;
    };
    let entry = NewAuditEntry {
        community_id: tenant.community(),
        action,
        actor_pubkey: Some(operator.to_bytes().to_vec()),
        object_id: Some(pubkey.to_owned()),
        detail,
    };
    if let Err(e) = audit_tx.send(entry).await {
        tracing::error!("roster audit channel closed — entry lost: {e}");
        metrics::counter!("colmenis_audit_send_errors_total").increment(1);
    }
}

/// End `pubkey`'s live sessions on `tenant`'s community, and its agents'.
/// A failure is reported as `propagation_pending`: the roster write is
/// committed, and a retry of the same request repeats this step.
async fn end_live_sessions(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    pubkey: &str,
    reason: &str,
    status: &'static str,
) -> Result<(), Error> {
    let bytes = hex::decode(pubkey).map_err(|e| internal_error(&format!("roster key: {e}")))?;
    // Fresh access on every pod for the next request, then close the
    // sessions whose subscriptions were registered with the old access.
    state.invalidate_membership(tenant, Uuid::nil(), &bytes);
    state
        .revoke_live_access(tenant, &bytes, &Uuid::new_v4().to_string(), reason)
        .await
        .map(|_| ())
        .map_err(|error| {
            tracing::warn!(
                community = %tenant.community(),
                %error,
                "operator roster change committed; live session revoke pending"
            );
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "roster updated; live sessions not yet closed — retry this request",
                    "code": "propagation_pending",
                    "status": status,
                })),
            )
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertRequest {
    community_host: String,
    pubkey: String,
    role: String,
}

/// `POST /operator/members/upsert`: put `pubkey` on the community's roster
/// with `role` (`admin`, `member` or `guest`), or change its role. Requires
/// `x-colmenis-actor`. Returns `{"status": "created" | "updated" |
/// "unchanged", "community_host", "pubkey", "role", "previous_role"?}`.
///
/// A new admin or member gets the community's default channels, as with
/// kind:9030. A key that ends up a guest has its live sessions closed, so it
/// reconnects with guest access; any other role change refreshes its access
/// on every pod. `guest` needs `COLMENIS_COMMUNITY_GUESTS=true`. Errors carry
/// a stable `code`: `not_operator`, `actor_required`, `invalid_actor`,
/// `invalid_request`, `community_guests_disabled`, `community_not_found`,
/// `community_not_served`, `owner_role` or `propagation_pending`.
pub async fn upsert_roster_member(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, ROSTER_UPSERT_PATH, &body).await?;
    let actor = colmenis_actor(&headers, true)?.expect("required actor");
    let request: UpsertRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid member upsert JSON: {e}")))?;
    let pubkey = roster_pubkey(&request.pubkey)?;
    let role: OperatorRosterRole = request
        .role
        .parse()
        .map_err(|_| invalid_request("role must be admin, member or guest"))?;
    if role == OperatorRosterRole::Guest && !state.config.community_guests {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "community_guests_disabled",
            "community guests are disabled on this relay (COLMENIS_COMMUNITY_GUESTS)",
        ));
    }
    let tenant = served_community(&state, &slot, &request.community_host).await?;
    let write = state
        .db
        .upsert_relay_member_as_operator(
            tenant.community(),
            &pubkey,
            role,
            actor,
            &state.relay_keypair,
        )
        .await
        .map_err(|error| match error {
            // The community's deletion fence landed after the lookup.
            colmenis_db::DbError::AccessDenied(_) => community_not_found(),
            error => internal_error(&format!("operator roster upsert: {error}")),
        })?;
    crate::community_guest::forget_has_guests(tenant.community());
    crate::handlers::side_effects::fan_out_nip43_membership_list(&tenant, &state, write.snapshot)
        .await;
    let (status, previous_role) = match write.outcome {
        OperatorUpsert::IsOwner => return Err(owner_role()),
        OperatorUpsert::Unchanged => ("unchanged", None),
        OperatorUpsert::Created => ("created", None),
        OperatorUpsert::Updated { previous_role } => ("updated", Some(previous_role)),
    };
    if status == "created" {
        if let Err(e) =
            crate::handlers::side_effects::publish_nip43_member_added(&tenant, &state, &pubkey)
                .await
        {
            tracing::warn!(error = %e, "failed to publish NIP-43 member added event");
        }
        if role != OperatorRosterRole::Guest {
            crate::handlers::side_effects::auto_join_default_channels(
                &tenant, &state, &pubkey, None,
            )
            .await;
        }
    }
    if status != "unchanged" {
        audit_roster_change(
            &state,
            &tenant,
            AuditAction::MemberAdded,
            &operator,
            &pubkey,
            serde_json::json!({
                "scope": "community",
                "role": role.as_str(),
                "previous_role": previous_role,
                "actor": actor.to_string(),
            }),
        )
        .await;
        if role == OperatorRosterRole::Guest {
            end_live_sessions(
                &state,
                &tenant,
                &pubkey,
                "restricted: your community access changed; reconnect",
                status,
            )
            .await?;
        } else if let Ok(bytes) = hex::decode(&pubkey) {
            state.invalidate_membership(&tenant, Uuid::nil(), &bytes);
        }
    }
    tracing::info!(
        community = %tenant.community(),
        role = role.as_str(),
        status,
        "operator roster upsert"
    );
    let mut response = serde_json::json!({
        "status": status,
        "community_host": tenant.host(),
        "pubkey": pubkey,
        "role": role.as_str(),
    });
    if let Some(previous_role) = previous_role {
        response["previous_role"] = previous_role.into();
    }
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RosterRemoveRequest {
    community_host: String,
    pubkey: String,
}

/// `POST /operator/members/remove`: take `pubkey` off the community's roster
/// (with its join-policy acceptances and the agents it owns, as kind:9031
/// does) and close its and its agents' live sessions on that community.
/// Requires `x-colmenis-actor`. Returns `{"status": "removed" |
/// "not_member"}`; a repeated request closes any session left open again, so
/// a retry after `propagation_pending` converges. Channel memberships are
/// kept, as with kind:9031, and give no access without the roster row. Errors
/// carry a stable `code`: `not_operator`, `actor_required`, `invalid_actor`,
/// `invalid_request`, `community_not_found`, `community_not_served`,
/// `owner_role` or `propagation_pending`.
pub async fn remove_roster_member(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, ROSTER_REMOVE_PATH, &body).await?;
    let actor = colmenis_actor(&headers, true)?.expect("required actor");
    let request: RosterRemoveRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid member removal JSON: {e}")))?;
    let pubkey = roster_pubkey(&request.pubkey)?;
    let tenant = served_community(&state, &slot, &request.community_host).await?;
    let write = state
        .db
        .remove_relay_member(tenant.community(), &pubkey, &state.relay_keypair)
        .await
        .map_err(|error| match error {
            colmenis_db::DbError::AccessDenied(_) => community_not_found(),
            error => internal_error(&format!("operator roster removal: {error}")),
        })?;
    crate::community_guest::forget_has_guests(tenant.community());
    let status = match write.outcome {
        RemoveResult::IsOwner => return Err(owner_role()),
        RemoveResult::Removed => "removed",
        RemoveResult::NotFound | RemoveResult::RoleMismatch => "not_member",
    };
    if status == "removed" {
        if let Err(e) =
            crate::handlers::side_effects::publish_nip43_member_removed(&tenant, &state, &pubkey)
                .await
        {
            tracing::warn!(error = %e, "failed to publish NIP-43 member removed event");
        }
        crate::handlers::side_effects::fan_out_nip43_membership_list(
            &tenant,
            &state,
            write.snapshot,
        )
        .await;
        audit_roster_change(
            &state,
            &tenant,
            AuditAction::MemberRemoved,
            &operator,
            &pubkey,
            serde_json::json!({
                "scope": "community",
                "actor": actor.to_string(),
            }),
        )
        .await;
    }
    end_live_sessions(
        &state,
        &tenant,
        &pubkey,
        "restricted: you were removed from this relay",
        status,
    )
    .await?;
    tracing::info!(community = %tenant.community(), status, "operator roster removal");
    Ok(Json(serde_json::json!({ "status": status })))
}
