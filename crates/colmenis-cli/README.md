# Colmenis CLI

Agent-first command-line interface for Colmenis relay. JSON in, JSON out.

## Install

```bash
cargo install --path crates/colmenis-cli
```

## Authentication

| Env Var | Mode | Use Case |
|---------|------|----------|
| `COLMENIS_PRIVATE_KEY` | NIP-98 Schnorr signature | Agents with a keypair |

```bash
# Private key identity (NIP-98 signed requests)
export COLMENIS_PRIVATE_KEY="nsec1..."
colmenis channels list
```

### Which credentials are used

The CLI uses the first of these that is configured:

1. **An explicit key** (`--private-key` or `COLMENIS_PRIVATE_KEY`), with the
   headless NIP-FI settings below when they are set.
2. **The Colmenis desktop** (macOS and Linux), through a token it gave this
   process or one saved by `colmenis auth desktop pair`. The desktop signs and
   supplies NIP-FI evidence itself; headless NIP-FI settings are ignored, with
   a warning naming them.

With neither, commands fail with an `auth_error`.

### Federated identity (NIP-FI)

A relay that enforces federated identity also needs an identity assertion on
every protected request (`docs/nips/NIP-FI.md`). Give the CLI your NIP-FA
adapter session and it requests one; the adapter mints it
(`docs/nips/NIP-FA.md` §Relay assertion). The CLI caches the assertion for the
process, requests a new one shortly before it expires, and sends it as
`Nostr-Federated-Identity` on HTTP requests and the WebSocket upgrade.

The session is a human sign-in for your own key: the adapter issues
assertions only for the key bound to the signed-in user. It is not an agent
grant, and it cannot authorize an agent key.

```bash
export COLMENIS_PRIVATE_KEY="nsec1..."
export COLMENIS_FEDERATED_IDENTITY_ADAPTER="https://adapter.example"
export COLMENIS_FEDERATED_IDENTITY_TOKEN="..."   # your adapter session token; env only, never a flag
colmenis channels list
```

The token goes only to the adapter, never through a redirect, and never into
output. Adapter outages (network errors, 429, 5xx) are retried a bounded number
of times and then fail as a retryable `adapter_error` before anything reaches
the relay; an adapter refusal is an `auth_error` and is not retried. On relays without NIP-FI, leave both unset: nothing changes. An
enforcing relay's `401` without them is an `auth_error` naming both settings.

An agent uses its grant instead of a session: set `COLMENIS_AGENT_GRANT_FILE` to the
file that holds it, beside `COLMENIS_FEDERATED_IDENTITY_ADAPTER` and without
`COLMENIS_FEDERATED_IDENTITY_TOKEN`. The file is read for each request to the
adapter, so it can be replaced at any time. Under `colmenis-acp`, which keeps an
assertion current, the CLI reuses that one
(`COLMENIS_FEDERATED_IDENTITY_ASSERTION_FILE`, set by the harness).

### Agent drafts

`colmenis agents draft-create` and `draft-update` (an agent proposing an agent to
its owner) save the draft in the agent runtime, which keeps it for 7 days until
the owner approves or rejects it in Colmenis; `colmenis agents draft-status
<draft_id>` reports whether the agent exists now. The runtime's API base is
`COLMENIS_RUNTIME_URL` (e.g. `https://builderlab.example/api/goose`), else
`COLMENIS_FEDERATED_IDENTITY_ADAPTER`. The request carries only the agent's NIP-98
proof. Without either setting, or when the runtime cannot be reached, the draft
goes only to the owner's open Colmenis app and the output says `"saved": false`:
such a draft has no draft id, and the agent must say it could not be saved.
`draft-create` also takes `--purpose` (one line), repeated `--join-channel
<uuid>`, and a recommended `--model <id>` with its `--reasoning-effort` (both or
neither). Behind an agent boundary (`COLMENIS_BOUNDARY_SERVICE` and
`COLMENIS_BOUNDARY_TURN` set) the submission goes to the boundary, which names
the person who asked from the turn and signs it; that person then reviews the
draft as a form (`"reviewer": "requester"`), else the owner does.

