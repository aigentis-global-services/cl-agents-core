//! Colmenis addition (not part of upstream block/buzz): channel files.
//!
//! Each channel has a file tree (channel knowledge ADR, D83): `channel_files`
//! holds one row per entry version, `channel_file_settings` the channel's
//! `files_write` and `knowledge` settings, and `channel_file_changes` the
//! change feed the knowledge service reads.
//!
//! Every write runs under community admission and takes, in this order:
//! the channel row `FOR SHARE` (so an archive or delete waits for it, or it
//! sees the archive or delete), the channel's file-tree advisory lock (so
//! the writes of one channel apply one at a time), the entry rows, and last
//! the global change-feed lock (see [`record_changes`]). Channel archive and
//! deletion take the channel row first and the feed lock last, so the two
//! orders never cross.
//!
//! Permissions follow [`colmenis_core::channel_file::file_access`], checked
//! inside the writing transaction.

use chrono::{DateTime, Utc};
use colmenis_core::channel_file::{
    self, FileAccess, FileAction, FileSettings, FilesWrite, IndexState,
};
use colmenis_core::CommunityId;
use colmenis_datastore_tracing::datastore_span;
use sqlx::Row;
use uuid::Uuid;

use crate::channel::LinkedMark;
use crate::error::{DbError, Result};
use crate::{observability, AdmittedTx, Db};

/// Most entries one move or delete may touch. A larger folder is refused
/// rather than rewritten in one unbounded transaction.
pub const MAX_TREE_ENTRIES: i64 = 10_000;

/// Most entries one listing page returns.
pub const MAX_PAGE_ENTRIES: i64 = 500;

/// Most change-feed rows one read returns.
pub const MAX_CHANGES_PAGE: i64 = 1_000;

/// Most members [`Db::channel_file_members`] returns.
pub const MAX_CHANNEL_MEMBERS: i64 = 10_000;

const ENTRY_COLUMNS: &str = "id, channel_id, path, name, folder, sha256, size, mime, uploaded_by, \
     index_state, index_reason, created_at, updated_at, deleted_at";

/// One entry of a channel's file tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// The channel.
    pub channel_id: Uuid,
    /// Absolute, normalized path.
    pub path: String,
    /// Display name; the last path segment unless the uploader named it.
    pub name: String,
    /// An explicit folder (no blob).
    pub folder: bool,
    /// Lowercase hex SHA-256 of the blob; `None` for a folder.
    pub sha256: Option<String>,
    /// Blob size in bytes; 0 for a folder.
    pub size: i64,
    /// MIME type of the blob.
    pub mime: Option<String>,
    /// Pubkey (32 bytes) of whoever uploaded this version.
    pub uploaded_by: Vec<u8>,
    /// [`IndexState`] value.
    pub index_state: String,
    /// Why indexing failed, when it did.
    pub index_reason: Option<String>,
    /// When the path's first version was created.
    pub created_at: DateTime<Utc>,
    /// When this entry last changed.
    pub updated_at: DateTime<Utc>,
    /// A tombstone: the entry was deleted, moved away or replaced.
    pub deleted: bool,
}

/// Why a file request was refused. Each maps to one HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRefusal {
    /// No such channel or entry, or the caller is not an active member.
    NotFound,
    /// The caller may not do this, or the channel is archived (read-only).
    Forbidden,
    /// A live entry already occupies the path, or a file occupies a folder
    /// the path needs.
    PathExists,
    /// The path, or a path a move produces, is not valid.
    InvalidPath,
    /// The caller has not uploaded the blob to this community.
    UnknownBlob,
    /// The file is larger than the per-file limit.
    TooLarge,
    /// The move or delete touches more than [`MAX_TREE_ENTRIES`] entries.
    TooManyEntries,
    /// The channel's live files would exceed the per-channel limit.
    QuotaExceeded,
}

/// A file request's answer: a value, or why it was refused.
pub type FileOutcome<T> = std::result::Result<T, FileRefusal>;

/// Who makes a file request.
#[derive(Debug, Clone, Copy)]
pub struct FileActor<'a> {
    /// The caller's pubkey (32 bytes).
    pub pubkey: &'a [u8],
    /// The caller authenticated as an agent (NIP-OA or an agent token).
    pub agent: bool,
}

/// Size limits a file upload is checked against, in bytes.
#[derive(Debug, Clone, Copy)]
pub struct FileLimits {
    /// Largest file.
    pub max_file_bytes: i64,
    /// Most live file bytes in one channel.
    pub max_channel_bytes: i64,
}

/// A file version to record at a path.
#[derive(Debug, Clone, Copy)]
pub struct NewFile<'a> {
    /// Normalized entry path.
    pub path: &'a str,
    /// Display name.
    pub name: &'a str,
    /// Lowercase hex SHA-256 of an uploaded blob.
    pub sha256: &'a str,
    /// Blob size in bytes.
    pub size: i64,
    /// MIME type.
    pub mime: &'a str,
}

/// What a write changed: the entries to announce, tombstones included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileWrite {
    /// Changed entries, tombstones first.
    pub entries: Vec<FileEntry>,
}

impl FileWrite {
    /// The live entries the write produced.
    pub fn live(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries.iter().filter(|entry| !entry.deleted)
    }

    /// The tombstones the write produced.
    pub fn tombstones(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries.iter().filter(|entry| entry.deleted)
    }
}

/// A page of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePage {
    /// Live entries, ordered by path byte for byte.
    pub files: Vec<FileEntry>,
    /// Pass as `cursor` for the next page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// What a settings change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsWrite {
    /// The settings now in force.
    pub settings: FileSettings,
    /// Files whose index state the knowledge switch changed.
    pub entries: Vec<FileEntry>,
}

