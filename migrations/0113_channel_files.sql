-- Colmenis addition: channel files (channel knowledge ADR, D83, D84, D90); see
-- schema/tables/public/channel_files.sql, channel_file_settings.sql and
-- channel_file_changes.sql.
--
-- Expand only: three new, empty tenant tables. The relay deployed before this
-- migration ignores them; its deletion catalog check reports them as unknown
-- until this release is deployed (docs/database.md, "What breaks the old
-- relay"). Their writers use community admission; no trigger, function or
-- foreign key.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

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

CREATE TABLE channel_file_settings (
    community_id UUID NOT NULL,
    channel_id   UUID NOT NULL,
    files_write  TEXT NOT NULL DEFAULT 'members' CHECK (files_write IN ('members', 'admins')),
    knowledge    BOOLEAN NOT NULL DEFAULT false,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by   BYTEA NOT NULL CHECK (length(created_by) = 32),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by   BYTEA NOT NULL CHECK (length(updated_by) = 32),
    PRIMARY KEY (community_id, channel_id)
);

CREATE TABLE channel_file_changes (
    community_id UUID NOT NULL,
    seq          BIGINT GENERATED ALWAYS AS IDENTITY,
    channel_id   UUID NOT NULL,
    op           TEXT NOT NULL CHECK (op IN ('upsert', 'delete', 'move', 'knowledge_on',
        'knowledge_off', 'channel_archived', 'channel_deleted')),
    path         TEXT,
    from_path    TEXT,
    sha256       TEXT,
    mime         TEXT,
    size         BIGINT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (community_id, seq)
);
CREATE INDEX channel_file_changes_feed ON channel_file_changes (seq);
