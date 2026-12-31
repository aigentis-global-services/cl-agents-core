# Linked channels

Colmenis addition (not part of upstream `block/buzz`). A linked channel is an
ordinary channel of its **host** community in which people of another
community or organization take part. The relay data model does not change:
the channel stays in the host community (`channels.community_id` is
immutable), and nothing reads across communities. The partner people are
[community guests](operator-community-guests.md) of the host, granted the
linked channel with `/operator/members/upsert` (`role: guest`) and
`/operator/channel-members/upsert`, so they see only the channels they are
granted and cannot admit agents through owner delegation. The control plane
(BuilderLab) keeps the link record, the approvals and the guest rows.

The relay's part is a **mark** on the channel, so clients and the agent
harness know the channel is linked.

## The mark

Each channel has `linked` and `linked_community_knowledge`
(`channel_file_settings`, migration 0115; a channel without a row is not
linked). While `linked` is set, the channel's relay-signed kind:39000 carries:

| Mark | Tag on kind:39000 |
|---|---|
| linked | `["linked"]` |
| linked, community knowledge allowed | `["linked", "community_knowledge"]` |
| not linked | none |

`community_knowledge` means the host allows its community knowledge bases in
the channel; it has no effect without `linked`.

Only operators set or clear the mark. A client kind:9002 edit cannot: a
kind:9002 whose only tag is `linked` is refused as having no metadata tag,
and a `linked` tag next to a real change is ignored. The kind:39000 that any
edit republishes carries the stored mark.

## Operator routes

Operator NIP-98 auth and replay protection, as the other `/operator/*`
routes. Errors are `{"error", "code"}`.

| Route | Body / query | Reply |
|---|---|---|
| `POST /operator/channels/linked` | Header `x-colmenis-actor` (the Keycloak subject, required). `{"community_host", "channel_id": "<uuid>", "linked": bool, "community_knowledge"?: bool}`, unknown fields refused; `community_knowledge` defaults to `false` and is ignored with `linked: false` | `{"status": "updated" \| "unchanged", "community_host", "channel_id", "linked", "community_knowledge"}` |
| `GET /operator/channel-members?channel_id=` | | Also `name`, `channel_type` (`stream`, `forum`, `dm`, `group_dm` for a DM with more than two members, or another stored type), `linked` and `community_knowledge`; see [channel-files.md](channel-files.md) |

The POST is idempotent. A change republishes the channel's kind:39000 and is
recorded in the community audit chain as `channel_updated` with `object_id` =
the channel id and `detail` `{"scope": "channel", "channel_id", "setting":
"linked", "linked", "community_knowledge", "previous_linked",
"previous_community_knowledge", "actor"}`; `actor_pubkey` is the signing
operator key. An `unchanged` request republishes kind:39000 when the live
event does not carry the stored mark, so a retry after
`propagation_pending` converges.

Codes: `not_operator` (403), `actor_required` / `invalid_actor` /
`invalid_request` (400), `community_not_found` (404: unknown, archived,
deleted or being deleted), `community_not_served` (403, single-community
mode), `channel_not_found` (404: no live channel with that id in the
community), `channel_refused` (409: a DM or group DM, or an archived channel
with `linked: true`; an archived channel can be unmarked),
`propagation_pending` (503: the mark is stored but kind:39000 was not
republished; retry).

## Rollout

Migration 0115 only adds two columns with constant defaults. A relay older
than this release ignores them, keeps them when it writes the file settings,
and publishes kind:39000 without the tag.
