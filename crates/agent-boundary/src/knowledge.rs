//! Knowledge searches: the worker names a base and asks a question; the
//! harness knows which bases the agent has and calls the gateway with its key.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{post, Router};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::model::Gateway;
use crate::service::Calls;
use crate::KNOWLEDGE_ENV;

/// "User query size" of Bedrock Knowledge Bases, a quota AWS does not raise
/// (<https://docs.aws.amazon.com/general/latest/gr/bedrock.html>). The API
/// reference's 20000 is only what the field takes.
const MAX_QUERY_CHARS: usize = 1000;
const MAX_PASSAGES: usize = 5;
/// A question of that length, with every character escaped.
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_ANSWER_BYTES: usize = 2 * 1024 * 1024;
/// A base that was idle can take long to wake up.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The knowledge bases an agent may search: Bedrock IDs by name.
#[derive(Debug, Default, PartialEq)]
pub struct Bases(BTreeMap<String, String>);

impl Bases {
    /// Read [`KNOWLEDGE_ENV`]; unset means none, and anything unclear is an error.
    pub fn from_env() -> std::io::Result<Self> {
        let bases = match std::env::var(KNOWLEDGE_ENV) {
            Err(std::env::VarError::NotPresent) => return Ok(Self::default()),
            Err(_) => Err("not text".to_owned()),
            Ok(list) => Self::parse(&list),
        };
        bases.map_err(|why| std::io::Error::other(format!("{KNOWLEDGE_ENV}: {why}")))
    }

    fn parse(list: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Base {
            name: String,
            id: String,
        }
        let list: Vec<Base> = serde_json::from_str(list).map_err(|e| e.to_string())?;
        let mut bases = BTreeMap::new();
        for Base { name, id } in list {
            let named = (1..=40).contains(&name.len())
                && !name.starts_with('-')
                && name
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'));
            if !named {
                return Err(format!("{name:?} is not a name"));
            }
            // It becomes part of a URL.
            if id.len() != 10
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(format!("{name} has no valid id"));
            }
            if bases.insert(name.clone(), id).is_some() {
                return Err(format!("{name} is there twice"));
            }
        }
        Ok(Self(bases))
    }
}

/// Where Bedrock puts the page of a passage, counted from 1.
const PAGE_ATTRIBUTE: &str = "x-amz-bedrock-kb-document-page-number";

/// What the worker gets: no score, no bucket, no other metadata.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Passages {
    pub(crate) passages: Vec<Passage>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Passage {
    /// The document's file name.
    pub(crate) source: String,
    /// Only for documents that have pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page: Option<u32>,
    pub(crate) text: String,
}

struct Knowledge {
    gateway: Arc<Gateway>,
    bases: Bases,
    calls: Calls,
}

pub(crate) fn router(gateway: Arc<Gateway>, bases: Bases) -> Router {
    Router::new()
        .route("/knowledge/{name}/search", post(search))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Arc::new(Knowledge {
            gateway,
            bases,
            calls: Calls::default(),
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    query: String,
}

/// Errors are plain text for the model to read.
async fn search(
    State(knowledge): State<Arc<Knowledge>>,
    Path(name): Path<String>,
    Json(Question { query }): Json<Question>,
) -> Response {
    if !knowledge.calls.admit("knowledge_search") {
        let why = "too many searches; wait ten seconds";
        return (StatusCode::TOO_MANY_REQUESTS, why).into_response();
    }
    // From here on the name is one of ours and safe to log.
    let Some((name, id)) = knowledge.bases.0.get_key_value(&name) else {
        tracing::warn!("audit: refused to search a knowledge base the agent does not have");
        let why = "this agent has no knowledge base with that name";
        return (StatusCode::NOT_FOUND, why).into_response();
    };
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        let why = format!("the question must have 1 to {MAX_QUERY_CHARS} characters");
        return (StatusCode::BAD_REQUEST, why).into_response();
    }
    match ask(&knowledge.gateway, id, query).await {
        Ok(passages) => {
            let count = passages.len();
            tracing::info!(%name, passages = count, "audit: searched a knowledge base for the agent");
            Json(Passages { passages }).into_response()
        }
        Err(why) => {
            tracing::warn!(%name, "audit: a knowledge search failed: {why}");
            (StatusCode::BAD_GATEWAY, why).into_response()
        }
    }
}

/// The last part of a name that may be a whole URI, whose host is the bucket.
/// Anything else is "unknown": a search does not fail for the name of a source.
fn file_name(name: &Value) -> &str {
    let name = name.as_str().unwrap_or_default();
    let path = match name.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => name,
    };
    match path.rsplit('/').next().unwrap_or_default().trim() {
        "" => "unknown",
        file => file,
    }
}

fn page_number(attributes: &Value) -> Option<u32> {
    let page = attributes.get(PAGE_ATTRIBUTE)?.as_f64()?;
    let valid = page.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(&page);
    valid.then_some(page as u32)
}

