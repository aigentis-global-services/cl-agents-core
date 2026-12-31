//! The harness's side: acts as the agent for the other container, on a Unix
//! socket. The protocol is `docs/local-credential-provider.md`, plus
//! `sign_git_object`.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, Router};
use axum::Json;
use base64::{engine::general_purpose::STANDARD, Engine};
use colmenis_cli::desktop_provider::provider_relay_url;
use nostr::nips::nip44;
use nostr::{JsonUtil, Keys, Kind, PublicKey, Tag, Timestamp, UnsignedEvent};
use serde::Deserialize;
use serde_json::{json, Value};

pub use crate::knowledge::{Bases, Turn, TurnBases, TurnOrigin, Turns, CHANNEL_BASE};
pub use crate::mcp::Bridges;
use crate::model::Gateway;
pub use crate::model::Model;
use crate::policy;

/// Path of the credential provider on the worker's service address.
pub(crate) const PROVIDER_PATH: &str = "/credentials";
/// Prefix of the model routes on the worker's service address.
pub(crate) const MODEL_PATH: &str = "/model";
const VERSION: &str = "1";
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Calls of one method per window.
const WINDOW: Duration = Duration::from_secs(10);
pub(crate) const CALLS_PER_WINDOW: u32 = 100;
const METHODS: [&str; 9] = [
    "get_public_key",
    "sign_event",
    "nip44_encrypt",
    "nip44_decrypt",
    "describe",
    "federated_identity",
    "auth_tag",
    "engram_d_tag",
    "sign_git_object",
];

/// The current relay assertion: empty when the relay needs none, an error
/// message when it needs one and there is none now.
pub type Assertion = Box<dyn Fn() -> Result<String, &'static str> + Send + Sync>;

/// What the service acts with.
pub struct Identity {
    /// The agent's keys.
    pub keys: Keys,
    /// The one relay it acts on.
    pub relay_url: String,
    /// Colmenis: the agent runtime's API base, whose draft routes the agent
    /// calls with its own NIP-98 proofs; `None` signs proofs for the relay only.
    pub runtime_url: Option<url::Url>,
    /// The owner's attestation (NIP-OA), as JSON.
    pub auth_tag: Option<String>,
    /// See [`Assertion`].
    pub assertion: Assertion,
}

struct Provider {
    identity: Identity,
    /// The relay in bound form.
    relay: String,
    /// The runtime URLs NIP-98 proofs may name besides the relay.
    drafts: Vec<url::Url>,
    token: String,
    calls: Calls,
}

/// How often each method was called in its current window.
#[derive(Default)]
pub(crate) struct Calls(Mutex<HashMap<&'static str, (Instant, u32)>>);

impl Calls {
    /// Count a call; false when the method has had too many.
    pub(crate) fn admit(&self, method: &'static str) -> bool {
        self.admit_up_to(method, CALLS_PER_WINDOW)
    }

    /// Count a call; false when the method has had more than `limit`.
    pub(crate) fn admit_up_to(&self, method: &'static str, limit: u32) -> bool {
        let mut calls = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (since, count) = calls.entry(method).or_insert((Instant::now(), 0));
        if since.elapsed() >= WINDOW {
            (*since, *count) = (Instant::now(), 0);
        }
        *count += 1;
        *count <= limit
    }
}

/// A running service; dropping it ends it.
pub struct Guard {
    task: tokio::task::JoinHandle<()>,
    token: String,
}

impl Guard {
    /// The value of `COLMENIS_CREDENTIAL_PROVIDER` for the agent's processes, which
    /// reach the service at the worker's `address`.
    pub fn provider_env(&self, address: &str) -> String {
        json!({"url": format!("http://{address}{PROVIDER_PATH}"), "token": self.token}).to_string()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serve `identity`, `model`, the knowledge `bases` and the MCP `bridges` on
/// the socket in `dir`. The harness marks in `turns` which channel each of its
/// agent processes answers.
pub fn start(
    dir: &Path,
    identity: Identity,
    model: Model,
    bases: Bases,
    bridges: Bridges,
    turns: Arc<Turns>,
) -> std::io::Result<Guard> {
    let path = crate::socket(dir);
    // Left by a harness that was killed.
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = tokio::net::UnixListener::bind(&path)?;
    // The worker's user shares only the group.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))?;

    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let provider = Arc::new(Provider {
        relay: provider_relay_url(&identity.relay_url).map_err(std::io::Error::other)?,
        drafts: identity
            .runtime_url
            .as_ref()
            .map(colmenis_cli::agent_drafts::agent_route_urls)
            .unwrap_or_default(),
        identity,
        token: token.clone(),
        calls: Calls::default(),
    });
    let gateway = Arc::new(Gateway::new(model)?);
    // Colmenis: agent drafts are submitted through the harness, which names
    // the person who asked (D95).
    let drafts = crate::drafts::router(
        provider.identity.keys.clone(),
        provider.identity.runtime_url.as_ref(),
        turns.clone(),
    )?;
    let app = Router::new()
        .route(PROVIDER_PATH, post(answer))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(provider)
        .nest(
            MODEL_PATH,
            crate::model::router(gateway.clone(), turns.clone()),
        )
        .merge(crate::knowledge::router(gateway.clone(), bases, turns))
        .merge(crate::mcp::router(gateway, bridges))
        .merge(drafts);
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!("the credential service ended: {error}");
        }
    });
    Ok(Guard { task, token })
}

