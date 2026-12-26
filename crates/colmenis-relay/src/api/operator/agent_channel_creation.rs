//! Colmenis addition (not part of upstream aigentis-global-services/cl-agents-core):
//! the per-community setting that decides whether agent keys create channels
//! (COL-450).
//!
//! With `draft`, the default, the relay refuses a kind:9007 signed by an agent
//! key and the agent proposes the channel as a draft that the person who
//! asked creates; with `direct`, agents create channels as any member does
//! (see `crate::handlers::ingest::AGENT_CHANNEL_CREATION_DENIED`). BuilderLab
//! sets it when an organization or community admin changes it, naming the
//! Keycloak subject that acted in `x-colmenis-actor`.

use super::members::{audit_roster_change, colmenis_actor, served_community};
use super::*;
use colmenis_audit::AuditAction;
use colmenis_db::AgentChannelCreation;

const PATH: &str = "/operator/communities/agent-channel-creation";

type Error = (StatusCode, Json<Value>);

fn invalid_request(message: &str) -> Error {
    coded_api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// Operator auth with a stable code on the not-an-operator refusal.
async fn authorize(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    raw_query: Option<&str>,
    body: Option<&[u8]>,
) -> Result<nostr::PublicKey, Error> {
    authorize_operator_request(state, slot, headers, method, PATH, raw_query, body)
        .await
        .map_err(|(status, Json(mut body))| {
            if status == StatusCode::FORBIDDEN {
                body["code"] = "not_operator".into();
            }
            (status, Json(body))
        })
}

fn setting(value: &str) -> Result<AgentChannelCreation, Error> {
    value
        .parse()
        .map_err(|_| invalid_request("agent_channel_creation must be draft or direct"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRequest {
    community_host: String,
    agent_channel_creation: String,
}

/// Query of `GET /operator/communities/agent-channel-creation`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentChannelCreationQuery {
    community_host: String,
}

/// `POST /operator/communities/agent-channel-creation`: set whether agent
/// keys create channels (`direct`) or propose them as drafts (`draft`) in the
/// community at `community_host`. Requires `x-colmenis-actor`. Idempotent:
/// returns `{"status": "updated" | "unchanged", "community_host",
/// "agent_channel_creation", "previous"?}`. A change is recorded in the
/// community audit chain with the actor. The relay reads the setting on each
/// kind:9007 by an agent key, so the next one sees it. Errors carry a stable
/// `code`: `not_operator`, `actor_required`, `invalid_actor`,
/// `invalid_request`, `community_not_found` (unknown, archived, deleted or
/// being deleted) or `community_not_served`.
pub async fn set_agent_channel_creation(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, "POST", None, Some(&body)).await?;
    let actor = colmenis_actor(&headers, true)?.ok_or_else(|| {
        coded_api_error(
            StatusCode::BAD_REQUEST,
            "actor_required",
            "x-colmenis-actor is required",
        )
    })?;
    let request: SetRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid agent-channel-creation JSON: {e}")))?;
    let value = setting(&request.agent_channel_creation)?;
    let tenant = served_community(&state, &slot, &request.community_host).await?;
    let change = state
        .db
        .set_community_agent_channel_creation(tenant.community(), value)
        .await
        .map_err(|e| internal_error(&format!("agent-channel-creation update: {e}")))?
        // The community was archived or its deletion started after the lookup.
        .ok_or_else(community_not_found)?;
    let changed = change.previous != value;
    if changed {
        audit_roster_change(
            &state,
            &tenant,
            AuditAction::ChannelUpdated,
            &operator,
            tenant.host(),
            serde_json::json!({
                "scope": "community",
                "setting": "agent_channel_creation",
                "value": value.as_str(),
                "previous": change.previous.as_str(),
                "actor": actor.to_string(),
            }),
        )
        .await;
        tracing::info!(
            community = %tenant.community(),
            agent_channel_creation = value.as_str(),
            "operator changed agent channel creation"
        );
    }
    let mut response = serde_json::json!({
        "status": if changed { "updated" } else { "unchanged" },
        "community_host": tenant.host(),
        "agent_channel_creation": value.as_str(),
    });
    if changed {
        response["previous"] = change.previous.as_str().into();
    }
    Ok(Json(response))
}

/// `GET /operator/communities/agent-channel-creation?community_host=`:
/// `{"community_host", "agent_channel_creation"}`. Read only. Errors carry a
/// stable `code`: `not_operator`, `invalid_request`, `community_not_found` or
/// `community_not_served`.
pub async fn agent_channel_creation(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, Error> {
    let _ = authorize(&state, &slot, &headers, "GET", raw.as_deref(), None).await?;
    let query: AgentChannelCreationQuery =
        serde_urlencoded::from_str(raw.as_deref().unwrap_or_default())
            .map_err(|e| invalid_request(&format!("invalid query: {e}")))?;
    let tenant = served_community(&state, &slot, &query.community_host).await?;
    let value = state
        .db
        .community_agent_channel_creation(tenant.community())
        .await
        .map_err(|e| internal_error(&format!("agent-channel-creation read: {e}")))?
        .ok_or_else(community_not_found)?;
    Ok(Json(serde_json::json!({
        "community_host": tenant.host(),
        "agent_channel_creation": value.as_str(),
    })))
}

fn community_not_found() -> Error {
    coded_api_error(
        StatusCode::NOT_FOUND,
        "community_not_found",
        "community not found",
    )
}
