//! The agent's federated identity (NIP-FI) on a relay that requires one.
//!
//! Off unless `COLMENIS_AGENT_GRANT_FILE` is set. Then one task exchanges the
//! agent's grant for short-lived assertions ([`colmenis_cli::agent_grant`]) and
//! owns every retry and log line about it:
//!
//! * the next exchange runs at half the assertion's life;
//! * an unreachable adapter is retried with backoff, up to once a minute;
//! * a refusal is final for that grant: the task then only watches the grant
//!   file, asks again every few minutes, and reports it once, when the last
//!   good assertion has run out. A refusal before that is usually the daily
//!   renewal: the old grant ends before its replacement reaches the file.
//!
//! The relay client finds the identity by relay address ([`for_relay`]), so an
//! assertion cannot be attached to any other host and callers that know
//! nothing about it need no change. Commands the agent runs get the current
//! assertion through two files in a private directory: the bare assertion for
//! the `colmenis` CLI and MCP server, and a Git config fragment for Git.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use colmenis_cli::agent_grant::{
    AgentGrant, MintError, Minted, AGENT_GRANT_FILE_ENV, ASSERTION_FILE_ENV,
    FEDERATED_IDENTITY_ADAPTER_ENV, HEADER,
};
use tokio::sync::watch;
use tokio::time::{sleep, sleep_until, Instant};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tracing::{debug, error, info, warn};

use crate::config::Config;

pub(crate) const IDENTITY_HEADER: &str = HEADER;

/// An assertion this close to its end is not sent: it could expire on the way.
const USE_MARGIN: Duration = Duration::from_secs(5);
/// How long before its assertion expires a connection is replaced.
const ROTATION_LEAD: Duration = Duration::from_secs(60);
/// Backoff ceiling while the adapter is unavailable (1, 2, 4 … seconds).
const UNAVAILABLE_MAX: Duration = Duration::from_secs(60);
/// The longest `Retry-After` honored.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(300);
/// How often a refused grant's file is checked for a replacement.
const GRANT_POLL: Duration = Duration::from_secs(5);
/// When a refused grant is tried again unchanged: while the last assertion
/// still works, and after.
const REFUSED_RETRY_CONNECTED: Duration = Duration::from_secs(60);
const REFUSED_RETRY: Duration = Duration::from_secs(300);

/// Identities by relay authority (`host[:port]`).
static IDENTITIES: RwLock<Vec<(String, Arc<AgentIdentity>)>> = RwLock::new(Vec::new());

/// The identity to present to `relay_url` (any scheme), if one is configured.
pub(crate) fn for_relay(relay_url: &str) -> Option<Arc<AgentIdentity>> {
    let identities = IDENTITIES.read().unwrap_or_else(|e| e.into_inner());
    if identities.is_empty() {
        return None;
    }
    let authority = colmenis_core::tenant::relay_url_authority(relay_url);
    identities
        .iter()
        .find(|(relay, _)| *relay == authority)
        .map(|(_, identity)| identity.clone())
}

/// At `trace`, tungstenite prints the whole upgrade request, assertion
/// included. With an identity configured that one target stops at `debug`.
pub(crate) fn keep_out_of_logs(
    filter: tracing_subscriber::EnvFilter,
) -> tracing_subscriber::EnvFilter {
    let configured = std::env::var_os(AGENT_GRANT_FILE_ENV).is_some();
    match "tungstenite::handshake::client=debug".parse() {
        Ok(directive) if configured => filter.add_directive(directive),
        _ => filter,
    }
}

/// The redirect policy for HTTP requests to `relay_url`. reqwest would repeat
/// the assertion to another host, so requests that carry one follow nothing.
pub(crate) fn redirects(relay_url: &str) -> reqwest::redirect::Policy {
    match for_relay(relay_url) {
        Some(_) => reqwest::redirect::Policy::none(),
        None => reqwest::redirect::Policy::default(),
    }
}

/// An assertion ready to send.
#[derive(Clone)]
pub(crate) struct Evidence {
    /// `Bearer <assertion>`, marked sensitive so `Debug` hides it.
    pub(crate) header: HeaderValue,
    expires_at: Instant,
}

/// What the newest relay connection was opened with.
#[derive(Clone, Copy)]
struct Presented {
    replace_at: Instant,
    expires_at: Instant,
}

/// The agent's current assertion for one relay.
pub(crate) struct AgentIdentity {
    current: watch::Sender<Option<Evidence>>,
    presented: Mutex<Option<Presented>>,
}

impl AgentIdentity {
    fn new() -> Self {
        Self {
            current: watch::Sender::new(None),
            presented: Mutex::new(None),
        }
    }

    /// The current assertion, unless it is about to expire.
    pub(crate) fn current(&self) -> Option<Evidence> {
        self.current
            .borrow()
            .clone()
            .filter(|e| e.expires_at > Instant::now() + USE_MARGIN)
    }

