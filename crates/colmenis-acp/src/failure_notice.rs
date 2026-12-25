//! User-facing failure notices for turns the harness could not complete.
//!
//! A failed turn surfaces two different texts. Operators get the full
//! technical error in the harness logs; the channel gets a short notice that
//! names the situation and what the reader can do, without provider names,
//! HTTP statuses, gateway output, or JSON bodies. Raw provider errors are not
//! actionable for channel members and can expose internal configuration.
//!
//! The notices are written in Spanish: user-facing chat text in this
//! distribution is Spanish, and the harness has no locale mechanism yet.

use crate::acp::AcpError;
use crate::pool::PromptOutcome;

/// What a failed turn means for the person waiting on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// The configured model does not exist, or this deployment may not use it.
    ModelUnavailable,
    /// The agent's credentials for its model provider were rejected.
    Auth,
    /// A spend, budget, quota, or credit limit stopped the request.
    Budget,
    /// The provider is rate limiting or overloaded.
    RateLimited,
    /// The turn ran out of time.
    Timeout,
    /// Anything else.
    Other,
}

/// Provider phrases meaning the configured model cannot be used: missing,
/// not enabled for the account, or denied by an access policy. Kept specific
/// so an unrelated "permission denied" (for example a file the agent could
/// not read) is not mistaken for a model problem, and generic gateway text
/// such as a model-group name (also present on rate limits) is not a marker.
const MODEL_UNAVAILABLE_MARKERS: &[&str] = &[
    "model not found",
    "model_not_found",
    "not available for this account",
    "permissiondeniederror",
    "accessdeniedexception",
    "does not have access to model",
    "do not have access to the model",
    "don't have access to the model",
    "model is not available",
    "invalid model",
    "no such model",
];

const BUDGET_MARKERS: &[&str] = &[
    "budget",
    "quota",
    "insufficient_quota",
    "credit balance",
    "usage credits",
    "spend limit",
    "billing",
];

const RATE_LIMIT_MARKERS: &[&str] = &[
    "rate limit",
    "ratelimit",
    "rate_limit",
    "too many requests",
    "throttl",
    "overloaded",
    "429",
    "529",
];

const AUTH_MARKERS: &[&str] = &[
    "re-authenticate",
    "api error: 401",
    "unauthorized",
    "invalid api key",
    "invalid x-api-key",
    "authentication_error",
    "authenticationerror",
];

const TIMEOUT_MARKERS: &[&str] = &["timed out", "timeout"];

/// JSON-RPC code `colmenis-agent` uses for provider auth rejections (401/403).
const LLM_AUTH_CODE: i64 = -32001;

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Classify an agent error. Budget is checked before model access because a
/// gateway may answer an exhausted budget with a permission-style status.
pub(crate) fn classify_error(error: &AcpError) -> FailureKind {
    match error {
        AcpError::IdleTimeout(_)
        | AcpError::HardTimeout { .. }
        | AcpError::Timeout(_)
        | AcpError::WriteTimeout(_)
        | AcpError::CancelDrainTimeout(_) => FailureKind::Timeout,
        AcpError::AgentError { code, message } => {
            let message = message.to_ascii_lowercase();
            if contains_any(&message, BUDGET_MARKERS) {
                FailureKind::Budget
            } else if contains_any(&message, MODEL_UNAVAILABLE_MARKERS) {
                // The code alone is not enough: ACP agents also use -32002 for
                // "resource not found" (for example a stale session).
                FailureKind::ModelUnavailable
            } else if contains_any(&message, RATE_LIMIT_MARKERS) {
                FailureKind::RateLimited
            } else if *code == LLM_AUTH_CODE || contains_any(&message, AUTH_MARKERS) {
                FailureKind::Auth
            } else if contains_any(&message, TIMEOUT_MARKERS) {
                FailureKind::Timeout
            } else {
                FailureKind::Other
            }
        }
        AcpError::Io(_) | AcpError::Json(_) | AcpError::AgentExited | AcpError::Protocol(_) => {
            FailureKind::Other
        }
    }
}

/// Classify a failed prompt outcome.
pub(crate) fn classify_outcome(outcome: &PromptOutcome) -> FailureKind {
    match outcome {
        PromptOutcome::Error(error) => classify_error(error),
        PromptOutcome::Timeout(_) | PromptOutcome::CancelDrainTimeout(_) => FailureKind::Timeout,
        _ => FailureKind::Other,
    }
}