#[derive(Deserialize)]
struct Request {
    id: String,
    method: String,
    #[serde(default)]
    params: Vec<String>,
}

/// A refusal: code and text of the contract.
type Refusal = (&'static str, String);

fn invalid(why: &str) -> Refusal {
    ("invalid_request", why.to_owned())
}

fn status(code: &str) -> StatusCode {
    match code {
        "denied" => StatusCode::FORBIDDEN,
        "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
        "revoked" => StatusCode::UNAUTHORIZED,
        "unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    }
}

async fn answer(
    State(provider): State<Arc<Provider>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Response {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let bearer = header("authorization").and_then(|value| value.strip_prefix("Bearer "));
    let result = if header("colmenis-credential-provider") != Some(VERSION) {
        Err(("unsupported_version", String::new()))
    } else if bearer != Some(provider.token.as_str()) {
        Err(("revoked", String::new()))
    } else {
        provider.call(&request)
    };
    match result {
        Ok(result) => Json(json!({"id": request.id, "result": result})).into_response(),
        Err((code, message)) => {
            let mut body =
                json!({"id": request.id, "result": "", "error": code, "message": message});
            if code == "unsupported_version" {
                body["versions"] = json!([1]);
            }
            if code == "rate_limited" {
                body["retry_after"] = WINDOW.as_secs().into();
            }
            (status(code), Json(body)).into_response()
        }
    }
}

impl Provider {
    fn call(&self, request: &Request) -> Result<String, Refusal> {
        let Some(method) = METHODS.into_iter().find(|name| *name == request.method) else {
            return Err(("unknown_method", String::new()));
        };
        if !self.calls.admit(method) {
            return Err(("rate_limited", format!("too many `{method}` calls")));
        }
        let params: Vec<&str> = request.params.iter().map(String::as_str).collect();
        let keys = &self.identity.keys;
        let peer = |hex: &str| PublicKey::from_hex(hex).map_err(|_| invalid("not a public key"));
        match (method, params.as_slice()) {
            ("get_public_key", []) => Ok(keys.public_key().to_hex()),
            ("describe", []) => Ok(self.describe().to_string()),
            ("auth_tag", []) => Ok(self.identity.auth_tag.clone().unwrap_or_default()),
            ("sign_event", [event]) => self.sign_event(event),
            ("nip44_encrypt", [to, text]) => {
                nip44::encrypt(keys.secret_key(), &peer(to)?, text, nip44::Version::V2)
                    .map_err(|_| invalid("the text cannot be encrypted"))
            }
            ("nip44_decrypt", [from, payload]) => {
                let text = nip44::decrypt(keys.secret_key(), &peer(from)?, payload)
                    .map_err(|_| invalid("not a payload for this identity"))?;
                tracing::info!(%from, "audit: decrypted for the agent");
                Ok(text)
            }
            ("federated_identity", [relay]) => {
                if provider_relay_url(relay).ok().as_ref() != Some(&self.relay) {
                    return Err(("denied", "not this agent's relay".to_owned()));
                }
                (self.identity.assertion)().map_err(|why| ("unavailable", why.to_owned()))
            }
            ("engram_d_tag", [with, slug]) => {
                colmenis_core::engram::validate_slug(slug)
                    .map_err(|_| invalid("not a memory slug"))?;
                let key = colmenis_core::engram::conversation_key(keys.secret_key(), &peer(with)?);
                Ok(colmenis_core::engram::d_tag(&key, slug))
            }
            ("sign_git_object", [payload]) => self.sign_git_object(payload),
            _ => Err(invalid("wrong number of params")),
        }
    }

    fn describe(&self) -> Value {
        let owner = self.identity.auth_tag.as_deref().and_then(|tag| {
            let tag: Vec<String> = serde_json::from_str(tag).ok()?;
            tag.get(1).cloned()
        });
        json!({
            "instance": "colmenis-agent",
            "pubkey": self.identity.keys.public_key().to_hex(),
            "role": "agent",
            "owner_pubkey": owner,
            "relays": [self.relay],
            "methods": METHODS,
        })
    }

    fn sign_event(&self, event: &str) -> Result<String, Refusal> {
        #[derive(Deserialize)]
        struct Unsigned {
            pubkey: Option<String>,
            created_at: u64,
            kind: u16,
            tags: Vec<Vec<String>>,
            content: String,
        }
        let event: Unsigned =
            serde_json::from_str(event).map_err(|_| invalid("not an unsigned event"))?;
        let keys = &self.identity.keys;
        let own = keys.public_key();
        if event.pubkey.is_some_and(|pubkey| pubkey != own.to_hex()) {
            return Err(("denied", "the event names another identity".to_owned()));
        }
        let tags = event
            .tags
            .into_iter()
            .map(Tag::parse)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid("an empty tag"))?;
        let event = UnsignedEvent::new(
            own,
            Timestamp::from(event.created_at),
            Kind::from(event.kind),
            tags,
            event.content,
        );
        let kind = event.kind.as_u16();
        let now = Timestamp::now().as_secs();
        if let Some(why) = policy::refusal(&event, &self.relay, &self.drafts, now) {
            tracing::warn!(kind, "audit: refused to sign an event: {why}");
            return Err(("denied", format!("kind {kind}: {why}")));
        }
        let event = event
            .sign_with_keys(keys)
            .map_err(|_| invalid("the event cannot be signed"))?;
        tracing::info!(kind, id = %event.id, "audit: signed an event for the agent");
        Ok(event.as_json())
    }

    fn sign_git_object(&self, payload: &str) -> Result<String, Refusal> {
        let payload = STANDARD
            .decode(payload)
            .map_err(|_| invalid("not base64"))?;
        let secret = self.identity.keys.secret_key().to_secret_hex();
        let signed = git_sign_nostr::sign_payload(secret.into(), &payload)
            .map_err(|why| ("unavailable", why))?;
        tracing::info!(
            bytes = payload.len(),
            "audit: signed a Git object for the agent"
        );
        Ok(json!({"armored": signed.armored, "t": signed.t, "pk": signed.pk}).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAY: &str = "wss://acme.relay.example";
    const RUNTIME: &str = "https://builderlab.example/api/goose";

    fn provider(assertion: Result<String, &'static str>) -> Provider {
        let runtime = colmenis_cli::agent_drafts::parse_runtime_url(RUNTIME).unwrap();
        let identity = Identity {
            keys: Keys::generate(),
            relay_url: RELAY.into(),
            runtime_url: Some(runtime.clone()),
            auth_tag: None,
            assertion: Box::new(move || assertion.clone()),
        };
        Provider {
            identity,
            relay: provider_relay_url(RELAY).unwrap(),
            drafts: colmenis_cli::agent_drafts::agent_route_urls(&runtime),
            token: "t".into(),
            calls: Calls::default(),
        }
    }

    fn call(provider: &Provider, method: &str, params: &[&str]) -> Result<String, &'static str> {
        let request = Request {
            id: "1".into(),
            method: method.into(),
            params: params.iter().map(|param| (*param).to_owned()).collect(),
        };
        provider.call(&request).map_err(|(code, _)| code)
    }

    #[test]
    fn memory_and_encryption_work_without_the_key() {
        let provider = provider(Ok(String::new()));
        let owner = Keys::generate();
        let (own, peer) = (
            provider.identity.keys.public_key(),
            owner.public_key().to_hex(),
        );
        let payload = call(&provider, "nip44_encrypt", &[&peer, "hello"]).unwrap();
        assert_eq!(
            nip44::decrypt(owner.secret_key(), &own, &payload).unwrap(),
            "hello"
        );
        let text = call(&provider, "nip44_decrypt", &[&peer, &payload]);
        assert_eq!(text.as_deref(), Ok("hello"));
        assert_eq!(
            call(&provider, "nip44_decrypt", &[&peer, "x"]),
            Err("invalid_request")
        );

        // The owner derives the same tag from its side.
        let key = colmenis_core::engram::conversation_key(owner.secret_key(), &own);
        let tag = call(&provider, "engram_d_tag", &[&peer, "core"]).unwrap();
        assert_eq!(tag, colmenis_core::engram::d_tag(&key, "core"));
        let oracle = call(&provider, "engram_d_tag", &[&peer, "NOT a slug"]);
        assert_eq!(oracle, Err("invalid_request"));
    }

    #[test]
    fn assertions_are_for_the_agents_relay() {
        let current = provider(Ok("a.b.c".into()));
        let ask = |provider: &Provider, relay| call(provider, "federated_identity", &[relay]);
        assert_eq!(ask(&current, RELAY).as_deref(), Ok("a.b.c"));
        assert_eq!(ask(&current, "wss://other.relay.example"), Err("denied"));
        assert_eq!(ask(&provider(Err("none")), RELAY), Err("unavailable"));
    }

    #[test]
    fn another_identity_is_refused_and_unknown_methods_are_named() {
        let provider = provider(Ok(String::new()));
        let other = Keys::generate().public_key().to_hex();
        let event = json!({"pubkey": other, "kind": 9, "created_at": 1, "tags": [], "content": ""});
        let refused = call(&provider, "sign_event", &[&event.to_string()]);
        assert_eq!(refused, Err("denied"));
        assert_eq!(
            call(&provider, "get_private_key", &[]),
            Err("unknown_method")
        );
    }

    #[test]
    fn draft_proofs_are_signed_for_the_runtime_and_nothing_else_there() {
        let provider = provider(Ok(String::new()));
        let proof = |url: &str| {
            let event = json!({
                "kind": 27235,
                "created_at": Timestamp::now().as_secs(),
                "tags": [["u", url], ["method", "POST"]],
                "content": "",
            });
            call(&provider, "sign_event", &[&event.to_string()])
        };
        // Submissions go through the harness's forwarder, which names the
        // requester: the agent's processes get no proof for them (D95).
        let submit = format!("{RUNTIME}/v3/beekeeper/submit-agent-draft");
        assert_eq!(proof(&submit), Err("denied"));
        assert!(proof(&format!("{RUNTIME}/v3/beekeeper/get-agent-draft")).is_ok());
        assert!(proof(&format!("{RUNTIME}/v3/beekeeper/get-agent-model-catalog")).is_ok());
        assert_eq!(
            proof(&format!("{RUNTIME}/v3/beekeeper/approve-agent-draft")),
            Err("denied")
        );
        assert_eq!(
            proof(&format!("{RUNTIME}/v1/nip-fi/agent-assertion")),
            Err("denied")
        );
    }

    #[test]
    fn a_flood_is_held_back_per_method() {
        let provider = provider(Ok(String::new()));
        for _ in 0..CALLS_PER_WINDOW {
            call(&provider, "get_public_key", &[]).unwrap();
        }
        assert_eq!(call(&provider, "get_public_key", &[]), Err("rate_limited"));
        assert!(call(&provider, "describe", &[]).is_ok());
    }
}
