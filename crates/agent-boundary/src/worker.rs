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
use crate::{required, CREDENTIAL_ENV, DIR_ENV, LAUNCH_ADDRESS_ENV, SERVICE_ADDRESS_ENV};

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
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .envs(env)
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