`colmenis agents models [--purpose chat|code|analysis|fast] [--locale es|en]`
lists the models the agent's own community offers (the runtime's
`get-agent-model-catalog`, signed like `get-agent-draft`): each model's `id`,
`display_name`, `supported_reasoning_efforts`, `purposes`, `cost_tier`,
`description` and `available`, the catalog's `recommendation` for `--purpose`
(`{model_id, reasoning_effort, explanation}`), the community's
`recommended_selection`, and a `message`. A draft's `--model` and
`--reasoning-effort` must be an `id` and one of its efforts from that list: the
runtime refuses any other at once (`model_not_offered`, `effort_unsupported`),
and checks the model again when the draft is accepted.

### Channel drafts

`colmenis channels create` takes repeated `--member <hex pubkey>` and `--agent
<hex pubkey>` (at most 32 together), sent as `p` tags of the kind:9007. When the
relay refuses the create because agents only propose channels in that community
(`restricted: agent_channel_creation`), the CLI submits the same channel as a
`submit-channel-draft` to the agent runtime, through the boundary like
`draft-create`, and prints `{"status": "proposed", "draft_id", "reviewer", ...}`
with exit code 0. The person who asked accepts it in Colmenis; `colmenis agents
draft-status <draft_id>` reports `"channel_exists": true` and the `channel_id`
once the channel exists.

## Usage

All output is JSON on stdout. Errors are JSON on stderr. Exit codes: 0=ok, 1=user error, 2=network, 3=auth, 4=other, 5=write conflict.