    /// Wait for a usable assertion.
    pub(crate) async fn ready(&self) -> Evidence {
        let mut changes = self.current.subscribe();
        loop {
            changes.borrow_and_update();
            if let Some(evidence) = self.current() {
                return evidence;
            }
            if changes.changed().await.is_err() {
                // Unreachable: `self` owns the sender.
                std::future::pending::<()>().await;
            }
        }
    }

    /// A relay connection was authenticated with `evidence`.
    pub(crate) fn presented(&self, evidence: &Evidence) {
        let left = evidence
            .expires_at
            .saturating_duration_since(Instant::now());
        *self.presented.lock().unwrap_or_else(|e| e.into_inner()) = Some(Presented {
            replace_at: evidence.expires_at - ROTATION_LEAD.min(left / 4),
            expires_at: evidence.expires_at,
        });
    }

    /// Wait until the open connection should be replaced: its assertion is
    /// near its end and a newer one is at hand. The relay closes a connection
    /// when its assertion expires and offers no renewal in place (NIP-FI
    /// §Re-authentication). Cancel-safe.
    pub(crate) async fn replacement_due(&self) {
        let presented = *self.presented.lock().unwrap_or_else(|e| e.into_inner());
        let Some(presented) = presented else {
            return std::future::pending().await;
        };
        sleep_until(presented.replace_at).await;
        let mut changes = self.current.subscribe();
        loop {
            changes.borrow_and_update();
            if self
                .current()
                .is_some_and(|e| e.expires_at > presented.expires_at)
            {
                return;
            }
            if changes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// The current assertion itself, for the agent's own container.
    #[cfg(unix)]
    pub(crate) fn assertion(&self) -> Option<String> {
        let header = self.current()?.header;
        Some(header.to_str().ok()?.strip_prefix("Bearer ")?.to_owned())
    }

    fn publish(&self, minted: &Minted) -> Result<(), &'static str> {
        let mut header = HeaderValue::try_from(format!("Bearer {}", minted.assertion))
            .map_err(|_| "the assertion is not a valid header value")?;
        header.set_sensitive(true);
        self.current.send_replace(Some(Evidence {
            header,
            expires_at: Instant::now() + minted.expires_in,
        }));
        Ok(())
    }
}

/// The current assertion, on disk for the agent's own commands. The directory
/// is readable by this user only, like the Git key beside it.
struct SharedFiles {
    dir: PathBuf,
    /// The relay's Git URL namespace.
    git_scope: String,
}

impl SharedFiles {
    fn assertion(&self) -> PathBuf {
        self.dir.join("assertion")
    }
    fn gitconfig(&self) -> PathBuf {
        self.dir.join("gitconfig")
    }

    /// Replace both files atomically, so a reader never sees half of one.
    fn write(&self, assertion: &str) -> std::io::Result<()> {
        // The empty value drops a header inherited from an outer harness:
        // the relay refuses two. Git would repeat the header to a redirect
        // target, and the relay never redirects Git.
        let gitconfig = format!(
            "[http \"{}\"]\n\tfollowRedirects = false\n\textraHeader =\n\textraHeader = \"{HEADER}: Bearer {assertion}\"\n",
            self.git_scope
        );
        replace(&self.dir, &self.assertion(), assertion)?;
        replace(&self.dir, &self.gitconfig(), &gitconfig)
    }
}

/// Git in the agent's own container reads these as another user of the group.
fn share_with_group(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    if crate::boundary::dir().is_some() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    let _ = (path, mode);
    Ok(())
}

fn replace(dir: &Path, path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    // `tempfile` creates it with mode 0600.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(content.as_bytes())?;
    share_with_group(file.path(), 0o640)?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Keeps the identity alive; dropping it ends the task and removes the files.
pub(crate) struct IdentityGuard {
    authority: String,
    task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for IdentityGuard {
    fn drop(&mut self) {
        self.task.abort();
        IDENTITIES
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(relay, _)| *relay != self.authority);
    }
}

/// Start presenting the configured grant's identity to `config`'s relay and
/// tell the agent's commands where to find it. `None`, with no effect at all,
/// when no grant file is configured. Call it after the Git environment exists.
pub(crate) fn start(config: &mut Config) -> anyhow::Result<Option<IdentityGuard>> {
    let Some(grant) =
        AgentGrant::from_env(&config.relay_url, &config.keys).map_err(anyhow::Error::msg)?
    else {
        return Ok(None);
    };
    // Set, or `from_env` would have failed.
    for name in [AGENT_GRANT_FILE_ENV, FEDERATED_IDENTITY_ADAPTER_ENV] {
        config.persona_env_vars.retain(|(n, _)| n != name);
        // An agent in another container has no grant: it asks the harness.
        if crate::boundary::dir().is_none() {
            config
                .persona_env_vars
                .push((name.into(), std::env::var(name)?));
        }
    }
    start_with(config, grant).map(Some)
}

fn start_with(config: &mut Config, grant: impl Exchange) -> anyhow::Result<IdentityGuard> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("colmenis-acp-identity-");
    let dir = match crate::boundary::dir() {
        Some(shared) => builder.tempdir_in(shared)?,
        None => builder.tempdir()?,
    };
    share_with_group(dir.path(), 0o750)?;
    let files = SharedFiles {
        dir: dir.path().to_path_buf(),
        git_scope: format!("{}/git", crate::relay::relay_ws_to_http(&config.relay_url)),
    };
    let utf8 = |path: PathBuf| {
        path.into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("the temporary directory path is not UTF-8"))
    };
    // Git skips an include that does not exist yet.
    let include = utf8(files.gitconfig())?;
    crate::git::append_config(&mut config.persona_env_vars, "include.path", &include);
    config
        .persona_env_vars
        .push((ASSERTION_FILE_ENV.into(), utf8(files.assertion())?));