/// One row of the change feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Feed position; resume after it.
    pub seq: i64,
    /// The channel's community.
    pub community_id: Uuid,
    /// The channel.
    pub channel_id: Uuid,
    /// `upsert`, `delete`, `move`, `knowledge_on`, `knowledge_off`,
    /// `channel_archived` or `channel_deleted`.
    pub op: String,
    /// The file's path (its new path for a move); `None` for channel ops.
    pub path: Option<String>,
    /// The path a move came from.
    pub from: Option<String>,
    /// The file's blob.
    pub sha256: Option<String>,
    /// The file's MIME type.
    pub mime: Option<String>,
    /// The file's size in bytes.
    pub size: Option<i64>,
}

/// A channel's members, for the runtime's vector-store key lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelFileMembers {
    /// The channel's file settings.
    pub settings: FileSettings,
    /// Whether the channel is archived.
    pub archived: bool,
    /// The channel's name.
    pub name: String,
    /// The channel's stored type (`stream`, `forum`, `dm`, `workflow`,
    /// `system`).
    pub channel_type: String,
    /// The channel's linked-channel mark (COL-517).
    pub linked: LinkedMark,
    /// `(pubkey, channel role)` of every active member, at most
    /// [`MAX_CHANNEL_MEMBERS`].
    pub members: Vec<(Vec<u8>, String)>,
}

/// The caller's standing in a channel, read with the channel row.
struct Standing {
    role: Option<String>,
    agent: bool,
    archived: bool,
    settings: FileSettings,
}

impl Standing {
    fn decide(&self, actor: &FileActor<'_>, action: FileAction) -> FileOutcome<()> {
        match channel_file::file_access(
            self.role.as_deref(),
            actor.agent || self.agent,
            self.settings.files_write,
            action,
        ) {
            FileAccess::NotFound => Err(FileRefusal::NotFound),
            FileAccess::Forbidden => Err(FileRefusal::Forbidden),
            FileAccess::Allowed if action != FileAction::Read && self.archived => {
                Err(FileRefusal::Forbidden)
            }
            FileAccess::Allowed => Ok(()),
        }
    }
}

fn standing_sql(lock: bool) -> String {
    format!(
        "SELECT c.channel_type::text AS channel_type, c.archived_at IS NOT NULL AS archived, \
           (SELECT m.role::text FROM channel_members m \
             WHERE m.community_id = c.community_id AND m.channel_id = c.id \
               AND m.pubkey = $3 AND m.removed_at IS NULL) AS role, \
           EXISTS (SELECT 1 FROM users u WHERE u.community_id = c.community_id \
             AND u.pubkey = $3 AND u.agent_owner_pubkey IS NOT NULL) AS agent, \
           s.files_write, s.knowledge \
         FROM channels c \
         LEFT JOIN channel_file_settings s \
           ON s.community_id = c.community_id AND s.channel_id = c.id \
         WHERE c.community_id = $1 AND c.id = $2 AND c.deleted_at IS NULL{}",
        if lock { " FOR SHARE OF c" } else { "" }
    )
}

fn settings_from(files_write: Option<String>, knowledge: Option<bool>) -> Result<FileSettings> {
    Ok(FileSettings {
        files_write: match files_write {
            Some(value) => value.parse::<FilesWrite>().map_err(DbError::InvalidData)?,
            None => FilesWrite::default(),
        },
        knowledge: knowledge.unwrap_or(false),
    })
}

/// Read the caller's standing on `conn`. `None` when the channel does not
/// exist, is deleted, or is a DM (DMs have no file area in v1).
async fn read_standing(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    channel: Uuid,
    pubkey: &[u8],
    lock: bool,
) -> Result<Option<Standing>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(standing_sql(lock)))
        .bind(community.as_uuid())
        .bind(channel)
        .bind(pubkey)
        .fetch_optional(conn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let channel_type: String = row.try_get("channel_type")?;
    if channel_type == "dm" {
        return Ok(None);
    }
    Ok(Some(Standing {
        role: row.try_get("role")?,
        agent: row.try_get("agent")?,
        archived: row.try_get("archived")?,
        settings: settings_from(row.try_get("files_write")?, row.try_get("knowledge")?)?,
    }))
}

/// Lock the channel row, then the channel's file tree, and return the
/// caller's standing. `None` as in [`read_standing`].
async fn lock_channel(
    tx: &mut AdmittedTx,
    channel: Uuid,
    pubkey: &[u8],
) -> Result<Option<Standing>> {
    let community = tx.community();
    let standing = read_standing(tx.conn(), community, channel, pubkey, true).await?;
    if standing.is_some() {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("colmenis-channel-files:{community}:{channel}"))
            .execute(tx.conn())
            .await?;
    }
    Ok(standing)
}

fn entry_from_row(row: &sqlx::postgres::PgRow) -> Result<FileEntry> {
    let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at")?;
    Ok(FileEntry {
        channel_id: row.try_get("channel_id")?,
        path: row.try_get("path")?,
        name: row.try_get("name")?,
        folder: row.try_get("folder")?,
        sha256: row.try_get("sha256")?,
        size: row.try_get("size")?,
        mime: row.try_get("mime")?,
        uploaded_by: row.try_get("uploaded_by")?,
        index_state: row.try_get("index_state")?,
        index_reason: row.try_get("index_reason")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        deleted: deleted_at.is_some(),
    })
}

/// A live entry and its row id.
struct LiveEntry {
    id: Uuid,
    entry: FileEntry,
}

fn live_from_row(row: &sqlx::postgres::PgRow) -> Result<LiveEntry> {
    Ok(LiveEntry {
        id: row.try_get("id")?,
        entry: entry_from_row(row)?,
    })
}

