//! Colmenis addition (not part of upstream block/buzz): channel files HTTP API.
//!
//! Each channel has a file tree whose entries point at blobs uploaded with
//! `PUT /upload` (the legacy `PUT /media/upload` takes only images and video).
//! All routes are NIP-98 signed on the community host
//! and admitted like the other relay HTTP routes (NIP-FI, replay, relay
//! membership and ban); the channel role decides the rest (see
//! [`colmenis_core::channel_file::file_access`]):
//!
//! - `GET /api/channels/{channel_id}/files?prefix=&cursor=&limit=`
//! - `PUT /api/channels/{channel_id}/files` `{path, sha256, size?, mime?, name?}`
//! - `DELETE /api/channels/{channel_id}/files?path=`
//! - `POST /api/channels/{channel_id}/folders` `{path}`
//! - `POST /api/channels/{channel_id}/files/move` `{from, to}`
//! - `GET /api/channels/{channel_id}/files/download?path=` (302 to the blob)
//! - `GET`/`PATCH /api/channels/{channel_id}/file-settings`
//!
//! Every change is announced live to the channel's members as a
//! relay-signed kind 30624 event. See `docs/channel-files.md`.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Json, Response},
};
use chrono::{DateTime, SecondsFormat, Utc};
use nostr::{EventBuilder, Kind, Tag};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;
use uuid::Uuid;

use colmenis_core::channel_file::{self, FileSettings, FilesWrite};
use colmenis_core::kind::KIND_CHANNEL_FILE;
use colmenis_core::{StoredEvent, TenantContext};
use colmenis_db::channel_files::{
    FileActor, FileEntry, FileLimits, FileOutcome, FileRefusal, NewFile, MAX_PAGE_ENTRIES,
};
use colmenis_pubsub::EventTopic;

use super::{api_error, bridge, internal_error};
use crate::access::AccessSlot;
use crate::nip_fi_http::admit_nip_fi_http_on_state;
use crate::state::AppState;

/// The MIME type the media store records when it cannot sniff one.
const UNKNOWN_MIME: &str = "application/octet-stream";

/// An admitted caller of a channel files route.
struct Caller {
    tenant: TenantContext,
    pubkey: nostr::PublicKey,
    /// Authenticated as an agent (NIP-OA owner link or agent token).
    agent: bool,
}

impl Caller {
    fn actor(&self) -> FileActor<'_> {
        FileActor {
            pubkey: self.pubkey.as_bytes(),
            agent: self.agent,
        }
    }
}

/// Bind the tenant, verify NIP-98 through NIP-FI admission for `method` and
/// the request URI, apply the API rate limit and replay guard, then relay
/// membership and ban.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
async fn admit(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &'static str,
    uri: &Uri,
    body: &[u8],
) -> Result<Caller, Response> {
    let Some(tenant) = crate::nip_fi_shadow::bind_tenant(state, headers).await else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "relay: no community is configured for this host",
        )
        .into_response());
    };
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| uri.path(), |value| value.as_str());
    let url = bridge::nip98_expected_url(&state.config.relay_url, &tenant, path_and_query);
    let has_body = matches!(method, "PUT" | "POST" | "PATCH");
    let admission = admit_nip_fi_http_on_state(
        state,
        headers,
        slot,
        bridge::make_nip98_closure_for_admission(
            slot.clone(),
            headers.clone(),
            method,
            url,
            has_body.then(|| body.to_vec()),
            true,
            has_body,
        ),
    )
    .await?;
    let mut caller = bridge::ProvenCaller::new(admission, slot, &tenant);
    caller
        .rate_limit_and_replay(state, &tenant)
        .await
        .map_err(IntoResponse::into_response)?;
    let membership = super::relay_members::enforce_relay_membership(
        state,
        &tenant,
        caller.pubkey.as_bytes(),
        super::relay_members::extract_auth_tag_header(headers),
        caller.signed_at,
        caller.token_owner,
    )
    .await;
    let owner = caller
        .admit_member(membership)
        .map_err(IntoResponse::into_response)?;
    Ok(Caller {
        tenant,
        pubkey: caller.pubkey,
        agent: owner.is_some() || caller.token_owner.is_some(),
    })
}