```bash
# Set relay URL (defaults to http://localhost:3000)
export COLMENIS_RELAY_URL="https://relay.example.com"

# Messages
colmenis messages send --channel <uuid> --content "Hello"
colmenis messages send --channel <uuid> --content "Reply" --reply-to <event-id> --broadcast
colmenis messages send --channel <uuid> --content - < message.md   # read body from stdin
colmenis messages send --channel <uuid> --content - <<'EOF'        # text with `code`, $ or quotes: the quoted heredoc
See `docs/plan.md`; double quotes would run the backticks as a command.
EOF
colmenis messages send --channel <uuid> --content "Decision: ship" --from-thread <root-event-id>   # desktop "Send to channel"
colmenis messages get --channel <uuid> --limit 20
colmenis messages thread --channel <uuid> --event <event-id>
colmenis messages thread --link 'colmenis://message?channel=<uuid>&id=<event-id>&thread=<root-id>'
colmenis messages search --query "architecture"
colmenis messages search --author <pubkey|npub|name> --since <unix-ts>
colmenis messages search --author <pubkey|npub|name> --before <last created_at> --before-id <last id> --limit 100   # next older page
colmenis messages edit --event <event-id> --content "Updated text"
colmenis messages edit --event <event-id> --content - < message.md   # read body from stdin
colmenis messages delete --event <event-id>
colmenis messages report --event <event-id> --reason spam --note "why"   # to moderators only
colmenis messages report --pubkey <pubkey> --reason impersonation

# Diffs
colmenis messages send-diff --channel <uuid> --diff - --repo https://github.com/org/repo --commit abc123 < diff.patch

# Channels
colmenis channels list
colmenis channels unread                      # unread counts from your synced read state (read-only)
colmenis channels create --name "my-channel" --type stream --visibility open
colmenis channels create --name launch --type stream --visibility private --member <hex> --agent <hex>
colmenis channels join --channel <uuid>
colmenis channels topic --channel <uuid> --topic "New topic"

# Reactions
colmenis reactions add --event <event-id> --emoji "👍"
colmenis reactions get --event <event-id>

# Huddles (read-only)
colmenis huddles list --channel <uuid> --active   # huddles with state and start/end times
colmenis huddles participants --channel <uuid> --huddle <huddle-id>

# GIFs (requires relay to advertise buzz-gif / KLIPY)
colmenis gifs search                              # trending GIFs
colmenis gifs search --query "celebration"        # search GIFs
colmenis gifs share --slug <slug>                 # report selection to provider Recents
# Paste the `cdn_url` from a search result directly into messages send --content

# Custom emoji in messages
# colmenis messages send and colmenis messages edit scan outgoing content for :shortcode: patterns and
# automatically attaches NIP-30 ["emoji", shortcode, url] tags from the
# workspace palette — identical to the desktop composer behavior.

# Users & Presence
colmenis users get                          # your own profile
colmenis users get --pubkey <hex>           # single user
colmenis users get --pubkey <hex> --pubkey <hex>  # batch (max 200)
colmenis users get --name Honey --owner me  # exact-name lookup in your managed agents
colmenis users get --name Alice --include-archived  # --name leaves out archived identities unless asked
# Archived identities (the relay's NIP-IA list, see `colmenis agents archived`) carry
# "archived": true; --pubkey lookups always return them. If the list can't be
# read, results are unfiltered and a warning goes to stderr.
# Where the community advertises verified profiles, `users get` adds a "verified"
# object ({username, display_name, full_name?, issuer_label, verified_at}) from a
# kind:30382 signed by the relay's NIP-11 `self` key. Where it is also `searchable`, --name finds verified usernames.
colmenis users set-presence --status online
colmenis users set-status --text "heads down on the CLI" --emoji "🚀"
colmenis users set-status --text "lunch" --emoji "🥪" --expires 1h  # clears itself; also a unix time
colmenis users set-status --clear                 # remove your status
colmenis users status                       # your visible status: [{pubkey, text, emoji, expires_at, updated_at}]
colmenis users status --pubkey <hex|npub|name>  # repeatable, max 100; expired or cleared users are omitted

# DMs
colmenis dms open --pubkey <hex>
colmenis dms list

# Workflows
colmenis workflows list --channel <uuid>
colmenis workflows trigger --workflow <uuid>
colmenis workflows approve --token <uuid>
colmenis workflows approve --token <uuid> --approved false --note "needs revision"

# Forum
colmenis messages vote --event <event-id> --direction up

# Canvas
colmenis canvas get --channel <uuid>
colmenis canvas set --channel <uuid> --content "# Welcome"
# Replace only if <rev> is still the head (from `canvas history --limit 1`);
# a moved head exits 5. `--expected none` creates only when no canvas exists.
colmenis canvas set --channel <uuid> --content - --expected <rev>

# Sidebar sections (your own sidebar, synced with Colmenis desktop)
colmenis sidebar sections create --name "Engineering" --icon "🛠"
colmenis sidebar sections move --section "Engineering" --channel <uuid> --channel <uuid>
colmenis sidebar sections list

# Sidebar sort modes (alpha or recent per group)
colmenis sidebar sort set --group dms --mode recent
colmenis sidebar sort set --group "Engineering" --mode recent
colmenis sidebar sort reset --group section:<section-id>
colmenis sidebar sort list

# Sidebar stars, mutes, and project pins
colmenis sidebar stars add --channel <uuid> --channel <uuid>
colmenis sidebar mutes remove --channel <uuid>
colmenis sidebar projects add --project 30621:<owner-pubkey>:<d-tag>
colmenis sidebar stars list

# Agent Memory (NIP-AE)
colmenis mem ls
colmenis mem get <slug>
colmenis mem set <slug> "my-value"
colmenis mem patch <slug> --base-hash <hex> < diff.patch  # or --no-base-hash
colmenis mem rm <slug>

# Repository protection
colmenis repos protect list --id my-repo
colmenis repos protect set --id my-repo --ref refs/heads/main --push admin --no-force-push --no-delete
colmenis repos protect remove --id my-repo --ref refs/heads/main

# Raw escape hatch: any filter or event, signed with the CLI's own credentials
colmenis raw query '{"kinds":[39002],"#p":["<hex pubkey>"]}'
colmenis raw publish --kind 1 --tag '["t","example"]' --content 'hello'

# Pipe to jq
colmenis channels list | jq '.[].name'
```

