//! Colmenis addition (not part of upstream): `colmenis agents models`, the
//! models the agent's own community offers (cl-agents-workspace
//! `docs/server-contract.md` §6, "Agent drafts").
//!
//! An agent recommending a model in `agents draft-create` / `draft-update` must
//! name one the community's catalog lists, with one of its reasoning efforts;
//! the runtime refuses any other at once (422 `model_not_offered` /
//! `effort_unsupported`). The catalog comes from the runtime's
//! `get-agent-model-catalog`, signed by the agent like `get-agent-draft`.

use serde_json::{json, Map, Value};

/// What a model is for, as the catalog's `purposes` and `--purpose` name it.
pub const PURPOSES: [&str; 4] = ["chat", "code", "analysis", "fast"];
/// Languages of the catalog's descriptions and explanation.
pub const LOCALES: [&str; 2] = ["es", "en"];

/// The `get-agent-model-catalog` body for `purpose` and `locale`.
pub fn request_body(purpose: Option<&str>, locale: Option<&str>) -> Vec<u8> {
    let mut body = Map::new();
    if let Some(purpose) = purpose {
        body.insert("purpose".into(), json!(purpose));
    }
    if let Some(locale) = locale {
        body.insert("locale".into(), json!(locale));
    }
    Value::Object(body).to_string().into_bytes()
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

/// The command's output for the runtime's catalog `answer`: the catalog as the
/// runtime sent it, and a `message` that says how a draft uses it.
pub fn catalog_output(answer: &Value) -> Value {
    let models = answer
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let recommendation = answer
        .get("recommendation")
        .filter(|recommendation| recommendation.is_object());
    let message = if models.is_empty() {
        "This community offers no models now. Do not recommend one: send drafts without \
         --model and --reasoning-effort, and tell the person they choose the model in Colmenis."
            .to_owned()
    } else {
        let mut message = "These are the only models this community offers. To recommend one in \
             `colmenis agents draft-create` or `draft-update`, copy a model's `id` into --model \
             and one of that model's `supported_reasoning_efforts` into --reasoning-effort. \
             Never guess, shorten or translate a model id or an effort; when none fits, send \
             the draft without --model and --reasoning-effort."
            .to_owned();
        if let Some((model, effort)) =
            recommendation.and_then(|r| Some((text(r, "model_id")?, text(r, "reasoning_effort")?)))
        {
            message.push_str(&format!(
                " For this purpose the catalog recommends --model {model} --reasoning-effort \
                 {effort}."
            ));
        }
        message
    };
    json!({
        "models": models,
        "recommendation": recommendation.cloned().unwrap_or(Value::Null),
        "recommended_selection": answer
            .get("recommended_selection")
            .cloned()
            .unwrap_or(Value::Null),
        "message": message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_body_carries_only_what_was_given() {
        let body = |purpose, locale| -> Value {
            serde_json::from_slice(&request_body(purpose, locale)).unwrap()
        };
        assert_eq!(body(None, None), json!({}));
        assert_eq!(
            body(Some("code"), Some("en")),
            json!({"purpose": "code", "locale": "en"})
        );
    }

    #[test]
    fn the_output_keeps_the_catalog_and_names_the_recommended_pair() {
        let answer = json!({
            "models": [{
                "id": "claude-opus-4-6",
                "display_name": "Claude Opus 4.6",
                "supported_reasoning_efforts": ["low", "medium", "high"],
                "fast": false,
                "available": true,
            }],
            "recommendation": {
                "model_id": "claude-opus-4-6",
                "reasoning_effort": "medium",
                "explanation": "The most capable model.",
            },
            "recommended_selection": {"model_id": "claude-opus-4-6", "reasoning_effort": "medium"},
        });
        let output = catalog_output(&answer);
        assert_eq!(output["models"], answer["models"]);
        assert_eq!(output["recommendation"], answer["recommendation"]);
        assert_eq!(
            output["recommended_selection"],
            answer["recommended_selection"]
        );
        let message = output["message"].as_str().unwrap();
        assert!(message.contains("only models this community offers"));
        assert!(message.contains("supported_reasoning_efforts"));
        assert!(message.contains("Never guess"));
        assert!(message.contains("--model claude-opus-4-6 --reasoning-effort medium"));
    }

    #[test]
    fn an_empty_catalog_says_to_send_no_model() {
        let output = catalog_output(&json!({"models": [], "recommendation": null}));
        assert_eq!(output["models"], json!([]));
        assert!(output["recommendation"].is_null());
        assert!(output["recommended_selection"].is_null());
        let message = output["message"].as_str().unwrap();
        assert!(message.contains("offers no models"));
        assert!(message.contains("without --model and --reasoning-effort"));
    }
}