type ApiError = (StatusCode, Json<Value>);

fn error(status: StatusCode, code: &str) -> ApiError {
    api_error(status, code)
}

fn not_found() -> ApiError {
    error(StatusCode::NOT_FOUND, "not_found")
}

fn invalid_path() -> ApiError {
    error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_path")
}

fn bad_request(message: &str) -> ApiError {
    api_error(StatusCode::BAD_REQUEST, message)
}

fn refusal(state: &AppState, refusal: FileRefusal) -> ApiError {
    match refusal {
        FileRefusal::NotFound => not_found(),
        FileRefusal::Forbidden => error(StatusCode::FORBIDDEN, "forbidden"),
        FileRefusal::PathExists => error(StatusCode::CONFLICT, "path_exists"),
        FileRefusal::InvalidPath => invalid_path(),
        FileRefusal::UnknownBlob => error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_blob"),
        FileRefusal::TooManyEntries => error(StatusCode::UNPROCESSABLE_ENTITY, "too_many_entries"),
        FileRefusal::TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": "too_large",
                "max_file_mib": state.config.channel_files_max_file_bytes >> 20,
            })),
        ),
        FileRefusal::QuotaExceeded => (
            StatusCode::INSUFFICIENT_STORAGE,
            Json(json!({
                "error": "quota_exceeded",
                "max_channel_files_gib": state.config.channel_files_max_channel_bytes >> 30,
            })),
        ),
    }
}

/// A database answer: the value, the refusal's error, or a 500. A
/// community being deleted reads as not found.
fn answer<T>(
    state: &AppState,
    what: &str,
    result: colmenis_db::Result<FileOutcome<T>>,
) -> Result<T, ApiError> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(refused)) => Err(refusal(state, refused)),
        Err(colmenis_db::DbError::AccessDenied(_)) => Err(not_found()),
        Err(e) => Err(internal_error(&format!("channel files {what}: {e}"))),
    }
}

fn channel_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| not_found())
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The wire form of an entry.
pub(crate) fn entry_json(entry: &FileEntry) -> Value {
    let mut value = json!({
        "path": entry.path,
        "name": entry.name,
        "folder": entry.folder,
        "sha256": entry.sha256,
        "size": entry.size,
        "mime": entry.mime,
        "uploaded_by": hex::encode(&entry.uploaded_by),
        "created_at": timestamp(entry.created_at),
        "updated_at": timestamp(entry.updated_at),
        "index_state": entry.index_state,
    });
    if let Some(reason) = &entry.index_reason {
        value["index_reason"] = reason.clone().into();
    }
    value
}

fn settings_json(settings: FileSettings) -> Value {
    json!({
        "files_write": settings.files_write.as_str(),
        "knowledge": settings.knowledge,
    })
}

/// The kind 30624 event announcing `entry`.
fn file_event(state: &AppState, entry: &FileEntry) -> Option<nostr::Event> {
    let channel = entry.channel_id.to_string();
    let mut tags = vec![
        vec!["h".to_owned(), channel],
        vec![
            "d".to_owned(),
            channel_file::event_d_tag(&entry.channel_id, &entry.path),
        ],
        vec!["size".to_owned(), entry.size.to_string()],
        vec!["state".to_owned(), entry.index_state.clone()],
    ];
    if let Some(sha256) = &entry.sha256 {
        tags.push(vec!["x".to_owned(), sha256.clone()]);
    }
    if let Some(mime) = &entry.mime {
        tags.push(vec!["m".to_owned(), mime.clone()]);
    }
    if entry.folder {
        tags.push(vec!["folder".to_owned(), "true".to_owned()]);
    }
    if entry.deleted {
        tags.push(vec!["deleted".to_owned(), "true".to_owned()]);
    }
    let tags = tags
        .into_iter()
        .map(Tag::parse)
        .collect::<Result<Vec<_>, _>>()
        .inspect_err(|e| warn!(channel = %entry.channel_id, "channel file tag failed: {e}"))
        .ok()?;
    EventBuilder::new(
        Kind::Custom(KIND_CHANNEL_FILE as u16),
        entry_json(entry).to_string(),
    )
    .tags(tags)
    .sign_with_keys(&state.relay_keypair)
    .inspect_err(|e| warn!(channel = %entry.channel_id, "channel file sign failed: {e}"))
    .ok()
}

