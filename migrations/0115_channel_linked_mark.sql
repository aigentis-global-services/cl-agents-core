-- Colmenis addition: the linked-channel mark (linked channels ADR D130, D136;
-- COL-517). BuilderLab sets it through POST /operator/channels/linked, and the
-- relay publishes it on the channel's kind:39000 as ["linked"] or
-- ["linked", "community_knowledge"].
--
-- Expand only, and the tenant model is unchanged: two columns on the existing
-- per-channel settings table, keyed by (community_id, channel_id) like every
-- other row there. channels.community_id stays immutable, no table, key or
-- index is added, and nothing reads across communities. The constant defaults
-- give every existing row "not linked" without a table rewrite.
--
-- An older relay never reads the columns, and its settings upsert names only
-- files_write and knowledge, so it keeps the mark as it is; it publishes
-- kind:39000 without the tag until this release is deployed.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channel_file_settings
    ADD COLUMN linked BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE channel_file_settings
    ADD COLUMN linked_community_knowledge BOOLEAN NOT NULL DEFAULT false;