    let identity = Arc::new(AgentIdentity::new());
    let authority = colmenis_core::tenant::relay_url_authority(&config.relay_url);
    info!(relay = %authority, "presenting this agent's federated identity");
    IDENTITIES
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .push((authority.clone(), identity.clone()));
    Ok(IdentityGuard {
        task: tokio::spawn(keep(grant, identity, files, authority.clone())),
        authority,
        _dir: dir,
    })
}

/// Whether the MCP server needs `name` from `env` for the agent's identity.
/// The adapter belongs to it only beside a grant file.
pub(crate) fn forwards(name: &str, env: &[(String, String)]) -> bool {
    name == FEDERATED_IDENTITY_ADAPTER_ENV && env.iter().any(|(n, _)| n == AGENT_GRANT_FILE_ENV)
}

/// Variables only this module sets for the agent's commands.
pub(crate) fn is_identity_env(name: &str) -> bool {
    matches!(name, AGENT_GRANT_FILE_ENV | ASSERTION_FILE_ENV)
}

/// The grant exchange [`keep`] drives.
trait Exchange: Send + Sync + 'static {
    fn mint(&self) -> impl std::future::Future<Output = Result<Minted, MintError>> + Send;
    /// The grant now on disk.
    fn grant(&self) -> Option<String>;
}

impl Exchange for AgentGrant {
    async fn mint(&self) -> Result<Minted, MintError> {
        AgentGrant::mint(self).await
    }
    fn grant(&self) -> Option<String> {
        self.current()
    }
}

fn unavailable_delay(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(6)).min(UNAVAILABLE_MAX)
}

/// Keep `identity` and `files` current for as long as the process runs.
async fn keep(
    source: impl Exchange,
    identity: Arc<AgentIdentity>,
    files: SharedFiles,
    relay: String,
) {
    let mut failures = 0u32;
    let mut reported = false;
    loop {
        let grant = source.grant();
        let result = source.mint().await.and_then(|minted| {
            identity
                .publish(&minted)
                .map_err(|why| MintError::Unavailable {
                    reason: why.into(),
                    retry_after: None,
                })?;
            Ok(minted)
        });
        match result {
            Ok(minted) => {
                if let Err(e) = files.write(&minted.assertion) {
                    warn!(%relay, "cannot share the relay assertion with the agent's commands: {e}");
                }
                if failures > 0 || reported {
                    info!(%relay, "the identity adapter issues assertions for this agent again");
                }
                debug!(%relay, expires_in = ?minted.expires_in, "relay assertion renewed");
                (failures, reported) = (0, false);
                sleep(minted.refresh_in.max(Duration::from_secs(1))).await;
            }
            Err(MintError::Unavailable {
                reason,
                retry_after,
            }) => {
                let delay = match retry_after {
                    Some(asked) => asked.clamp(Duration::from_secs(1), RETRY_AFTER_MAX),
                    None => crate::relay::jittered_duration(unavailable_delay(failures)),
                };
                failures = failures.saturating_add(1);
                warn!(
                    %relay,
                    still_valid = identity.current().is_some(),
                    "no relay assertion from the identity adapter; retrying in {:.0}s: {reason}",
                    delay.as_secs_f64()
                );
                sleep(delay).await;
            }
            Err(MintError::Refused(reason)) => {
                let retry_at = Instant::now()
                    + if identity.current().is_some() {
                        info!(%relay, "the agent grant was refused; waiting for a renewed one: {reason}");
                        REFUSED_RETRY_CONNECTED
                    } else {
                        REFUSED_RETRY
                    };
                loop {
                    if !reported && identity.current().is_none() {
                        reported = true;
                        error!(
                            %relay,
                            "this agent is offline: the organization refused its grant: {reason}. \
                             Restore the owner's access to the community and to agents, then renew \
                             the agent's grant. The grant file is checked every {}s and the same \
                             grant retried every {}s; this is not logged again",
                            GRANT_POLL.as_secs(),
                            REFUSED_RETRY.as_secs()
                        );
                    }
                    sleep(GRANT_POLL).await;
                    let now = source.grant();
                    if Instant::now() >= retry_at || (now.is_some() && now != grant) {
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