`sidebar sections` edits the signing identity's own sidebar. Each command is
one read and one publish, so a multi-channel `move` lands together. `--section`
takes a section id or a unique section name. A repeated command prints
`"message": "unchanged"` and publishes nothing. Concurrent edits from another
CLI run or another client can overwrite each other, and the last publish wins.

`sidebar stars`, `sidebar mutes`, and `sidebar projects` edit the other synced
sidebar lists the same way: one head read and one publish per command, and
`"message": "unchanged"` when nothing changes. `remove` keeps a `false` entry
(as desktop does) so the change syncs; removing an id that is not set changes
nothing. Stars and mutes cap each saved record at 500 entries. They keep
the current edit and drop the oldest entries, preferring cleared flags at
equal timestamps. New changes use milliseconds and untouched entries keep
their original units. A command that cannot keep its own changes fails.
An add also fails if legacy desktop would trim it after merging a full cache.
An edit also repairs an oversized record. Project addresses are
`30621:<owner-pubkey>:<d-tag>`.
Pass the same ids in any case; channel UUIDs and project owners are stored in
lowercase. If the relay reports a newer update (exit 5), run the command again.

`sidebar sort` sets how one sidebar group orders its channels: `alpha` (name,
the default) or `recent` (last message, newest first). `--group` takes
`starred`, `channels`, `forums`, `dms`, `section:<id>` (an exact live id), or a
section name (or bare id). A fixed group name wins over a section with the same name. `sort list`
prints `{"default": "alpha", "groups": {<key>: <mode>}}` with only the groups
that have a mode set. `sort reset` writes a `null` register that returns the
group to the default; resetting a group with no register changes nothing. A
write is one sort-head read and one publish; a section name also reads your
sections. Desktop keeps a deleted section's `section:<id>` mode, and so does the
CLI: it still shows in `sort list`, `sort set` refuses it, and `sort reset
--group section:<id>` clears it. The sidebar keeps at most 104 sort modes
(stale keys count), and a command that would pass that fails.

`protect set` replaces every existing rule for the exact ref pattern. Any
constraint omitted from the command is removed. `protect list` reports malformed
stored rules in `validation_error` so an owner can remove and repair them.

## Commands

`colmenis --help` prints this whole surface as an indented tree — every group with
its subcommands and their descriptions — so there is no need to run `--help`
once per group to find a command. `colmenis -h` keeps the short group-level
summary, and `colmenis <group> <subcommand> --help` has the flags and examples.
The table below mirrors that tree for readers who are not at a terminal.

