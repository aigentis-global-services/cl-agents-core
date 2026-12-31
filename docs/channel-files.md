# Channel files

Colmenis addition (not part of upstream block/buzz). Every channel except a DM
has a file tree: folders and files whose content is a blob uploaded with the
existing Blossom upload, `PUT /upload`. Clients use that route: it takes
documents (PDF, text, Markdown, Office files, CSV) as well as images and video,
while the legacy `PUT /media/upload` takes only images and video and answers
415 for anything else. Every successful upload records its uploader, whatever
`COLMENIS_MEDIA_READ_MODE` is; that record is what `PUT` below checks. A channel can turn on
**knowledge**; an external knowledge service then indexes its files for the
channel's agents and reports each file's index state back to the relay.

## Model

- **Entry**: `{ path, name, folder, sha256, size, mime, uploaded_by,
  created_at, updated_at, index_state, index_reason? }`. `uploaded_by` is the
  uploader's hex pubkey; times are RFC 3339 UTC. Folders have no `sha256` or
  `mime` and size 0.
- **Paths** are absolute and `/`-separated, normalized to Unicode NFC, at most
  512 bytes, segments at most 255 bytes, no empty, `.` or `..` segments and no
  control characters. They compare case-sensitively, byte for byte. One live
  entry exists per `(channel, path)`. A folder exists explicitly (created
  with `POST .../folders`) or implicitly (an ancestor of a file).
- **Versions**: putting a file at a path that already holds a file replaces
  it; the old row stays as a tombstone (logical delete). Moves and deletes
  also leave tombstones. `created_at`/`created_by` survive versions and moves.
- **Settings** per channel: `files_write` (`members`, the default, or
  `admins`) and `knowledge` (default `false`).
- **Index state**: `off` while knowledge is off; `pending` when a file is
  added or knowledge is turned on; then whatever the knowledge service reports
  (`indexing`, `indexed`, `failed`, `too_large`, `unsupported`, or `pending`
  again).

## Permissions

Decided by the caller's role in the channel:

| Role | Read (list, download, settings) | Write (put, folder, move) | Delete | Settings |
| --- | --- | --- | --- | --- |
| owner, admin | yes | yes | yes | yes |
| member | yes | when `files_write = members` | its own entries, when `files_write = members` | no |
| guest | yes | no | no | no |
| agent (`bot` role, an agent profile, NIP-OA or an agent token) | no | no | no | no |
| not a member | 404 | 404 | 404 | 404 |

Agents reach channel files only through the knowledge service's search. An
archived channel's files are read-only for everyone. A member may delete a
folder only when it uploaded every entry in it.

Naming a blob in `PUT` requires the caller to have uploaded that blob to the
community, so a file entry cannot share a blob its author could not read. A
live channel file grants its channel's active members (except agents) read
access to the blob through `GET /media/<sha256>.<ext>`.

## HTTP routes (community host)

NIP-98 (kind 27235) signed, admitted like the other relay HTTP routes (NIP-FI,
API rate limit, replay guard, relay membership and ban). `PUT`, `POST` and
`PATCH` bodies must be covered by the `payload` tag.

| Route | Body / query | Answer |
| --- | --- | --- |
| `GET /api/channels/{channel_id}/files` | `prefix` (default `/`), `cursor`, `limit` 1..500 (default 100) | `{ files: [Entry], next_cursor }` |
| `PUT /api/channels/{channel_id}/files` | `{ path, sha256, size?, mime?, name? }` | 201 `Entry` |
| `POST /api/channels/{channel_id}/folders` | `{ path }` | 201 `Entry` (`folder: true`) |
| `POST /api/channels/{channel_id}/files/move` | `{ from, to }` | 200 `{ moved: n }` |
| `DELETE /api/channels/{channel_id}/files` | `?path=` | 200 `{ deleted: n }` |
| `GET /api/channels/{channel_id}/files/download` | `?path=` | 302 to the blob's media URL |
| `GET /api/channels/{channel_id}/file-settings` | | `{ files_write, knowledge }` |
| `PATCH /api/channels/{channel_id}/file-settings` | `{ files_write?, knowledge? }` | 200 `{ files_write, knowledge }` |

- Listing: live entries at and below `prefix` (a prefix names a folder or a
  file, not a partial segment), ordered by path byte for byte. Pass
  `next_cursor` as `cursor` for the next page; it is `null` on the last page.
- `PUT`: the blob's size and MIME type come from the media store. A `size`
  that differs is refused; the request's `mime` is used only when the store
  could not sniff a type (`application/octet-stream`). `name` defaults to the
  last path segment.
- Move: `from` may be a file or a folder; children move with it. `to` must not
  lie inside `from`. Counts are entries (files and explicit folders); one move
  or delete handles at most 10,000 entries.
- Download: the 302 goes to the community's `/media/<sha256>.<ext>`; reading
  it needs the usual Blossom `t=get` authorization.

Errors use the relay envelope `{"error": "<code>"}`:

