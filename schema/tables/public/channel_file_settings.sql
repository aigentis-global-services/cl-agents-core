-- ── Channel file settings ─────────────────────────────────────────────────────
-- Colmenis addition: per-channel file settings (channel knowledge ADR, D84 and
-- D88). A channel without a row has the defaults: members write, knowledge off.
-- Audit fields (D62) hold the Nostr pubkey of the owner or admin who changed it.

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
