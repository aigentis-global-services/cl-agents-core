-- ── Channel file changes ──────────────────────────────────────────────────────
-- Colmenis addition: the change feed `GET /operator/channel-files/changes`
-- serves to the knowledge service. Rows are written in the transaction of the
-- change, only for channels with knowledge on, plus the knowledge switches and
-- the archive or deletion of such a channel. Every writer takes one global
-- advisory lock before inserting, so `seq` grows in commit order and a reader
-- that resumes after a `seq` misses nothing.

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
