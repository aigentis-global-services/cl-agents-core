-- Colmenis addition: who may create channels with an agent key (COL-450).
--
-- Expand only. agent_channel_creation is 'draft' (agents propose channels as
-- drafts that the person who asked creates) or 'direct' (agents create
-- channels as any member does). The constant default gives every existing
-- community 'draft' without a table rewrite, and the check is validated
-- without blocking writes. See docs/operator-agent-channel-creation.md.
--
-- An older relay never reads or writes the column, so it keeps letting agents
-- create channels; rolling back past this release lifts the restriction.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE communities
    ADD COLUMN agent_channel_creation TEXT NOT NULL DEFAULT 'draft';
ALTER TABLE communities
    ADD CONSTRAINT communities_agent_channel_creation_check
    CHECK (agent_channel_creation IN ('draft', 'direct')) NOT VALID;
ALTER TABLE communities VALIDATE CONSTRAINT communities_agent_channel_creation_check;