/// The error text is ours: the gateway's may hold the key or AWS details.
async fn ask(gateway: &Gateway, id: &str, query: &str) -> Result<Vec<Passage>, String> {
    #[derive(Deserialize)]
    struct Answer {
        data: Vec<Found>,
    }
    #[derive(Deserialize)]
    struct Found {
        content: Vec<Text>,
        /// These two are not checked here, so a strange one costs only itself.
        #[serde(default)]
        filename: Value,
        #[serde(default)]
        attributes: Value,
    }
    #[derive(Deserialize)]
    struct Text {
        text: String,
    }
    let request = gateway
        .post(&format!("/v1/vector_stores/{id}/search"))
        .timeout(TIMEOUT)
        .json(&json!({
            "query": query,
            "max_num_results": MAX_PASSAGES,
            "custom_llm_provider": "bedrock",
        }));
    let silent = |_| "the model gateway did not answer".to_owned();
    let mut answer = request.send().await.map_err(silent)?;
    if !answer.status().is_success() {
        let status = answer.status().as_u16();
        return Err(format!("the model gateway refused it with status {status}"));
    }
    let mut body = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(silent)? {
        body.extend_from_slice(&piece);
        if body.len() > MAX_ANSWER_BYTES {
            return Err("the model gateway's answer is too long".to_owned());
        }
    }
    // An answer without `data` is a failure, not an empty result.
    let answer: Answer = serde_json::from_slice(&body)
        .map_err(|_| "the model gateway's answer is not a search result".to_owned())?;
    let passages = answer.data.into_iter().take(MAX_PASSAGES).map(|found| {
        let texts: Vec<String> = found.content.into_iter().map(|part| part.text).collect();
        Passage {
            source: file_name(&found.filename).to_owned(),
            page: page_number(&found.attributes),
            text: texts.join("\n"),
        }
    });
    Ok(passages.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;
    use crate::service::CALLS_PER_WINDOW;
    use axum::http::HeaderMap;
    use std::sync::Mutex;

    type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    /// The service with one base, before a gateway that gives one answer.
    async fn service(status: u16, answer: &'static str) -> (String, Seen) {
        let seen = Seen::default();
        let log = seen.clone();
        let gateway = Router::new().fallback(
            move |uri: axum::http::Uri, headers: HeaderMap, body: Json<Value>| async move {
                log.lock().unwrap().push((uri.to_string(), headers, body.0));
                (StatusCode::from_u16(status).unwrap(), answer)
            },
        );
        let model = Model {
            url: serve(gateway).await,
            key: "sk-key".into(),
        };
        let bases = Bases::parse(r#"[{"name":"hr","id":"ABCDEFGHIJ"}]"#).unwrap();
        let gateway = Arc::new(Gateway::new(model).unwrap());
        (serve(router(gateway, bases)).await, seen)
    }

    async fn ask(service: &str, name: &str, body: Value) -> (u16, String) {
        let url = format!("{service}/knowledge/{name}/search");
        let request = reqwest::Client::new().post(url).json(&body);
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }

    #[test]
    fn only_a_clear_list_is_accepted() {
        let parse = |list: &str| Bases::parse(list).map(|bases| bases.0.len()).ok();
        assert_eq!(parse("[]"), Some(0));
        assert_eq!(
            parse(r#"[{"name":"a","id":"ABCDEFGHIJ"},{"name":"b-2","id":"0123456789"}]"#),
            Some(2)
        );
        for list in [
            "",
            "{}",
            "null",
            r#"[{"name":"a"}]"#,
            r#"[{"name":"A","id":"ABCDEFGHIJ"}]"#,
            r#"[{"name":"","id":"ABCDEFGHIJ"}]"#,
            r#"[{"name":"-a","id":"ABCDEFGHIJ"}]"#,
            r#"[{"name":"a","id":"ABCDEFGHI"}]"#,
            r#"[{"name":"a","id":"../../keys"}]"#,
            r#"[{"name":"a","id":"ABCDEFGHIJ"},{"name":"a","id":"ABCDEFGHIK"}]"#,
        ] {
            assert_eq!(parse(list), None, "{list}");
        }
    }

    #[tokio::test]
    async fn the_caller_controls_only_the_question() {
        let (service, seen) = service(
            200,
            r#"{"data":[{"score":0.5,"file_id":"s3://bucket/a.pdf","filename":"a.pdf",
                "attributes":{"x-amz-bedrock-kb-source-uri":"s3://bucket/a.pdf"},
                "content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]}]}"#,
        )
        .await;
        let (status, body) = ask(&service, "hr", json!({"query": " días? "})).await;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"passages": [{"source": "a.pdf", "text": "one\ntwo"}]})
        );
        let (path, headers, sent) = seen.lock().unwrap().remove(0);
        assert_eq!(path, "/v1/vector_stores/ABCDEFGHIJ/search");
        assert_eq!(headers["authorization"], "Bearer sk-key");
        assert_eq!(
            sent,
            json!({"query": "días?", "max_num_results": 5, "custom_llm_provider": "bedrock"})
        );

        for (name, body, expected) in [
            ("hr", json!({"query": "a", "filters": {}}), 422),
            ("hr", json!({"query": ["a"]}), 422),
            ("hr", json!({"query": "  "}), 400),
            ("hr", json!({"query": "ñ".repeat(1001)}), 400),
            ("hr", json!({"query": "a".repeat(20_000)}), 413),
            ("finance", json!({"query": "a"}), 404),
            ("ABCDEFGHIJ", json!({"query": "a"}), 404),
            ("..%2Fhr", json!({"query": "a"}), 404),
        ] {
            assert_eq!(ask(&service, name, body).await.0, expected, "{name}");
        }
        assert!(seen.lock().unwrap().is_empty(), "a refused call went out");
        let longest = json!({"query": "ñ".repeat(1000)});
        assert_eq!(ask(&service, "hr", longest).await.0, 200);
    }

    #[test]
    fn a_source_is_a_file_name_and_never_a_bucket() {
        for (name, expected) in [
            (json!("a.pdf"), "a.pdf"),
            (json!("días #1?.pdf"), "días #1?.pdf"),
            (json!("s3://bucket/hr/a.pdf"), "a.pdf"),
            (json!("bucket/hr/a.pdf"), "a.pdf"),
            (json!("s3://bucket"), "unknown"),
            (json!("s3://bucket/"), "unknown"),
            (json!("s3://bucket/hr/"), "unknown"),
            (json!(" "), "unknown"),
            (json!(null), "unknown"),
            (json!(7), "unknown"),
            (json!({"uri": "s3://bucket/a.pdf"}), "unknown"),
        ] {
            assert_eq!(file_name(&name), expected, "{name}");
        }
    }

    #[test]
    fn only_a_page_that_can_exist_is_given() {
        let page = |page: Value| page_number(&json!({PAGE_ATTRIBUTE: page}));
        // Bedrock sends a float.
        assert_eq!(page(json!(3.0)), Some(3));
        assert_eq!(page(json!(12)), Some(12));
        for wrong in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!(1e12),
            json!("3"),
            json!([3]),
            json!(null),
        ] {
            assert_eq!(page(wrong.clone()), None, "{wrong}");
        }
        for attributes in [json!(null), json!({}), json!("3"), json!([3])] {
            assert_eq!(page_number(&attributes), None, "{attributes}");
        }
    }

    #[tokio::test]
    async fn a_search_survives_a_strange_source() {
        let (service, _) = service(
            200,
            r#"{"data":[
                {"filename":7,"attributes":"x","content":[{"text":"one"}]},
                {"content":[{"text":"two"}]},
                {"filename":"b.pdf","content":[{"text":"three"}],
                 "attributes":{"x-amz-bedrock-kb-document-page-number":2.0}}]}"#,
        )
        .await;
        let (status, body) = ask(&service, "hr", json!({"query": "a"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"passages": [
                {"source": "unknown", "text": "one"},
                {"source": "unknown", "text": "two"},
                {"source": "b.pdf", "page": 2, "text": "three"},
            ]})
        );
    }

    #[tokio::test]
    async fn a_failure_is_neither_an_empty_result_nor_the_gateways_text() {
        for (status, answer) in [
            (401, "refused sk-key"),
            (307, "elsewhere"),
            (500, r#"{"data":[]}"#),
            (200, r#"{"error":"sk-key"}"#),
            (200, r#"{"data":[{"filename":"a.pdf"}]}"#),
            (200, ""),
        ] {
            let (service, _) = service(status, answer).await;
            let (code, text) = ask(&service, "hr", json!({"query": "a"})).await;
            assert_eq!(code, 502, "{answer}");
            assert!(text.starts_with("the model gateway"), "{text}");
            assert!(!text.contains("sk-key"), "{text}");
        }
        let (service, _) = service(200, r#"{"data":[]}"#).await;
        let empty = ask(&service, "hr", json!({"query": "a"})).await;
        assert_eq!(empty, (200, r#"{"passages":[]}"#.to_owned()));
    }

    #[tokio::test]
    async fn a_flood_of_searches_is_held_back() {
        let (service, seen) = service(200, r#"{"data":[]}"#).await;
        for _ in 0..CALLS_PER_WINDOW {
            assert_eq!(ask(&service, "hr", json!({"query": "a"})).await.0, 200);
        }
        assert_eq!(ask(&service, "hr", json!({"query": "a"})).await.0, 429);
        assert_eq!(seen.lock().unwrap().len(), CALLS_PER_WINDOW as usize);
    }
}
