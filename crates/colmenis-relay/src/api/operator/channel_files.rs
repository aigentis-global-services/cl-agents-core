//! Colmenis addition (not part of upstream block/buzz): operator routes for
//! the channel knowledge service.
//!
//! - `GET /operator/channel-files/changes?after=&limit=`: the change feed of
//!   files in channels with knowledge on, across communities.
//! - `POST /operator/channel-files/state`: the service reports a file's
//!   index state; ignored when the blob is no longer current.
//! - `GET /operator/channel-members?channel_id=`: a channel's members and
//!   roles, for the runtime's vector-store key lists, with its name, type and
//!   linked-channel mark (COL-517).
//!
//! All use the deployment operator's NIP-98 signature, like the other
//! `/operator/*` routes. See `docs/channel-files.md`.

use super::*;
use colmenis_core::channel_file::IndexState;
use colmenis_db::channel_files::{FileChange, MAX_CHANGES_PAGE};

const CHANGES_PATH: &str = "/operator/channel-files/changes";
const STATE_PATH: &str = "/operator/channel-files/state";
const MEMBERS_PATH: &str = "/operator/channel-members";
/// Longest index failure reason kept.
const MAX_REASON_BYTES: usize = 1024;

type Error = (StatusCode, Json<Value>);

fn invalid_request(message: &str) -> Error {
    coded_api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn channel_not_found() -> Error {
    coded_api_error(
        StatusCode::NOT_FOUND,
        "channel_not_found",
        "channel not found",
    )
}

fn not_operator(error: Error) -> Error {
    let (status, Json(mut body)) = error;
    if status == StatusCode::FORBIDDEN {
        body["code"] = "not_operator".into();
    }
    (status, Json(body))
}

/// The live channel `channel_id` names, as a tenant.
async fn channel_tenant(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    channel_id: Uuid,
) -> Result<TenantContext, Error> {
    let (community, host) = state
        .db
        .channel_file_community(channel_id)
        .await
        .map_err(|e| internal_error(&format!("channel files community lookup: {e}")))?
        .ok_or_else(channel_not_found)?;
    slot.in_community(community);
    Ok(TenantContext::resolved(community, host))
}

/// Query parameters for `GET /operator/channel-files/changes`.
#[derive(Debug, Default, Deserialize)]
pub struct ChangesQuery {
    after: Option<String>,
    limit: Option<i64>,
}

fn change_json(change: &FileChange) -> Value {
    let mut value = serde_json::json!({
        "seq": change.seq,
        "community_id": change.community_id,
        "channel_id": change.channel_id,
        "path": change.path,
        "sha256": change.sha256,
        "mime": change.mime,
        "size": change.size,
        "op": change.op,
    });
    if let Some(from) = &change.from {
        value["from"] = from.clone().into();
    }
    value
}

/// `GET /operator/channel-files/changes?after=<cursor>&limit=`: feed rows
/// after `after` (default: the start), oldest first, at most `limit`
/// (default and maximum 1000). `next_cursor` is the cursor to pass next;
/// it equals `after` when nothing is new.
pub async fn channel_file_changes(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(
        &state,
        &slot,
        &headers,
        "GET",
        CHANGES_PATH,
        raw_query.as_deref(),
        None,
    )
    .await
    .map_err(not_operator)?;
    let query: ChangesQuery = super::super::parse_query_or_400(raw_query.as_deref())?;
    let after = match query.after.as_deref() {
        None | Some("") => 0,
        Some(cursor) => cursor
            .parse::<i64>()
            .ok()
            .filter(|after| *after >= 0)
            .ok_or_else(|| invalid_request("after must be a cursor from next_cursor"))?,
    };
    let limit = query.limit.unwrap_or(MAX_CHANGES_PAGE);
    if !(1..=MAX_CHANGES_PAGE).contains(&limit) {
        return Err(invalid_request(&format!(
            "limit must be 1 to {MAX_CHANGES_PAGE}"
        )));
    }
    let changes = state
        .db
        .channel_file_changes(after, limit)
        .await
        .map_err(|e| internal_error(&format!("channel file changes: {e}")))?;
    let next = changes.last().map_or(after, |change| change.seq);
    Ok(Json(serde_json::json!({
        "changes": changes.iter().map(change_json).collect::<Vec<_>>(),
        "next_cursor": next.to_string(),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateRequest {
    channel_id: Uuid,
    path: String,
    sha256: String,
    state: String,
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /operator/channel-files/state`: record the index state of the file
/// at `path` while its blob is still `sha256` and the channel's knowledge is
/// on. Answers `{"updated": bool}`; a stale report is `false`, not an
/// error. A change is announced to the channel like any file change.
pub async fn set_channel_file_state(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(
        &state,
        &slot,
        &headers,
        "POST",
        STATE_PATH,
        None,
        Some(&body[..]),
    )
    .await
    .map_err(not_operator)?;
    let request: StateRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid_request(&format!("invalid channel file state JSON: {e}")))?;
    let index_state = request
        .state
        .parse::<IndexState>()
        .ok()
        .filter(|index_state| index_state.reportable())
        .ok_or_else(|| {
            invalid_request(
                "state must be pending, indexing, indexed, failed, too_large or unsupported",
            )
        })?;
    let path = colmenis_core::channel_file::normalize_path(&request.path)
        .map_err(|e| invalid_request(&format!("invalid path: {e}")))?;
    let sha256 = request.sha256.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_request("sha256 must be 64 hex characters"));
    }
    let reason = request
        .reason
        .as_deref()
        .map(|reason| truncate(reason, MAX_REASON_BYTES));
    let tenant = channel_tenant(&state, &slot, request.channel_id).await?;
    let entry = state
        .db
        .set_channel_file_index_state(
            tenant.community(),
            request.channel_id,
            &path,
            &sha256,
            index_state,
            reason,
        )
        .await
        .map_err(|e| match e {
            colmenis_db::DbError::AccessDenied(_) => channel_not_found(),
            e => internal_error(&format!("channel file state: {e}")),
        })?;
    let updated = entry.is_some();
    if let Some(entry) = entry {
        crate::api::channel_files::spawn_announce(&state, &tenant, vec![entry]);
    }
    Ok(Json(serde_json::json!({ "updated": updated })))
}

/// The longest prefix of `text` within `max` bytes, on a char boundary.
fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Query parameters for `GET /operator/channel-members`.
#[derive(Debug, Default, Deserialize)]
pub struct MembersQuery {
    channel_id: Option<String>,
}

/// `GET /operator/channel-members?channel_id=`: the channel's community,
/// name, type (`stream`, `forum`, `dm`, `group_dm`, ...), linked-channel mark
/// (`linked`, `community_knowledge`), file settings, archive state and
/// active members with their channel roles (agents are members by pubkey).
/// DMs are answered too. Errors: `channel_not_found`.
pub async fn channel_file_members(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(
        &state,
        &slot,
        &headers,
        "GET",
        MEMBERS_PATH,
        raw_query.as_deref(),
        None,
    )
    .await
    .map_err(not_operator)?;
    let query: MembersQuery = super::super::parse_query_or_400(raw_query.as_deref())?;
    let channel_id = query
        .channel_id
        .as_deref()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or_else(|| invalid_request("channel_id must be a channel UUID"))?;
    let tenant = channel_tenant(&state, &slot, channel_id).await?;
    let listed = state
        .db
        .channel_file_members(tenant.community(), channel_id)
        .await
        .map_err(|e| internal_error(&format!("channel members: {e}")))?
        .ok_or_else(channel_not_found)?;
    let members: Vec<Value> = listed
        .members
        .iter()
        .map(|(pubkey, role)| serde_json::json!({ "pubkey": hex::encode(pubkey), "role": role }))
        .collect();
    Ok(Json(serde_json::json!({
        "channel_id": channel_id,
        "community_id": tenant.community().as_uuid(),
        "name": listed.name,
        "channel_type": channel_type_name(&listed.channel_type, listed.members.len()),
        "linked": listed.linked.linked,
        "community_knowledge": listed.linked.community_knowledge,
        "files_write": listed.settings.files_write.as_str(),
        "knowledge": listed.settings.knowledge,
        "archived": listed.archived,
        "members": members,
    })))
}

/// The `channel_type` the operator API reports (COL-517): the stored type,
/// except that a DM with more than two members is a `group_dm` (the relay
/// stores both as `dm`). Other types pass through; clients treat any value
/// they do not know as unknown.
fn channel_type_name(stored: &str, members: usize) -> &str {
    if stored == "dm" && members > 2 {
        "group_dm"
    } else {
        stored
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dms_with_more_than_two_members_are_group_dms() {
        assert_eq!(channel_type_name("dm", 2), "dm");
        assert_eq!(channel_type_name("dm", 3), "group_dm");
        assert_eq!(channel_type_name("stream", 5), "stream");
        assert_eq!(channel_type_name("forum", 1), "forum");
    }

    #[test]
    fn reasons_are_cut_on_a_char_boundary() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc");
        // "é" is two bytes; a cut inside it backs off to before it.
        assert_eq!(truncate("aé", 2), "a");
    }

    #[test]
    fn changes_name_the_source_of_a_move_only() {
        let change = FileChange {
            seq: 7,
            community_id: Uuid::nil(),
            channel_id: Uuid::nil(),
            op: "move".to_owned(),
            path: Some("/b".to_owned()),
            from: Some("/a".to_owned()),
            sha256: None,
            mime: None,
            size: Some(1),
        };
        let value = change_json(&change);
        assert_eq!(value["from"], "/a");
        assert_eq!(value["seq"], 7);
        let value = change_json(&FileChange {
            from: None,
            op: "knowledge_on".to_owned(),
            path: None,
            size: None,
            ..change
        });
        assert!(value.get("from").is_none());
        assert_eq!(value["path"], Value::Null);
    }
}
