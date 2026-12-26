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
//! runtime it was given are signed.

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
/// Called by the agent: reads one of its drafts.
pub const GET_ROUTE: &str = "get-agent-draft";
const ROUTE_PREFIX: &str = "/v3/beekeeper/";
/// The runtime's agent name rule: 1-64 ASCII letters, digits, spaces, `.`, `-`, `_`.
pub const MAX_NAME_LEN: usize = 64;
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

/// The only runtime URLs an agent signs NIP-98 proofs for.
pub fn agent_route_urls(base: &Url) -> Vec<Url> {
    [SUBMIT_ROUTE, GET_ROUTE]
        .into_iter()
        .filter_map(|route| Url::parse(&route_url(base, route)).ok())
        .collect()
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
    pub agent_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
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
    ) -> Result<Self, CliError> {
        Ok(Self {
            request_id: String::new(),
            action: "create",
            target_agent_name: None,
            agent_name: Some(agent_name(name, "display name")?),
            agent_instructions: Some(nonblank(instructions, "system prompt")?),
            model_id: None,
            reasoning_effort: None,
            channel_id: Some(channel(channel_id)?),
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
        let (model_id, reasoning_effort) =
            match (changes.model, changes.reasoning_effort) {
                (Some(model), Some(effort)) => (
                    Some(nonblank(model, "model")?),
                    Some(nonblank(effort, "reasoning effort")?),
                ),
                (None, None) => (None, None),
                _ => return Err(CliError::Usage(
                    "--model and --reasoning-effort go together: give both or neither. Nothing \
                     was sent."
                        .into(),
                )),
            };
        let submission = Self {
            request_id: String::new(),
            action: "update",
            target_agent_name: Some(agent_name(target, "agent name")?),
            agent_name: changes
                .name
                .map(|name| agent_name(name, "display name"))
                .transpose()?,
            agent_instructions: changes
                .instructions
                .map(|text| nonblank(text, "system prompt"))
                .transpose()?,
            model_id,
            reasoning_effort,
            channel_id: Some(channel(channel_id)?),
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
        let digest = Sha256::digest(format!("colmenis-agent-draft\n{agent_hex}\n{content}"));
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&digest[..16]);
        // RFC 9562 version 8 (custom), RFC variant.
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        self.request_id = uuid::Uuid::from_bytes(bytes).to_string();
        self
    }

    pub(crate) fn body(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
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
    Submit { target: Option<&'a str> },
    Get { draft_id: &'a str },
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
            Call::Get { draft_id } => CliError::NotFound(format!(
                "this agent has no draft {draft_id} (not_found). Use the draft_id printed by \
                 `colmenis agents draft-create` or `draft-update`."
            )),
        },
        (409, Some("idempotency_key_reused")) => CliError::Conflict(format!(
            "the runtime already holds a different draft under this request id \
             (idempotency_key_reused). {nothing} Do not send it again; tell the user."
        )),
        (429, Some("too_many_pending_drafts")) => CliError::Conflict(format!(
            "5 drafts of this agent are already waiting for the owner's approval, the most \
             allowed (too_many_pending_drafts). This draft was not saved. {nothing} Do not send \
             another draft: tell the user to approve or reject the pending drafts in Colmenis \
             first."
        )),
        (409, code) => CliError::Conflict(format!(
            "the agent runtime refused the request ({}): {message}. {nothing}",
            code.unwrap_or("conflict")
        )),
        (400, _) => CliError::Usage(format!(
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

/// The note for a draft the runtime keeps and nobody resolved yet.
pub(crate) fn saved_note(draft_id: &str) -> String {
    format!(
        "DRAFT ONLY: nothing was created or changed yet. The draft is saved: the owner can \
         review and approve it in Colmenis any time within 7 days, also if they are offline \
         now. Tell the user exactly that, and do not send this draft again. Check it with \
         `colmenis agents draft-status {draft_id}`; only when that reports \"agent_exists\": \
         true may you say the agent was created or changed."
    )
}

/// The output of `draft-create` / `draft-update` once the runtime has `answer`.
/// `not_saved` names the requested changes the runtime does not store.
pub(crate) fn saved_output(answer: &Value, owner_notified: bool, not_saved: &[&str]) -> Value {
    let draft = answer.get("draft").unwrap_or(&Value::Null);
    let draft_id = text(draft, "draft_id").unwrap_or_default();
    let status = text(draft, "status").unwrap_or("unknown");
    let mut message = if status == "pending" {
        saved_note(draft_id)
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

/// The output of `draft-status` for a `get-agent-draft` answer.
pub(crate) fn status_output(answer: &Value) -> Value {
    let draft = answer.get("draft").unwrap_or(&Value::Null);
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
    let message = match (status, action, exists) {
        ("approved", "create", true) => format!(
            "The owner approved this draft: the agent \"{name}\" now exists. You may tell the \
             user it was created."
        ),
        ("approved", _, true) => format!(
            "The owner approved this draft: the agent \"{name}\" was changed. You may tell the \
             user the change was made."
        ),
        ("approved", _, false) => "The owner approved this draft, but its agent does not exist \
             now (it was deleted). Tell the user; do not say the agent exists."
            .to_owned(),
        ("pending", ..) => format!(
            "Still waiting for the owner's approval (the draft expires at {expires_at}). Nothing \
             was created or changed yet: do not say it was. Do not send the draft again; check \
             later with `colmenis agents draft-status {draft_id}`."
        ),
        ("rejected", ..) => "The owner rejected this draft. Nothing was created or changed. \
             Tell the user; send a new draft only if they ask for one."
            .to_owned(),
        ("expired", ..) => "The draft expired after 7 days without the owner's approval. \
             Nothing was created or changed. Tell the user; send a new draft only if they ask \
             for one."
            .to_owned(),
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
        Submission::create(AGENT, CHANNEL, " Research helper ", "Find sources.").unwrap()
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
        let urls: Vec<String> = agent_route_urls(&base).iter().map(Url::to_string).collect();
        assert_eq!(
            urls,
            [
                "https://builderlab.example/api/goose/v3/beekeeper/submit-agent-draft",
                "https://builderlab.example/api/goose/v3/beekeeper/get-agent-draft",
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
        let error = Submission::create(AGENT, CHANNEL, "Investigación", "Help").unwrap_err();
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
        let other = Submission::create(AGENT, CHANNEL, "Research helper", "Other.").unwrap();
        assert_ne!(other.request_id, submission.request_id);
        let other_agent =
            Submission::create("bb", CHANNEL, "Research helper", "Find sources.").unwrap();
        assert_ne!(other_agent.request_id, submission.request_id);
        assert!(Submission::create(AGENT, "general", "Scout", "Help").is_err());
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