/// Announce `entries` live to their channels' members (kind 30624, not
/// stored): to the other relay pods through Redis, then to this pod's
/// subscribers through the fan-out access gate.
pub(crate) async fn announce(state: Arc<AppState>, tenant: TenantContext, entries: Vec<FileEntry>) {
    for entry in &entries {
        let Some(event) = file_event(&state, entry) else {
            continue;
        };
        state.mark_local_event(tenant.community(), &event.id);
        if let Err(e) = state
            .pubsub
            .publish_event(&tenant, EventTopic::Channel(entry.channel_id), &event)
            .await
        {
            state
                .local_event_ids
                .invalidate(&(tenant.community(), event.id.to_bytes()));
            warn!(channel = %entry.channel_id, "channel file Redis publish failed: {e}");
        }
        let stored = StoredEvent::new(event, Some(entry.channel_id));
        crate::handlers::event::fan_out_event_to_local_subscribers(
            &state,
            tenant.community(),
            &stored,
        )
        .await;
    }
}

/// Announce in the background, so a large change does not hold the response.
pub(crate) fn spawn_announce(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    entries: Vec<FileEntry>,
) {
    if entries.is_empty() {
        return;
    }
    tokio::spawn(announce(state.clone(), tenant.clone(), entries));
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| bad_request(&format!("invalid JSON body: {e}")))
}

fn path_or_422(raw: &str) -> Result<String, ApiError> {
    channel_file::normalize_path(raw).map_err(|_| invalid_path())
}