/// The live entries at `path` and below it, locked, ordered by path; at most
/// [`MAX_TREE_ENTRIES`] + 1 so the caller can refuse a larger tree.
async fn lock_subtree(tx: &mut AdmittedTx, channel: Uuid, path: &str) -> Result<Vec<LiveEntry>> {
    let sql = format!(
        "SELECT {ENTRY_COLUMNS} FROM channel_files \
         WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL \
           AND (path = $3 OR starts_with(path, $3 || '/')) \
         ORDER BY path COLLATE \"C\" LIMIT $4 FOR UPDATE"
    );
    let community = tx.community();
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(channel)
        .bind(path)
        .bind(MAX_TREE_ENTRIES + 1)
        .fetch_all(tx.conn())
        .await?;
    rows.iter().map(live_from_row).collect()
}

/// Whether placing an entry at `path` collides with the tree, ignoring the
/// rows in `moving`: a live entry at `path`, a live file at one of its
/// ancestors, or (when `file`) a live entry below it.
async fn occupied(
    tx: &mut AdmittedTx,
    channel: Uuid,
    path: &str,
    file: bool,
    moving: &[Uuid],
) -> Result<bool> {
    let ancestors: Vec<String> = channel_file::ancestors(path)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_files \
           WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL \
             AND NOT (id = ANY($5)) \
             AND (path = $3 \
               OR (path = ANY($4) AND NOT folder) \
               OR ($6 AND starts_with(path, $3 || '/'))))",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(path)
    .bind(ancestors)
    .bind(moving)
    .bind(file)
    .fetch_one(tx.conn())
    .await?)
}

/// Mark the rows `ids` deleted by `actor` (`None` when the channel's deletion
/// does it) and return them as tombstones.
async fn tombstone(
    tx: &mut AdmittedTx,
    ids: &[Uuid],
    actor: Option<&[u8]>,
) -> Result<Vec<FileEntry>> {
    let sql = format!(
        "UPDATE channel_files SET deleted_at = now(), deleted_by = $3, \
           updated_at = now(), updated_by = COALESCE($3, updated_by) \
         WHERE community_id = $1 AND id = ANY($2) AND deleted_at IS NULL \
         RETURNING {ENTRY_COLUMNS}"
    );
    let community = tx.community();
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(ids)
        .bind(actor)
        .fetch_all(tx.conn())
        .await?;
    let mut entries = rows
        .iter()
        .map(entry_from_row)
        .collect::<Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(entries)
}

/// One change-feed row to record.
struct Change<'a> {
    channel: Uuid,
    op: &'static str,
    path: Option<&'a str>,
    from: Option<&'a str>,
    sha256: Option<&'a str>,
    mime: Option<&'a str>,
    size: Option<i64>,
}

impl<'a> Change<'a> {
    fn channel(channel: Uuid, op: &'static str) -> Self {
        Self {
            channel,
            op,
            path: None,
            from: None,
            sha256: None,
            mime: None,
            size: None,
        }
    }

    fn file(op: &'static str, entry: &'a FileEntry, from: Option<&'a str>) -> Self {
        Self {
            channel: entry.channel_id,
            op,
            path: Some(&entry.path),
            from,
            sha256: entry.sha256.as_deref(),
            mime: entry.mime.as_deref(),
            size: Some(entry.size),
        }
    }
}

/// Append `changes` to the feed, in order.
///
/// Takes the feed's global advisory lock first and holds it until commit, so
/// no transaction can take a `seq` before another commits a smaller one: a
/// reader that resumes after the last `seq` it saw misses nothing. Call it
/// last in a transaction, after every other lock.
async fn record_changes(tx: &mut AdmittedTx, changes: &[Change<'_>]) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('colmenis-channel-file-changes', 0))",
    )
    .execute(tx.conn())
    .await?;
    let channels: Vec<Uuid> = changes.iter().map(|c| c.channel).collect();
    let ops: Vec<String> = changes.iter().map(|c| c.op.to_owned()).collect();
    let paths: Vec<Option<String>> = changes.iter().map(|c| c.path.map(str::to_owned)).collect();
    let froms: Vec<Option<String>> = changes.iter().map(|c| c.from.map(str::to_owned)).collect();
    let hashes: Vec<Option<String>> = changes
        .iter()
        .map(|c| c.sha256.map(str::to_owned))
        .collect();
    let mimes: Vec<Option<String>> = changes.iter().map(|c| c.mime.map(str::to_owned)).collect();
    let sizes: Vec<Option<i64>> = changes.iter().map(|c| c.size).collect();
    let community = tx.community();
    sqlx::query(
        "INSERT INTO channel_file_changes \
           (community_id, channel_id, op, path, from_path, sha256, mime, size) \
         SELECT $1, c.channel_id, c.op, c.path, c.from_path, c.sha256, c.mime, c.size \
         FROM unnest($2::uuid[], $3::text[], $4::text[], $5::text[], $6::text[], \
                     $7::text[], $8::bigint[]) \
              WITH ORDINALITY AS c(channel_id, op, path, from_path, sha256, mime, size, ord) \
         ORDER BY c.ord",
    )
    .bind(community.as_uuid())
    .bind(channels)
    .bind(ops)
    .bind(paths)
    .bind(froms)
    .bind(hashes)
    .bind(mimes)
    .bind(sizes)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Set every live file of `channel` to `state` and return them.
async fn set_all_index_states(
    tx: &mut AdmittedTx,
    channel: Uuid,
    state: IndexState,
) -> Result<Vec<FileEntry>> {
    let sql = format!(
        "UPDATE channel_files SET index_state = $3, index_reason = NULL \
         WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL AND NOT folder \
         RETURNING {ENTRY_COLUMNS}"
    );
    let community = tx.community();
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(channel)
        .bind(state.as_str())
        .fetch_all(tx.conn())
        .await?;
    let mut entries = rows
        .iter()
        .map(entry_from_row)
        .collect::<Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok(entries)
}

/// `knowledge_on`, then an `upsert` for every live file, so the knowledge
/// service can build the channel's index from the feed alone.
async fn record_knowledge_on(
    tx: &mut AdmittedTx,
    channel: Uuid,
    files: &[FileEntry],
) -> Result<()> {
    let mut changes = vec![Change::channel(channel, "knowledge_on")];
    changes.extend(
        files
            .iter()
            .map(|entry| Change::file("upsert", entry, None)),
    );
    record_changes(tx, &changes).await
}

async fn knowledge_on(tx: &mut AdmittedTx, channel: Uuid) -> Result<bool> {
    let community = tx.community();
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT knowledge FROM channel_file_settings WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_optional(tx.conn())
    .await?
    .unwrap_or(false))
}

