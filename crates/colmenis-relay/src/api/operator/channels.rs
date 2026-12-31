//! Colmenis addition (not part of upstream aigentis-global-services/cl-agents-core):
//! `POST /operator/channels/ensure`, a named channel that BuilderLab keeps in
//! place for a community (COL-451), and `POST /operator/channels/linked`, the
//! linked-channel mark (COL-517).
//!
//! Every organization community gets a platform-managed agent (Nizz) that
//! lives in a welcome channel. Agents cannot create channels (COL-450), and
//! the channel belongs to the organization, not to a person, so BuilderLab asks
//! the relay for it with the deployment operator's NIP-98 signature, naming
//! the organization's steward key (the community's roster owner) as its owner
//! and the Keycloak subject it acts for in `x-colmenis-actor`.

use super::members::{
    apply_channel_put_effects, audit_roster_change, colmenis_actor, served_community,
};
use super::*;
use colmenis_audit::AuditAction;
use colmenis_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use colmenis_db::channel::LinkedMark;
use colmenis_db::channel_files::LinkedWrite;

const PATH: &str = "/operator/channels/ensure";
const LINKED_PATH: &str = "/operator/channels/linked";
/// Most members one request may name.
const MAX_MEMBERS: usize = 32;
/// Longest description accepted.
const MAX_DESCRIPTION_CHARS: usize = 1000;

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureRequest {
    community_host: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    owner_pubkey: String,
    #[serde(default)]
    members: Vec<EnsureMember>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureMember {
    pubkey: String,
    role: String,
}

/// A member to put in the channel: its key and whether it is an agent.
struct Wanted {
    pubkey: Vec<u8>,
    agent: bool,
}

fn key_bytes(value: &str, field: &str) -> Result<Vec<u8>, Error> {
    validate_pubkey_hex(value)
        .and_then(|hex| hex::decode(hex.to_ascii_lowercase()).ok())
        .filter(|bytes| bytes.len() == 32)
        .ok_or_else(|| invalid_request(&format!("invalid {field}: expected 64-char hex pubkey")))
}

/// The request's members, deduplicated, without the owner.
fn wanted_members(request: &EnsureRequest, owner: &[u8]) -> Result<Vec<Wanted>, Error> {
    if request.members.len() > MAX_MEMBERS {
        return Err(invalid_request(&format!(
            "members must hold at most {MAX_MEMBERS} keys"
        )));
    }
    let mut wanted: Vec<Wanted> = Vec::with_capacity(request.members.len());
    for member in &request.members {
        let agent = match member.role.as_str() {
            "member" => false,
            "bot" => true,
            _ => return Err(invalid_request("member role must be member or bot")),
        };
        let pubkey = key_bytes(&member.pubkey, "member pubkey")?;
        if pubkey == owner || wanted.iter().any(|w| w.pubkey == pubkey) {
            continue;
        }
        wanted.push(Wanted { pubkey, agent });
    }
    Ok(wanted)
}

/// The community's live, listed stream or forum channel named `name`
/// (ignoring case), as the listed-name index compares names.
async fn find_named(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    name: &str,
) -> Result<Option<colmenis_db::channel::ChannelRecord>, Error> {
    let wanted = name.to_lowercase();
    let channels = state
        .db
        .list_channels(tenant.community(), Some("open"))
        .await
        .map_err(|e| internal_error(&format!("channel ensure: list channels: {e}")))?;
    Ok(channels.into_iter().find(|channel| {
        channel.deleted_at.is_none()
            && !channel.unlisted
            && (channel.channel_type == "stream" || channel.channel_type == "forum")
            && channel.name.to_lowercase() == wanted
    }))
}

/// `POST /operator/channels/ensure`: find the community's open channel named
/// `name`, or create it as an open stream channel owned by `owner_pubkey` (the
/// roster owner or a roster admin), then make each of `members` a channel
/// member unless it already is one. `bot` members are agent keys: they join
/// with the channel role `bot`, and `owner_pubkey` becomes their recorded
/// agent owner when they have none. Requires `x-colmenis-actor`. Idempotent;
/// returns `{"status": "created" | "existing", "community_host",
/// "channel_id", "added"}`. Errors carry a stable `code`: `not_operator`,
/// `actor_required`, `invalid_actor`, `invalid_request`,
/// `community_not_found`, `community_not_served`, `owner_not_admin` or
/// `channel_refused` (the name belongs to an archived channel).
pub async fn ensure_channel(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, PATH, &body).await?;
    let actor = colmenis_actor(&headers, true)?.ok_or_else(|| {
        coded_api_error(
            StatusCode::BAD_REQUEST,
            "actor_required",
            "x-colmenis-actor is required",
        )
    })?;
    let request: EnsureRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid channel ensure JSON: {e}")))?;
    let name = colmenis_core::channel::canonical_channel_name(&request.name).to_owned();
    if name.is_empty()
        || name.chars().count() > colmenis_core::channel::MAX_CHANNEL_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid_request("invalid channel name"));
    }
    let description = request
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    if description
        .as_deref()
        .is_some_and(|text| text.chars().count() > MAX_DESCRIPTION_CHARS)
    {
        return Err(invalid_request("description is too long"));
    }
    let owner = key_bytes(&request.owner_pubkey, "owner_pubkey")?;
    let members = wanted_members(&request, &owner)?;
    let tenant = served_community(&state, &slot, &request.community_host).await?;

    let owner_hex = hex::encode(&owner);
    let owner_role = state
        .db
        .get_relay_member(tenant.community(), &owner_hex)
        .await
        .map_err(|e| internal_error(&format!("channel ensure: roster read: {e}")))?
        .map(|member| member.role);
    if !matches!(owner_role.as_deref(), Some("owner" | "admin")) {
        return Err(coded_api_error(
            StatusCode::CONFLICT,
            "owner_not_admin",
            "owner_pubkey must be the community's owner or an admin",
        ));
    }

    let (channel, created) = match find_named(&state, &tenant, &name).await? {
        Some(channel) => (channel, false),
        None => {
            state
                .db
                .ensure_user(tenant.community(), &owner)
                .await
                .map_err(|e| internal_error(&format!("channel ensure: owner user: {e}")))?;
            match state
                .db
                .create_channel(
                    tenant.community(),
                    &name,
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    description.as_deref(),
                    &owner,
                    None,
                )
                .await
            {
                Ok(channel) => (channel, true),
                // Another request created it first.
                Err(colmenis_db::DbError::ChannelNameTaken(_)) => {
                    match find_named(&state, &tenant, &name).await? {
                        Some(channel) => (channel, false),
                        None => {
                            return Err(coded_api_error(
                                StatusCode::CONFLICT,
                                "channel_refused",
                                "the channel name is taken",
                            ))
                        }
                    }
                }
                Err(error) => {
                    return Err(internal_error(&format!(
                        "channel ensure: create channel: {error}"
                    )))
                }
            }
        }
    };
    if channel.archived_at.is_some() {
        return Err(coded_api_error(
            StatusCode::CONFLICT,
            "channel_refused",
            "a channel with that name is archived",
        ));
    }
    if created {
        audit_roster_change(
            &state,
            &tenant,
            AuditAction::ChannelCreated,
            &operator,
            &owner_hex,
            serde_json::json!({
                "scope": "channel",
                "channel_id": channel.id.to_string(),
                "name": name,
                "actor": actor.to_string(),
            }),
        )
        .await;
        if let Err(error) =
            crate::handlers::side_effects::emit_group_discovery_events(&tenant, &state, channel.id)
                .await
        {
            tracing::warn!(channel = %channel.id, %error, "channel ensure: discovery events failed");
        }
    }

    let mut added = 0_u64;
    for member in &members {
        if state
            .db
            .is_member(tenant.community(), channel.id, &member.pubkey)
            .await
            .map_err(|e| internal_error(&format!("channel ensure: member read: {e}")))?
        {
            continue;
        }
        state
            .db
            .ensure_user(tenant.community(), &member.pubkey)
            .await
            .map_err(|e| internal_error(&format!("channel ensure: member user: {e}")))?;
        let role = if member.agent {
            state
                .db
                .ensure_user(tenant.community(), &owner)
                .await
                .map_err(|e| internal_error(&format!("channel ensure: owner user: {e}")))?;
            state
                .db
                .set_agent_owner(tenant.community(), &member.pubkey, &owner)
                .await
                .map_err(|e| internal_error(&format!("channel ensure: agent owner: {e}")))?;
            MemberRole::Bot
        } else {
            MemberRole::Member
        };
        state
            .db
            .add_member(
                tenant.community(),
                channel.id,
                &member.pubkey,
                role,
                Some(owner.as_slice()),
            )
            .await
            .map_err(|e| internal_error(&format!("channel ensure: add member: {e}")))?;
        added += 1;
        audit_roster_change(
            &state,
            &tenant,
            AuditAction::MemberAdded,
            &operator,
            &hex::encode(&member.pubkey),
            serde_json::json!({
                "scope": "channel",
                "channel_id": channel.id.to_string(),
                "role": role.as_str(),
                "actor": actor.to_string(),
            }),
        )
        .await;
        apply_channel_put_effects(&state, &tenant, channel.id, &member.pubkey, true).await;
    }

    Ok(Json(serde_json::json!({
        "status": if created { "created" } else { "existing" },
        "community_host": tenant.host(),
        "channel_id": channel.id.to_string(),
        "added": added,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkedRequest {
    community_host: String,
    channel_id: Uuid,
    linked: bool,
    #[serde(default)]
    community_knowledge: bool,
}

/// Whether the live kind:39000 of `channel` already carries `mark`'s tag
/// (and no other linked tag). `false` when there is none or it cannot be
/// read, so the caller republishes.
async fn published_mark_matches(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: Uuid,
    mark: LinkedMark,
) -> bool {
    let Ok(events) = state
        .db
        .query_events(&colmenis_db::event::EventQuery {
            kinds: Some(vec![colmenis_core::kind::KIND_NIP29_GROUP_METADATA as i32]),
            d_tag: Some(channel.to_string()),
            limit: Some(1),
            ..colmenis_db::event::EventQuery::for_community(tenant.community())
        })
        .await
    else {
        return false;
    };
    let Some(event) = events.first() else {
        return false;
    };
    let published: Vec<Vec<String>> = event
        .event
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .filter(|tag: &Vec<String>| tag.first().map(String::as_str) == Some("linked"))
        .collect();
    published == mark.tag().into_iter().collect::<Vec<_>>()
}

/// `POST /operator/channels/linked`: mark (`linked: true`) or unmark a
/// channel of the community at `community_host` as linked (linked channels
/// ADR D136, COL-517). While marked, the channel's kind:39000 carries
/// `["linked"]`, or `["linked", "community_knowledge"]` when
/// `community_knowledge` is `true` (ignored with `linked: false`). Only
/// operators set the mark; a client kind:9002 edit neither sets nor clears
/// it. Requires `x-colmenis-actor`. Idempotent: returns `{"status":
/// "updated" | "unchanged", "community_host", "channel_id", "linked",
/// "community_knowledge"}`; a change is recorded in the community audit
/// chain with the actor and republishes kind:39000, and a retry republishes
/// it when the live event does not carry the mark yet. Errors carry a stable
/// `code`: `not_operator`, `actor_required`, `invalid_actor`,
/// `invalid_request`, `community_not_found`, `community_not_served`,
/// `channel_not_found` or `channel_refused` (a DM or group DM, or an
/// archived channel with `linked: true`); `propagation_pending` (503) when
/// the mark is stored but kind:39000 could not be republished (retry).
pub async fn set_channel_linked(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, LINKED_PATH, &body).await?;
    let actor = colmenis_actor(&headers, true)?.ok_or_else(|| {
        coded_api_error(
            StatusCode::BAD_REQUEST,
            "actor_required",
            "x-colmenis-actor is required",
        )
    })?;
    let request: LinkedRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid channel linked JSON: {e}")))?;
    let mark = LinkedMark::new(request.linked, request.community_knowledge);
    let tenant = served_community(&state, &slot, &request.community_host).await?;
    let channel = request.channel_id;
    let outcome = state
        .db
        .set_channel_linked(tenant.community(), channel, &operator.to_bytes(), mark)
        .await
        .map_err(|error| match error {
            // The community's deletion fence landed after the lookup.
            colmenis_db::DbError::AccessDenied(_) => coded_api_error(
                StatusCode::NOT_FOUND,
                "community_not_found",
                "community not found",
            ),
            error => internal_error(&format!("channel linked: {error}")),
        })?;
    let changed = match outcome {
        LinkedWrite::NotFound => {
            return Err(coded_api_error(
                StatusCode::NOT_FOUND,
                "channel_not_found",
                "channel not found",
            ))
        }
        LinkedWrite::Refused(reason) => {
            return Err(coded_api_error(
                StatusCode::CONFLICT,
                "channel_refused",
                reason,
            ))
        }
        LinkedWrite::Unchanged => false,
        LinkedWrite::Updated { previous } => {
            audit_roster_change(
                &state,
                &tenant,
                AuditAction::ChannelUpdated,
                &operator,
                &channel.to_string(),
                serde_json::json!({
                    "scope": "channel",
                    "channel_id": channel.to_string(),
                    "setting": "linked",
                    "linked": mark.linked,
                    "community_knowledge": mark.community_knowledge,
                    "previous_linked": previous.linked,
                    "previous_community_knowledge": previous.community_knowledge,
                    "actor": actor.to_string(),
                }),
            )
            .await;
            tracing::info!(
                community = %tenant.community(),
                %channel,
                linked = mark.linked,
                community_knowledge = mark.community_knowledge,
                "operator changed the linked-channel mark"
            );
            true
        }
    };
    if changed || !published_mark_matches(&state, &tenant, channel, mark).await {
        if let Err(error) =
            crate::handlers::side_effects::emit_group_discovery_events(&tenant, &state, channel)
                .await
        {
            tracing::warn!(%channel, %error, "channel linked: kind:39000 republish failed");
            return Err(coded_api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "propagation_pending",
                "the mark is stored but kind:39000 was not republished; retry",
            ));
        }
    }
    Ok(Json(serde_json::json!({
        "status": if changed { "updated" } else { "unchanged" },
        "community_host": tenant.host(),
        "channel_id": channel.to_string(),
        "linked": mark.linked,
        "community_knowledge": mark.community_knowledge,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(members: Value) -> EnsureRequest {
        serde_json::from_value(serde_json::json!({
            "community_host": "acme-general.relay.example",
            "name": "bienvenida",
            "owner_pubkey": "a".repeat(64),
            "members": members,
        }))
        .expect("request")
    }

    #[test]
    fn members_are_deduplicated_and_never_include_the_owner() {
        let owner = vec![0xaa; 32];
        let wanted = wanted_members(
            &request(serde_json::json!([
                {"pubkey": "b".repeat(64), "role": "bot"},
                {"pubkey": "B".repeat(64), "role": "member"},
                {"pubkey": "a".repeat(64), "role": "member"},
                {"pubkey": "c".repeat(64), "role": "member"},
            ])),
            &owner,
        )
        .expect("members");
        assert_eq!(wanted.len(), 2);
        assert!(wanted[0].agent);
        assert_eq!(wanted[0].pubkey, vec![0xbb; 32]);
        assert!(!wanted[1].agent);
    }

    #[test]
    fn unknown_roles_and_bad_keys_are_refused() {
        let owner = vec![0xaa; 32];
        assert!(wanted_members(
            &request(serde_json::json!([{"pubkey": "b".repeat(64), "role": "admin"}])),
            &owner
        )
        .is_err());
        assert!(wanted_members(
            &request(serde_json::json!([{"pubkey": "xyz", "role": "member"}])),
            &owner
        )
        .is_err());
        let too_many: Vec<Value> = (0..=MAX_MEMBERS)
            .map(|i| serde_json::json!({"pubkey": format!("{i:064x}"), "role": "member"}))
            .collect();
        assert!(wanted_members(&request(Value::Array(too_many)), &owner).is_err());
    }

    #[test]
    fn linked_requests_default_community_knowledge_and_refuse_unknown_fields() {
        let parsed: LinkedRequest = serde_json::from_value(serde_json::json!({
            "community_host": "h",
            "channel_id": Uuid::nil(),
            "linked": true,
        }))
        .expect("request");
        assert!(parsed.linked && !parsed.community_knowledge);
        for extra in [
            serde_json::json!({"community_host": "h", "channel_id": Uuid::nil(), "linked": true, "community_id": Uuid::nil()}),
            serde_json::json!({"community_host": "h", "channel_id": Uuid::nil()}),
            serde_json::json!({"community_host": "h", "channel_id": "nope", "linked": true}),
            serde_json::json!({"community_host": "h", "channel_id": Uuid::nil(), "linked": "yes"}),
        ] {
            assert!(serde_json::from_value::<LinkedRequest>(extra).is_err());
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let parsed: Result<EnsureRequest, _> = serde_json::from_value(serde_json::json!({
            "community_host": "h",
            "name": "bienvenida",
            "owner_pubkey": "a".repeat(64),
            "visibility": "private",
        }));
        assert!(parsed.is_err());
    }
}
