//! Colmenis addition (not part of upstream): agent drafts kept by the agent
//! runtime until the owner approves or rejects them (cl-agents-workspace
//! `docs/server-contract.md` §6, "Agent drafts").
//!
//! An observer frame alone reached the owner only while their Colmenis app was
//! open; a draft sent while it was closed was lost (incident 2026-12-23). The
//! runtime now stores the draft for 7 days, and the frame stays a best-effort
//! notice to an open app.
//!
//! The agent signs these requests with its own key (NIP-98, kind 27235): no
//! session, no NIP-OA tag, no NIP-FI assertion. Behind a credential boundary
//! (`crates/agent-boundary`) only the routes of [`agent_route_urls`] on the
//! runtime it was given are signed for the agent's processes.
//!
//! Guided agent creation (cl-agents-workspace
//! `docs/architecture/guided-agent-creation-adr.md`, D95): behind a boundary,
//! `submit-agent-draft` is never signed for the agent's processes. The CLI posts
//! the body to the boundary ([`BOUNDARY_SUBMIT_PATH`]) with the turn token, and
//! the boundary sets who asked, from which event and channel
//! ([`forwarded_body`]), signs and forwards it. The model cannot name the person
//! a draft is for.
//!
//! Channel drafts (COL-450, ADR D98): a community relay refuses a kind:9007
//! signed by an agent key unless the community lets agents create channels
//! ([`AGENT_CHANNEL_CREATION_REFUSAL`]). `colmenis channels create` then
//! proposes the channel with `submit-channel-draft` ([`propose_channel`]), the
//! same way, and the person who asked creates it from Colmenis.

use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::client::ColmenisClient;
use crate::error::CliError;
use crate::federated_identity::FEDERATED_IDENTITY_ADAPTER_ENV;

/// The agent runtime's API base, e.g. `https://builderlab.colmenis.ai/api/goose`.
/// Unset: the identity adapter's base, where the Beekeeper routes are served too.
pub const RUNTIME_URL_ENV: &str = "COLMENIS_RUNTIME_URL";
/// Called by the agent: stores a draft.
pub const SUBMIT_ROUTE: &str = "submit-agent-draft";
/// Called by the agent: stores a channel draft (COL-450, ADR D98).
pub const SUBMIT_CHANNEL_ROUTE: &str = "submit-channel-draft";
/// The start of the relay's refusal of a kind:9007 signed by an agent key in a
/// community where agents propose channels as drafts (COL-450, ADR D98).
pub const AGENT_CHANNEL_CREATION_REFUSAL: &str = "restricted: agent_channel_creation";
/// Most keys a channel starts with besides its creator, members and agents
/// together (the relay's limit of initial members on a kind:9007).
pub const MAX_CHANNEL_KEYS: usize = 32;
/// Called by the agent: reads one of its drafts.
pub const GET_ROUTE: &str = "get-agent-draft";
/// Called by the agent: reads the models its community offers, the only ones a
/// draft may name (`colmenis agents models`).
pub const MODEL_CATALOG_ROUTE: &str = "get-agent-model-catalog";
const ROUTE_PREFIX: &str = "/v3/beekeeper/";
/// The runtime's agent name rule: 1-64 ASCII letters, digits, spaces, `.`, `-`, `_`.
pub const MAX_NAME_LEN: usize = 64;
/// Where the boundary's service is, `127.0.0.1:<port>` (agent-boundary
/// `SERVICE_ADDRESS_ENV`).
pub const BOUNDARY_SERVICE_ENV: &str = "COLMENIS_BOUNDARY_SERVICE";
/// The token of the agent process's turn (agent-boundary `TURN_ENV`).
pub const BOUNDARY_TURN_ENV: &str = "COLMENIS_BOUNDARY_TURN";
/// The header that carries [`BOUNDARY_TURN_ENV`] to the boundary.
pub const TURN_HEADER: &str = "colmenis-turn";
/// The boundary's route that submits a draft for the agent.
pub const BOUNDARY_SUBMIT_PATH: &str = "/drafts/submit";
/// The boundary's route that submits a channel draft for the agent (COL-450).
pub const BOUNDARY_SUBMIT_CHANNEL_PATH: &str = "/drafts/submit-channel";
/// Longest `--purpose`, in characters.
pub const MAX_PURPOSE_CHARS: usize = 200;
/// Most channels a draft proposes for the agent to join.
pub const MAX_JOIN_CHANNELS: usize = 10;
/// Fields only the boundary sets: any value the CLI sends is dropped.
const TURN_FIELDS: [&str; 3] = ["requested_by_pubkey", "source_event_id", "channel_id"];
/// Waits before the second and third attempt of a call the runtime could not answer.
pub(crate) const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
/// Longest error text of the runtime repeated in a message.
const MAX_DETAIL_CHARS: usize = 300;

/// `raw` as a runtime base: `http(s)`, a host, an optional path, nothing else;
/// without a final `/`.
pub fn parse_runtime_url(raw: &str) -> Result<Url, String> {
    let raw = raw.trim();
    let invalid = |why: &str| format!("invalid agent runtime URL {raw:?}: {why}");
    let mut url = Url::parse(raw).map_err(|_| invalid("not a URL"))?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(invalid("not an http(s) URL"));
    }
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("only a scheme, a host and a path are allowed"));
    }
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Ok(url)
}

/// The runtime base this process is configured with: [`RUNTIME_URL_ENV`], else
/// the identity adapter's base. `None` when neither is set.
pub fn runtime_url_from_env() -> Option<Result<Url, String>> {
    [RUNTIME_URL_ENV, FEDERATED_IDENTITY_ADAPTER_ENV]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .map(|value| parse_runtime_url(&value))
}

/// The URL of `route` under the runtime `base`.
pub fn route_url(base: &Url, route: &str) -> String {
    format!(
        "{}{ROUTE_PREFIX}{route}",
        base.as_str().trim_end_matches('/')
    )
}

/// The only runtime URLs an agent's processes get NIP-98 proofs for: reads of
/// its own drafts and of its community's models. Not [`SUBMIT_ROUTE`] nor
/// [`SUBMIT_CHANNEL_ROUTE`]: behind a boundary the boundary signs submissions
/// itself, with the requester of the turn (D95, D98).
pub fn agent_route_urls(base: &Url) -> Vec<Url> {
    [GET_ROUTE, MODEL_CATALOG_ROUTE]
        .into_iter()
        .filter_map(|route| Url::parse(&route_url(base, route)).ok())
        .collect()
}

/// The boundary's service and the turn token of this process, when the agent
/// runs behind a boundary: then submissions go through [`BOUNDARY_SUBMIT_PATH`].
pub fn boundary_from_env() -> Option<(String, String)> {
    let var = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    Some((var(BOUNDARY_SERVICE_ENV)?, var(BOUNDARY_TURN_ENV)?))
}

/// What the harness knows of the turn a submission comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnFacts {
    /// The channel of the turn; `None` in DMs and scheduled turns.
    pub channel: Option<uuid::Uuid>,
    /// The author of the event that started the turn (64-hex), as the harness
    /// resolved it; `None` for a turn without one.
    pub requester: Option<String>,
    /// That event's id (64-hex).
    pub source_event: Option<String>,
}

fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A version 8 UUID from the SHA-256 of `content`.
fn uuid_from(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 version 8 (custom), RFC variant.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// The `submit-agent-draft` body the boundary forwards for a CLI `body`: the
/// fields only the harness may set are dropped and set again from `turn`, and
/// with a requester the `request_id` is derived from it too, so a retry in the
/// same turn replays the draft and two people asking alike get one draft each.
pub fn forwarded_body(body: &[u8], turn: &TurnFacts) -> Result<Vec<u8>, String> {
    let mut fields = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(fields)) => fields,
        _ => return Err("the draft is not a JSON object".to_owned()),
    };
    for name in TURN_FIELDS {
        fields.remove(name);
    }
    if let Some(channel) = turn.channel {
        fields.insert("channel_id".into(), json!(channel.to_string()));
    }
    let requester = turn.requester.as_deref().filter(|key| hex64(key));
    if let Some(requester) = requester {
        let event = turn.source_event.as_deref().filter(|id| hex64(id));
        let request_id = fields
            .get("request_id")
            .and_then(Value::as_str)
            .ok_or("the draft has no request_id")?;
        let derived = uuid_from(&format!(
            "colmenis-agent-draft-turn\n{request_id}\n{requester}\n{}",
            event.unwrap_or_default()
        ));
        fields.insert("request_id".into(), json!(derived));
        fields.insert("requested_by_pubkey".into(), json!(requester));
        if let Some(event) = event {
            fields.insert("source_event_id".into(), json!(event));
        }
    }
    serde_json::to_vec(&Value::Object(fields)).map_err(|e| e.to_string())
}

/// A NIP-98 `Authorization` value (`Nostr <base64 event>`) for `POST url` with
/// `body`, signed now with `keys`: what the boundary sends the runtime.
pub fn post_proof(keys: &nostr::Keys, url: &str, body: &[u8]) -> Result<String, String> {
    use base64::Engine;
    use nostr::JsonUtil;
    let event = crate::federated_identity::nip98_event("POST", url, Some(body))
        .map_err(|e| e.to_string())?
        .sign_with_keys(keys)
        .map_err(|e| e.to_string())?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(event.as_json().as_bytes());
    Ok(format!("Nostr {encoded}"))
}

/// Whether the runtime takes `name` as an agent name (after trimming).
pub fn is_agent_name(name: &str) -> bool {
    let name = name.trim();
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b' ' | b'.' | b'-'))
}

