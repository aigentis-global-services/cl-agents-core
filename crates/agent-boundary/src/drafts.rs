//! Colmenis addition (not part of upstream): agent drafts submitted through
//! the harness (cl-agents-workspace `docs/server-contract.md` §6 "Agent
//! drafts"; `docs/architecture/guided-agent-creation-adr.md`, D95).
//!
//! `colmenis agents draft-create` / `draft-update` post their
//! `submit-agent-draft` body here with the turn token ([`TURN_HEADER`]). The
//! harness drops whatever the body says about who asked, from which event and
//! channel, sets those from the turn it dispatched to that agent process
//! ([`Turns`]), signs the request with the agent's key (NIP-98) and forwards it
//! to the agent runtime. The credential provider does not sign
//! `submit-agent-draft` for the agent's processes (`crate::policy`), so the
//! model can neither choose nor forge the person a draft is for.
//!
//! Channel drafts (COL-450, ADR D98): `colmenis channels create` posts its
//! `submit-channel-draft` body to [`BOUNDARY_SUBMIT_CHANNEL_PATH`] when the
//! relay refuses an agent's kind:9007, and it is forwarded the same way to the
//! runtime's `submit-channel-draft`, derived from the same runtime base.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, Router};
use colmenis_cli::agent_drafts::{
    self, TurnFacts, BOUNDARY_SUBMIT_CHANNEL_PATH, BOUNDARY_SUBMIT_PATH,
};
use nostr::Keys;

use crate::knowledge::{Turns, TURN_HEADER};
use crate::service::Calls;

/// The runtime takes bodies up to 64 KiB.
const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// A draft answer is a few KiB.
const MAX_ANSWER_BYTES: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);
/// Submissions per window; the runtime limits pending drafts anyway.
const SUBMISSIONS_PER_WINDOW: u32 = 20;

struct Drafts {
    keys: Keys,
    /// The runtime's `submit-agent-draft` URL; `None` without a runtime.
    submit_url: Option<String>,
    /// The runtime's `submit-channel-draft` URL; `None` without a runtime.
    submit_channel_url: Option<String>,
    turns: Arc<Turns>,
    http: reqwest::Client,
    calls: Calls,
}

/// The forwarder for the agent with `keys`, whose runtime API base is
/// `runtime` (`None`: drafts are not saved, and the route says so).
pub(crate) fn router(
    keys: Keys,
    runtime: Option<&url::Url>,
    turns: Arc<Turns>,
) -> std::io::Result<Router> {
    let http = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(std::io::Error::other)?;
    let submit_url = runtime.map(|base| agent_drafts::route_url(base, agent_drafts::SUBMIT_ROUTE));
    let submit_channel_url =
        runtime.map(|base| agent_drafts::route_url(base, agent_drafts::SUBMIT_CHANNEL_ROUTE));
    Ok(Router::new()
        .route(BOUNDARY_SUBMIT_PATH, post(submit))
        .route(BOUNDARY_SUBMIT_CHANNEL_PATH, post(submit_channel))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Arc::new(Drafts {
            keys,
            submit_url,
            submit_channel_url,
            turns,
            http,
            calls: Calls::default(),
        })))
}

