# Community guests and operator roster routes

Colmenis addition (not part of upstream `block/buzz`). An identity service
(BuilderLab in Colmenis) keeps each community's relay roster (`relay_members`)
in step with its own community membership, and can admit people as
**community guests**: keys that see and use only the channels they were
explicitly added to.

## Two kinds of "guest"

| Name | Stored in | Meaning |
|---|---|---|
| **Community guest** | `relay_members.role = 'guest'` | A restricted community member. Reads and writes only channels where it is an explicit channel member. New in migration 0112. |
| **Channel guest** | `channel_members.role = 'guest'`, `channels.join_role = 'guest'` | A read-only role inside one channel (announce channels, `restricted` in kind:39000). Unchanged. |

The two are independent. A community guest added to a channel gets the channel
role the adder chooses, `member` by default, and posts with it. A community
guest added as a channel guest can only read that channel. In code the
community role is always called "community guest" (`is_community_guest`,
`colmenis_db::community_roster`).

## What a community guest can do

| Action | Community guest | Admin or member |
|---|---|---|
| Admission (AUTH, NIP-98, NIP-FI) | Admitted: the roster row is a membership | Admitted |
| REQ, COUNT, `/query`, search, thread windows, workflow run lists | Only channels it is an active member of. No open-channel half, no listed or unlisted open channels, no open system channels | Member channels plus listed open channels |
| Channel discovery (kind:39000-39003 of other channels) | None: those events are channel-scoped | Open channels |
| Post, react, edit in a channel | Where it is a member, with its channel role | Where it is a member, and open channels with `join_role = member` |
| Create a channel (kind:9007) | Refused | Allowed |
| Join an open channel by itself (kind:9021, or kind:9000 self-add) | Refused | Allowed |
| Default channels (`auto_join`) | Never auto-joined | Auto-joined on roster add |
| Open a DM (kind:41010) or add people to a DM (kind:41011) | Refused | Allowed |
| Take part in a DM someone else opens with it | Allowed: it is then a DM member | Allowed |
| Join a huddle | In channels it is a member of; in a private ephemeral huddle whose parent it is a member of | Also open channels |
| Workflow actions posting to a channel | Only channels it is a member of | Also open channels |
| Admit its agents through owner delegation (NIP-OA, agent assertion `nostr_owner_pubkey`) | Refused: its agents need their own roster row | Allowed |
| Read community-global events (profiles, kind:8000/8001, the NIP-43 list kind:13534) | Allowed (see open items) | Allowed |

The relay always enforces the role on a row that holds it. The
`COLMENIS_COMMUNITY_GUESTS` setting (default `false`) only controls whether
`/operator/members/upsert` may grant it.

## Operator routes

All routes are signed with NIP-98 by a key in `RELAY_OPERATOR_PUBKEYS`, with
the same origin binding and replay protection as `POST /operator/communities`.
Errors are JSON `{"error", "code"}`.

### `x-colmenis-actor`

The Keycloak subject (a UUID) of the person or service account the caller acts
for. Exactly one value. Required on `/operator/members/upsert` and
`/operator/members/remove` (`400 actor_required`, `400 invalid_actor`);
optional on `/operator/communities/transfer`. The relay stores it in
`relay_members.created_by`/`updated_by` and in the community audit chain
(`audit_log.detail.actor`); `audit_log.actor_pubkey` is the operator key that
signed the request. A request body never sets it.

### `POST /operator/members/upsert`

Body (unknown fields refused): `{"community_host", "pubkey": "<64 hex>",
"role": "admin" | "member" | "guest"}`.

Response: `{"status": "created" | "updated" | "unchanged", "community_host",
"pubkey", "role", "previous_role"?}`. Idempotent: the same role again is
`unchanged` and writes nothing.

- A new admin or member gets the default-channel work kind:9030 records; a
  guest never does, and a key that becomes a guest drops pending work.
- Every change commits a new NIP-43 list (kind:13534) and, for a new key, a
  kind:8000 announcement.
- A change that leaves the key a guest closes its live sessions (and its
  agents') on that community, so it reconnects with guest access. Other
  changes refresh its cached access on every pod.
- Errors: `403 not_operator`, `400 invalid_request`, `400 actor_required`,
  `400 invalid_actor`, `403 community_guests_disabled`,
  `404 community_not_found` (unknown, archived, deleted or being deleted),
  `403 community_not_served`, `409 owner_role` (the owner changes only through
  transfer), `503 propagation_pending` (written; retry to close sessions).

### `POST /operator/members/remove`

Body: `{"community_host", "pubkey": "<64 hex>"}`.

Response: `{"status": "removed" | "not_member"}`. Removes the roster row, the
key's join-policy acceptances and the roster rows of agents it owns (as
kind:9031 does), publishes kind:8001 and the new kind:13534, and closes the
key's and its agents' live sessions on that community. A repeated request
closes any session left open again, so a retry after `503
propagation_pending` converges. Channel memberships are kept, as with
kind:9031; they give no access without the roster row.

Errors: as upsert, without `community_guests_disabled`; `409 owner_role` for
the owner.

### `POST /operator/communities/transfer` (extended)

Body: `{"community_id", "new_owner_pubkey", "expected_owner_pubkey",
"previous_owner_role"?: "member" | "admin"}`. Without `previous_owner_role` the
former owner becomes `member`, as before. Colmenis moves every community to its
organization's steward key with `"previous_owner_role": "admin"`.

## Audit columns (`relay_members`)

| Column | Rule |
|---|---|
| `created_at`, `updated_at` | Existing; set by every writer |
| `created_by` | Keycloak subject that added the row through an operator route or transfer. `NULL` for Nostr-signed adds (kind:9030, invites, startup owner) and rows older than migration 0112 |
| `updated_by` | Keycloak subject of the last operator change. Set to `NULL` by a Nostr-signed role change, so it never names an actor for a change it did not make |

`relay_members` keeps physical deletion. Every reader treats a row as a
membership (about 80 queries), and an older relay would read a logically
deleted row as a member after a rollback, so a removed member is recorded in
the community audit chain (`action = member_removed`,
`detail.scope = community`) instead of a `deleted_at` column. Channel
memberships already use logical deletion (`channel_members.removed_at`,
`removed_by`). Rows are not backfilled (docs/database.md Rule 3).

## Rollout and rollback

1. Deploy the release with migration 0112 (expand: the wider role check and two
   nullable columns; an older relay ignores both).
2. Grant guests only after every relay pod runs this release, then set
   `COLMENIS_COMMUNITY_GUESTS=true`.
3. Before rolling back past this release, remove every guest
   (`SELECT community_id, pubkey FROM relay_members WHERE role = 'guest'`): an
   older relay reads a guest as a plain member.

The identity service must upsert a guest's roster row before it issues the
guest a NIP-FI assertion: on a relay that admits keys without a roster row, a
key with no row has no guest restriction.