/// The linked-channel mark of `channel` on `conn` (COL-517). A channel
/// without a settings row is not linked.
pub(crate) async fn select_linked_mark(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    channel: Uuid,
) -> Result<LinkedMark> {
    let row: Option<(bool, bool)> = sqlx::query_as(
        "SELECT linked, linked_community_knowledge FROM channel_file_settings \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_optional(conn)
    .await?;
    Ok(row
        .map(|(linked, community_knowledge)| LinkedMark::new(linked, community_knowledge))
        .unwrap_or_default())
}

/// Outcome of [`Db::set_channel_linked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedWrite {
    /// The channel was marked as asked; `previous` is the mark it had.
    Updated {
        /// The mark before the change.
        previous: LinkedMark,
    },
    /// The channel already had the mark asked for.
    Unchanged,
    /// No live channel has that id in the community.
    NotFound,
    /// The channel cannot carry the mark: a DM or group DM, or an archived
    /// channel asked to become linked.
    Refused(&'static str),
}

/// Channel lifecycle hook: `channel` was archived (`true`) or restored, on
/// `tx`. An archived channel's files are read-only (enforced by every
/// writer). With knowledge on, the feed records `channel_archived`, or, on
/// restore, `knowledge_on` and the channel's files again.
pub(crate) async fn on_channel_archive_changed(
    tx: &mut AdmittedTx,
    channel: Uuid,
    archived: bool,
) -> Result<()> {
    if !knowledge_on(tx, channel).await? {
        return Ok(());
    }
    if archived {
        return record_changes(tx, &[Change::channel(channel, "channel_archived")]).await;
    }
    let sql = format!(
        "SELECT {ENTRY_COLUMNS} FROM channel_files \
         WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL AND NOT folder \
         ORDER BY path COLLATE \"C\""
    );
    let community = tx.community();
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_all(tx.conn())
        .await?;
    let files = rows
        .iter()
        .map(entry_from_row)
        .collect::<Result<Vec<_>>>()?;
    record_knowledge_on(tx, channel, &files).await
}

/// Channel lifecycle hook: `channel` was deleted on `tx`. Tombstones its
/// live entries (their blobs follow media retention) and, with knowledge on,
/// records `channel_deleted`.
pub(crate) async fn on_channel_deleted(tx: &mut AdmittedTx, channel: Uuid) -> Result<()> {
    let community = tx.community();
    sqlx::query(
        "UPDATE channel_files SET deleted_at = now(), updated_at = now() \
         WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .execute(tx.conn())
    .await?;
    if knowledge_on(tx, channel).await? {
        record_changes(tx, &[Change::channel(channel, "channel_deleted")]).await?;
    }
    Ok(())
}

async fn refuse<T>(tx: AdmittedTx, refusal: FileRefusal) -> Result<FileOutcome<T>> {
    tx.rollback().await?;
    Ok(Err(refusal))
}

/// The name an entry takes at `to`: a name that followed the old path
/// follows the new one; a name the uploader chose stays.
fn moved_name(entry: &FileEntry, to: &str) -> String {
    if entry.name == channel_file::file_name(&entry.path) {
        channel_file::file_name(to).to_owned()
    } else {
        entry.name.clone()
    }
}

impl Db {
    async fn begin_file_write(&self, community: CommunityId) -> Result<AdmittedTx> {
        crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await
    }

    async fn read_file_standing(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: &FileActor<'_>,
    ) -> Result<FileOutcome<(Standing, sqlx::pool::PoolConnection<sqlx::Postgres>)>> {
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let standing = read_standing(&mut conn, community, channel, actor.pubkey, false).await?;
        let Some(standing) = standing else {
            return Ok(Err(FileRefusal::NotFound));
        };
        if let Err(refusal) = standing.decide(actor, FileAction::Read) {
            return Ok(Err(refusal));
        }
        Ok(Ok((standing, conn)))
    }

    /// List the live entries at and below `prefix` (`/` for the whole tree),
    /// ordered by path byte for byte, after `cursor`, at most `limit`
    /// (clamped to 1..=[`MAX_PAGE_ENTRIES`]).
    #[datastore_span(name = "list_channel_files", system = "postgresql")]
    pub async fn list_channel_files(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        prefix: &str,
        cursor: Option<&str>,
        limit: i64,
    ) -> Result<FileOutcome<FilePage>> {
        let (_, mut conn) = match self.read_file_standing(community, channel, &actor).await? {
            Ok(read) => read,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let limit = limit.clamp(1, MAX_PAGE_ENTRIES);
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM channel_files \
             WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL \
               AND ($3::text = '/' OR path = $3 OR starts_with(path, $3 || '/')) \
               AND ($4::text IS NULL OR path COLLATE \"C\" > $4::text COLLATE \"C\") \
             ORDER BY path COLLATE \"C\" LIMIT $5"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(prefix)
            .bind(cursor)
            .bind(limit + 1)
            .fetch_all(&mut *conn)
            .await?;
        let mut files = rows
            .iter()
            .map(entry_from_row)
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = if files.len() as i64 > limit {
            files.truncate(limit as usize);
            files.last().map(|entry| entry.path.clone())
        } else {
            None
        };
        Ok(Ok(FilePage { files, next_cursor }))
    }

    /// The live file at `path`, for a download.
    #[datastore_span(name = "channel_file", system = "postgresql")]
    pub async fn channel_file(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        path: &str,
    ) -> Result<FileOutcome<FileEntry>> {
        let (_, mut conn) = match self.read_file_standing(community, channel, &actor).await? {
            Ok(read) => read,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM channel_files \
             WHERE community_id = $1 AND channel_id = $2 AND path = $3 \
               AND deleted_at IS NULL AND NOT folder"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(path)
            .fetch_optional(&mut *conn)
            .await?;
        match row {
            Some(row) => Ok(Ok(entry_from_row(&row)?)),
            None => Ok(Err(FileRefusal::NotFound)),
        }
    }

    /// The channel's file settings, for a reader.
    #[datastore_span(name = "channel_file_settings", system = "postgresql")]
    pub async fn channel_file_settings(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
    ) -> Result<FileOutcome<FileSettings>> {
        Ok(self
            .read_file_standing(community, channel, &actor)
            .await?
            .map(|(standing, _)| standing.settings))
    }

    /// Record `file` at its path: a new entry, or a new version that
    /// replaces (tombstones) the live file there. Refused when the caller did
    /// not upload the blob, a folder is at the path, a file is at one of its
    /// ancestors, entries exist below it, or a limit is exceeded.
    #[datastore_span(name = "put_channel_file", system = "postgresql")]
    pub async fn put_channel_file(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        file: NewFile<'_>,
        limits: FileLimits,
    ) -> Result<FileOutcome<FileWrite>> {
        let mut tx = self.begin_file_write(community).await?;
        let Some(standing) = lock_channel(&mut tx, channel, actor.pubkey).await? else {
            return refuse(tx, FileRefusal::NotFound).await;
        };
        if let Err(refusal) = standing.decide(&actor, FileAction::Write) {
            return refuse(tx, refusal).await;
        }
        if file.size > limits.max_file_bytes {
            return refuse(tx, FileRefusal::TooLarge).await;
        }
        // Naming a blob shares it with the channel, so only its uploader may.
        let uploaded: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media_uploaders \
               WHERE community_id = $1 AND sha256 = $2 AND pubkey = $3)",
        )
        .bind(community.as_uuid())
        .bind(file.sha256)
        .bind(actor.pubkey)
        .fetch_one(tx.conn())
        .await?;
        if !uploaded {
            return refuse(tx, FileRefusal::UnknownBlob).await;
        }
        let current = lock_subtree(&mut tx, channel, file.path).await?;
        let replaced: Vec<&LiveEntry> = current
            .iter()
            .filter(|live| live.entry.path == file.path && !live.entry.folder)
            .collect();
        let replaced_ids: Vec<Uuid> = replaced.iter().map(|live| live.id).collect();
        if occupied(&mut tx, channel, file.path, true, &replaced_ids).await? {
            return refuse(tx, FileRefusal::PathExists).await;
        }
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(size), 0)::bigint FROM channel_files \
             WHERE community_id = $1 AND channel_id = $2 AND deleted_at IS NULL \
               AND NOT folder AND NOT (id = ANY($3))",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(&replaced_ids)
        .fetch_one(tx.conn())
        .await?;
        if used.saturating_add(file.size) > limits.max_channel_bytes {
            return refuse(tx, FileRefusal::QuotaExceeded).await;
        }
        let replaced_id: Option<Uuid> = replaced.first().map(|live| live.id);
        let mut entries = tombstone(&mut tx, &replaced_ids, Some(actor.pubkey)).await?;
        let state = if standing.settings.knowledge {
            IndexState::Pending
        } else {
            IndexState::Off
        };
        let sql = format!(
            "INSERT INTO channel_files \
               (community_id, channel_id, path, name, folder, sha256, size, mime, uploaded_by, \
                index_state, created_at, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, false, $5, $6, $7, $8, $9, \
               COALESCE((SELECT created_at FROM channel_files \
                 WHERE community_id = $1 AND id = $10), now()), \
               COALESCE((SELECT created_by FROM channel_files \
                 WHERE community_id = $1 AND id = $10), $8), $8) \
             RETURNING {ENTRY_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(file.path)
            .bind(file.name)
            .bind(file.sha256)
            .bind(file.size)
            .bind(file.mime)
            .bind(actor.pubkey)
            .bind(state.as_str())
            .bind(replaced_id)
            .fetch_one(tx.conn())
            .await?;
        let entry = entry_from_row(&row)?;
        if standing.settings.knowledge {
            record_changes(&mut tx, &[Change::file("upsert", &entry, None)]).await?;
        }
        tx.commit().await?;
        // A replaced version shares the new entry's path, so only the new
        // entry is announced.
        entries.retain(|tombstone| tombstone.path != entry.path);
        entries.push(entry);
        Ok(Ok(FileWrite { entries }))
    }

    /// Create an explicit, empty folder at `path`.
    #[datastore_span(name = "create_channel_folder", system = "postgresql")]
    pub async fn create_channel_folder(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        path: &str,
    ) -> Result<FileOutcome<FileEntry>> {
        let mut tx = self.begin_file_write(community).await?;
        let Some(standing) = lock_channel(&mut tx, channel, actor.pubkey).await? else {
            return refuse(tx, FileRefusal::NotFound).await;
        };
        if let Err(refusal) = standing.decide(&actor, FileAction::Write) {
            return refuse(tx, refusal).await;
        }
        if occupied(&mut tx, channel, path, false, &[]).await? {
            return refuse(tx, FileRefusal::PathExists).await;
        }
        let sql = format!(
            "INSERT INTO channel_files \
               (community_id, channel_id, path, name, folder, size, uploaded_by, index_state, \
                created_by, updated_by) \
             VALUES ($1, $2, $3, $4, true, 0, $5, 'off', $5, $5) \
             RETURNING {ENTRY_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(path)
            .bind(channel_file::file_name(path))
            .bind(actor.pubkey)
            .fetch_one(tx.conn())
            .await?;
        let entry = entry_from_row(&row)?;
        tx.commit().await?;
        Ok(Ok(entry))
    }

    /// Move (or rename) the file or folder at `from`, with everything below
    /// it, to `to`. The old entries become tombstones; the new ones keep their
    /// blobs, uploaders, index states and creation times.
    #[datastore_span(name = "move_channel_files", system = "postgresql")]
    pub async fn move_channel_files(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        from: &str,
        to: &str,
    ) -> Result<FileOutcome<FileWrite>> {
        let mut tx = self.begin_file_write(community).await?;
        let Some(standing) = lock_channel(&mut tx, channel, actor.pubkey).await? else {
            return refuse(tx, FileRefusal::NotFound).await;
        };
        if let Err(refusal) = standing.decide(&actor, FileAction::Write) {
            return refuse(tx, refusal).await;
        }
        if channel_file::is_within(to, from) {
            return refuse(tx, FileRefusal::InvalidPath).await;
        }
        let moving = lock_subtree(&mut tx, channel, from).await?;
        if moving.is_empty() {
            return refuse(tx, FileRefusal::NotFound).await;
        }
        if moving.len() as i64 > MAX_TREE_ENTRIES {
            return refuse(tx, FileRefusal::TooManyEntries).await;
        }
        let mut targets = Vec::with_capacity(moving.len());
        for live in &moving {
            let target = channel_file::rebase(&live.entry.path, from, to).filter(|target| {
                channel_file::normalize_path(target).is_ok_and(|normalized| normalized == *target)
            });
            let Some(target) = target else {
                return refuse(tx, FileRefusal::InvalidPath).await;
            };
            targets.push(target);
        }
        let ids: Vec<Uuid> = moving.iter().map(|live| live.id).collect();
        // The root decides what may lie below `to`: a file needs it empty.
        let root_is_file = moving
            .iter()
            .any(|live| live.entry.path == from && !live.entry.folder);
        for (index, target) in targets.iter().enumerate() {
            let file = index == 0 && root_is_file;
            if occupied(&mut tx, channel, target, file, &ids).await? {
                return refuse(tx, FileRefusal::PathExists).await;
            }
        }
        let tombstones = tombstone(&mut tx, &ids, Some(actor.pubkey)).await?;
        let names: Vec<String> = moving
            .iter()
            .zip(&targets)
            .map(|(live, target)| moved_name(&live.entry, target))
            .collect();
        let sql = format!(
            "INSERT INTO channel_files \
               (community_id, channel_id, path, name, folder, sha256, size, mime, uploaded_by, \
                index_state, index_reason, created_at, created_by, updated_at, updated_by) \
             SELECT f.community_id, f.channel_id, n.path, n.name, f.folder, f.sha256, f.size, \
                    f.mime, f.uploaded_by, f.index_state, f.index_reason, f.created_at, \
                    f.created_by, now(), $5 \
             FROM unnest($2::uuid[], $3::text[], $4::text[]) AS n(old_id, path, name) \
             JOIN channel_files f ON f.community_id = $1 AND f.id = n.old_id \
             RETURNING {ENTRY_COLUMNS}"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(ids)
            .bind(&targets)
            .bind(names)
            .bind(actor.pubkey)
            .fetch_all(tx.conn())
            .await?;
        let mut moved = rows
            .iter()
            .map(entry_from_row)
            .collect::<Result<Vec<_>>>()?;
        moved.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        if standing.settings.knowledge {
            let changes: Vec<Change<'_>> = moving
                .iter()
                .zip(&targets)
                .filter(|(live, _)| !live.entry.folder)
                .filter_map(|(live, target)| {
                    let entry = moved.iter().find(|entry| entry.path == *target)?;
                    Some(Change::file("move", entry, Some(live.entry.path.as_str())))
                })
                .collect();
            record_changes(&mut tx, &changes).await?;
        }
        tx.commit().await?;
        let mut entries = tombstones;
        entries.extend(moved);
        Ok(Ok(FileWrite { entries }))
    }

    /// Delete the file or folder at `path` and everything below it. A member
    /// may delete only entries it uploaded.
    #[datastore_span(name = "delete_channel_files", system = "postgresql")]
    pub async fn delete_channel_files(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        path: &str,
    ) -> Result<FileOutcome<FileWrite>> {
        let mut tx = self.begin_file_write(community).await?;
        let Some(standing) = lock_channel(&mut tx, channel, actor.pubkey).await? else {
            return refuse(tx, FileRefusal::NotFound).await;
        };
        if let Err(refusal) = standing.decide(&actor, FileAction::Delete { own: true }) {
            return refuse(tx, refusal).await;
        }
        let doomed = lock_subtree(&mut tx, channel, path).await?;
        if doomed.is_empty() {
            return refuse(tx, FileRefusal::NotFound).await;
        }
        if doomed.len() as i64 > MAX_TREE_ENTRIES {
            return refuse(tx, FileRefusal::TooManyEntries).await;
        }
        let own = doomed
            .iter()
            .all(|live| live.entry.uploaded_by.as_slice() == actor.pubkey);
        if let Err(refusal) = standing.decide(&actor, FileAction::Delete { own }) {
            return refuse(tx, refusal).await;
        }
        let ids: Vec<Uuid> = doomed.iter().map(|live| live.id).collect();
        let entries = tombstone(&mut tx, &ids, Some(actor.pubkey)).await?;
        if standing.settings.knowledge {
            let changes: Vec<Change<'_>> = entries
                .iter()
                .filter(|entry| !entry.folder)
                .map(|entry| Change::file("delete", entry, None))
                .collect();
            record_changes(&mut tx, &changes).await?;
        }
        tx.commit().await?;
        Ok(Ok(FileWrite { entries }))
    }

    /// Change the channel's file settings (owners and admins). Turning
    /// knowledge on marks every file `pending` and feeds `knowledge_on` and
    /// the files; turning it off marks them `off` and feeds `knowledge_off`.
    #[datastore_span(name = "update_channel_file_settings", system = "postgresql")]
    pub async fn update_channel_file_settings(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: FileActor<'_>,
        files_write: Option<FilesWrite>,
        knowledge: Option<bool>,
    ) -> Result<FileOutcome<SettingsWrite>> {
        let mut tx = self.begin_file_write(community).await?;
        let Some(standing) = lock_channel(&mut tx, channel, actor.pubkey).await? else {
            return refuse(tx, FileRefusal::NotFound).await;
        };
        if let Err(refusal) = standing.decide(&actor, FileAction::Configure) {
            return refuse(tx, refusal).await;
        }
        let before = standing.settings;
        let settings = FileSettings {
            files_write: files_write.unwrap_or(before.files_write),
            knowledge: knowledge.unwrap_or(before.knowledge),
        };
        sqlx::query(
            "INSERT INTO channel_file_settings \
               (community_id, channel_id, files_write, knowledge, created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $5, $5) \
             ON CONFLICT (community_id, channel_id) DO UPDATE SET \
               files_write = EXCLUDED.files_write, knowledge = EXCLUDED.knowledge, \
               updated_at = now(), updated_by = EXCLUDED.updated_by",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(settings.files_write.as_str())
        .bind(settings.knowledge)
        .bind(actor.pubkey)
        .execute(tx.conn())
        .await?;
        let entries = match (before.knowledge, settings.knowledge) {
            (false, true) => {
                let files = set_all_index_states(&mut tx, channel, IndexState::Pending).await?;
                record_knowledge_on(&mut tx, channel, &files).await?;
                files
            }
            (true, false) => {
                let files = set_all_index_states(&mut tx, channel, IndexState::Off).await?;
                record_changes(&mut tx, &[Change::channel(channel, "knowledge_off")]).await?;
                files
            }
            _ => Vec::new(),
        };
        tx.commit().await?;
        Ok(Ok(SettingsWrite { settings, entries }))
    }

    /// Record the knowledge service's index `state` for the file at `path`.
    /// `None` (nothing written) when the file is gone, its blob is no longer
    /// `sha256`, the channel is deleted, or its knowledge is off.
    #[datastore_span(name = "set_channel_file_index_state", system = "postgresql")]
    pub async fn set_channel_file_index_state(
        &self,
        community: CommunityId,
        channel: Uuid,
        path: &str,
        sha256: &str,
        state: IndexState,
        reason: Option<&str>,
    ) -> Result<Option<FileEntry>> {
        let mut tx = self.begin_file_write(community).await?;
        // The relay key is never a member: only the channel row matters here.
        let Some(standing) = lock_channel(&mut tx, channel, &[0_u8; 32]).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if !standing.settings.knowledge {
            tx.rollback().await?;
            return Ok(None);
        }
        let sql = format!(
            "UPDATE channel_files SET index_state = $5, index_reason = $6 \
             WHERE community_id = $1 AND channel_id = $2 AND path = $3 AND sha256 = $4 \
               AND deleted_at IS NULL AND NOT folder \
             RETURNING {ENTRY_COLUMNS}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(path)
            .bind(sha256)
            .bind(state.as_str())
            .bind(reason)
            .fetch_optional(tx.conn())
            .await?;
        let entry = row.as_ref().map(entry_from_row).transpose()?;
        tx.commit().await?;
        Ok(entry)
    }

    /// Change-feed rows after `after`, oldest first, at most `limit`
    /// (clamped to 1..=[`MAX_CHANGES_PAGE`]). Across every community.
    #[datastore_span(name = "channel_file_changes", system = "postgresql")]
    pub async fn channel_file_changes(&self, after: i64, limit: i64) -> Result<Vec<FileChange>> {
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let rows = sqlx::query(
            "SELECT seq, community_id, channel_id, op, path, from_path, sha256, mime, size \
             FROM channel_file_changes WHERE seq > $1 ORDER BY seq LIMIT $2",
        )
        .bind(after)
        .bind(limit.clamp(1, MAX_CHANGES_PAGE))
        .fetch_all(&mut *conn)
        .await?;
        rows.iter()
            .map(|row| -> Result<FileChange> {
                Ok(FileChange {
                    seq: row.try_get("seq")?,
                    community_id: row.try_get("community_id")?,
                    channel_id: row.try_get("channel_id")?,
                    op: row.try_get("op")?,
                    path: row.try_get("path")?,
                    from: row.try_get("from_path")?,
                    sha256: row.try_get("sha256")?,
                    mime: row.try_get("mime")?,
                    size: row.try_get("size")?,
                })
            })
            .collect()
    }

    /// The community (id and host) of the live channel `channel`, for the
    /// operator routes that name only a channel. `None` when no live channel
    /// of a live community has that id, or more than one does.
    #[datastore_span(name = "channel_file_community", system = "postgresql")]
    pub async fn channel_file_community(
        &self,
        channel: Uuid,
    ) -> Result<Option<(CommunityId, String)>> {
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let rows = sqlx::query(
            "SELECT c.community_id, m.host FROM channels c \
             JOIN communities m ON m.id = c.community_id \
             WHERE c.id = $1 AND c.deleted_at IS NULL \
               AND m.deleted_at IS NULL AND m.deletion_state = 'active' \
             LIMIT 2",
        )
        .bind(channel)
        .fetch_all(&mut *conn)
        .await?;
        let [row] = rows.as_slice() else {
            return Ok(None);
        };
        Ok(Some((
            CommunityId::from_uuid(row.try_get("community_id")?),
            row.try_get("host")?,
        )))
    }

    /// Set the linked-channel mark of `channel` (COL-517), on the operator's
    /// authority: `actor` is the key recorded in the settings row's audit
    /// columns. Idempotent. DMs and group DMs are refused, and so is marking
    /// an archived channel (unmarking one is allowed). The channel row is
    /// read `FOR SHARE`, so an archive or delete waits for this write or is
    /// seen by it. Runs under community admission.
    #[datastore_span(name = "set_channel_linked", system = "postgresql")]
    pub async fn set_channel_linked(
        &self,
        community: CommunityId,
        channel: Uuid,
        actor: &[u8],
        mark: LinkedMark,
    ) -> Result<LinkedWrite> {
        let mark = LinkedMark::new(mark.linked, mark.community_knowledge);
        let mut tx = self.begin_file_write(community).await?;
        let row: Option<(String, bool)> = sqlx::query_as(
            "SELECT channel_type::text, archived_at IS NOT NULL FROM channels \
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL FOR SHARE",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_optional(tx.conn())
        .await?;
        let refusal = match row {
            None => Some(LinkedWrite::NotFound),
            Some((channel_type, _)) if channel_type == "dm" => Some(LinkedWrite::Refused(
                "direct messages and group direct messages cannot be linked",
            )),
            Some((_, true)) if mark.linked => {
                Some(LinkedWrite::Refused("an archived channel cannot be linked"))
            }
            Some(_) => None,
        };
        if let Some(refusal) = refusal {
            tx.rollback().await?;
            return Ok(refusal);
        }
        let previous = select_linked_mark(tx.conn(), community, channel).await?;
        if previous == mark {
            tx.rollback().await?;
            return Ok(LinkedWrite::Unchanged);
        }
        sqlx::query(
            "INSERT INTO channel_file_settings \
               (community_id, channel_id, linked, linked_community_knowledge, \
                created_by, updated_by) \
             VALUES ($1, $2, $3, $4, $5, $5) \
             ON CONFLICT (community_id, channel_id) DO UPDATE SET \
               linked = EXCLUDED.linked, \
               linked_community_knowledge = EXCLUDED.linked_community_knowledge, \
               updated_at = now(), updated_by = EXCLUDED.updated_by",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(mark.linked)
        .bind(mark.community_knowledge)
        .bind(actor)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(LinkedWrite::Updated { previous })
    }

    /// The linked-channel mark of `channel` (COL-517); not linked when the
    /// channel has no settings row.
    #[datastore_span(name = "channel_linked_mark", system = "postgresql")]
    pub async fn channel_linked_mark(
        &self,
        community: CommunityId,
        channel: Uuid,
    ) -> Result<LinkedMark> {
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        select_linked_mark(&mut conn, community, channel).await
    }

    /// The channel's settings, name, type, linked mark and active members
    /// with their roles. `None` when the channel does not exist or is
    /// deleted. DMs are listed too (with the default file settings), so a
    /// caller can tell their type.
    #[datastore_span(name = "channel_file_members", system = "postgresql")]
    pub async fn channel_file_members(
        &self,
        community: CommunityId,
        channel: Uuid,
    ) -> Result<Option<ChannelFileMembers>> {
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::Authorization,
        )
        .await?;
        let row = sqlx::query(
            "SELECT c.name, c.channel_type::text AS channel_type, \
               c.archived_at IS NOT NULL AS archived, s.files_write, s.knowledge, \
               s.linked, s.linked_community_knowledge \
             FROM channels c \
             LEFT JOIN channel_file_settings s \
               ON s.community_id = c.community_id AND s.channel_id = c.id \
             WHERE c.community_id = $1 AND c.id = $2 AND c.deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let linked: Option<bool> = row.try_get("linked")?;
        let community_knowledge: Option<bool> = row.try_get("linked_community_knowledge")?;
        let rows = sqlx::query(
            "SELECT pubkey, role::text AS role FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND removed_at IS NULL \
             ORDER BY joined_at, pubkey LIMIT $3",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(MAX_CHANNEL_MEMBERS)
        .fetch_all(&mut *conn)
        .await?;
        let members = rows
            .iter()
            .map(|row| -> Result<(Vec<u8>, String)> {
                Ok((row.try_get("pubkey")?, row.try_get("role")?))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(ChannelFileMembers {
            settings: settings_from(row.try_get("files_write")?, row.try_get("knowledge")?)?,
            archived: row.try_get("archived")?,
            name: row.try_get("name")?,
            channel_type: row.try_get("channel_type")?,
            linked: LinkedMark::new(
                linked.unwrap_or(false),
                community_knowledge.unwrap_or(false),
            ),
            members,
        }))
    }
}

#[cfg(test)]
mod postgres_tests;