fn finish(result: Result<Response, ApiError>) -> Response {
    result.unwrap_or_else(IntoResponse::into_response)
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    prefix: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

/// `GET /api/channels/{channel_id}/files`: the live entries at and below
/// `prefix`, ordered by path, a page at a time.
pub async fn list_files(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "GET", &uri, &[]).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let query: ListQuery = super::parse_query_or_400(raw_query.as_deref())?;
            let prefix = channel_file::normalize_prefix(query.prefix.as_deref().unwrap_or("/"))
                .map_err(|_| invalid_path())?;
            let limit = query.limit.unwrap_or(100);
            if !(1..=MAX_PAGE_ENTRIES).contains(&limit) {
                return Err(bad_request(&format!(
                    "limit must be 1 to {MAX_PAGE_ENTRIES}"
                )));
            }
            let page = answer(
                &state,
                "list",
                state
                    .db
                    .list_channel_files(
                        caller.tenant.community(),
                        channel,
                        caller.actor(),
                        &prefix,
                        query.cursor.as_deref(),
                        limit,
                    )
                    .await,
            )?;
            Ok(Json(json!({
                "files": page.files.iter().map(entry_json).collect::<Vec<_>>(),
                "next_cursor": page.next_cursor,
            }))
            .into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
struct PutRequest {
    path: String,
    sha256: String,
    #[serde(default)]
    size: Option<i64>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// Whether `mime` looks like `type/subtype` (no parameters, no spaces).
fn plausible_mime(mime: &str) -> bool {
    let Some((kind, subtype)) = mime.split_once('/') else {
        return false;
    };
    let token = |part: &str| {
        !part.is_empty()
            && part.len() <= 127
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    token(kind) && token(subtype)
}

/// `PUT /api/channels/{channel_id}/files`: record an uploaded blob at
/// `path`, as a new entry or a new version. The blob's size and sniffed MIME
/// type come from the media store; the request's `mime` is used only when
/// the store could not sniff one.
pub async fn put_file(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    body: Bytes,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "PUT", &uri, &body).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let request: PutRequest = parse_json(&body)?;
            let path = path_or_422(&request.path)?;
            let sha256 = request.sha256.to_ascii_lowercase();
            if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_blob"));
            }
            let blob = state
                .media_storage
                .get_sidecar(&caller.tenant, &sha256)
                .await
                .map_err(|_| error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_blob"))?;
            let size = i64::try_from(blob.size).unwrap_or(i64::MAX);
            if request.size.is_some_and(|claimed| claimed != size) {
                return Err(error(StatusCode::UNPROCESSABLE_ENTITY, "size_mismatch"));
            }
            let mime = match request.mime.as_deref() {
                Some(claimed) if blob.mime_type == UNKNOWN_MIME && plausible_mime(claimed) => {
                    claimed.to_ascii_lowercase()
                }
                _ => blob.mime_type.clone(),
            };
            let name = request
                .name
                .as_deref()
                .filter(|name| channel_file::valid_name(name))
                .unwrap_or_else(|| channel_file::file_name(&path))
                .to_owned();
            let limits = FileLimits {
                max_file_bytes: state.config.channel_files_max_file_bytes,
                max_channel_bytes: state.config.channel_files_max_channel_bytes,
            };
            let written = answer(
                &state,
                "put",
                state
                    .db
                    .put_channel_file(
                        caller.tenant.community(),
                        channel,
                        caller.actor(),
                        NewFile {
                            path: &path,
                            name: &name,
                            sha256: &sha256,
                            size,
                            mime: &mime,
                        },
                        limits,
                    )
                    .await,
            )?;
            let created = written
                .live()
                .next()
                .map(entry_json)
                .ok_or_else(|| internal_error("channel files put: no entry written"))?;
            spawn_announce(&state, &caller.tenant, written.entries);
            Ok((StatusCode::CREATED, Json(created)).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
struct FolderRequest {
    path: String,
}

/// `POST /api/channels/{channel_id}/folders`: create an empty folder.
pub async fn create_folder(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    body: Bytes,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "POST", &uri, &body).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let request: FolderRequest = parse_json(&body)?;
            let path = path_or_422(&request.path)?;
            let folder = answer(
                &state,
                "folder",
                state
                    .db
                    .create_channel_folder(
                        caller.tenant.community(),
                        channel,
                        caller.actor(),
                        &path,
                    )
                    .await,
            )?;
            let created = entry_json(&folder);
            spawn_announce(&state, &caller.tenant, vec![folder]);
            Ok((StatusCode::CREATED, Json(created)).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
struct MoveRequest {
    from: String,
    to: String,
}

/// `POST /api/channels/{channel_id}/files/move`: move or rename a file or a
/// folder with its children. Answers `{moved: n}`, the entries moved.
pub async fn move_files(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    body: Bytes,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "POST", &uri, &body).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let request: MoveRequest = parse_json(&body)?;
            let from = path_or_422(&request.from)?;
            let to = path_or_422(&request.to)?;
            if from == to {
                return Err(invalid_path());
            }
            let written = answer(
                &state,
                "move",
                state
                    .db
                    .move_channel_files(
                        caller.tenant.community(),
                        channel,
                        caller.actor(),
                        &from,
                        &to,
                    )
                    .await,
            )?;
            let moved = written.live().count();
            spawn_announce(&state, &caller.tenant, written.entries);
            Ok(Json(json!({ "moved": moved })).into_response())
        }
        .await,
    )
}

#[derive(Debug, Default, Deserialize)]
struct PathQuery {
    path: Option<String>,
}

fn query_path(raw_query: Option<&str>) -> Result<String, ApiError> {
    let query: PathQuery = super::parse_query_or_400(raw_query)?;
    let raw = query.path.ok_or_else(|| bad_request("path is required"))?;
    path_or_422(&raw)
}

/// `DELETE /api/channels/{channel_id}/files?path=`: delete a file, or a
/// folder with its children. Answers `{deleted: n}`.
pub async fn delete_files(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "DELETE", &uri, &[]).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let path = query_path(raw_query.as_deref())?;
            let written = answer(
                &state,
                "delete",
                state
                    .db
                    .delete_channel_files(caller.tenant.community(), channel, caller.actor(), &path)
                    .await,
            )?;
            let deleted = written.entries.len();
            spawn_announce(&state, &caller.tenant, written.entries);
            Ok(Json(json!({ "deleted": deleted })).into_response())
        }
        .await,
    )
}

