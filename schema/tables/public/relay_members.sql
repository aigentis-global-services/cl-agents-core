-- ── Relay members (NIP-43) ────────────────────────────────────────────────────
-- Conformance: membership gate, community-scoped. pubkey stored as hex TEXT
-- (unchanged wire form). PK (community_id, pubkey).
-- Role 'guest' is a community guest (Colmenis, migration 0112): it reads and
-- writes only channels it is an explicit member of. It is unrelated to the
-- channel role 'guest' in channel_members (read-only, announce channels).
-- created_by/updated_by: Keycloak subject of the operator actor, NULL for
-- Nostr-signed changes and rows older than migration 0112.

CREATE TABLE relay_members (
    community_id UUID NOT NULL,
    pubkey      TEXT NOT NULL,
    role        TEXT NOT NULL CHECK (role IN ('owner', 'admin', 'member', 'guest')),
    added_by    TEXT,
    auto_join_pending UUID,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_by  UUID,
    updated_by  UUID,
    PRIMARY KEY (community_id, pubkey)
);

CREATE INDEX idx_relay_members_role ON relay_members (community_id, role);
