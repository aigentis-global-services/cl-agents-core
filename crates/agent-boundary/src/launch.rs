//! `agent-launch <command> [args…]`: starts the command in the agent's
//! container and is its stdin and stdout. The harness runs it as
//! `COLMENIS_ACP_LAUNCH_PREFIX`; ending it ends the command.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{required, LAUNCH_ADDRESS_ENV};

/// The worker may still be starting, or restarting after it ran out of memory.
const CONNECT_FOR: Duration = Duration::from_secs(30);

/// The first line a launch sends.
#[derive(Serialize, Deserialize)]
pub(crate) struct Launch {
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: String,
    pub(crate) env: Vec<(String, String)>,
}

/// What the harness sets for an agent and its tools. This process inherits the
/// harness's whole environment, credentials included, so nothing else passes.
fn passes(name: &str) -> bool {
    name.starts_with("GIT_CONFIG_")
        || matches!(
            name,
            "COLMENIS_ACP_DISPLAY_NAME"
                | "COLMENIS_CREDENTIAL_PROVIDER"
                | "COLMENIS_GIT_IDENTITY"
                | "COLMENIS_OUTPUT_FORMAT"
                | "COLMENIS_RELAY_URL"
                | colmenis_cli::agent_drafts::RUNTIME_URL_ENV
                | crate::TURN_ENV
                | "GIT_TERMINAL_PROMPT"
        )
}

fn connect(address: &str) -> std::io::Result<TcpStream> {
    let deadline = Instant::now() + CONNECT_FOR;
    loop {
        match TcpStream::connect(address) {
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

/// Pass on every piece as it arrives. Not `std::io::copy`: on Linux it uses
/// `splice`, which keeps the pipe locked while it waits for the socket, so the
/// harness could not read an answer that was already there.
fn carry(from: &mut impl Read, to: &mut impl Write) -> std::io::Result<()> {
    let mut piece = [0; 16 * 1024];
    loop {
        match from.read(&mut piece) {
            Ok(0) => return Ok(()),
            Ok(read) => {
                to.write_all(&piece[..read])?;
                to.flush()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Run until the command closes its output.
pub fn run() -> std::io::Result<()> {
    let launch = Launch {
        argv: std::env::args().skip(1).collect(),
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
        env: std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| passes(name))
            .collect(),
    };
    let mut stream = connect(&required(LAUNCH_ADDRESS_ENV)?)?;
    stream.set_nodelay(true)?;
    let mut line = serde_json::to_vec(&launch)?;
    line.push(b'\n');
    stream.write_all(&line)?;

    let mut input = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = carry(&mut std::io::stdin().lock(), &mut input);
        let _ = input.shutdown(Shutdown::Write);
    });
    // Not `stdout()`: its line buffer would hold back a partial line.
    let mut output =
        std::fs::File::from(std::os::fd::AsFd::as_fd(&std::io::stdout()).try_clone_to_owned()?);
    carry(&mut stream, &mut output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_credential_passes_to_the_agent() {
        for name in crate::CREDENTIAL_ENV.into_iter().chain([
            "COLMENIS_AUTH_TAG",
            "COLMENIS_ACP_SYSTEM_PROMPT",
            "OPENAI_COMPAT_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "HOME",
            "PATH",
            "TMPDIR",
        ]) {
            assert!(!passes(name), "{name}");
        }
        assert!(passes("GIT_CONFIG_KEY_0"));
        assert!(passes("COLMENIS_CREDENTIAL_PROVIDER"));
        assert!(passes(crate::TURN_ENV));
        // Not a credential: where the agent saves drafts for its owner.
        assert!(passes("COLMENIS_RUNTIME_URL"));
        assert!(!passes("COLMENIS_FEDERATED_IDENTITY_ADAPTER"));
    }
}