/// The channel text for a failure of `kind`. Never includes provider output.
pub(crate) fn user_notice(kind: FailureKind) -> String {
    let text = match kind {
        FailureKind::ModelUnavailable => {
            "No pude completar tu solicitud: el modelo configurado para este agente no está \
             disponible en este momento. Pide a tu administrador que elija otro modelo."
        }
        FailureKind::Auth => {
            "No pude completar tu solicitud: el agente no pudo conectarse a su servicio de \
             modelos. Pide a tu administrador que revise la configuración del agente."
        }
        FailureKind::Budget => {
            "No pude completar tu solicitud: este agente alcanzó su límite de uso. Pide a tu \
             administrador que revise el presupuesto del agente."
        }
        FailureKind::RateLimited => {
            "No pude completar tu solicitud porque el servicio de modelos está saturado en este \
             momento. Inténtalo de nuevo en unos minutos."
        }
        FailureKind::Timeout => {
            "No pude completar tu solicitud porque tardó demasiado. Inténtalo de nuevo; si es una \
             tarea larga, divídela en pasos más pequeños."
        }
        FailureKind::Other => {
            "No pude completar tu solicitud por un error interno. Inténtalo de nuevo en unos \
             minutos; si el problema continúa, avisa a tu administrador."
        }
    };
    format!("⚠️ {text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::TimeoutKind;
    use std::time::Duration;

    fn agent_error(code: i64, message: &str) -> AcpError {
        AcpError::AgentError {
            code,
            message: message.to_string(),
        }
    }

    /// The provider error observed in production when a gateway refused a
    /// model the account was not entitled to.
    const GATEWAY_MODEL_DENIED: &str = "API Error: 403 litellm.PermissionDeniedError: \
        BedrockException - {\"message\":\"anthropic.claude-example is not available for this \
        account\"} LiteLLM: model group 'claude-example' failed";

    #[test]
    fn gateway_model_denial_is_model_unavailable() {
        assert_eq!(
            classify_error(&agent_error(-32000, GATEWAY_MODEL_DENIED)),
            FailureKind::ModelUnavailable
        );
        assert_eq!(
            classify_error(&agent_error(LLM_AUTH_CODE, GATEWAY_MODEL_DENIED)),
            FailureKind::ModelUnavailable
        );
    }

    #[test]
    fn model_not_found_is_model_unavailable_but_other_resources_are_not() {
        assert_eq!(
            classify_error(&agent_error(-32002, "llm model not found: x")),
            FailureKind::ModelUnavailable
        );
        assert_eq!(
            classify_error(&agent_error(
                -32002,
                "Resource not found: session no longer exists"
            )),
            FailureKind::Other
        );
    }

    #[test]
    fn budget_and_quota_errors_are_budget() {
        for message in [
            "llm: (m) 400 Budget has been exceeded! Current cost: 12.5, Max budget: 10.0",
            "llm: (m) 429 You exceeded your current quota (insufficient_quota)",
            "Usage credits required for 1M context",
        ] {
            assert_eq!(
                classify_error(&agent_error(-32000, message)),
                FailureKind::Budget,
                "{message}"
            );
        }
    }

    #[test]
    fn rate_limits_and_overload_are_rate_limited() {
        for message in [
            "llm: (m) 429 Too Many Requests",
            "API Error: 529 overloaded_error",
            "ThrottlingException: Rate limit reached",
        ] {
            assert_eq!(
                classify_error(&agent_error(-32000, message)),
                FailureKind::RateLimited,
                "{message}"
            );
        }
    }

    #[test]
    fn credential_rejections_are_auth() {
        assert_eq!(
            classify_error(&agent_error(LLM_AUTH_CODE, "llm auth: (m) invalid bearer")),
            FailureKind::Auth
        );
        assert_eq!(
            classify_error(&agent_error(
                -32000,
                "API Error: 401 OAuth access token has expired. Re-authenticate to continue."
            )),
            FailureKind::Auth
        );
    }

    #[test]
    fn timeouts_are_timeouts() {
        assert_eq!(
            classify_outcome(&PromptOutcome::Timeout(TimeoutKind::Idle)),
            FailureKind::Timeout
        );
        assert_eq!(
            classify_error(&AcpError::Timeout(Duration::from_secs(5))),
            FailureKind::Timeout
        );
        assert_eq!(
            classify_error(&agent_error(
                -32000,
                "llm: request timed out after 3 attempts"
            )),
            FailureKind::Timeout
        );
    }

    #[test]
    fn unrelated_errors_fall_back_to_other() {
        assert_eq!(
            classify_error(&agent_error(-32000, "mcp: permission denied (os error 13)")),
            FailureKind::Other
        );
        assert_eq!(
            classify_outcome(&PromptOutcome::AgentExited),
            FailureKind::Other
        );
    }

    #[test]
    fn notices_hide_internal_details() {
        for kind in [
            FailureKind::ModelUnavailable,
            FailureKind::Auth,
            FailureKind::Budget,
            FailureKind::RateLimited,
            FailureKind::Timeout,
            FailureKind::Other,
        ] {
            let notice = user_notice(kind);
            let lower = notice.to_lowercase();
            for leaked in [
                "litellm",
                "bedrock",
                "anthropic",
                "openai",
                "nostr",
                "relay",
                "api error",
                "http",
                "403",
                "401",
                "429",
                "{",
                "}",
            ] {
                assert!(
                    !lower.contains(leaked),
                    "{kind:?} notice leaks {leaked}: {notice}"
                );
            }
            assert!(notice.starts_with("⚠️ No pude completar tu solicitud"));
        }
        assert!(user_notice(FailureKind::ModelUnavailable)
            .contains("Pide a tu administrador que elija otro modelo."));
        assert!(user_notice(FailureKind::RateLimited).contains("Inténtalo de nuevo"));
    }
}
