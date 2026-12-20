-- Colmenis addition: community guests and actor columns on relay_members.
--
-- Expand only. The role check gains 'guest' (a restricted community member,
-- see docs/operator-community-guests.md); no existing row changes, and the
-- wider check is validated without blocking writes. created_by and updated_by
-- hold the Keycloak subject (UUID) of whoever made an operator roster change;
-- they are
-- nullable because Nostr-signed roster changes have no Keycloak subject and
-- existing rows are not backfilled (docs/database.md Rule 3).
--
-- An older relay never writes 'guest' and ignores the new columns. It reads a
-- 'guest' row as a plain member, so remove every guest before rolling back
-- past the release that introduced them.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE relay_members DROP CONSTRAINT relay_members_role_check;
ALTER TABLE relay_members
    ADD CONSTRAINT relay_members_role_check
    CHECK (role IN ('owner', 'admin', 'member', 'guest')) NOT VALID;
ALTER TABLE relay_members VALIDATE CONSTRAINT relay_members_role_check;

ALTER TABLE relay_members ADD COLUMN created_by UUID;
ALTER TABLE relay_members ADD COLUMN updated_by UUID;