fn agent_name(value: &str, label: &str) -> Result<String, CliError> {
    if !is_agent_name(value) {
        return Err(CliError::Usage(format!(
            "{label} {value:?} cannot be used: an agent name has 1 to {MAX_NAME_LEN} characters, \
             only letters A-Z, digits, spaces, '.', '-' and '_' (no accents or emoji). Nothing \
             was sent. Pick a name that fits and run the command again."
        )));
    }
    Ok(value.trim().to_owned())
}

fn nonblank(value: &str, label: &str) -> Result<String, CliError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(CliError::Usage(format!("{label} is required")));
    }
    Ok(value.to_owned())
}

fn channel(value: &str) -> Result<String, CliError> {
    let value = value.trim();
    uuid::Uuid::parse_str(value)
        .map_err(|_| CliError::Usage(format!("invalid channel UUID: {value}")))?;
    Ok(value.to_owned())
}

fn purpose(value: &str) -> Result<String, CliError> {
    let value = value.trim();
    let count = value.chars().count();
    if count == 0 || count > MAX_PURPOSE_CHARS || value.chars().any(char::is_control) {
        return Err(CliError::Usage(format!(
            "--purpose must be one line of 1 to {MAX_PURPOSE_CHARS} characters. Nothing was \
             sent."
        )));
    }
    Ok(value.to_owned())
}

/// The channels to join: the source channel first, each once, at most
/// [`MAX_JOIN_CHANNELS`].
fn join_channels(source: &str, join: &[String]) -> Result<Option<Vec<String>>, CliError> {
    if join.is_empty() {
        return Ok(None);
    }
    let mut channels = vec![channel(source)?];
    for id in join {
        let id = channel(id)?;
        if !channels.contains(&id) {
            channels.push(id);
        }
    }
    if channels.len() > MAX_JOIN_CHANNELS {
        return Err(CliError::Usage(format!(
            "a draft proposes at most {MAX_JOIN_CHANNELS} channels, the current one included. \
             Nothing was sent."
        )));
    }
    Ok(Some(channels))
}

/// A `submit-agent-draft` body.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Submission {
    pub request_id: String,
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// The channels the proposed agent should join (create drafts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_ids: Option<Vec<String>>,
}

/// What `draft-create` may add besides name and instructions.
#[derive(Debug, Default)]
pub(crate) struct CreateExtras<'a> {
    pub purpose: Option<&'a str>,
    /// `--join-channel`: channels besides the current one.
    pub join: &'a [String],
    /// `--model`, the recommended model (D96); only with `reasoning_effort`.
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
}

/// The changes `draft-update` can put in a saved draft.
#[derive(Debug, Default)]
pub(crate) struct UpdateChanges<'a> {
    pub name: Option<&'a str>,
    pub instructions: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
}

impl Submission {
    pub(crate) fn create(
        agent_hex: &str,
        channel_id: &str,
        name: &str,
        instructions: &str,
        extras: CreateExtras<'_>,
    ) -> Result<Self, CliError> {
        let (model_id, reasoning_effort) = model_pair(extras.model, extras.reasoning_effort)?;
        Ok(Self {
            request_id: String::new(),
            action: "create",
            target_agent_name: None,
            agent_name: Some(agent_name(name, "display name")?),
            purpose: extras.purpose.map(purpose).transpose()?,
            agent_instructions: Some(nonblank(instructions, "system prompt")?),
            model_id,
            reasoning_effort,
            channel_id: Some(channel(channel_id)?),
            channel_ids: join_channels(channel_id, extras.join)?,
        }
        .identified(agent_hex))
    }

    /// `None` when none of the changes is one the runtime stores.
    pub(crate) fn update(
        agent_hex: &str,
        channel_id: &str,
        target: &str,
        changes: UpdateChanges<'_>,
    ) -> Result<Option<Self>, CliError> {
        let (model_id, reasoning_effort) = model_pair(changes.model, changes.reasoning_effort)?;
        let submission = Self {
            request_id: String::new(),
            action: "update",
            target_agent_name: Some(agent_name(target, "agent name")?),
            agent_name: changes
                .name
                .map(|name| agent_name(name, "display name"))
                .transpose()?,
            purpose: None,
            agent_instructions: changes
                .instructions
                .map(|text| nonblank(text, "system prompt"))
                .transpose()?,
            model_id,
            reasoning_effort,
            channel_id: Some(channel(channel_id)?),
            channel_ids: None,
        };
        if submission.agent_name.is_none()
            && submission.agent_instructions.is_none()
            && submission.model_id.is_none()
        {
            return Ok(None);
        }
        Ok(Some(submission.identified(agent_hex)))
    }

    /// With a `request_id` derived from the agent and the content: the same
    /// draft sent again is the same request, which the runtime answers with the
    /// draft it already has instead of storing a second one.
    fn identified(mut self, agent_hex: &str) -> Self {
        self.request_id = String::new();
        let content = serde_json::to_string(&self).unwrap_or_default();
        self.request_id = uuid_from(&format!("colmenis-agent-draft\n{agent_hex}\n{content}"));
        self
    }