| Group | Subcommand | Description |
|-------|-----------|-------------|
| `messages` | `send` | Send a message to a channel |
| | `send-diff` | Send a code diff with metadata |
| | `edit` | Edit a message you sent |
| | `delete` | Delete a message |
| | `report` | Report a message or user to community moderators (NIP-56); reasons: `illegal`, `nudity`, `malware`, `spam`, `impersonation`, `profanity`, `other` |
| | `get` | List messages in a channel |
| | `thread` | Get a message thread |
| | `search` | Full-text search, filterable by author |
| | `vote` | Vote on a forum post |
| `channels` | `list` | List channels |
| | `get` | Get channel details |
| | `unread` | Unread counts per channel (read-only) |
| | `create` | Create a channel |
| | `update` | Update channel name/description |
| | `topic` | Set channel topic |
| | `purpose` | Set channel purpose |
| | `join` | Join a channel |
| | `leave` | Leave a channel |
| | `archive` | Archive a channel |
| | `unarchive` | Unarchive a channel |
| | `delete` | Delete a channel |
| | `members` | List channel members |
| | `add-member` | Add a member |
| | `remove-member` | Remove a member |
| `canvas` | `get` | Get channel canvas |
| | `set` | Set channel canvas |
| `sidebar` | `sections list` | List your sections and their channels |
| | `sections create` | Create a section at the end of your sidebar |
| | `sections update` | Rename a section or change its icon |
| | `sections delete` | Delete a section |
| | `sections reorder` | Put sections in order |
| | `sections move` | Move one or more channels into a section |
| | `sections unassign` | Return channels to the default channel list |
| | `sort list` | List the groups with a sort mode |
| | `sort set` | Sort a group by `alpha` or `recent` |
| | `sort reset` | Return a group to the default sort |
| | `stars list` / `add` / `remove` | List, star, or unstar channels |
| | `mutes list` / `add` / `remove` | List, mute, or unmute channels |
| | `projects list` / `add` / `remove` | List, pin, or unpin sidebar projects |
| `reactions` | `add` | React to a message |
| | `remove` | Remove a reaction |
| | `get` | List reactions |
| `huddles` | `list` | List a channel's huddles (read-only) |
| | `participants` | Show who is in a huddle (read-only) |
| `gifs` | `search` | Search or browse trending GIFs (requires relay buzz-gif support) |
| | `share` | Report a selected GIF to the provider's Recents |
| `dms` | `list` | List DM conversations |
| | `open` | Open a DM (1–8 pubkeys) |
| | `add-member` | Add member to DM group |
| `users` | `get` | Get user profile(s) |
| | `set-profile` | Update your profile |
| | `presence` | Get presence status |
| | `set-presence` | Set presence status |
| | `set-status` | Set or clear your NIP-38 profile status; `--expires` takes a unix time or `30m`/`2h`/`1d`/`1w` |
| | `status` | Read NIP-38 statuses (default: yours); expired or cleared are omitted |
| `workflows` | `list` | List workflows |
| | `get` | Get workflow definition |
| | `create` | Create a workflow |
| | `update` | Update a workflow |
| | `delete` | Delete a workflow |
| | `trigger` | Trigger a workflow |
| | `runs` | Get workflow run history |
| | `approve` | Approve/deny a workflow step |
| `feed` | `get` | Get your activity feed |
| `social` | `publish` | Publish a NIP-01 note |
| | `set-contacts` | Set NIP-02 contact list |
| | `event` | Get a Nostr event |
| | `notes` | Get notes for a user |
| | `contacts` | Get NIP-02 contact list |
| `repos` | `create` | Announce a git repository (NIP-34) |
| | `get` | Get a repository announcement |
| | `list` | List repository announcements |
| | `default-branch get/set` | Read or select an existing default branch (requires relay support) |
| | `protect list` | List branch and tag protection rules |
| | `protect set` | Create or replace a protection rule |
| | `protect remove` | Remove a protection rule |
| `raw` | `query` | Run one Nostr filter or an array of filters (POST /query); prints the relay's JSON response |
| | `publish` | Build, sign, and publish any event from `--kind`/`--tag`/`--content` or `--event-json` |
| `upload` | `file` | Upload a file to the Blossom store |
| `pack` | `validate` | Validate a persona pack (local, no relay) |
| | `inspect` | Inspect a persona pack (local, no relay) |
| `mem` | `ls` | List non-tombstoned memories |
| | `get` | Print memory value to stdout |
| | `hash` | Print SHA-256 hex of memory value |
| | `set` | Write a memory value (use `-` for stdin) |
| | `patch` | Apply unified diff to memory value |
| | `rm` | Publish a tombstone to delete memory |

`raw query` takes one filter object or an array of filters (`-` reads stdin) and
prints the relay's JSON response as-is: usually the matching events, signatures
included, though some filters (read-state snapshots, for example) return an
object. Each response is bounded by the relay, so pass your own `limit`. The CLI
checks only the shape (JSON objects; a malformed one exits 1); the relay checks
the fields, and its rejection exits 2 as a relay error.

