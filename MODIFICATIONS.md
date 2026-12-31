# Modifications

This repository is the aiGentis fork of Block's `buzz` (Apache-2.0,
"Copyright 2026 Block, Inc."). `LICENSE` and the upstream copyright headers are
unchanged; `NOTICE` carries the attribution. Apache-2.0 §4(b): files changed by
aiGentis are covered by this notice and by the git history of this repository.

Modified by aiGentis - Gentis Global Services, 2026. Main changes:

- Renamed to Colmenis (#15): crates `buzz-*` are `colmenis-*` (the relay reports
  itself as "Colmenis Relay"), binaries, images, environment variables
  (`COLMENIS_*`; the old `BUZZ_*` names were read during the transition and
  no longer are)
  and documentation. Nostr wire tags (`buzz-channel` and similar) and database
  names are kept so existing data and clients keep working.
- Removed the legacy `desktop/` and `mobile/` clients; the Colmenis clients live in
  `cl-agents-desktop` and `cl-agents-mobile`.
- Relay: operator member activity and channel member removal routes (#14).
- Relay: community guests and operator roster routes (COL-311): the
  `relay_members` role `guest` (a key that reads and writes only the channels
  it is an explicit member of), `POST /operator/members/upsert` and
  `/operator/members/remove`, `previous_owner_role` on
  `/operator/communities/transfer`, the `x-colmenis-actor` header, and the
  `created_by`/`updated_by` columns on `relay_members` (migration 0112). See
  `docs/operator-community-guests.md`.
- Relay: community guests read only their channel peers' global events and
  never the member list; `POST /operator/channel-members/upsert`; community
  admins remove and change guests (kinds 9031/9032); `exempt_owner_quota` for
  organization steward keys (COL-311).
- Relay: community guests read only their own public memberships;
  `/.well-known/nostr.json` answers names only with `COLMENIS_NIP05_PUBLIC=true`;
  `COLMENIS_REQUIRE_OPERATOR_ACTOR` makes `x-colmenis-actor` required on
  `/operator/channel-members/remove` (COL-311).
- Relay: channel files (migration 0113): a file tree per channel over the
  media store, `/api/channels/{channel_id}/files|folders|file-settings`,
  per-channel `files_write` and `knowledge` settings, live kind 30624 events
  to channel members, and the operator change feed, index-state and
  channel-member routes for a knowledge service. See `docs/channel-files.md`.
- Relay: channel creation by agents (COL-450, migration 0114): the
  per-community setting `agent_channel_creation` (`draft`, the default, or
  `direct`); with `draft` the relay refuses a kind:9007 signed by an agent key
  with `restricted: agent_channel_creation: ...`, and
  `POST`/`GET /operator/communities/agent-channel-creation` set and read it.
  See `docs/operator-agent-channel-creation.md`.
- Agents propose channels as drafts (COL-450): `colmenis channels create`
  takes `--member`/`--agent` and, when the relay refuses an agent's channel,
  submits `submit-channel-draft` through the agent boundary (which sets who
  asked from the turn and signs it); `colmenis agents draft-status` reports
  `channel_exists` and `channel_id` for channel drafts; the base prompt tells
  agents not to claim a channel exists before that.
- Agent (ACP): platform-managed agents (COL-451): optional settings
  `COLMENIS_ACP_ALLOWLIST_IN_DMS`, `COLMENIS_ACP_HOME_CHANNELS`,
  `COLMENIS_ACP_REFUSAL_MESSAGE` and `COLMENIS_ACP_FIXED_REPLY` let the agent
  runtime run an agent that serves its allowlist in DMs, handles only its home
  channels, refuses everyone else once per conversation without a model turn,
  and answers with a fixed text while no model may run
  (`crates/colmenis-acp/src/platform_agent.rs`). The base prompt points
  community owners and administrators to Nizz for agent design.
- CLI: `colmenis agents models [--purpose] [--locale]` lists the models the
  agent's community offers (the runtime's `get-agent-model-catalog`, which the
  agent boundary signs like `get-agent-draft`); the base prompt tells agents to
  recommend a draft's `--model`/`--reasoning-effort` only from it, and the CLI
  explains the runtime's `model_not_offered` / `effort_unsupported` refusals.
- Relay: `POST /operator/channels/ensure` (COL-451): BuilderLab keeps a named
  open channel for a community (the platform agent's `bienvenida`), owned by the
  organization steward key, and puts members in it; agent members join with the
  channel role `bot` and the steward key as their recorded owner.
- Relay: linked channels (COL-517, migration 0115): `POST
  /operator/channels/linked` marks a channel as linked (operator only,
  `x-colmenis-actor`, audited); its kind:39000 then carries `["linked"]` or
  `["linked", "community_knowledge"]`, which client kind:9002 edits cannot set
  or clear. `GET /operator/channel-members` also returns `name`,
  `channel_type`, `linked` and `community_knowledge`, and answers for DMs. See
  `docs/operator-linked-channels.md`.
- Agent (ACP): the planned replacement of the relay connection before its
  assertion expires is logged as such, not as a reconnect.
- Agent runtime pieces (`sprig`, agent boundary, ACP):
  - a `sprig-claude` image target with Claude Code (#4);
  - an agent presents its federated identity from its grant (#5);
  - agent credentials stay out of the container its model uses (#7, #9);
  - isolated agents can search their knowledge bases (#10, #12) and use the
    gateway's MCP servers (#13);
  - members of chosen channels can instruct an agent (#11);
  - output and platform fixes (#6, #8).
  - the ACP relay client reconnects forever with capped exponential backoff
    and full jitter instead of giving up after a fixed number of attempts.
- Agent harness truthfulness: failed turns post a short Spanish notice by failure
  class (model unavailable, credentials, budget, rate limit, timeout, other) and
  keep the provider error in the logs; agent and project-channel drafts report
  `"status": "pending_owner_approval"`; `channels add-member` help shows the
  name lookup; the shared base prompt adds rules for user-facing messages.
- CI publishes the relay and push gateway images to Amazon ECR (#1, #3).
- Push gateway: the fixed APNs alert is localized on the device with a `loc-key`
  ("New activity in Colmenis", Spanish in the app's `es.lproj`) instead of the
  English body "Reconnect to your relay now" (localization ADR, COL-498).
- Rust CI (`.github/workflows/ci.yml`, Linux only) replaces the upstream CI removed with the
  legacy clients: lanes are selected per change by `scripts/ci_changes.py`, and `CI required`
  is the single required check.

The complete list of changes is the commit history after the fork point
(`git log --author` of the aiGentis contributors, or the pull requests of
`aigentis-global-services/cl-agents-core`).
