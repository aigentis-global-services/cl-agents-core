//! Colmenis addition (not part of upstream aigentis-global-services/cl-agents-core): an agent that runs in
//! another container than its credentials.
//!
//! The harness (`colmenis-acp`) holds the agent's Nostr key, server grant and model
//! key. The agent and every command its model runs live in a second container of
//! the same pod, which shares the network and one read-only directory with the
//! harness. Three pieces connect them:
//!
//! * [`service`], in the harness: acts as the agent on request
//!   (`docs/local-credential-provider.md`) and forwards model calls, on a Unix
//!   socket in the shared directory;
//! * [`worker`], `agent-worker`, the main process of the agent's container:
//!   gives that socket a loopback address and starts the agent;
//! * [`launch`], `agent-launch`, the harness's launch prefix: asks the worker to
//!   start the agent and carries its ACP stream.
//!
//! A fourth, [`search`], `agent-knowledge`, is what the model runs to search the
//! agent's knowledge bases, and the files of the channel it is answering in,
//! through that service, and a fifth, [`bridge`],
//! `agent-mcp`, is the MCP server through which the agent reaches the
//! gateway's MCP servers it was given.
//!
//! Off unless [`DIR_ENV`] is set. `docs/remote-agents.md` describes the pod.
#![cfg(unix)]
#![forbid(unsafe_code)]

pub mod bridge;
mod drafts;
mod knowledge;
pub mod launch;
mod mcp;
mod model;
mod policy;
pub mod search;
pub mod service;
pub mod worker;

/// The directory both containers see. Setting it turns the boundary on.
pub const DIR_ENV: &str = "COLMENIS_BOUNDARY_DIR";
/// `127.0.0.1:<port>` where the worker offers the harness's service.
pub const SERVICE_ADDRESS_ENV: &str = "COLMENIS_BOUNDARY_SERVICE";
/// `127.0.0.1:<port>` where the worker takes launches.
pub const LAUNCH_ADDRESS_ENV: &str = "COLMENIS_BOUNDARY_LAUNCH";
/// The model gateway, without `/v1`. Harness only.
pub const MODEL_URL_ENV: &str = "COLMENIS_BOUNDARY_MODEL_URL";
/// The model gateway's key. Harness only.
pub const MODEL_KEY_ENV: &str = "COLMENIS_BOUNDARY_MODEL_KEY";
/// Colmenis: the BuilderLab community id the agent belongs to, tagged on its
/// model calls and searches, see [`service::Model`]. Harness only; optional.
pub const COMMUNITY_ENV: &str = "COLMENIS_BOUNDARY_COMMUNITY";
/// The knowledge bases the agent may search, see [`service::Bases`]. Harness only.
pub const KNOWLEDGE_ENV: &str = "COLMENIS_BOUNDARY_KNOWLEDGE";
/// The gateway's MCP servers the agent may use, see [`service::Bridges`]. Harness only.
pub const MCP_ENV: &str = "COLMENIS_BOUNDARY_MCP";
/// Which of the harness's agent processes a command runs under, see
/// [`service::Turns`]. Set per process by the harness; passes to the worker.
pub const TURN_ENV: &str = "COLMENIS_BOUNDARY_TURN";

/// Variables that carry a credential. The worker refuses to start with one.
const CREDENTIAL_ENV: [&str; 4] = [
    "COLMENIS_PRIVATE_KEY",
    "NOSTR_PRIVATE_KEY",
    "COLMENIS_AGENT_GRANT_FILE",
    MODEL_KEY_ENV,
];

/// The harness's socket in the shared directory.
fn socket(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("service.sock")
}

/// A name the agent uses for one of its knowledge bases or MCP servers.
fn is_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn required(name: &str) -> std::io::Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| std::io::Error::other(format!("{name} is not set")))
}
