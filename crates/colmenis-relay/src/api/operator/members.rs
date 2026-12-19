//! Colmenis addition (not part of upstream aigentis-global-services/cl-agents-core): operator views and
//! removals of channel memberships across communities.
//!
//! An organization's admin panel shows the keys its people run as agents on
//! their desktops: the channels each key is in, with its message counts, and
//! lets an admin remove a key from a channel. The panel's backend calls these
//! routes with the deployment operator's NIP-98 signature, like the other
//! `/operator/*` routes. A removal is an operator kick: it bypasses the
//! actor's channel role, keeps the channel's last owner, and has the live
//! effects of a moderation kick.

use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use colmenis_db::operator_members::{MemberActivity, OperatorChannelRemoval};

const ACTIVITY_PATH: &str = "/operator/members/activity";
const REMOVE_PATH: &str = "/operator/channel-members/remove";
/// Most keys one activity request may name.
const MAX_ACTIVITY_PUBKEYS: usize = 100;
/// Most channels listed per key.
const MAX_ACTIVITY_CHANNELS: usize = 50;

type Error = (StatusCode, Json<Value>);

fn invalid_request(message: &str) -> Error {
    coded_api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// Operator auth with a stable code on the not-an-operator refusal.
async fn authorize(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    path: &str,
    body: &[u8],
) -> Result<(), Error> {
    authorize_operator_request(state, slot, headers, "POST", path, None, Some(body))
        .await
        .map(|_| ())
        .map_err(|(status, Json(mut body))| {
            if status == StatusCode::FORBIDDEN {
                body["code"] = "not_operator".into();
            }
            (status, Json(body))
        })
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
    authorize(&state, &slot, &headers, ACTIVITY_PATH, &body).await?;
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
/// `not_operator`, `invalid_request`, `community_not_found`,
/// `community_not_served`, `channel_not_found`, `last_owner` or
/// `propagation_pending`.
pub async fn remove_channel_member(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize(&state, &slot, &headers, REMOVE_PATH, &body).await?;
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
