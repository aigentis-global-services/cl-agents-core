//! `agent-worker`: the main process of the container without credentials. It
//! gives the harness's socket a loopback address, because the `colmenis` CLI and
//! model clients speak TCP and the CLI sends its token only to a process of its
//! own user, and starts agents for `agent-launch`.

use std::path::PathBuf;
use std::process::Stdio;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};

use crate::launch::Launch;
use crate::{required, CREDENTIAL_ENV, DIR_ENV, LAUNCH_ADDRESS_ENV, SERVICE_ADDRESS_ENV, TURN_ENV};

const MAX_LAUNCH_BYTES: u64 = 1024 * 1024;

/// Run until the container is stopped.
pub fn run() -> std::io::Result<()> {
    if let Some(name) = CREDENTIAL_ENV
        .into_iter()
        .find(|name| std::env::var_os(name).is_some())
    {
        return Err(std::io::Error::other(format!(
            "{name} is set: the agent's container must not hold credentials"
        )));
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> std::io::Result<()> {
    let socket = crate::socket(&PathBuf::from(required(DIR_ENV)?));
    let service = TcpListener::bind(required(SERVICE_ADDRESS_ENV)?).await?;
    let launches = TcpListener::bind(required(LAUNCH_ADDRESS_ENV)?).await?;
    // As the first process of a container it gets no default signal action.
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            accepted = service.accept() => {
                let (mut caller, _) = accepted?;
                let socket = socket.clone();
                tokio::spawn(async move {
                    // Without a harness the caller sees a closed connection.
                    if let Ok(mut harness) = UnixStream::connect(socket).await {
                        let _ = tokio::io::copy_bidirectional(&mut caller, &mut harness).await;
                    }
                });
            }
            accepted = launches.accept() => {
                let (stream, _) = accepted?;
                tokio::spawn(async move {
                    if let Err(error) = launch(stream).await {
                        eprintln!("agent-worker: the agent did not start: {error}");
                    }
                });
            }
            _ = stop.recv() => return Ok(()),
        }
    }
}

async fn launch(stream: TcpStream) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    (&mut read)
        .take(MAX_LAUNCH_BYTES)
        .read_line(&mut line)
        .await?;
    let Launch { argv, cwd, env } = serde_json::from_str(&line)?;
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("no command"))?;
    let in_turn = match env.iter().find(|(name, _)| name == TURN_ENV) {
        Some((_, token)) => {
            let own = std::env::vars_os().filter_map(|(name, value)| {
                Some((name.into_string().ok()?, value.into_string().ok()?))
            });
            turn_model_urls(own, &required(SERVICE_ADDRESS_ENV)?, token)
        }
        None => Vec::new(),
    };
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .envs(env)
        .envs(in_turn)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let group = child.id().map(|id| Pid::from_raw(id as i32));
    let (Some(mut input), Some(mut output)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(std::io::Error::other("no pipes"));
    };
    tokio::select! {
        // The harness closed or lost the connection: it wants the agent gone.
        _ = async {
            let _ = tokio::io::copy(&mut read, &mut input).await;
            // The agent may close its input first; its output still counts.
            let _ = tokio::io::copy(&mut read, &mut tokio::io::sink()).await;
        } => {}
        _ = tokio::io::copy(&mut output, &mut write) => {}
    }
    if let Some(group) = group {
        let _ = killpg(group, Signal::SIGKILL);
    }
    child.wait().await?;
    write.shutdown().await
}

/// Colmenis: the variables of this container that point a model client at the
/// harness's model routes (`http://<service address>/model...`), pointed
/// instead at those of the agent process's turn (`.../model/turn/<token>...`),
/// so the harness tags the spend of its calls with the channel it answers
/// (`crate::model`). A token that is not one of the harness's changes nothing.
fn turn_model_urls(
    own: impl Iterator<Item = (String, String)>,
    address: &str,
    token: &str,
) -> Vec<(String, String)> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Vec::new();
    }
    let base = format!("http://{address}{}", crate::service::MODEL_PATH);
    own.filter_map(|(name, value)| {
        let rest = value.strip_prefix(&base)?;
        (rest.is_empty() || rest.starts_with('/')).then(|| {
            let url = format!("{base}{}/{token}{rest}", crate::model::TURN_PREFIX);
            (name, url)
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_urls_name_the_turn_of_the_agent_process() {
        let own = || {
            [
                ("OPENAI_COMPAT_BASE_URL", "http://127.0.0.1:7000/model/v1"),
                ("ANTHROPIC_BASE_URL", "http://127.0.0.1:7000/model"),
                ("OTHER_URL", "http://127.0.0.1:7000/models"),
                ("ELSEWHERE", "https://gateway.example.org/model/v1"),
                ("HOME", "/workspace/agents/a"),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
        };
        assert_eq!(
            turn_model_urls(own(), "127.0.0.1:7000", "abc123"),
            [
                (
                    "OPENAI_COMPAT_BASE_URL".to_owned(),
                    "http://127.0.0.1:7000/model/turn/abc123/v1".to_owned()
                ),
                (
                    "ANTHROPIC_BASE_URL".to_owned(),
                    "http://127.0.0.1:7000/model/turn/abc123".to_owned()
                ),
            ]
        );
        for token in ["", "../v1", "a/b", "a?b"] {
            assert!(
                turn_model_urls(own(), "127.0.0.1:7000", token).is_empty(),
                "{token}"
            );
        }
    }
}
