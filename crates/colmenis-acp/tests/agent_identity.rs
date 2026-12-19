//! The shipped harness against an identity adapter and a relay: the grant goes
//! to the adapter only, the assertion to the relay, and neither to the log.
#![cfg(unix)]
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "0000000000000000000000000000000000000000000000000000000000000001";
const GRANT: &str = "bbag_integration-secret";

fn jws(claims: &Value) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let part = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
    format!(
        "{}.{}.c2lnbmF0dXJl",
        part(&json!({"alg": "ES256"})),
        part(claims)
    )
}

#[allow(clippy::result_large_err)] // tungstenite's handshake callback type
#[tokio::test]
async fn the_harness_signs_in_with_an_assertion_for_its_grant() {
    let issued: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = issued.clone();
    let adapter = axum::Router::new().route(
        "/api/goose/v1/nip-fi/agent-assertion",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| async move {
                assert_eq!(headers["authorization"], format!("Bearer {GRANT}"));
                assert!(headers.contains_key("nostr-authorization"));
                let body: Value = serde_json::from_slice(&body).unwrap();
                let now = chrono::Utc::now().timestamp();
                let pubkey = &body["nostr_pubkey"];
                let assertion = jws(&json!({"nostr_pubkey": pubkey, "iat": now, "exp": now + 300}));
                log.lock().unwrap().push(assertion.clone());
                json!({"assertion": assertion, "nostr_pubkey": pubkey, "expires_at": now + 300})
                    .to_string()
            },
        ),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter_url = format!("http://{}/api/goose", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, adapter).await.unwrap() });

    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let grant = dir.path().join("grant");
    std::fs::write(&grant, GRANT).unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_colmenis-acp"));
    for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("COLMENIS_")) {
        command.env_remove(name);
    }
    let mut harness = command
        .args(["--private-key", KEY, "--agent-command", "true"])
        .args(["--lazy-pool", "--relay-url"])
        .arg(format!("ws://{}", relay.local_addr().unwrap()))
        .env("COLMENIS_AGENT_GRANT_FILE", &grant)
        .env("COLMENIS_FEDERATED_IDENTITY_ADAPTER", adapter_url)
        .env("RUST_LOG", "trace")
        .current_dir(dir.path())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = harness.stderr.take().unwrap();
    let logs = tokio::spawn(async move {
        let mut logs = String::new();
        let _ = stderr.read_to_string(&mut logs).await;
        logs
    });

    let (stream, _) = tokio::time::timeout(Duration::from_secs(20), relay.accept())
        .await
        .expect("the harness connects")
        .unwrap();
    let mut header = None;
    let callback = |request: &Request, response: Response| {
        let value = request.headers().get("nostr-federated-identity").cloned();
        header = value.map(|v| v.to_str().unwrap().to_owned());
        Ok(response)
    };
    let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback)
        .await
        .unwrap();
    let assertion = issued.lock().unwrap()[0].clone();
    assert_eq!(header, Some(format!("Bearer {assertion}")));
    let challenge = json!(["AUTH", "challenge"]).to_string();
    ws.send(Message::Text(challenge.into())).await.unwrap();
    let auth = ws.next().await.unwrap().unwrap();
    assert!(auth.to_text().unwrap().starts_with("[\"AUTH\""));

    harness.start_kill().unwrap();
    harness.wait().await.unwrap();
    let logs = logs.await.unwrap();
    assert!(logs.contains("TRACE"), "every library logged: {logs}");
    for secret in [GRANT, &assertion, KEY] {
        assert!(!logs.contains(secret), "a credential was logged: {logs}");
    }
}
