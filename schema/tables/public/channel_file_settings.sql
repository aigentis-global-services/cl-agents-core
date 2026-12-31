-- ── Channel file settings ─────────────────────────────────────────────────────
-- Colmenis addition: per-channel file settings (channel knowledge ADR, D84 and
-- D88). A channel without a row has the defaults: members write, knowledge off,
-- not linked.
-- Audit fields (D62) hold the Nostr pubkey of the owner or admin who changed it.

CREATE TABLE channel_file_settings (
    community_id UUID NOT NULL,
    channel_id   UUID NOT NULL,
    files_write  TEXT NOT NULL DEFAULT 'members' CHECK (files_write IN ('members', 'admins')),
    knowledge    BOOLEAN NOT NULL DEFAULT false,
    -- Colmenis addition (migration 0115, COL-517): the linked-channel mark
    -- BuilderLab sets; published on kind:39000 as ["linked"] or
    -- ["linked", "community_knowledge"].
    linked       BOOLEAN NOT NULL DEFAULT false,
    linked_community_knowledge BOOLEAN NOT NULL DEFAULT false,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by   BYTEA NOT NULL CHECK (length(created_by) = 32),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_by   BYTEA NOT NULL CHECK (length(updated_by) = 32),
    PRIMARY KEY (community_id, channel_id)
);