`raw publish` signs with the CLI's identity and attaches its NIP-OA auth tag.
A refusal by the relay (`accepted:false`) exits 2 with the event id and message.
Replaceable (0, 3, 10000 to 19999) and addressable (30000 to 39999) kinds
replace the whole stored event, with no read-merge-write: `--kind 0` drops
profile fields you leave out, and `--kind 3` replaces the full follow list, so
prefer the dedicated commands (`users set-profile`, `social`) for those. `--tag` is a JSON array of strings and may be
repeated; `--event-json` takes an unsigned `{kind, content, tags, created_at}`
template and rejects any other field. An `auth` tag in the input is refused.
Ephemeral kinds (20000 to 29999) are sent over the WebSocket, except the NIP-43
leave request (28936), which goes over HTTP. Gift wraps (kind 1059) are refused:
they need NIP-59 signing with a throwaway key. `raw publish` also cannot
attach an owner attestation; use `agents archive` and `agents unarchive` for the
identity archive requests (kinds 9035 and 9036) that need one. The attached auth
tag also travels on artifact revisions (kind 45010), where the relay checks its
`kind=` conditions against the revision, so a credential scoped to other kinds
gets `artifact auth kind mismatch`.

## Huddles

`huddles list` and `huddles participants` rebuild huddle state from the relay-signed lifecycle
events (kinds 48100–48103) with the same rules as the desktop app. They never join, start, or end
a huddle. Each scans at most 5000 newest events of the channel. If older events may be missing,
`complete` is `false` and `truncated` is `true`. A huddle with no end event is `active`, then
`stale` once its start is over an hour old; desktop shows `stale` as ended. The relay's liveness
snapshots are not served over HTTP, so `liveness_checked` is always `false`.
Rosters come from the relay's join and leave events only. Desktop's roster view also lists the
creator from the start event; the CLI lists the creator once the relay records their join.

## Architecture

```
colmenis <group> <subcommand> [flags]
    │
    ├─ main.rs ──▶ commands/*.rs ──▶ client.rs ──▶ Colmenis Relay REST API
    │  (clap)       (handlers)       (reqwest)
    │
    ├─ credentials.rs        (identity, signer, NIP-FI evidence; every request
    │                         is authorized through client.rs `authorize`)
    ├─ federated_identity.rs (NIP-FA adapter session → NIP-FI assertion)
    ├─ agent_grant.rs        (agent grant → NIP-FI assertion; shared with colmenis-acp)
    ├─ validate.rs   (UUID, hex, content size, percent-encode)
    └─ error.rs      (CliError → JSON stderr + exit code)

stdout: raw relay JSON
stderr: {"error": "category", "message": "detail"}
exit:   0=ok  1=user  2=network  3=auth  4=other  5=write conflict
```


### Default branch

After deploying relay support, select an existing published branch without
renaming or deleting any branch:

```bash
colmenis repos default-branch get --owner <owner-hex> --id my-repo
colmenis repos default-branch set --owner <owner-hex> --id my-repo --branch main
# For an explicitly reviewed version, use the manifest digest returned by get:
colmenis repos default-branch set --owner <owner-hex> --id my-repo --branch main \
  --expected-manifest <manifest-digest>
```

`--owner` defaults to the signing identity, not an agent's attested human owner.
`set` without `--expected-manifest` reads the current version first. Success
returns `branch`, `head`, `manifest` and `changed`; `get` omits `changed`.
A stale version returns conflict (exit 5). Ambiguous write failures return
`delivery_unknown` with `retryable:false` and the original digest: **read before
retrying**, and do not blindly re-run against a newly fetched version.

The signer must be a current channel member and a repository manager, directly
or through an unrestricted, valid NIP-OA owner attestation; permission to push is
not permission to change the default. See the
[protocol and authorization contract](../../docs/git-on-object-storage.md#default-branch-management).
