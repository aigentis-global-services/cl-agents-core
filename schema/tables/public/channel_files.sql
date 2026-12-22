-- ── Channel files ─────────────────────────────────────────────────────────────
-- Colmenis addition: each channel's file tree (channel knowledge ADR, D83). One
-- row per entry version of a path: a file (a media blob named by `sha256`) or
-- an explicit folder (`folder`, no blob). Rename, move and delete set
-- `deleted_at`/`deleted_by` and, for a rename or move, insert the entry at its
-- new path; at most one live row per (community, channel, path). Paths are
-- NFC, absolute and compared byte for byte. Audit fields (D62) hold Nostr
-- pubkeys; `deleted_by` is NULL when the channel's deletion tombstoned the
-- entry. Writers use community admission and a per-channel advisory lock
-- (crates/colmenis-db/src/store/channel_files.rs).

CREATE TABLE channel_files (
    community_id UUID NOT NULL,
    id           UUID NOT NULL DEFAULT gen_random_uuid(),
    channel_id   UUID NOT NULL,
    path         TEXT NOT NULL,
    name         TEXT NOT NULL,
    folder       BOOLEAN NOT NULL DEFAULT false,
    sha256       TEXT CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    size         BIGINT NOT NULL DEFAULT 0 CHECK (size >= 0),
    mime         TEXT,
    uploaded_by  BYTEA NOT NULL CHECK (length(uploaded_by) = 32),
    index_state  TEXT NOT NULL DEFAULT 'off' CHECK (index_state IN
        ('off', 'pending', 'indexing', 'indexed', 'failed', 'too_large', 'unsupported')),
    index_reason TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by   BYTEA NOT NULL CHECK (length(created_by) = 32),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by   BYTEA NOT NULL CHECK (length(updated_by) = 32),
    deleted_at   TIMESTAMPTZ,
    deleted_by   BYTEA CHECK (length(deleted_by) = 32),
    PRIMARY KEY (community_id, id)
);
CREATE UNIQUE INDEX channel_files_live_path ON channel_files (community_id, channel_id, path)
    WHERE deleted_at IS NULL;
CREATE INDEX channel_files_live_blob ON channel_files (community_id, sha256)
    WHERE deleted_at IS NULL;
