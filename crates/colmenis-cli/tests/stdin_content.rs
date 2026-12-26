//! Runs the real `colmenis` binary to check that message bodies passed as
//! `--content -` are read from stdin verbatim.
//!
//! Agents post through a shell. Inside a double-quoted `--content "…"`
//! argument the shell runs backticks and `$(…)` as command substitution, so
//! a path written as `` `/docs/a.md` `` silently disappeared from the message.
//! Reading the body from stdin (fed by a single-quoted heredoc) keeps it out of
//! shell parsing entirely.
//!
//! The child gets none of the caller's `COLMENIS_*` variables, so an agent's
//! inherited auth tag or federated identity cannot change the outcome.

use std::io::Write;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::routing::post;
use axum::Router;
use tokio::net::TcpListener;

/// Text that a shell would rewrite inside double quotes.
const SHELL_SENSITIVE: &str =
    "Es Tlaxcala (según `/docs/alpha-project.md`).\nCost: $(echo 0) and $HOME stay literal.\n";

/// A relay bridge whose `/events` accepts every event and records the
/// content of the last one.
async fn recording_relay() -> (String, Arc<Mutex<Option<String>>>) {
    let seen = Arc::new(Mutex::new(None));
    let store = seen.clone();
    let app = Router::new().route(
        "/events",
        post(move |body: String| {
            let store = store.clone();
            async move {
                let event: serde_json::Value = serde_json::from_str(&body).unwrap();
                let id = event["id"].as_str().unwrap().to_string();
                *store.lock().unwrap() = event["content"].as_str().map(str::to_string);
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    format!(r#"{{"event_id":"{id}","accepted":true,"message":""}}"#),
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

/// Run `colmenis --relay <relay> --private-key <fresh> <args…>` with `stdin`
/// piped in.
async fn run(relay: &str, args: &[&str], stdin: String) -> Output {
    let key = nostr::Keys::generate().secret_key().to_secret_hex();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_colmenis"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("COLMENIS_") {
            cmd.env_remove(name);
        }
    }
    cmd.args(["--relay", relay, "--private-key", key.as_str()])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tokio::task::spawn_blocking(move || {
        let mut child = cmd.spawn().unwrap();
        // A command that never reads stdin may exit first; the assertions
        // then report that, not a broken pipe here.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn social_publish_reads_content_from_stdin_verbatim() {
    let (url, seen) = recording_relay().await;

    let output = run(
        &url,
        &["social", "publish", "--content", "-"],
        SHELL_SENSITIVE.to_string(),
    )
    .await;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr: {stderr}");
    assert_eq!(seen.lock().unwrap().as_deref(), Some(SHELL_SENSITIVE));
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_edit_reads_content_from_stdin() {
    // The size check runs before any network call, so an over-limit body on
    // stdin is refused only when `-` is read as stdin rather than as the
    // literal one-byte content "-". No relay is needed.
    let event = "a".repeat(64);
    let oversized = "x".repeat(70_000);

    let output = run(
        "http://127.0.0.1:9",
        &["messages", "edit", "--event", &event, "--content", "-"],
        oversized,
    )
    .await;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("content exceeds maximum size"),
        "stderr: {stderr}"
    );
}