| Status | `error` | When |
| --- | --- | --- |
| 400 | message | malformed JSON or query, `limit` out of range, unknown `files_write` |
| 403 | `forbidden` | the role does not allow it, or the channel is archived |
| 404 | `not_found` | no such channel or entry, a DM, or the caller is not an active member |
| 409 | `path_exists` | a live entry occupies the path, a file occupies a needed folder, or a file would cover existing entries |
| 413 | `too_large` (+ `max_file_mib`) | the blob exceeds the per-file limit |
| 422 | `invalid_path` | a path breaks the rules above, or a move into itself |
| 422 | `invalid_blob` | unknown blob, malformed `sha256`, or the caller did not upload it |
| 422 | `size_mismatch` | `size` differs from the stored blob |
| 422 | `too_many_entries` | a move or delete over 10,000 entries |
| 507 | `quota_exceeded` (+ `max_channel_files_gib`) | the channel's live files would exceed the per-channel limit |

Limits: `COLMENIS_CHANNEL_FILES_MAX_FILE_MIB` (default 50) and
`COLMENIS_CHANNEL_FILES_MAX_CHANNEL_GIB` (default 2).

## Live updates (kind 30624)

Each changed entry is announced with a relay-signed, addressable kind 30624
event (`KIND_CHANNEL_FILE`). The events are **live only**: they are not
stored, and a client reloads the listing over HTTP after reconnecting. They
reach only the channel's active members, also in open channels. Clients
subscribe with `{"kinds": [30624], "#h": ["<channel_id>"]}`.

| Tag | Value |
| --- | --- |
| `h` | channel id |
| `d` | `<channel_id>:<path>` |
| `x` | sha256 (files) |
| `m` | MIME type (files) |
| `size` | bytes |
| `state` | index state |
| `folder` | `true` on a folder |
| `deleted` | `true` on a tombstone (deleted, moved away) |

The content is the entry's JSON. A move announces a tombstone for each old
path and an entry for each new one. Clients cannot publish kind 30624.

## Operator routes (knowledge service)

Deployment operator NIP-98 auth, like the other `/operator/*` routes. Errors
carry a stable `code`.

### `GET /operator/channel-files/changes?after=<cursor>&limit=`

The change feed, across communities, oldest first. `after` defaults to the
start; `limit` is 1..1000 (default 1000). Answer:

```json
{
  "changes": [
    { "seq": 42, "community_id": "…", "channel_id": "…", "op": "upsert",
      "path": "/docs/a.pdf", "sha256": "…", "mime": "application/pdf", "size": 1234 }
  ],
  "next_cursor": "42"
}
```

`next_cursor` equals `after` when nothing is new. Rows are recorded only for
channels with knowledge on, and only for files (folders are not indexed):

| `op` | Recorded when | Fields |
| --- | --- | --- |
| `upsert` | a file is put, or knowledge is turned on or a knowledge channel restored (one per live file, right after `knowledge_on`) | `path`, `sha256`, `mime`, `size` |
| `move` | a file moves (also each file of a moved folder) | `path` (new), `from` (old), blob fields |
| `delete` | a file is deleted (also each file of a deleted folder) | `path`, blob fields |
| `knowledge_on` | knowledge turned on, or a knowledge channel restored from archive | — |
| `knowledge_off` | knowledge turned off | — |
| `channel_archived` | a knowledge channel is archived (also by TTL) | — |
| `channel_deleted` | a knowledge channel is deleted | — |

`seq` is assigned in commit order, so a reader that resumes after the last
`seq` it processed misses nothing. The feed is not pruned yet.

### `POST /operator/channel-files/state`

`{ channel_id, path, sha256, state, reason? }`, `state` one of `pending`,
`indexing`, `indexed`, `failed`, `too_large`, `unsupported`; `reason` is cut to
1,024 bytes. Answers `{"updated": true}` and announces the entry, or
`{"updated": false}` when the file is gone, its blob is no longer `sha256`,
or the channel's knowledge is off. Errors: `invalid_request`,
`channel_not_found`, `not_operator`.

### `GET /operator/channel-members?channel_id=`

```json
{ "channel_id": "…", "community_id": "…", "name": "clientes-clave",
  "channel_type": "stream", "linked": true, "community_knowledge": false,
  "files_write": "members", "knowledge": true, "archived": false,
  "members": [ { "pubkey": "<hex>", "role": "owner" } ] }
```

Active members with their channel roles (`owner`, `admin`, `member`, `guest`,
`bot`; agents are members by pubkey), at most 10,000. `channel_type` is the
stored type (`stream`, `forum`, `dm`, `workflow`, `system`), except that a DM
with more than two members is `group_dm`; DMs are answered too. `linked` and
`community_knowledge` are the linked-channel mark
([operator-linked-channels.md](operator-linked-channels.md)). Errors:
`invalid_request`, `channel_not_found`, `not_operator`.

## Lifecycle

- **Channel archived** (by command or TTL): files become read-only; the feed
  records `channel_archived` when knowledge is on. Restoring records
  `knowledge_on` and the files again.
- **Channel deleted**: every live entry becomes a tombstone (`deleted_by` is
  empty); the feed records `channel_deleted` when knowledge is on. Blobs follow
  media retention.
- **Community deleted**: `channel_files`, `channel_file_settings` and
  `channel_file_changes` are community-scoped tables; the deletion fence stops
  writes and the purge removes their rows.

## Storage

Tables (migration `0113_channel_files.sql`): `channel_files` (entries and
tombstones, audit columns `created_*`, `updated_*`, `deleted_*` holding
pubkeys), `channel_file_settings`, and `channel_file_changes` (the feed).
Writes to one channel's tree are serialized by a transaction advisory lock;
feed inserts take a global advisory lock last in their transaction so `seq`
follows commit order.
