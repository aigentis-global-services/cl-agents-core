//! Owner-reviewed agent draft requests published through Colmenis observer frames.
//!
//! Colmenis: agent drafts are also stored by the agent runtime
//! ([`crate::agent_drafts`]); the frame is then a best-effort notice to an open
//! Colmenis app and carries the same `requestId`.

use colmenis_core::observer::{OBSERVER_FRAME_TELEMETRY, OBSERVER_MAX_PLAINTEXT_LEN};
use nostr::{Event, PublicKey};
use serde::Serialize;

use crate::credentials::Credentials;
use crate::error::CliError;

const AGENT_REQUEST_KIND: &str = "agent_management_request";
/// `status` of every draft request: the owner has not approved it yet.
pub(crate) const PENDING_OWNER_APPROVAL: &str = "pending_owner_approval";
/// Note for the agent reading `agents draft-create` / `draft-update` output
/// when the draft went only to the owner's open app (no agent runtime).
pub(crate) const AGENT_DRAFT_NOTE: &str = "NOT SAVED: nothing was created or changed, and the \
agent runtime did not keep this draft, so it has no draft id (the `request_id` is not one). It was \
only offered to the owner's Colmenis app, which shows it only if it is open right now. Tell the user \
plainly that the proposal could not be saved, never give them an id for it, and do not send this \
draft again.";
/// Note for the agent reading `projects add-channel` output.
pub(crate) const PROJECT_CHANNEL_DRAFT_NOTE: &str = "DRAFT ONLY: the channel was not created yet. \
The request waits for the owner to review and approve it in Colmenis, and it reaches the owner \
only while they have Colmenis open. Tell the user exactly that, and do not send this request again.";
const PROJECT_CHANNEL_REQUEST_KIND: &str = "project_channel_request";
const MAX_NAME_CHARS: usize = 120;
const MAX_PROMPT_CHARS: usize = 20_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAgentDraft {
    pub channel_id: String,
    pub display_name: String,
    pub system_prompt: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAgentDraft {
    pub channel_id: String,
    pub agent_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub respond_to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectChannelDraft {
    pub home_channel_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub visibility: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_name: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagementRequest<T> {
    #[serde(rename = "type")]
    request_type: &'static str,
    action: &'static str,
    request_id: String,
    request: T,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ObserverEvent<T> {
    seq: u64,
    timestamp: String,
    kind: &'static str,
    agent_index: Option<usize>,
    channel_id: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    payload: ManagementRequest<T>,
}

#[derive(Debug)]
pub struct BuiltDraftRequest {
    pub event: Event,
    pub request_id: String,
    pub action: &'static str,
}

/// The command output for a sent draft request. It states that nothing exists
/// yet, so an agent reading it cannot report the draft as created; the
/// relay's own acknowledgement (`accepted`) is left out for the same reason.
pub(crate) fn pending_approval_output(
    relay_response: &str,
    request_id: &str,
    action: &str,
    note: &str,
) -> Result<serde_json::Value, CliError> {
    let relay: serde_json::Value = serde_json::from_str(relay_response)
        .map_err(|error| CliError::Other(format!("invalid relay response: {error}")))?;
    Ok(serde_json::json!({
        "status": PENDING_OWNER_APPROVAL,
        "created": false,
        "saved": false,
        "action": action,
        "request_id": request_id,
        "event_id": relay.get("event_id").cloned().unwrap_or(serde_json::Value::Null),
        "message": note,
    }))
}

fn required(value: String, label: &str, max: usize) -> Result<String, CliError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(CliError::Usage(format!("{label} is required")));
    }
    if value.chars().count() > max {
        return Err(CliError::Usage(format!(
            "{label} is too long (max {max} characters)"
        )));
    }
    Ok(value.to_owned())
}

fn optional(value: Option<String>, label: &str) -> Result<Option<String>, CliError> {
    value.map(|value| required(value, label, 300)).transpose()
}

async fn build<T: Serialize>(
    credentials: &Credentials,
    owner: &PublicKey,
    channel_id: String,
    request_kind: &'static str,
    action: &'static str,
    request: T,
    request_id: String,
) -> Result<BuiltDraftRequest, CliError> {
    let payload = ObserverEvent {
        seq: 0,
        timestamp: chrono::Utc::now().to_rfc3339(),
        kind: request_kind,
        agent_index: None,
        channel_id: Some(channel_id),
        session_id: None,
        turn_id: None,
        payload: ManagementRequest {
            request_type: request_kind,
            action,
            request_id: request_id.clone(),
            request,
        },
    };
    let plaintext = serde_json::to_string(&payload)
        .map_err(|error| CliError::Other(format!("could not encode draft request: {error}")))?;
    if plaintext.len() > OBSERVER_MAX_PLAINTEXT_LEN {
        return Err(CliError::Usage(format!(
            "draft request is too large: {} bytes (max {OBSERVER_MAX_PLAINTEXT_LEN})",
            plaintext.len()
        )));
    }
    let encrypted = credentials.nip44_encrypt(owner, &plaintext).await?;
    let builder = colmenis_sdk::build_agent_observer_frame(
        &owner.to_hex(),
        &credentials.public_key().to_hex(),
        OBSERVER_FRAME_TELEMETRY,
        &encrypted,
    )
    .map_err(|error| CliError::Other(format!("could not build draft request: {error}")))?;
    let event = credentials.sign(builder).await?;
    Ok(BuiltDraftRequest {
        event,
        request_id,
        action,
    })
}

/// `request_id` is the saved draft's, when the runtime stores it too.
pub(crate) async fn build_create(
    credentials: &Credentials,
    owner: &PublicKey,
    draft: CreateAgentDraft,
    request_id: String,
) -> Result<BuiltDraftRequest, CliError> {
    let channel_id = required(draft.channel_id, "channel", 128)?;
    uuid::Uuid::parse_str(&channel_id)
        .map_err(|_| CliError::Usage(format!("invalid channel UUID: {channel_id}")))?;
    let request = CreateAgentDraft {
        channel_id: channel_id.clone(),
        display_name: required(draft.display_name, "display name", MAX_NAME_CHARS)?,
        system_prompt: required(draft.system_prompt, "system prompt", MAX_PROMPT_CHARS)?,
    };
    build(
        credentials,
        owner,
        channel_id,
        AGENT_REQUEST_KIND,
        "create",
        request,
        request_id,
    )
    .await
}

/// `request_id` is the saved draft's, when the runtime stores it too.
pub(crate) async fn build_update(
    credentials: &Credentials,
    owner: &PublicKey,
    draft: UpdateAgentDraft,
    request_id: String,
) -> Result<BuiltDraftRequest, CliError> {
    let channel_id = required(draft.channel_id, "channel", 128)?;
    uuid::Uuid::parse_str(&channel_id)
        .map_err(|_| CliError::Usage(format!("invalid channel UUID: {channel_id}")))?;
    let respond_to = optional(draft.respond_to, "respond-to")?;
    if respond_to
        .as_deref()
        .is_some_and(|value| value != "owner-only" && value != "anyone")
    {
        return Err(CliError::Usage(
            "respond-to must be owner-only or anyone".into(),
        ));
    }
    let request = UpdateAgentDraft {
        channel_id: channel_id.clone(),
        agent_name: required(draft.agent_name, "agent name", MAX_NAME_CHARS)?,
        display_name: optional(draft.display_name, "display name")?,
        system_prompt: draft
            .system_prompt
            .map(|value| required(value, "system prompt", MAX_PROMPT_CHARS))
            .transpose()?,
        runtime: optional(draft.runtime, "runtime")?,
        provider: optional(draft.provider, "provider")?,
        model: optional(draft.model, "model")?,
        respond_to,
    };
    if request.display_name.is_none()
        && request.system_prompt.is_none()
        && request.runtime.is_none()
        && request.provider.is_none()
        && request.model.is_none()
        && request.respond_to.is_none()
    {
        return Err(CliError::Usage(
            "include at least one field to update".into(),
        ));
    }
    build(
        credentials,
        owner,
        channel_id,
        AGENT_REQUEST_KIND,
        "update",
        request,
        request_id,
    )
    .await
}

pub(crate) async fn build_project_channel(
    credentials: &Credentials,
    owner: &PublicKey,
    draft: CreateProjectChannelDraft,
) -> Result<BuiltDraftRequest, CliError> {
    let home_channel_id = required(draft.home_channel_id, "home channel", 128)?;
    uuid::Uuid::parse_str(&home_channel_id)
        .map_err(|_| CliError::Usage(format!("invalid channel UUID: {home_channel_id}")))?;
    let visibility = required(draft.visibility, "visibility", 16)?;
    if visibility != "open" && visibility != "private" {
        return Err(CliError::Usage("visibility must be open or private".into()));
    }
    if draft.ttl_seconds == Some(0) {
        return Err(CliError::Usage("ttl must be greater than zero".into()));
    }
    let request = CreateProjectChannelDraft {
        home_channel_id: home_channel_id.clone(),
        name: required(draft.name, "name", MAX_NAME_CHARS)?,
        description: draft
            .description
            .map(|value| required(value, "description", 2_048))
            .transpose()?,
        visibility,
        ttl_seconds: draft.ttl_seconds,
        template_name: optional(draft.template_name, "template")?,
    };
    build(
        credentials,
        owner,
        home_channel_id,
        PROJECT_CHANNEL_REQUEST_KIND,
        "create",
        request,
        uuid::Uuid::new_v4().to_string(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use colmenis_core::observer::{
        decrypt_observer_payload, OBSERVER_AGENT_TAG, OBSERVER_FRAME_TAG,
    };
    use nostr::Keys;

    const CHANNEL: &str = "7c07e659-3610-42f4-9a5e-1e9973c09da9";

    #[tokio::test]
    async fn create_is_owner_encrypted_and_matches_desktop_contract() {
        let agent = Keys::generate();
        let owner = Keys::generate();
        let built = build_create(
            &Credentials::from_keys(agent.clone()),
            &owner.public_key(),
            CreateAgentDraft {
                channel_id: CHANNEL.into(),
                display_name: "Research helper".into(),
                system_prompt: "Find sources.".into(),
            },
            "req-1".into(),
        )
        .await
        .unwrap();

        assert_eq!(built.request_id, "req-1");
        assert_eq!(built.event.kind.as_u16(), 24_200);
        let tags: Vec<Vec<String>> = built
            .event
            .tags
            .iter()
            .map(|tag| tag.as_slice().to_vec())
            .collect();
        assert!(tags
            .iter()
            .any(|tag| tag == &["p", &owner.public_key().to_hex()]));
        assert!(tags
            .iter()
            .any(|tag| tag == &[OBSERVER_AGENT_TAG, &agent.public_key().to_hex()]));
        assert!(tags
            .iter()
            .any(|tag| tag == &[OBSERVER_FRAME_TAG, OBSERVER_FRAME_TELEMETRY]));
        assert!(!tags
            .iter()
            .any(|tag| tag.first().map(String::as_str) == Some("h")));

        let payload: serde_json::Value = decrypt_observer_payload(&owner, &built.event).unwrap();
        assert_eq!(payload["kind"], AGENT_REQUEST_KIND);
        assert_eq!(payload["channelId"], CHANNEL);
        assert_eq!(payload["payload"]["type"], AGENT_REQUEST_KIND);
        assert_eq!(payload["payload"]["action"], "create");
        assert_eq!(payload["payload"]["requestId"], "req-1");
        assert_eq!(
            payload["payload"]["request"]["displayName"],
            "Research helper"
        );
        assert!(payload["payload"]["request"].get("runtime").is_none());
        assert!(payload["payload"]["request"].get("respondTo").is_none());
    }

    #[test]
    fn draft_output_reports_pending_owner_approval() {
        let relay = r#"{"event_id":"abc","accepted":true,"message":""}"#;
        let output = pending_approval_output(relay, "req-1", "create", AGENT_DRAFT_NOTE).unwrap();
        assert_eq!(output["status"], PENDING_OWNER_APPROVAL);
        assert_eq!(output["created"], false);
        assert_eq!(output["saved"], false);
        assert_eq!(output["action"], "create");
        assert_eq!(output["request_id"], "req-1");
        assert_eq!(output["event_id"], "abc");
        assert!(output.get("accepted").is_none());
        let message = output["message"].as_str().unwrap();
        // COL-452: an unsaved draft must not be reported as saved, nor by an id.
        assert!(message.starts_with("NOT SAVED: nothing was created or changed"));
        assert!(message.contains("the proposal could not be saved"));
        assert!(message.contains("has no draft id"));
        assert!(message.contains("`request_id` is not one"));
        assert!(message.contains("do not send this draft again"));
    }

    #[test]
    fn project_channel_output_reports_pending_owner_approval() {
        let relay = r#"{"event_id":"abc","accepted":true,"message":""}"#;
        let output =
            pending_approval_output(relay, "req-2", "add-channel", PROJECT_CHANNEL_DRAFT_NOTE)
                .unwrap();
        assert_eq!(output["status"], PENDING_OWNER_APPROVAL);
        assert_eq!(output["created"], false);
        let message = output["message"].as_str().unwrap();
        assert!(message.starts_with("DRAFT ONLY: the channel was not created"));
        assert!(message.contains("Tell the user exactly that"));
    }

    #[test]
    fn draft_output_rejects_invalid_relay_response() {
        let error =
            pending_approval_output("not json", "r", "create", AGENT_DRAFT_NOTE).unwrap_err();
        assert!(error.to_string().contains("invalid relay response"));
    }

    #[tokio::test]
    async fn update_requires_a_change() {
        let error = build_update(
            &Credentials::from_keys(Keys::generate()),
            &Keys::generate().public_key(),
            UpdateAgentDraft {
                channel_id: CHANNEL.into(),
                agent_name: "Scout".into(),
                display_name: None,
                system_prompt: None,
                runtime: None,
                provider: None,
                model: None,
                respond_to: None,
            },
            "req".into(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("at least one field"));
    }

    #[tokio::test]
    async fn create_rejects_invalid_channel() {
        let error = build_create(
            &Credentials::from_keys(Keys::generate()),
            &Keys::generate().public_key(),
            CreateAgentDraft {
                channel_id: "general".into(),
                display_name: "Scout".into(),
                system_prompt: "Help".into(),
            },
            "req".into(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("invalid channel UUID"));
    }

    #[tokio::test]
    async fn project_channel_request_is_owner_encrypted() {
        let agent = Keys::generate();
        let owner = Keys::generate();
        let built = build_project_channel(
            &Credentials::from_keys(agent.clone()),
            &owner.public_key(),
            CreateProjectChannelDraft {
                home_channel_id: CHANNEL.into(),
                name: "release-planning".into(),
                description: Some("Coordinate the next release.".into()),
                visibility: "open".into(),
                ttl_seconds: None,
                template_name: Some("Release team".into()),
            },
        )
        .await
        .unwrap();

        let payload: serde_json::Value = decrypt_observer_payload(&owner, &built.event).unwrap();
        assert_eq!(payload["kind"], PROJECT_CHANNEL_REQUEST_KIND);
        assert_eq!(payload["channelId"], CHANNEL);
        assert_eq!(payload["payload"]["type"], PROJECT_CHANNEL_REQUEST_KIND);
        assert_eq!(payload["payload"]["action"], "create");
        assert_eq!(payload["payload"]["request"]["homeChannelId"], CHANNEL);
        assert_eq!(
            payload["payload"]["request"]["templateName"],
            "Release team"
        );
    }
}
