//! Nostr tag names, NIP-11 extensions and labels that predate the Colmenis name.
//!
//! Wire format, kept for compatibility with stored events: relays, clients and
//! stored events already carry these exact values, so they keep their original
//! spelling. New wire names never use the legacy prefix.

/// Tag naming the channel an event belongs to.
pub const CHANNEL_TAG: &str = "buzz-channel";
/// Tag carrying a channel's visibility.
pub const VISIBILITY_TAG: &str = "buzz-visibility";
/// Tag marking a protected channel or ref.
pub const PROTECT_TAG: &str = "buzz-protect";
/// Tag naming the agent an event originated from.
pub const ORIGIN_AGENT_TAG: &str = "buzz-origin-agent";
/// Tag linking a message to the thread it was sent from.
pub const SENT_FROM_THREAD_TAG: &str = "buzz:sent-from-thread";
/// `d` tag of the community custom-emoji set.
pub const CUSTOM_EMOJI_SET_D_TAG: &str = "buzz:custom-emoji";
/// `k` tag of relay-mesh member status events.
pub const MESH_STATUS_TAG: &str = "buzz-mesh-status";

/// Workflow definition tag.
pub const WORKFLOW_TAG: &str = "buzz:workflow";
/// Workflow agent-mention tag.
pub const WORKFLOW_MENTION_TAG: &str = "buzz:workflow-mention";
/// Workflow owner tag.
pub const WORKFLOW_OWNER_TAG: &str = "buzz:workflow-owner";

/// Artifact type of a task.
pub const TASK_ARTIFACT_TYPE: &str = "buzz.task";
/// Artifact type of a note.
pub const NOTE_ARTIFACT_TYPE: &str = "buzz.note";
/// Channel label of a Solo channel.
pub const SOLO_LABEL: &str = "buzz.solo";

/// NIP-11 extension: GIF search.
pub const GIF_EXTENSION: &str = "buzz-gif";
/// NIP-11 extension: unlisted channels.
pub const UNLISTED_CHANNELS_EXTENSION: &str = "buzz-unlisted-channels";
/// NIP-11 extension: bridge `/query` sort order.
pub const SEARCH_SORT_EXTENSION: &str = "buzz-search-sort";
/// NIP-11 extension: editing a Solo member's role.
pub const SOLO_MEMBER_ROLE_EXTENSION: &str = "buzz-solo-member-role";
/// NIP-11 extension: channel files (relay file tree and its HTTP routes).
pub const CHANNEL_FILES_EXTENSION: &str = "colmenis-channel-files";