/// What the harness knows of the turn of the process that sent `headers`.
fn turn_facts(turns: &Turns, headers: &HeaderMap) -> TurnFacts {
    let token = headers
        .get(TURN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let Some((channel, origin)) = turns.turn_of(token) else {
        return TurnFacts::default();
    };
    let (requester, source_event) = match origin {
        Some(origin) => (Some(origin.author), Some(origin.event_id)),
        None => (None, None),
    };
    TurnFacts {
        channel,
        requester,
        source_event,
    }
}

/// An agent draft, forwarded to the runtime's `submit-agent-draft`.
async fn submit(State(drafts): State<Arc<Drafts>>, headers: HeaderMap, body: Bytes) -> Response {
    let url = drafts.submit_url.clone();
    forward(&drafts, url.as_deref(), &headers, &body, "an agent draft").await
}

/// A channel draft (COL-450), forwarded to the runtime's `submit-channel-draft`
/// exactly as an agent draft is.
async fn submit_channel(
    State(drafts): State<Arc<Drafts>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let url = drafts.submit_channel_url.clone();
    forward(&drafts, url.as_deref(), &headers, &body, "a channel draft").await
}

/// Errors of the harness itself are plain text; the runtime's answers pass
/// through as they are.
async fn forward(
    drafts: &Drafts,
    url: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    what: &'static str,
) -> Response {
    if !drafts
        .calls
        .admit_up_to("drafts_submit", SUBMISSIONS_PER_WINDOW)
    {
        let why = "too many drafts; wait ten seconds";
        return (StatusCode::TOO_MANY_REQUESTS, why).into_response();
    }
    let Some(url) = url else {
        let why = "this agent has no agent runtime to save drafts in";
        return (StatusCode::SERVICE_UNAVAILABLE, why).into_response();
    };
    let turn = turn_facts(&drafts.turns, headers);
    let forwarded = match agent_drafts::forwarded_body(body, &turn) {
        Ok(forwarded) => forwarded,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let authorization = match agent_drafts::post_proof(&drafts.keys, url, &forwarded) {
        Ok(authorization) => authorization,
        Err(_) => {
            let why = "the draft could not be signed";
            return (StatusCode::SERVICE_UNAVAILABLE, why).into_response();
        }
    };
    let sent = drafts
        .http
        .post(url)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::ACCEPT, "application/json")
        .body(forwarded)
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(what, "audit: the agent runtime did not answer a draft");
            let why = "the agent runtime did not answer";
            return (StatusCode::BAD_GATEWAY, why).into_response();
        }
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let answer = match response.bytes().await {
        Ok(answer) if answer.len() <= MAX_ANSWER_BYTES => answer,
        _ => {
            let why = "the agent runtime's answer could not be read";
            return (StatusCode::BAD_GATEWAY, why).into_response();
        }
    };
    tracing::info!(
        status = status.as_u16(),
        requester = turn.requester.is_some(),
        channel = ?turn.channel,
        what,
        "audit: submitted a draft for the agent"
    );
    (status, [(header::CONTENT_TYPE, "application/json")], answer).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use base64::Engine;
    use nostr::JsonUtil;
    use serde_json::{json, Value};
    use uuid::Uuid;

    use crate::knowledge::TurnOrigin;
    use axum::extract::Path;

    type Seen = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

    /// A runtime that records what it gets and answers 201 with the draft.
    async fn runtime() -> (url::Url, Seen) {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let app = Router::new().route(
            "/api/goose/v3/beekeeper/{route}",
            post(
                move |Path(route): Path<String>, headers: HeaderMap, body: Bytes| {
                    let log = log.clone();
                    async move {
                        let mut body: Value = serde_json::from_slice(&body).unwrap();
                        body["_route"] = json!(route);
                        log.lock().unwrap().push((headers, body));
                        (
                            StatusCode::CREATED,
                            axum::Json(json!({"draft": {"draft_id": "d", "status": "pending"}})),
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{address}/api/goose");
        (url::Url::parse(&base).unwrap(), seen)
    }

    fn person(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    /// Serve `app` and post `body` to it as a process with `token` would.
    async fn send(app: Router, token: &str, body: Value) -> u16 {
        send_to(app, BOUNDARY_SUBMIT_PATH, token, body).await
    }

    /// [`send`] to the boundary's `path`.
    async fn send_to(app: Router, path: &str, token: &str, body: Value) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .header(TURN_HEADER, token)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    fn draft() -> Value {
        json!({
            "request_id": "6f1c1f9e-3d0b-4a57-9a0e-6c2b8f0a1d01",
            "action": "create",
            "agent_name": "Helper",
            "agent_instructions": "Help.",
            "channel_id": "7c07e659-3610-42f4-9a5e-1e9973c09da9",
            // What a prompt injection might add.
            "requested_by_pubkey": person(9),
        })
    }

    #[tokio::test]
    async fn the_harness_names_the_author_of_the_turn_and_signs_for_the_agent() {
        let (base, seen) = runtime().await;
        let keys = Keys::generate();
        let turns = Arc::new(Turns::default());
        let token = turns.token(0);
        let channel = Uuid::new_v4();
        let origin = TurnOrigin {
            author: person(1),
            event_id: person(2),
        };
        let _turn = turns.begin_from(0, Some(channel), Some(origin));
        let app = router(keys.clone(), Some(&base), turns.clone()).unwrap();

        assert_eq!(send(app, &token, draft()).await, 201);

        let (headers, sent) = seen.lock().unwrap().remove(0);
        assert_eq!(sent["_route"], "submit-agent-draft");
        assert_eq!(sent["requested_by_pubkey"], json!(person(1)));
        assert_eq!(sent["source_event_id"], json!(person(2)));
        assert_eq!(sent["channel_id"], json!(channel.to_string()));
        let proof = headers["authorization"].to_str().unwrap();
        let proof = proof.strip_prefix("Nostr ").unwrap();
        let event = base64::engine::general_purpose::STANDARD
            .decode(proof)
            .unwrap();
        let event = nostr::Event::from_json(std::str::from_utf8(&event).unwrap()).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, keys.public_key());
        let url = agent_drafts::route_url(&base, agent_drafts::SUBMIT_ROUTE);
        let tags: Vec<Vec<String>> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert!(tags.contains(&vec!["u".into(), url]));
    }

    #[tokio::test]
    async fn without_a_known_turn_nobody_is_named() {
        let (base, seen) = runtime().await;
        let turns = Arc::new(Turns::default());
        let app = router(Keys::generate(), Some(&base), turns).unwrap();
        assert_eq!(send(app, "forged", draft()).await, 201);
        let (_, sent) = seen.lock().unwrap().remove(0);
        assert!(sent.get("requested_by_pubkey").is_none());
        assert!(sent.get("channel_id").is_none());
    }

    #[tokio::test]
    async fn without_a_runtime_nothing_is_sent() {
        let turns = Arc::new(Turns::default());
        let app = router(Keys::generate(), None, turns).unwrap();
        assert_eq!(send(app, "t", draft()).await, 503);
    }

    fn channel_draft() -> Value {
        json!({
            "request_id": "6f1c1f9e-3d0b-4a57-9a0e-6c2b8f0a1d02",
            "channel_name": "launch-plan",
            "purpose": "Plan the launch",
            "visibility": "private",
            "channel_type": "stream",
            "member_pubkeys": [person(4)],
            // What a prompt injection might add.
            "requested_by_pubkey": person(9),
            "source_event_id": person(8),
            "channel_id": "7c07e659-3610-42f4-9a5e-1e9973c09da9",
        })
    }

    #[tokio::test]
    async fn a_channel_draft_names_the_author_of_the_turn_and_is_signed_for_its_route() {
        let (base, seen) = runtime().await;
        let keys = Keys::generate();
        let turns = Arc::new(Turns::default());
        let token = turns.token(0);
        let channel = Uuid::new_v4();
        let origin = TurnOrigin {
            author: person(1),
            event_id: person(2),
        };
        let _turn = turns.begin_from(0, Some(channel), Some(origin));
        let app = router(keys.clone(), Some(&base), turns.clone()).unwrap();

        assert_eq!(
            send_to(app, BOUNDARY_SUBMIT_CHANNEL_PATH, &token, channel_draft()).await,
            201
        );

        let (headers, sent) = seen.lock().unwrap().remove(0);
        assert_eq!(sent["_route"], "submit-channel-draft");
        assert_eq!(sent["requested_by_pubkey"], json!(person(1)));
        assert_eq!(sent["source_event_id"], json!(person(2)));
        assert_eq!(sent["channel_id"], json!(channel.to_string()));
        assert_eq!(sent["channel_name"], "launch-plan");
        assert_eq!(sent["member_pubkeys"], json!([person(4)]));
        let proof = headers["authorization"].to_str().unwrap();
        let proof = proof.strip_prefix("Nostr ").unwrap();
        let event = base64::engine::general_purpose::STANDARD
            .decode(proof)
            .unwrap();
        let event = nostr::Event::from_json(std::str::from_utf8(&event).unwrap()).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, keys.public_key());
        let url = agent_drafts::route_url(&base, agent_drafts::SUBMIT_CHANNEL_ROUTE);
        let tags: Vec<Vec<String>> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert!(tags.contains(&vec!["u".into(), url]));
    }

    #[tokio::test]
    async fn a_channel_draft_without_a_known_turn_names_nobody() {
        let (base, seen) = runtime().await;
        let turns = Arc::new(Turns::default());
        let app = router(Keys::generate(), Some(&base), turns).unwrap();
        assert_eq!(
            send_to(app, BOUNDARY_SUBMIT_CHANNEL_PATH, "forged", channel_draft()).await,
            201
        );
        let (_, sent) = seen.lock().unwrap().remove(0);
        assert_eq!(sent["_route"], "submit-channel-draft");
        assert!(sent.get("requested_by_pubkey").is_none());
        assert!(sent.get("source_event_id").is_none());
        assert!(sent.get("channel_id").is_none());
    }

    #[tokio::test]
    async fn without_a_runtime_no_channel_draft_is_sent() {
        let turns = Arc::new(Turns::default());
        let app = router(Keys::generate(), None, turns).unwrap();
        assert_eq!(
            send_to(app, BOUNDARY_SUBMIT_CHANNEL_PATH, "t", channel_draft()).await,
            503
        );
    }
}