/// `GET /api/channels/{channel_id}/files/download?path=`: 302 to the media
/// URL of the file's blob. The media read itself is authorized by the
/// caller's channel membership (Blossom `t=get` auth, as for any blob).
pub async fn download_file(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "GET", &uri, &[]).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let path = query_path(raw_query.as_deref())?;
            let entry = answer(
                &state,
                "download",
                state
                    .db
                    .channel_file(caller.tenant.community(), channel, caller.actor(), &path)
                    .await,
            )?;
            let sha256 = entry.sha256.ok_or_else(not_found)?;
            let blob = state
                .media_storage
                .get_sidecar(&caller.tenant, &sha256)
                .await
                .map_err(|_| not_found())?;
            let location = format!(
                "{}/{sha256}.{}",
                super::media::media_base_url_for_tenant(
                    &state.config.relay_url,
                    caller.tenant.host()
                ),
                blob.ext
            );
            let location = HeaderValue::from_str(&location)
                .map_err(|_| internal_error("channel files download: bad media URL"))?;
            Ok((
                StatusCode::FOUND,
                [
                    (header::LOCATION, location),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                ],
            )
                .into_response())
        }
        .await,
    )
}

/// `GET /api/channels/{channel_id}/file-settings`.
pub async fn get_settings(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "GET", &uri, &[]).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let settings = answer(
                &state,
                "settings",
                state
                    .db
                    .channel_file_settings(caller.tenant.community(), channel, caller.actor())
                    .await,
            )?;
            Ok(Json(settings_json(settings)).into_response())
        }
        .await,
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsRequest {
    #[serde(default)]
    files_write: Option<String>,
    #[serde(default)]
    knowledge: Option<bool>,
}

/// `PATCH /api/channels/{channel_id}/file-settings`: owners and admins.
pub async fn patch_settings(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    uri: Uri,
    Path(channel): Path<String>,
    body: Bytes,
) -> Response {
    let caller = match admit(&state, &slot, &headers, "PATCH", &uri, &body).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    finish(
        async {
            let channel = channel_id(&channel)?;
            let request: SettingsRequest = parse_json(&body)?;
            let files_write = request
                .files_write
                .as_deref()
                .map(str::parse::<FilesWrite>)
                .transpose()
                .map_err(|e| bad_request(&e))?;
            let written = answer(
                &state,
                "settings",
                state
                    .db
                    .update_channel_file_settings(
                        caller.tenant.community(),
                        channel,
                        caller.actor(),
                        files_write,
                        request.knowledge,
                    )
                    .await,
            )?;
            spawn_announce(&state, &caller.tenant, written.entries);
            Ok(Json(settings_json(written.settings)).into_response())
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(deleted: bool, folder: bool) -> FileEntry {
        let at = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .map(|at| at.with_timezone(&Utc))
            .unwrap_or_default();
        FileEntry {
            channel_id: Uuid::nil(),
            path: "/a/b.pdf".to_owned(),
            name: "b.pdf".to_owned(),
            folder,
            sha256: (!folder).then(|| "a".repeat(64)),
            size: if folder { 0 } else { 7 },
            mime: (!folder).then(|| "application/pdf".to_owned()),
            uploaded_by: vec![1; 32],
            index_state: "failed".to_owned(),
            index_reason: Some("encrypted".to_owned()),
            created_at: at,
            updated_at: at,
            deleted,
        }
    }

    #[test]
    fn entries_serialize_to_the_contract_shape() {
        let value = entry_json(&entry(false, false));
        assert_eq!(
            value,
            json!({
                "path": "/a/b.pdf",
                "name": "b.pdf",
                "folder": false,
                "sha256": "a".repeat(64),
                "size": 7,
                "mime": "application/pdf",
                "uploaded_by": "01".repeat(32),
                "created_at": "2026-12-01T10:00:00Z",
                "updated_at": "2026-12-01T10:00:00Z",
                "index_state": "failed",
                "index_reason": "encrypted",
            })
        );
        let mut plain = entry(false, true);
        plain.index_reason = None;
        let value = entry_json(&plain);
        assert!(value.get("index_reason").is_none());
        assert_eq!(value["sha256"], Value::Null);
    }

    #[test]
    fn mime_types_are_checked_for_shape() {
        for good in ["text/markdown", "application/vnd.ms-excel", "text/x-c++"] {
            assert!(plausible_mime(good), "{good}");
        }
        for bad in ["text", "/x", "text/", "text/plain; charset=utf-8", "a b/c"] {
            assert!(!plausible_mime(bad), "{bad}");
        }
    }
}