    pub(crate) fn body(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// `--model` with `--reasoning-effort`: both or neither (the runtime's rule).
type ModelPair = (Option<String>, Option<String>);

fn model_pair(model: Option<&str>, effort: Option<&str>) -> Result<ModelPair, CliError> {
    match (model, effort) {
        (Some(model), Some(effort)) => Ok((
            Some(nonblank(model, "model")?),
            Some(nonblank(effort, "reasoning effort")?),
        )),
        (None, None) => Ok((None, None)),
        _ => Err(CliError::Usage(
            "--model and --reasoning-effort go together: give both or neither. Nothing was sent."
                .into(),
        )),
    }
}

/// What a call to the runtime came to.
#[derive(Debug)]
pub(crate) enum Answer {
    /// A 2xx JSON object.
    Ok(Value),
    /// The runtime decided: the message says what it means for the agent.
    Refused(CliError),
    /// Nothing usable came back: network, 5xx, a route not served, or a signer
    /// that does not sign for the runtime.
    Unreachable(String),
}

/// Which call a refusal answers, for its message.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Call<'a> {
    Submit {
        target: Option<&'a str>,
    },
    /// `submit-channel-draft` (COL-450).
    SubmitChannel,
    Get {
        draft_id: &'a str,
    },
    /// `get-agent-model-catalog`.
    Catalog,
}

/// Where a submission goes.
#[derive(Debug, Clone)]
pub(crate) enum Route<'a> {
    /// Straight to the runtime `url`, with this agent's own NIP-98 proof.
    Direct(&'a str),
    /// To the boundary's `path` ([`BOUNDARY_SUBMIT_PATH`] or
    /// [`BOUNDARY_SUBMIT_CHANNEL_PATH`]) at `service` with the turn `token`;
    /// the boundary signs and forwards it to the runtime.
    Boundary {
        service: &'a str,
        token: &'a str,
        path: &'a str,
    },
}

/// [`call`] for `route`.
pub(crate) async fn submit(
    client: &ColmenisClient,
    route: Route<'_>,
    body: &[u8],
    kind: Call<'_>,
    delays: &[Duration],
) -> Answer {
    let (service, token, path) = match route {
        Route::Direct(url) => return call(client, url, body, kind, delays).await,
        Route::Boundary {
            service,
            token,
            path,
        } => (service, token, path),
    };
    let url = format!("http://{service}{path}");
    let http = reqwest::Client::new();
    let mut delays = delays.iter();
    loop {
        let sent = http
            .post(&url)
            .header(TURN_HEADER, token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(45))
            .body(body.to_vec())
            .send()
            .await;
        let answer = match sent {
            Ok(response) => {
                let status = response.status().as_u16();
                match response.bytes().await {
                    Ok(bytes) => interpret(kind, status, &bytes),
                    Err(error) => Answer::Unreachable(error.to_string()),
                }
            }
            Err(error) => Answer::Unreachable(format!(
                "the agent's credential boundary did not answer ({error})"
            )),
        };
        match (&answer, delays.next()) {
            (Answer::Unreachable(_), Some(delay)) => tokio::time::sleep(*delay).await,
            _ => return answer,
        }
    }
}

/// POST `body` to `url`, signed by this agent, retrying what the runtime could
/// not answer after each of `delays`.
pub(crate) async fn call(
    client: &ColmenisClient,
    url: &str,
    body: &[u8],
    kind: Call<'_>,
    delays: &[Duration],
) -> Answer {
    let mut delays = delays.iter();
    loop {
        // A fresh proof each attempt: the runtime accepts one only within 60 s.
        let authorization = match client.key_proof("POST", url, body).await {
            Ok(authorization) => authorization,
            Err(error) => {
                return Answer::Unreachable(format!(
                    "this agent's signer does not sign requests for the agent runtime ({error})"
                ))
            }
        };
        let answer = match client.post_signed_json(url, authorization, body).await {
            Ok((status, bytes)) => interpret(kind, status, &bytes),
            Err(error) => Answer::Unreachable(error.to_string()),
        };
        match (&answer, delays.next()) {
            (Answer::Unreachable(_), Some(delay)) => tokio::time::sleep(*delay).await,
            _ => return answer,
        }
    }
}

fn detail(text: &str) -> String {
    let text = text.trim();
    let mut short: String = text.chars().take(MAX_DETAIL_CHARS).collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

/// The meaning of the runtime's answer `status` + `bytes` to `call`.
pub(crate) fn interpret(call: Call<'_>, status: u16, bytes: &[u8]) -> Answer {
    let body: Option<Value> = serde_json::from_slice(bytes).ok();
    if (200..300).contains(&status) {
        return match body {
            Some(body @ Value::Object(_)) => Answer::Ok(body),
            _ if matches!(call, Call::Catalog) => {
                Answer::Unreachable("the agent runtime's catalog could not be read".into())
            }
            _ => Answer::Refused(CliError::DeliveryUnknown(
                "the agent runtime's answer could not be read, so it is not known whether the \
                 draft was saved. Running the same command again is safe: the runtime \
                 recognizes the same draft and does not store it twice."
                    .into(),
            )),
        };
    }
    let error = body.as_ref().and_then(|body| body.get("error"));
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str);
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(detail)
        .unwrap_or_default();
    if status >= 500 {
        return Answer::Unreachable(format!(
            "the agent runtime is unavailable (HTTP {status}{})",
            code.map(|code| format!(", {code}")).unwrap_or_default()
        ));
    }
    // A route the deployment does not serve answers without the envelope.
    if matches!(status, 404 | 405) && code.is_none() {
        return Answer::Unreachable(format!(
            "the agent runtime does not serve agent drafts here (HTTP {status})"
        ));
    }
    let nothing = "Nothing was created or changed.";
    Answer::Refused(match (status, code) {
        (401, _) => CliError::Auth(format!(
            "the agent runtime did not accept this agent's signed request (invalid_proof). \
             {nothing} Check that this machine's clock is right; if it is, tell the user the \
             draft could not be sent."
        )),
        (403, Some("organization_suspended")) => CliError::Auth(format!(
            "the organization is suspended, so the agent runtime takes no drafts \
             (organization_suspended). {nothing} Tell the user to contact their organization's \
             administrator."
        )),
        (403, _) => CliError::Auth(format!(
            "the agent runtime does not count this agent as an active agent of its \
             organization, so it refused the request (authorization_denied). {nothing} Tell \
             the user; do not retry."
        )),
        (404, _) => match call {
            Call::Submit { target } => CliError::NotFound(format!(
                "no agent named {:?} belongs to your owner in this organization (not_found). \
                 {nothing} Ask the user for the agent's exact name.",
                target.unwrap_or_default()
            )),
            Call::SubmitChannel => CliError::NotFound(format!(
                "the agent runtime did not find what this channel proposal refers to \
                 (not_found): {message}. {nothing} Tell the user."
            )),
            Call::Get { draft_id } => CliError::NotFound(format!(
                "this agent has no draft {draft_id} (not_found). Use the draft_id printed by \
                 `colmenis agents draft-create`, `draft-update` or `colmenis channels create`."
            )),
            Call::Catalog => CliError::NotFound(format!(
                "the agent runtime found no model catalog for this agent (not_found): \
                 {message}. Do not recommend a model; tell the user."
            )),
        },
        (409, Some("idempotency_key_reused")) => CliError::Conflict(format!(
            "the runtime already holds a different draft under this request id \
             (idempotency_key_reused). {nothing} Do not send it again; tell the user."
        )),
        (429, Some("too_many_pending_drafts")) => CliError::Conflict(format!(
            "too many drafts are already waiting for review: 5 drafts of this agent, or 10 for \
             the person who asked (too_many_pending_drafts). This draft was not saved. {nothing} Do \
             not send another draft: tell the user to accept or reject the pending drafts in \
             Colmenis first."
        )),
        (409, code) => CliError::Conflict(format!(
            "the agent runtime refused the request ({}): {message}. {nothing}",
            code.unwrap_or("conflict")
        )),
        (422, Some("requester_not_member")) if matches!(call, Call::SubmitChannel) => {
            CliError::Auth(format!(
                "only admins and members of this community can have channels proposed for them, \
                 and the person who asked is not one (requester_not_member). {nothing} Do not \
                 retry: tell the person to ask a community admin."
            ))
        }
        (422, Some("requester_not_member")) => CliError::Auth(format!(
            "only admins and members of this community can have agents created for them, and \
             the person who asked is not one (requester_not_member). {nothing} Do not retry: \
             tell the person to ask a community admin."
        )),
        (422, Some(code @ ("model_not_offered" | "effort_unsupported"))) => {
            CliError::Usage(format!(
                "this community does not offer that model with that reasoning effort ({code}). \
                 {nothing} Run `colmenis agents models` and send the draft again with a model \
                 `id` and one of its `supported_reasoning_efforts` copied from that list, or \
                 without --model and --reasoning-effort."
            ))
        }
        (422, Some("channel_mismatch")) => CliError::Usage(format!(
            "the agent runtime could not confirm that you and the person who asked are members \
             of this channel (channel_mismatch). {nothing} Do not retry; tell the person."
        )),
        (400 | 422, _) => CliError::Usage(format!(
            "the agent runtime refused the draft as invalid: {message}. {nothing} Fix the \
             request and run the command again."
        )),
        _ => CliError::Relay {
            status,
            body: detail(&String::from_utf8_lossy(bytes)),
        },
    })
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

/// Who reviews a draft: the person who asked (`resolver` "requester"), else
/// the owner.
fn reviewer(draft: &Value) -> &'static str {
    if text(draft, "resolver") == Some("requester") {
        "the person who asked for it"
    } else {
        "the owner"
    }
}

/// The note for a draft the runtime keeps and nobody resolved yet.
pub(crate) fn saved_note(draft_id: &str, reviewer: &str) -> String {
    format!(
        "DRAFT ONLY: nothing was created or changed yet. The draft is saved: {reviewer} can \
         review it as a form in Colmenis, edit it, and accept or reject it any time within 7 \
         days, also if they are offline now. Tell the user exactly that, and do not send this \
         draft again. Check it with `colmenis agents draft-status {draft_id}`; only when that \
         reports \"agent_exists\": true may you say the agent was created or changed."
    )
}

/// The output of `draft-create` / `draft-update` once the runtime has `answer`.
/// `not_saved` names the requested changes the runtime does not store.
pub(crate) fn saved_output(answer: &Value, owner_notified: bool, not_saved: &[&str]) -> Value {
    let draft = answer.get("draft").unwrap_or(&Value::Null);
    let draft_id = text(draft, "draft_id").unwrap_or_default();
    let status = text(draft, "status").unwrap_or("unknown");
    let mut message = if status == "pending" {
        saved_note(draft_id, reviewer(draft))
    } else {
        format!(
            "This same draft was sent before and is already {status}; nothing new was saved. \
             Run `colmenis agents draft-status {draft_id}` before telling the user anything \
             about the agent, and do not send this draft again."
        )
    };
    if !not_saved.is_empty() {
        message.push_str(&format!(
            " The draft does not carry the requested {} change: the owner makes those in \
             Colmenis. Tell the user.",
            not_saved.join(", ")
        ));
    }
    let shown = if status == "pending" {
        crate::agent_management::PENDING_OWNER_APPROVAL
    } else {
        status
    };
    let mut output = json!({
        "status": shown,
        "created": false,
        "saved": true,
        "draft_id": draft_id,
        "action": draft.get("action").cloned().unwrap_or(Value::Null),
        "reviewer": if reviewer(draft) == "the owner" { "owner" } else { "requester" },
        "request_id": draft.get("request_id").cloned().unwrap_or(Value::Null),
        "expires_at": draft.get("expires_at").cloned().unwrap_or(Value::Null),
        "owner_notified": owner_notified,
        "message": message,
    });
    if !not_saved.is_empty() {
        output["not_saved"] = json!(not_saved);
    }
    output
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The output of `draft-status` for a `get-agent-draft` answer.
pub(crate) fn status_output(answer: &Value) -> Value {
    let draft = answer.get("draft").unwrap_or(&Value::Null);
    if text(draft, "kind") == Some("channel") {
        return channel_status_output(answer);
    }
    let agent = answer.get("agent").filter(|agent| agent.is_object());
    let draft_id = text(draft, "draft_id").unwrap_or_default();
    let status = text(draft, "status").unwrap_or("unknown");
    let action = text(draft, "action").unwrap_or_default();
    let exists = agent
        .and_then(|agent| agent.get("exists"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let approved = status == "approved";
    let name = agent
        .and_then(|agent| text(agent, "agent_name"))
        .or_else(|| draft.get("payload").and_then(|p| text(p, "agent_name")))
        .unwrap_or("the agent");
    let expires_at = text(draft, "expires_at").unwrap_or("the end of its 7 days");
    let who = reviewer(draft);
    let message = match (status, action, exists) {
        ("approved", "create", true) => format!(
            "{} accepted this draft: the agent \"{name}\" now exists. You may tell the user it \
             was created.",
            capitalized(who)
        ),
        ("approved", _, true) => format!(
            "{} approved this draft: the agent \"{name}\" was changed. You may tell the user \
             the change was made.",
            capitalized(who)
        ),
        ("approved", _, false) => format!(
            "{} approved this draft, but its agent does not exist now (it was deleted). Tell \
             the user; do not say the agent exists.",
            capitalized(who)
        ),
        ("pending", ..) => format!(
            "Still waiting for review by {who} (the draft expires at {expires_at}). Nothing \
             was created or changed yet: do not say it was. Do not send the draft again; check \
             later with `colmenis agents draft-status {draft_id}`."
        ),
        ("pending_admin_approval", ..) => format!(
            "{} accepted it, but may not create agents in this community, so the draft now \
             waits for the community's administrators (until {expires_at}). Nothing was \
             created yet: do not say it was. Tell the user an administrator has to approve it; \
             do not send the draft again. Check later with `colmenis agents draft-status \
             {draft_id}`.",
            capitalized(who)
        ),
        ("rejected", ..) => format!(
            "{} rejected this draft. Nothing was created or changed. Tell the user; send a new \
             draft only if they ask for one.",
            capitalized(who)
        ),
        ("expired", ..) => format!(
            "The draft expired after 7 days without being accepted by {who}. Nothing was \
             created or changed. Tell the user; send a new draft only if they ask for one."
        ),
        _ => format!(
            "The draft's status is {status:?}. Do not say the agent exists; tell the user the \
             draft's state is unclear."
        ),
    };
    json!({
        "draft_id": draft_id,
        "status": status,
        "action": action,
        "agent_exists": exists,
        "created": approved && action == "create" && exists,
        "updated": approved && action == "update" && exists,
        "agent": agent.cloned().unwrap_or(Value::Null),
        "expires_at": draft.get("expires_at").cloned().unwrap_or(Value::Null),
        "resolved_at": draft.get("resolved_at").cloned().unwrap_or(Value::Null),
        "message": message,
    })
}

// ── Channel drafts (COL-450, ADR D98) ─────────────────────────────────────────

/// Whether `error` is the relay's refusal of a kind:9007 signed by an agent
/// key ([`AGENT_CHANNEL_CREATION_REFUSAL`]): the agent proposes the channel
/// instead. The HTTP bridge answers it as a 400 whose `error` is the message.
pub fn is_agent_channel_creation_refusal(error: &CliError) -> bool {
    matches!(error, CliError::Relay { body, .. } if body.contains(AGENT_CHANNEL_CREATION_REFUSAL))
}

fn channel_key(value: &str, flag: &str) -> Result<String, CliError> {
    let key = value.trim().to_ascii_lowercase();
    if !hex64(&key) {
        return Err(CliError::Usage(format!(
            "{flag} {value:?} is not a public key: give the 64-character hex key. Nothing was \
             sent."
        )));
    }
    Ok(key)
}

/// The `--member` and `--agent` keys of `channels create`: lowercase 64-hex,
/// each once (a key given as both stays a member), at most
/// [`MAX_CHANNEL_KEYS`] together.
pub fn channel_keys(
    members: &[String],
    agents: &[String],
) -> Result<(Vec<String>, Vec<String>), CliError> {
    let mut member_keys: Vec<String> = Vec::new();
    for value in members {
        let key = channel_key(value, "--member")?;
        if !member_keys.contains(&key) {
            member_keys.push(key);
        }
    }
    let mut agent_keys: Vec<String> = Vec::new();
    for value in agents {
        let key = channel_key(value, "--agent")?;
        if !member_keys.contains(&key) && !agent_keys.contains(&key) {
            agent_keys.push(key);
        }
    }
    if member_keys.len() + agent_keys.len() > MAX_CHANNEL_KEYS {
        return Err(CliError::Usage(format!(
            "a channel starts with at most {MAX_CHANNEL_KEYS} people and agents besides you \
             (--member and --agent together). Nothing was sent."
        )));
    }
    Ok((member_keys, agent_keys))
}

/// A `submit-channel-draft` body.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ChannelSubmission {
    /// Derived from the agent and the content, like an agent draft's.
    pub request_id: String,
    /// The channel name as the relay stores it.
    pub channel_name: String,
    /// One line, from `--description`; becomes the channel's `about`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// `open` or `private`.
    pub visibility: String,
    /// `stream` or `forum`.
    pub channel_type: String,
    /// People to add.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub member_pubkeys: Vec<String>,
    /// Agents to add.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub agent_pubkeys: Vec<String>,
}

impl ChannelSubmission {
    /// The proposal of `channels create` by the agent `agent_hex`. `members`
    /// and `agents` are already checked by [`channel_keys`].
    pub fn new(
        agent_hex: &str,
        name: &str,
        description: Option<&str>,
        visibility: &str,
        channel_type: &str,
        members: Vec<String>,
        agents: Vec<String>,
    ) -> Result<Self, CliError> {
        let channel_name = colmenis_core::channel::canonical_channel_name(name);
        if let Some(why) = colmenis_core::channel::channel_name_error(channel_name) {
            return Err(CliError::Usage(format!(
                "invalid channel name {name:?}: {why}. Nothing was sent."
            )));
        }
        if channel_name.chars().any(char::is_control) {
            return Err(CliError::Usage(format!(
                "invalid channel name {name:?}: it has control characters. Nothing was sent."
            )));
        }
        let purpose = match description.map(str::trim) {
            None => None,
            Some(text)
                if (1..=MAX_PURPOSE_CHARS).contains(&text.chars().count())
                    && !text.chars().any(char::is_control) =>
            {
                Some(text.to_owned())
            }
            Some(_) => {
                return Err(CliError::Usage(format!(
                    "--description must be one line of 1 to {MAX_PURPOSE_CHARS} characters to \
                     propose the channel. Nothing was created; run the command again with a \
                     shorter description."
                )))
            }
        };
        let mut submission = Self {
            request_id: String::new(),
            channel_name: channel_name.to_owned(),
            purpose,
            visibility: visibility.to_owned(),
            channel_type: channel_type.to_owned(),
            member_pubkeys: members,
            agent_pubkeys: agents,
        };
        let content = serde_json::to_string(&submission).unwrap_or_default();
        submission.request_id =
            uuid_from(&format!("colmenis-channel-draft\n{agent_hex}\n{content}"));
        Ok(submission)
    }

    /// The JSON body.
    pub fn body(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// Who accepts a channel proposal, in Spanish, capitalized.
fn reviewer_es(draft: &Value) -> &'static str {
    if text(draft, "resolver") == Some("requester") {
        "La persona que lo pidió"
    } else {
        "El dueño de este agente"
    }
}

/// The output of `channels create` once the runtime saved the proposal.
pub(crate) fn channel_saved_output(answer: &Value, channel_name: &str) -> Value {
    let draft = answer.get("draft").unwrap_or(&Value::Null);
    let draft_id = text(draft, "draft_id").unwrap_or_default();
    let status = text(draft, "status").unwrap_or("unknown");
    let message = if status == "pending" {
        format!(
            "Propuesta enviada: el canal \"{channel_name}\" todavía no existe. {} debe aceptar \
             la propuesta en Colmenis, donde puede revisarla y editarla, dentro de 7 días, \
             aunque ahora no esté conectada. Díselo así al usuario y no envíes la propuesta otra \
             vez. Consulta su estado con `colmenis agents draft-status {draft_id}`: solo cuando \
             indique \"channel_exists\": true puedes decir que el canal existe.",
            reviewer_es(draft)
        )
    } else {
        format!(
            "Esta misma propuesta ya se había enviado y está {status}; no se guardó nada nuevo. \
             Ejecuta `colmenis agents draft-status {draft_id}` antes de decir nada sobre el \
             canal y no envíes la propuesta otra vez."
        )
    };
    json!({
        "status": if status == "pending" { "proposed" } else { status },
        "created": false,
        "channel_exists": false,
        "saved": true,
        "kind": "channel",
        "draft_id": draft_id,
        "channel_name": channel_name,
        "reviewer": if reviewer(draft) == "the owner" { "owner" } else { "requester" },
        "request_id": draft.get("request_id").cloned().unwrap_or(Value::Null),
        "expires_at": draft.get("expires_at").cloned().unwrap_or(Value::Null),
        "message": message,
    })
}

/// The output of `draft-status` for a channel draft: `channel_exists` only once
/// the runtime names the created channel.
pub(crate) fn channel_status_output(answer: &Value) -> Value {
    let draft = answer.get("draft").unwrap_or(&Value::Null);
    let channel_id = answer
        .get("channel")
        .filter(|channel| channel.is_object())
        .and_then(|channel| text(channel, "channel_id"));
    let draft_id = text(draft, "draft_id").unwrap_or_default();
    let status = text(draft, "status").unwrap_or("unknown");
    let name = ["form", "payload"]
        .iter()
        .filter_map(|field| draft.get(*field))
        .find_map(|fields| text(fields, "channel_name"))
        .unwrap_or("the channel");
    let expires_at = text(draft, "expires_at").unwrap_or("the end of its 7 days");
    let who = reviewer(draft);
    let message = match (status, channel_id) {
        ("approved", Some(id)) => format!(
            "{} accepted this proposal: the channel \"{name}\" now exists (channel_id {id}). You \
             may tell the user it was created.",
            capitalized(who)
        ),
        ("pending", _) => format!(
            "Still waiting for {who} to accept this channel proposal (it expires at \
             {expires_at}). The channel does not exist yet: do not say it does. Do not send the \
             proposal again; check later with `colmenis agents draft-status {draft_id}`."
        ),
        ("rejected", _) => format!(
            "{} rejected this channel proposal. The channel was not created. Tell the user; \
             propose it again only if they ask.",
            capitalized(who)
        ),
        ("expired", _) => format!(
            "The proposal expired after 7 days without being accepted by {who}. The channel was \
             not created. Tell the user; propose it again only if they ask."
        ),
        _ => format!(
            "The proposal's status is {status:?} and the runtime names no channel. Do not say \
             the channel exists; tell the user its state is unclear."
        ),
    };
    let mut output = json!({
        "draft_id": draft_id,
        "kind": "channel",
        "status": status,
        "channel_exists": channel_id.is_some(),
        "channel_name": name,
        "expires_at": draft.get("expires_at").cloned().unwrap_or(Value::Null),
        "resolved_at": draft.get("resolved_at").cloned().unwrap_or(Value::Null),
        "message": message,
    });
    if let Some(id) = channel_id {
        output["channel_id"] = json!(id);
    }
    output
}

/// Propose a channel the relay refused to let this agent create: save it in
/// the agent `runtime` through the `boundary` (service, turn token) when the
/// agent runs behind one, else with this agent's own proof. Returns the
/// output of `channels create`.
pub(crate) async fn propose_channel(
    client: &ColmenisClient,
    submission: &ChannelSubmission,
    runtime: Option<Url>,
    boundary: Option<(String, String)>,
    delays: &[Duration],
) -> Result<Value, CliError> {
    let Some(runtime) = runtime else {
        return Err(CliError::Usage(format!(
            "this community does not let agents create channels: an agent proposes them and the \
             person who asked creates them in Colmenis. This agent has no agent runtime \
             ({RUNTIME_URL_ENV} or {FEDERATED_IDENTITY_ADAPTER_ENV}), so the proposal could not \
             be sent. Nothing was created: do not say the channel exists; tell the user to \
             create it in Colmenis."
        )));
    };
    let url = route_url(&runtime, SUBMIT_CHANNEL_ROUTE);
    let route = match &boundary {
        Some((service, token)) => Route::Boundary {
            service,
            token,
            path: BOUNDARY_SUBMIT_CHANNEL_PATH,
        },
        None => Route::Direct(&url),
    };
    let body = submission.body();
    match submit(client, route, &body, Call::SubmitChannel, delays).await {
        Answer::Ok(answer) => Ok(channel_saved_output(&answer, &submission.channel_name)),
        Answer::Refused(error) => Err(error),
        Answer::Unreachable(why) => Err(CliError::Unavailable(format!(
            "{why}. This community does not let agents create channels, and the channel \
             proposal could not be saved. Nothing was created: do not say the channel exists; \
             tell the user and try again later."
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use base64::Engine;
    use nostr::JsonUtil;

    const AGENT: &str = "aa";
    const CHANNEL: &str = "7c07e659-3610-42f4-9a5e-1e9973c09da9";
    const DRAFT: &str = "0193f0b4-0000-7000-8000-000000000001";

    fn create() -> Submission {
        Submission::create(
            AGENT,
            CHANNEL,
            " Research helper ",
            "Find sources.",
            CreateExtras::default(),
        )
        .unwrap()
    }

    #[test]
    fn runtime_urls_are_exact() {
        let base = parse_runtime_url("https://builderlab.example/api/goose/").unwrap();
        assert_eq!(
            route_url(&base, SUBMIT_ROUTE),
            "https://builderlab.example/api/goose/v3/beekeeper/submit-agent-draft"
        );
        let bare = parse_runtime_url("https://runtime.example").unwrap();
        assert_eq!(
            route_url(&bare, GET_ROUTE),
            "https://runtime.example/v3/beekeeper/get-agent-draft"
        );
        assert_eq!(
            route_url(&base, SUBMIT_CHANNEL_ROUTE),
            "https://builderlab.example/api/goose/v3/beekeeper/submit-channel-draft"
        );
        // Submissions are signed by the boundary, never for the agent's processes.
        let urls: Vec<String> = agent_route_urls(&base).iter().map(Url::to_string).collect();
        assert_eq!(
            urls,
            [
                "https://builderlab.example/api/goose/v3/beekeeper/get-agent-draft",
                "https://builderlab.example/api/goose/v3/beekeeper/get-agent-model-catalog",
            ]
        );
        for bad in [
            "builderlab.example",
            "ftp://builderlab.example",
            "https://a@builderlab.example",
            "https://builderlab.example/api?x=1",
            "https://builderlab.example/#a",
        ] {
            assert!(parse_runtime_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_follow_the_runtime_rule() {
        let (longest, too_long) = ("x".repeat(64), "x".repeat(65));
        for good in ["Scout", "Research helper", "a.b-c_d 9", longest.as_str()] {
            assert!(is_agent_name(good), "{good}");
        }
        for bad in [
            "",
            "  ",
            "Investigación",
            "Bot 🤖",
            "a/b",
            too_long.as_str(),
        ] {
            assert!(!is_agent_name(bad), "{bad}");
        }
        let error = Submission::create(
            AGENT,
            CHANNEL,
            "Investigación",
            "Help",
            CreateExtras::default(),
        )
        .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.to_string().contains("1 to 64 characters"));
        assert!(error.to_string().contains("Nothing was sent"));
    }

    #[test]
    fn a_create_carries_the_contract_fields_and_a_stable_request_id() {
        let submission = create();
        let body: Value = serde_json::from_slice(&submission.body()).unwrap();
        assert_eq!(body["action"], "create");
        assert_eq!(body["agent_name"], "Research helper");
        assert_eq!(body["agent_instructions"], "Find sources.");
        assert_eq!(body["channel_id"], CHANNEL);
        assert!(body.get("target_agent_name").is_none());
        assert!(body.get("model_id").is_none());
        let id = uuid::Uuid::parse_str(body["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(id.get_version_num(), 8);
        // The same draft is the same request; other content or another agent is not.
        assert_eq!(create().request_id, submission.request_id);
        let other = Submission::create(
            AGENT,
            CHANNEL,
            "Research helper",
            "Other.",
            CreateExtras::default(),
        )
        .unwrap();
        assert_ne!(other.request_id, submission.request_id);
        let other_agent = Submission::create(
            "bb",
            CHANNEL,
            "Research helper",
            "Find sources.",
            CreateExtras::default(),
        )
        .unwrap();
        assert_ne!(other_agent.request_id, submission.request_id);
        assert!(
            Submission::create(AGENT, "general", "Scout", "Help", CreateExtras::default()).is_err()
        );
    }

    /// COL-452: the recommended model reaches the draft's form (D96).
    #[test]
    fn a_create_carries_the_recommended_model_with_its_effort() {
        let extras = CreateExtras {
            model: Some(" claude-haiku "),
            reasoning_effort: Some("low"),
            ..Default::default()
        };
        let submission = Submission::create(AGENT, CHANNEL, "Scout", "Help", extras).unwrap();
        let body: Value = serde_json::from_slice(&submission.body()).unwrap();
        assert_eq!(body["model_id"], "claude-haiku");
        assert_eq!(body["reasoning_effort"], "low");
        let plain =
            Submission::create(AGENT, CHANNEL, "Scout", "Help", CreateExtras::default()).unwrap();
        assert_ne!(plain.request_id, submission.request_id);

        for (model, effort) in [(Some("claude-haiku"), None), (None, Some("low"))] {
            let extras = CreateExtras {
                model,
                reasoning_effort: effort,
                ..Default::default()
            };
            let error = Submission::create(AGENT, CHANNEL, "Scout", "Help", extras).unwrap_err();
            assert!(error.to_string().contains("go together"), "{error}");
        }
    }

    #[test]
    fn an_update_names_its_target_and_keeps_model_and_effort_together() {
        let changes = UpdateChanges {
            name: Some("Scout two"),
            model: Some("claude-sonnet"),
            reasoning_effort: Some("medium"),
            ..Default::default()
        };
        let submission = Submission::update(AGENT, CHANNEL, "Scout", changes)
            .unwrap()
            .unwrap();
        assert_eq!(submission.action, "update");
        assert_eq!(submission.target_agent_name.as_deref(), Some("Scout"));
        assert_eq!(submission.agent_name.as_deref(), Some("Scout two"));
        assert_eq!(submission.model_id.as_deref(), Some("claude-sonnet"));
        assert_eq!(submission.reasoning_effort.as_deref(), Some("medium"));

        let half = UpdateChanges {
            model: Some("claude-sonnet"),
            ..Default::default()
        };
        let error = Submission::update(AGENT, CHANNEL, "Scout", half).unwrap_err();
        assert!(error.to_string().contains("go together"));

        // Nothing the runtime stores: the caller falls back to the live frame.
        let none = Submission::update(AGENT, CHANNEL, "Scout", UpdateChanges::default());
        assert!(none.unwrap().is_none());

        let bad = UpdateChanges {
            instructions: Some("x"),
            ..Default::default()
        };
        assert!(Submission::update(AGENT, CHANNEL, "Scout/1", bad).is_err());
    }

    fn envelope(code: &str) -> Vec<u8> {
        json!({"error": {"code": code, "message": "m"}, "correlation_id": "c"})
            .to_string()
            .into_bytes()
    }

    fn refused(call: Call<'_>, status: u16, code: &str) -> CliError {
        match interpret(call, status, &envelope(code)) {
            Answer::Refused(error) => error,
            other => panic!("{status} {code}: {other:?}"),
        }
    }

    #[test]
    fn refusals_tell_the_agent_what_to_do() {
        let submit = Call::Submit {
            target: Some("Scout"),
        };
        let get = Call::Get { draft_id: DRAFT };

        let error = refused(submit, 429, "too_many_pending_drafts");
        assert!(matches!(error, CliError::Conflict(_)));
        assert!(!crate::error::is_retryable_error(&error));
        let text = error.to_string();
        assert!(text.contains("5 drafts"));
        assert!(text.contains("was not saved"));
        assert!(text.contains("Do not send another draft"));

        let error = refused(submit, 409, "idempotency_key_reused");
        assert!(matches!(error, CliError::Conflict(_)));
        assert!(error.to_string().contains("Do not send it again"));

        let error = refused(submit, 403, "organization_suspended");
        assert!(matches!(error, CliError::Auth(_)));
        assert!(error.to_string().contains("organization is suspended"));

        let error = refused(submit, 403, "authorization_denied");
        assert!(error
            .to_string()
            .contains("not count this agent as an active agent"));

        let error = refused(submit, 401, "invalid_proof");
        assert!(error.to_string().contains("clock"));

        let error = refused(submit, 404, "not_found");
        assert!(matches!(error, CliError::NotFound(_)));
        assert!(error.to_string().contains("\"Scout\""));

        let error = refused(get, 404, "not_found");
        assert!(error.to_string().contains(DRAFT));

        let error = refused(submit, 400, "invalid_request");
        assert!(matches!(error, CliError::Usage(_)));

        // A model the community does not offer points to its catalog.
        for code in ["model_not_offered", "effort_unsupported"] {
            let error = refused(submit, 422, code);
            assert!(matches!(error, CliError::Usage(_)), "{code}");
            let text = error.to_string();
            assert!(text.contains(code), "{code}");
            assert!(text.contains("colmenis agents models"), "{code}");
            assert!(
                text.contains("without --model and --reasoning-effort"),
                "{code}"
            );
        }

        let error = refused(Call::Catalog, 403, "authorization_denied");
        assert!(matches!(error, CliError::Auth(_)));
        assert!(matches!(
            interpret(Call::Catalog, 200, b"not json"),
            Answer::Unreachable(_)
        ));
        assert!(matches!(
            interpret(Call::Catalog, 503, &envelope("temporarily_unavailable")),
            Answer::Unreachable(_)
        ));

        for (status, body) in [
            (503, envelope("temporarily_unavailable")),
            (502, b"<html>bad gateway</html>".to_vec()),
            (404, b"".to_vec()),
        ] {
            assert!(
                matches!(interpret(submit, status, &body), Answer::Unreachable(_)),
                "{status}"
            );
        }
        assert!(matches!(
            interpret(submit, 201, b"not json"),
            Answer::Refused(CliError::DeliveryUnknown(_))
        ));
    }

    fn draft(status: &str, action: &str) -> Value {
        json!({
            "draft_id": DRAFT,
            "action": action,
            "status": status,
            "request_id": "r",
            "payload": {"agent_name": "Research helper"},
            "expires_at": "2026-12-31T10:00:00Z",
            "resolved_at": null,
        })
    }

    #[test]
    fn a_saved_draft_is_pending_with_its_id_and_the_status_command() {
        let output = saved_output(&json!({"draft": draft("pending", "create")}), false, &[]);
        assert_eq!(output["status"], "pending_owner_approval");
        assert_eq!(output["created"], false);
        assert_eq!(output["saved"], true);
        assert_eq!(output["draft_id"], DRAFT);
        assert_eq!(output["owner_notified"], false);
        let message = output["message"].as_str().unwrap();
        assert!(message.starts_with("DRAFT ONLY: nothing was created"));
        assert!(message.contains("any time within 7 days"));
        assert!(message.contains(&format!("colmenis agents draft-status {DRAFT}")));
        assert!(output.get("not_saved").is_none());

        let partial = saved_output(
            &json!({"draft": draft("pending", "update")}),
            true,
            &["runtime"],
        );
        assert_eq!(partial["not_saved"], json!(["runtime"]));
        assert!(partial["message"]
            .as_str()
            .unwrap()
            .contains("runtime change"));

        let replay = saved_output(&json!({"draft": draft("rejected", "create")}), true, &[]);
        assert_eq!(replay["status"], "rejected");
        assert!(replay["message"].as_str().unwrap().contains("draft-status"));
    }

    #[test]
    fn status_says_created_only_when_the_agent_exists() {
        let agent = json!({
            "agent_id": "a", "agent_name": "Research helper",
            "status": "unattested", "exists": true
        });
        let created = status_output(&json!({"draft": draft("approved", "create"), "agent": agent}));
        assert_eq!(created["created"], true);
        assert_eq!(created["agent_exists"], true);
        assert!(created["message"].as_str().unwrap().contains("now exists"));

        let updated = status_output(&json!({"draft": draft("approved", "update"), "agent": agent}));
        assert_eq!(updated["created"], false);
        assert_eq!(updated["updated"], true);

        let deleted = json!({
            "agent_id": "a", "agent_name": "Research helper",
            "status": "deleted", "exists": false
        });
        let gone = status_output(&json!({"draft": draft("approved", "create"), "agent": deleted}));
        assert_eq!(gone["created"], false);
        assert!(gone["message"].as_str().unwrap().contains("does not exist"));

        for (status, words) in [
            ("pending", "Still waiting"),
            ("pending_admin_approval", "community's administrators"),
            ("rejected", "rejected"),
            ("expired", "expired"),
            ("odd", "Do not say the agent exists"),
        ] {
            let output = status_output(&json!({"draft": draft(status, "create"), "agent": null}));
            assert_eq!(output["created"], false, "{status}");
            assert_eq!(output["agent_exists"], false, "{status}");
            assert!(
                output["message"].as_str().unwrap().contains(words),
                "{status}"
            );
        }
    }

    type Seen = Arc<Mutex<Vec<(HeaderMap, Bytes)>>>;

    async fn runtime(answers: Vec<(u16, Value)>) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let answers = Arc::new(Mutex::new(answers.into_iter()));
        let log = seen.clone();
        let app = axum::Router::new().route(
            "/api/goose/v3/beekeeper/{route}",
            axum::routing::post(move |headers: HeaderMap, body: Bytes| {
                let (log, answers) = (log.clone(), answers.clone());
                async move {
                    log.lock().unwrap().push((headers, body));
                    let (status, body) = answers.lock().unwrap().next().unwrap();
                    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}/api/goose"), seen)
    }

    fn client() -> ColmenisClient {
        let keys = nostr::Keys::generate();
        ColmenisClient::new(
            "http://127.0.0.1:9".into(),
            crate::credentials::Credentials::from_keys(keys),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_submission_is_signed_nip98_for_the_exact_url_and_body() {
        let (base, seen) = runtime(vec![
            (503, json!({"error": {"code": "temporarily_unavailable"}})),
            (201, json!({"draft": draft("pending", "create")})),
        ])
        .await;
        let base = parse_runtime_url(&base).unwrap();
        let url = route_url(&base, SUBMIT_ROUTE);
        let client = client();
        let submission = create();
        let body = submission.body();
        let delays = [Duration::ZERO; 2];
        let answer = call(&client, &url, &body, Call::Submit { target: None }, &delays).await;
        let Answer::Ok(answer) = answer else {
            panic!("{answer:?}")
        };
        assert_eq!(answer["draft"]["draft_id"], DRAFT);

        let seen = seen.lock().unwrap();
        // Retried once after the 503, with the same body and request id.
        assert_eq!(seen.len(), 2);
        for (headers, sent) in seen.iter() {
            assert_eq!(sent.as_ref(), body.as_slice());
            assert!(headers.get("x-auth-tag").is_none());
            assert!(headers.get("nostr-federated-identity").is_none());
            let proof = headers["authorization"].to_str().unwrap();
            let proof = proof.strip_prefix("Nostr ").unwrap();
            let event = base64::engine::general_purpose::STANDARD
                .decode(proof)
                .unwrap();
            let event = nostr::Event::from_json(std::str::from_utf8(&event).unwrap()).unwrap();
            event.verify().unwrap();
            assert_eq!(event.kind.as_u16(), 27235);
            assert_eq!(event.pubkey, client.public_key());
            let tags: Vec<Vec<String>> = event
                .tags
                .iter()
                .map(|tag| tag.as_slice().to_vec())
                .collect();
            assert!(tags.contains(&vec!["u".into(), url.clone()]));
            assert!(tags.contains(&vec!["method".into(), "POST".into()]));
            let payload = hex::encode(Sha256::digest(&body));
            assert!(tags.contains(&vec!["payload".into(), payload]));
        }
    }

    #[tokio::test]
    async fn a_refusal_is_not_retried() {
        let (base, seen) = runtime(vec![(
            429,
            json!({"error": {"code": "too_many_pending_drafts", "message": "m"}}),
        )])
        .await;
        let url = route_url(&parse_runtime_url(&base).unwrap(), SUBMIT_ROUTE);
        let body = create().body();
        let answer = call(
            &client(),
            &url,
            &body,
            Call::Submit { target: None },
            &[Duration::ZERO; 2],
        )
        .await;
        assert!(matches!(answer, Answer::Refused(CliError::Conflict(_))));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_runtime_is_reported_after_the_retries() {
        let (base, seen) =
            runtime(vec![(502, json!({})), (502, json!({})), (502, json!({}))]).await;
        let url = route_url(&parse_runtime_url(&base).unwrap(), GET_ROUTE);
        let body = json!({"draft_id": DRAFT}).to_string().into_bytes();
        let answer = call(
            &client(),
            &url,
            &body,
            Call::Get { draft_id: DRAFT },
            &[Duration::ZERO; 2],
        )
        .await;
        assert!(matches!(answer, Answer::Unreachable(_)));
        assert_eq!(seen.lock().unwrap().len(), 3);
    }
}

#[cfg(test)]
mod requester_tests {
    use super::*;

    const AGENT: &str = "aa";
    const CHANNEL: &str = "7c07e659-3610-42f4-9a5e-1e9973c09da9";
    const OTHER: &str = "0c1b7f2e-5d4a-4f3b-9c2d-1e0f9a8b7c6d";
    const TURN_CHANNEL: &str = "11111111-2222-4333-8444-555555555555";

    fn person(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn submission() -> Submission {
        Submission::create(
            AGENT,
            CHANNEL,
            "Research helper",
            "Find sources.",
            CreateExtras {
                purpose: Some(" Find sources for sales "),
                join: &[OTHER.to_owned(), CHANNEL.to_owned()],
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn forwarded(body: &[u8], turn: &TurnFacts) -> Value {
        serde_json::from_slice(&forwarded_body(body, turn).unwrap()).unwrap()
    }

    #[test]
    fn a_create_carries_purpose_and_the_channels_to_join() {
        let body: Value = serde_json::from_slice(&submission().body()).unwrap();
        assert_eq!(body["purpose"], "Find sources for sales");
        assert_eq!(body["channel_ids"], json!([CHANNEL, OTHER]));
        let plain =
            Submission::create(AGENT, CHANNEL, "Scout", "Help", CreateExtras::default()).unwrap();
        let plain: Value = serde_json::from_slice(&plain.body()).unwrap();
        assert!(plain.get("purpose").is_none());
        assert!(plain.get("channel_ids").is_none());

        let long = "x".repeat(MAX_PURPOSE_CHARS + 1);
        for bad in ["", "a\nb", long.as_str()] {
            let extras = CreateExtras {
                purpose: Some(bad),
                ..Default::default()
            };
            assert!(Submission::create(AGENT, CHANNEL, "Scout", "Help", extras).is_err());
        }
        let many: Vec<String> = (0..MAX_JOIN_CHANNELS)
            .map(|n| format!("7c07e659-3610-42f4-9a5e-1e9973c09d{n:02}"))
            .collect();
        let extras = CreateExtras {
            join: &many,
            ..Default::default()
        };
        assert!(Submission::create(AGENT, CHANNEL, "Scout", "Help", extras).is_err());
        let extras = CreateExtras {
            join: &["general".to_owned()],
            ..Default::default()
        };
        assert!(Submission::create(AGENT, CHANNEL, "Scout", "Help", extras).is_err());
    }

    #[test]
    fn the_boundary_sets_the_requester_and_the_channel_from_the_turn() {
        // What the model might try: naming someone else and another channel.
        let mut body: Value = serde_json::from_slice(&submission().body()).unwrap();
        body["requested_by_pubkey"] = json!(person(9));
        body["source_event_id"] = json!(person(8));
        let body = serde_json::to_vec(&body).unwrap();
        let original: Value = serde_json::from_slice(&body).unwrap();

        let turn = TurnFacts {
            channel: Some(uuid::Uuid::parse_str(TURN_CHANNEL).unwrap()),
            requester: Some(person(1)),
            source_event: Some(person(2)),
        };
        let sent = forwarded(&body, &turn);
        assert_eq!(sent["requested_by_pubkey"], json!(person(1)));
        assert_eq!(sent["source_event_id"], json!(person(2)));
        assert_eq!(sent["channel_id"], TURN_CHANNEL);
        assert_eq!(sent["agent_name"], "Research helper");
        assert_eq!(sent["channel_ids"], original["channel_ids"]);
        assert_ne!(sent["request_id"], original["request_id"]);
        // The same turn sends the same request: a retry replays the draft.
        assert_eq!(forwarded(&body, &turn)["request_id"], sent["request_id"]);
        // Another person asking alike gets their own draft.
        let other = TurnFacts {
            requester: Some(person(3)),
            ..turn.clone()
        };
        assert_ne!(forwarded(&body, &other)["request_id"], sent["request_id"]);
    }

    #[test]
    fn a_turn_without_an_author_has_no_requester() {
        let mut body: Value = serde_json::from_slice(&submission().body()).unwrap();
        body["requested_by_pubkey"] = json!(person(9));
        let body = serde_json::to_vec(&body).unwrap();
        let original: Value = serde_json::from_slice(&body).unwrap();
        let sent = forwarded(&body, &TurnFacts::default());
        assert!(sent.get("requested_by_pubkey").is_none());
        assert!(sent.get("source_event_id").is_none());
        // No channel in the turn: none is claimed.
        assert!(sent.get("channel_id").is_none());
        assert_eq!(sent["request_id"], original["request_id"]);
        // A malformed author is no author.
        let odd = TurnFacts {
            requester: Some("Z".repeat(64)),
            ..TurnFacts::default()
        };
        assert!(forwarded(&body, &odd).get("requested_by_pubkey").is_none());
        assert!(forwarded_body(b"[1]", &TurnFacts::default()).is_err());
    }

    #[test]
    fn the_boundary_proof_covers_the_exact_url_and_body() {
        use base64::Engine;
        use nostr::JsonUtil;
        let keys = nostr::Keys::generate();
        let url = "https://builderlab.example/api/goose/v3/beekeeper/submit-agent-draft";
        let proof = post_proof(&keys, url, b"{}").unwrap();
        let encoded = proof.strip_prefix("Nostr ").unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let event = nostr::Event::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
        event.verify().unwrap();
        assert_eq!(event.pubkey, keys.public_key());
        assert_eq!(event.kind.as_u16(), 27235);
        let tags: Vec<Vec<String>> = event.tags.iter().map(|t| t.as_slice().to_vec()).collect();
        assert!(tags.contains(&vec!["u".into(), url.into()]));
        assert!(tags.contains(&vec!["method".into(), "POST".into()]));
        let payload = hex::encode(Sha256::digest(b"{}"));
        assert!(tags.contains(&vec!["payload".into(), payload]));
    }

    fn envelope(code: &str) -> Vec<u8> {
        json!({"error": {"code": code, "message": "m"}})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn requester_refusals_tell_the_agent_what_to_do() {
        let submit = Call::Submit { target: None };
        let Answer::Refused(error) = interpret(submit, 422, &envelope("requester_not_member"))
        else {
            panic!("not refused")
        };
        let text = error.to_string();
        assert!(text.contains("only admins and members of this community"));
        assert!(text.contains("ask a community admin"));
        assert!(text.contains("Nothing was created"));
        let Answer::Refused(error) = interpret(submit, 422, &envelope("channel_mismatch")) else {
            panic!("not refused")
        };
        assert!(error.to_string().contains("channel_mismatch"));
    }

    #[test]
    fn the_reviewer_is_the_person_who_asked_when_there_is_one() {
        let draft = |resolver: &str, status: &str| {
            json!({"draft": {
                "draft_id": "d", "action": "create", "status": status, "resolver": resolver,
                "payload": {"agent_name": "Helper"}, "expires_at": "2026-12-31T10:00:00Z",
            }})
        };
        let saved = saved_output(&draft("requester", "pending"), false, &[]);
        assert_eq!(saved["reviewer"], "requester");
        let message = saved["message"].as_str().unwrap();
        assert!(message.contains("the person who asked for it can review it as a form"));
        let saved = saved_output(&draft("owner", "pending"), false, &[]);
        assert_eq!(saved["reviewer"], "owner");
        assert!(saved["message"]
            .as_str()
            .unwrap()
            .contains("the owner can review"));

        let pending = status_output(&draft("requester", "pending"));
        assert!(pending["message"]
            .as_str()
            .unwrap()
            .contains("review by the person who asked for it"));
        let rejected = status_output(&draft("requester", "rejected"));
        assert!(rejected["message"]
            .as_str()
            .unwrap()
            .starts_with("The person who asked for it rejected"));
    }

    #[test]
    fn the_boundary_is_found_from_the_environment_names() {
        assert_eq!(BOUNDARY_SERVICE_ENV, "COLMENIS_BOUNDARY_SERVICE");
        assert_eq!(BOUNDARY_TURN_ENV, "COLMENIS_BOUNDARY_TURN");
        assert_eq!(TURN_HEADER, "colmenis-turn");
        assert_eq!(BOUNDARY_SUBMIT_PATH, "/drafts/submit");
        assert_eq!(BOUNDARY_SUBMIT_CHANNEL_PATH, "/drafts/submit-channel");
    }
}

#[cfg(test)]
mod channel_draft_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::extract::Path;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;

    const AGENT: &str = "aa";
    const DRAFT: &str = "0193f0b4-0000-7000-8000-000000000002";
    const REFUSAL: &str = "restricted: agent_channel_creation: agents propose channels as drafts; \
                           the person who asked creates the channel";

    fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn submission() -> ChannelSubmission {
        ChannelSubmission::new(
            AGENT,
            "  #launch-plan ",
            Some(" Plan the launch "),
            "private",
            "stream",
            vec![key(1)],
            vec![key(2)],
        )
        .unwrap()
    }

    #[test]
    fn the_relay_refusal_is_recognized_by_its_prefix() {
        assert!(REFUSAL.starts_with(AGENT_CHANNEL_CREATION_REFUSAL));
        let refused = CliError::Relay {
            status: 400,
            body: REFUSAL.into(),
        };
        assert!(is_agent_channel_creation_refusal(&refused));
        for other in [
            CliError::Relay {
                status: 400,
                body: "restricted: community guests cannot create or join channels".into(),
            },
            CliError::Usage(REFUSAL.into()),
        ] {
            assert!(!is_agent_channel_creation_refusal(&other), "{other}");
        }
    }

    #[test]
    fn member_and_agent_keys_are_checked_and_deduplicated() {
        let upper = key(0xab).to_ascii_uppercase();
        let (members, agents) =
            channel_keys(&[key(1), upper.clone(), key(1)], &[key(2), key(1), key(2)]).unwrap();
        assert_eq!(members, [key(1), key(0xab)]);
        // A key given as both stays a member.
        assert_eq!(agents, [key(2)]);

        for bad in ["abc".to_owned(), "z".repeat(64)] {
            let error = channel_keys(&[bad], &[]).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)));
            assert!(error.to_string().contains("--member"));
        }
        assert!(channel_keys(&[], &["xyz".to_owned()])
            .unwrap_err()
            .to_string()
            .contains("--agent"));

        let people: Vec<String> = (0..20).map(key).collect();
        let bots: Vec<String> = (20..=MAX_CHANNEL_KEYS as u8).map(key).collect();
        let error = channel_keys(&people, &bots).unwrap_err();
        assert!(error.to_string().contains("at most 32"));
        let bots: Vec<String> = (20..MAX_CHANNEL_KEYS as u8).map(key).collect();
        assert!(channel_keys(&people, &bots).is_ok());
    }

    #[test]
    fn a_channel_submission_carries_the_contract_fields() {
        let body: Value = serde_json::from_slice(&submission().body()).unwrap();
        assert_eq!(body["channel_name"], "launch-plan");
        assert_eq!(body["purpose"], "Plan the launch");
        assert_eq!(body["visibility"], "private");
        assert_eq!(body["channel_type"], "stream");
        assert_eq!(body["member_pubkeys"], json!([key(1)]));
        assert_eq!(body["agent_pubkeys"], json!([key(2)]));
        // The boundary sets these from the turn.
        for field in TURN_FIELDS {
            assert!(body.get(field).is_none(), "{field}");
        }
        let id = uuid::Uuid::parse_str(body["request_id"].as_str().unwrap()).unwrap();
        assert_eq!(id.get_version_num(), 8);
        // The same proposal is the same request.
        assert_eq!(submission().request_id, body["request_id"]);

        let plain =
            ChannelSubmission::new(AGENT, "notes", None, "open", "forum", vec![], vec![]).unwrap();
        let plain: Value = serde_json::from_slice(&plain.body()).unwrap();
        assert!(plain.get("purpose").is_none());
        assert!(plain.get("member_pubkeys").is_none());
        assert!(plain.get("agent_pubkeys").is_none());
        assert_ne!(plain["request_id"], body["request_id"]);

        let long = "x".repeat(MAX_PURPOSE_CHARS + 1);
        for bad in ["", "a\nb", long.as_str()] {
            let error =
                ChannelSubmission::new(AGENT, "n", Some(bad), "open", "stream", vec![], vec![])
                    .unwrap_err();
            assert!(error.to_string().contains("--description"), "{bad:?}");
        }
        assert!(
            ChannelSubmission::new(AGENT, " ## ", None, "open", "stream", vec![], vec![]).is_err()
        );
    }

    fn channel_draft(status: &str, resolver: &str) -> Value {
        json!({
            "draft_id": DRAFT,
            "kind": "channel",
            "action": "create",
            "status": status,
            "resolver": resolver,
            "request_id": "r",
            "payload": {"channel_name": "launch-plan", "visibility": "private"},
            "form": {"channel_name": "launch", "visibility": "private"},
            "expires_at": "2026-12-31T10:00:00Z",
            "resolved_at": null,
        })
    }

    #[test]
    fn a_saved_proposal_says_the_channel_does_not_exist_yet() {
        let output = channel_saved_output(
            &json!({"draft": channel_draft("pending", "requester")}),
            "launch-plan",
        );
        assert_eq!(output["status"], "proposed");
        assert_eq!(output["draft_id"], DRAFT);
        assert_eq!(output["kind"], "channel");
        assert_eq!(output["created"], false);
        assert_eq!(output["channel_exists"], false);
        assert_eq!(output["reviewer"], "requester");
        let message = output["message"].as_str().unwrap();
        assert!(message.starts_with("Propuesta enviada:"));
        assert!(message.contains("todavía no existe"));
        assert!(message.contains("La persona que lo pidió debe aceptar"));
        assert!(message.contains(&format!("colmenis agents draft-status {DRAFT}")));
        assert!(message.contains("\"channel_exists\": true"));

        let owner = channel_saved_output(
            &json!({"draft": channel_draft("pending", "owner")}),
            "launch-plan",
        );
        assert_eq!(owner["reviewer"], "owner");
        assert!(owner["message"]
            .as_str()
            .unwrap()
            .contains("El dueño de este agente"));

        let replay = channel_saved_output(
            &json!({"draft": channel_draft("rejected", "requester")}),
            "launch-plan",
        );
        assert_eq!(replay["status"], "rejected");
        assert_eq!(replay["channel_exists"], false);
    }

    #[test]
    fn status_says_the_channel_exists_only_with_its_id() {
        let id = "326d56bc-c96c-4af0-86a1-5e804cd1b467";
        let accepted = status_output(&json!({
            "draft": channel_draft("approved", "requester"),
            "agent": null,
            "channel": {"channel_id": id},
        }));
        assert_eq!(accepted["kind"], "channel");
        assert_eq!(accepted["status"], "approved");
        assert_eq!(accepted["channel_exists"], true);
        assert_eq!(accepted["channel_id"], id);
        assert_eq!(accepted["channel_name"], "launch");
        assert!(accepted["message"].as_str().unwrap().contains("now exists"));

        for status in ["pending", "rejected", "expired", "approved"] {
            let output = status_output(&json!({
                "draft": channel_draft(status, "requester"),
                "agent": null,
                "channel": null,
            }));
            assert_eq!(output["kind"], "channel", "{status}");
            assert_eq!(output["channel_exists"], false, "{status}");
            assert!(output.get("channel_id").is_none(), "{status}");
            assert!(output.get("agent_exists").is_none(), "{status}");
        }
        let pending = status_output(&json!({
            "draft": channel_draft("pending", "requester"),
            "agent": null,
            "channel": null,
        }));
        assert!(pending["message"]
            .as_str()
            .unwrap()
            .contains("does not exist yet"));
    }

    #[test]
    fn channel_refusals_tell_the_agent_what_to_do() {
        let envelope = |code: &str| {
            json!({"error": {"code": code, "message": "m"}})
                .to_string()
                .into_bytes()
        };
        let refused =
            |status, code: &str| match interpret(Call::SubmitChannel, status, &envelope(code)) {
                Answer::Refused(error) => error,
                other => panic!("{status} {code}: {other:?}"),
            };
        let text = refused(422, "requester_not_member").to_string();
        assert!(text.contains("channels proposed for them"));
        assert!(text.contains("ask a community admin"));
        assert!(refused(422, "channel_mismatch")
            .to_string()
            .contains("channel_mismatch"));
        let error = refused(429, "too_many_pending_drafts");
        assert!(matches!(error, CliError::Conflict(_)));
        assert!(error.to_string().contains("Do not send another draft"));
    }

    type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

    /// A server answering every POST under `prefix` with 201 and a pending
    /// channel draft, recording the path, headers and body.
    async fn server(prefix: &'static str) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().route(
            &format!("{prefix}{{route}}"),
            axum::routing::post(
                move |Path(route): Path<String>, headers: HeaderMap, body: Bytes| {
                    let log = log.clone();
                    async move {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        log.lock().unwrap().push((route, headers, body));
                        let draft = json!({
                            "draft_id": DRAFT, "kind": "channel", "status": "pending",
                            "resolver": "requester",
                        });
                        (StatusCode::CREATED, axum::Json(json!({"draft": draft}))).into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (address.to_string(), seen)
    }

    fn client() -> ColmenisClient {
        ColmenisClient::new(
            "http://127.0.0.1:9".into(),
            crate::credentials::Credentials::from_keys(nostr::Keys::generate()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn without_a_boundary_the_agent_signs_the_proposal_itself() {
        let (address, seen) = server("/api/goose/v3/beekeeper/").await;
        let runtime = parse_runtime_url(&format!("http://{address}/api/goose")).unwrap();
        let output = propose_channel(
            &client(),
            &submission(),
            Some(runtime),
            None,
            &[Duration::ZERO; 2],
        )
        .await
        .unwrap();
        assert_eq!(output["status"], "proposed");
        assert_eq!(output["draft_id"], DRAFT);
        let (route, headers, body) = seen.lock().unwrap().remove(0);
        assert_eq!(route, SUBMIT_CHANNEL_ROUTE);
        assert!(headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("Nostr "));
        assert_eq!(body["channel_name"], "launch-plan");
    }

    #[tokio::test]
    async fn behind_a_boundary_the_proposal_goes_to_its_channel_route_with_the_turn() {
        let (address, seen) = server("/drafts/").await;
        let runtime = parse_runtime_url("https://builderlab.example/api/goose").unwrap();
        let output = propose_channel(
            &client(),
            &submission(),
            Some(runtime),
            Some((address, "turn-token".into())),
            &[Duration::ZERO; 2],
        )
        .await
        .unwrap();
        assert_eq!(output["status"], "proposed");
        let (route, headers, body) = seen.lock().unwrap().remove(0);
        assert_eq!(format!("/drafts/{route}"), BOUNDARY_SUBMIT_CHANNEL_PATH);
        assert_eq!(headers[TURN_HEADER], "turn-token");
        // The boundary signs; this process sends no proof.
        assert!(headers.get("authorization").is_none());
        assert_eq!(body["agent_pubkeys"], json!([key(2)]));
    }

    #[tokio::test]
    async fn without_a_runtime_nothing_is_proposed() {
        let error = propose_channel(&client(), &submission(), None, None, &[])
            .await
            .unwrap_err();
        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.to_string().contains("do not say the channel exists"));
    }
}
