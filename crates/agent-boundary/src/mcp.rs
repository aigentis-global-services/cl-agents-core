//! MCP servers of the gateway: the worker's `agent-mcp <name>` sends each
//! JSON-RPC message here; the harness knows which gateway servers the agent
//! may use, passes only tool calls, and adds the agent's key.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, Router};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::Gateway;
use crate::service::Calls;
use crate::MCP_ENV;

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// Calls of all the agent's MCP servers together, per ten seconds.
const CALLS_PER_WINDOW: u32 = 20;
/// Longer than a tool waits for the system behind it.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The only requests and notifications passed; no resources, prompts or sampling.
const METHODS: [&str; 4] = ["initialize", "ping", "tools/list", "tools/call"];
/// Headers of the MCP transport passed both ways; nothing that names a caller.
const SESSION_HEADER: &str = "mcp-session-id";
const PASSED_HEADERS: [&str; 2] = [SESSION_HEADER, "mcp-protocol-version"];
/// JSON-RPC: the bridge does not pass this method.
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC, implementation-defined: the call did not get through.
const NOT_DELIVERED: i64 = -32000;

/// The gateway's MCP servers an agent may use: server names by the names the
/// agent knows them by.
#[derive(Debug, Default, PartialEq)]
pub struct Bridges(BTreeMap<String, String>);

impl Bridges {
    /// Read [`MCP_ENV`]; unset means none, and anything unclear is an error.
    pub fn from_env() -> std::io::Result<Self> {
        let bridges = match std::env::var(MCP_ENV) {
            Err(std::env::VarError::NotPresent) => return Ok(Self::default()),
            Err(_) => Err("not text".to_owned()),
            Ok(list) => Self::parse(&list),
        };
        bridges.map_err(|why| std::io::Error::other(format!("{MCP_ENV}: {why}")))
    }

    fn parse(list: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Bridge {
            name: String,
            server: String,
        }
        let list: Vec<Bridge> = serde_json::from_str(list).map_err(|e| e.to_string())?;
        let mut bridges = BTreeMap::new();
        for Bridge { name, server } in list {
            if !crate::is_name(&name) {
                return Err(format!("{name:?} is not a name"));
            }
            // It becomes part of a URL.
            let valid = (1..=64).contains(&server.len())
                && !server.starts_with('-')
                && server
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !valid {
                return Err(format!("{name} has no valid server"));
            }
            if bridges.insert(name.clone(), server).is_some() {
                return Err(format!("{name} is there twice"));
            }
        }
        Ok(Self(bridges))
    }

    /// The names the agent uses, each one an `agent-mcp <name>` server.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// What the harness answers the worker: the messages to write, in order.
#[derive(Debug, Default, serde::Serialize, Deserialize)]
pub(crate) struct Answer {
    pub(crate) messages: Vec<Value>,
}

/// A JSON-RPC error for the request `id`.
pub(crate) fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

struct Mcp {
    gateway: Arc<Gateway>,
    bridges: Bridges,
    calls: Calls,
}

pub(crate) fn router(gateway: Arc<Gateway>, bridges: Bridges) -> Router {
    Router::new()
        .route("/mcp/{name}", post(relay))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Arc::new(Mcp {
            gateway,
            bridges,
            calls: Calls::default(),
        }))
}

fn passed(method: &str) -> bool {
    METHODS.contains(&method) || method.starts_with("notifications/")
}

/// The tool of a `tools/call`, when it is safe to log.
fn tool_name(message: &Value) -> &str {
    let name = message["params"]["name"].as_str().unwrap_or_default();
    let readable = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if readable {
        name
    } else {
        "unreadable"
    }
}

/// The request's id; notifications have none.
fn request_id(message: &Value) -> Option<Value> {
    message.get("id").filter(|id| !id.is_null()).cloned()
}

/// Errors to the worker are JSON-RPC errors for the model to read; the
/// gateway's own text never reaches it.
async fn relay(
    State(mcp): State<Arc<Mcp>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !mcp.calls.admit_up_to("mcp", CALLS_PER_WINDOW) {
        let why = "too many MCP calls; wait ten seconds";
        return (StatusCode::TOO_MANY_REQUESTS, why).into_response();
    }
    // From here on the name is one of ours and safe to log.
    let Some((name, server)) = mcp.bridges.0.get_key_value(&name) else {
        tracing::warn!("audit: refused an MCP server the agent does not have");
        let why = "this agent has no MCP server with that name";
        return (StatusCode::NOT_FOUND, why).into_response();
    };
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message @ Value::Object(_)) => message,
        _ => {
            let why = "send one JSON-RPC message";
            return (StatusCode::BAD_REQUEST, why).into_response();
        }
    };
    let id = request_id(&message);
    let Some(method) = message["method"].as_str().filter(|method| passed(method)) else {
        tracing::warn!(%name, "audit: refused an MCP message the bridge does not pass");
        let refusal = id.map(|id| error(id, METHOD_NOT_FOUND, "not available through this bridge"));
        return Json(Answer {
            messages: refusal.into_iter().collect(),
        })
        .into_response();
    };
    let tool = if method == "tools/call" {
        tool_name(&message)
    } else {
        ""
    };
    match forward(&mcp.gateway, server, &headers, body).await {
        Ok((session, messages)) => {
            let outcome = outcome(id.as_ref(), &messages);
            tracing::info!(%name, method, tool, outcome, "audit: an MCP call for the agent");
            let mut response = Json(Answer { messages }).into_response();
            if let Some(session) = session {
                response.headers_mut().insert(SESSION_HEADER, session);
            }
            response
        }
        Err(why) => {
            tracing::warn!(%name, method, tool, "audit: an MCP call failed: {why}");
            let failure = id.map(|id| error(id, NOT_DELIVERED, &why));
            Json(Answer {
                messages: failure.into_iter().collect(),
            })
            .into_response()
        }
    }
}

/// How the request `id` ended, for the log.
fn outcome(id: Option<&Value>, messages: &[Value]) -> &'static str {
    let Some(id) = id else {
        return "sent";
    };
    match messages
        .iter()
        .find(|message| message.get("id") == Some(id))
    {
        None => "no answer",
        Some(answer) if answer.get("error").is_some() => "error",
        Some(answer) if answer["result"]["isError"] == json!(true) => "tool error",
        Some(_) => "ok",
    }
}

/// Answers and notifications pass back; requests of the server do not, as
/// nobody here would answer them.
fn passes_back(message: &Value) -> bool {
    match message["method"].as_str() {
        None => message.get("id").is_some(),
        Some(method) => method.starts_with("notifications/") && request_id(message).is_none(),
    }
}

async fn forward(
    gateway: &Gateway,
    server: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<(Option<HeaderValue>, Vec<Value>), String> {
    let mut request = gateway
        .post(&format!("/{server}/mcp"))
        .timeout(TIMEOUT)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(body);
    for name in PASSED_HEADERS {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    let silent = |_| "the MCP gateway did not answer".to_owned();
    let mut answer = request.send().await.map_err(silent)?;
    let status = answer.status();
    if !status.is_success() {
        let status = status.as_u16();
        return Err(format!("the MCP gateway refused it with status {status}"));
    }
    let session = answer.headers().get(SESSION_HEADER).cloned();
    let events = answer
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let mut body = Vec::new();
    while let Some(piece) = answer.chunk().await.map_err(silent)? {
        body.extend_from_slice(&piece);
        if body.len() > MAX_ANSWER_BYTES {
            return Err("the MCP gateway's answer is too long".to_owned());
        }
    }
    let unreadable = |_| "the MCP gateway's answer is not MCP".to_owned();
    let messages = if body.iter().all(u8::is_ascii_whitespace) {
        Vec::new()
    } else if events {
        event_data(&body)
            .map_err(|_| "the MCP gateway's answer is not MCP".to_owned())?
            .iter()
            .map(|data| serde_json::from_str(data))
            .collect::<Result<_, _>>()
            .map_err(unreadable)?
    } else {
        match serde_json::from_slice(&body).map_err(unreadable)? {
            Value::Array(messages) => messages,
            message => vec![message],
        }
    };
    let messages = messages.into_iter().filter(passes_back).collect();
    Ok((session, messages))
}

/// The data of each server-sent event that has some.
fn event_data(body: &[u8]) -> Result<Vec<String>, std::str::Utf8Error> {
    let text = std::str::from_utf8(body)?;
    let mut events = Vec::new();
    let mut data: Option<String> = None;
    let lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    for line in lines.chain([""]) {
        if line.is_empty() {
            events.extend(data.take().filter(|data| !data.trim().is_empty()));
        } else if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            match &mut data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => data = Some(value.to_owned()),
            }
        }
    }
    Ok(events)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::Model;
    use std::sync::Mutex;

    type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

    pub(crate) async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    /// The service with one server, before a gateway that gives one answer.
    pub(crate) async fn service(
        status: u16,
        content_type: &'static str,
        answer: &'static str,
    ) -> (String, Seen) {
        let seen = Seen::default();
        let log = seen.clone();
        let gateway = Router::new().fallback(
            move |uri: axum::http::Uri, headers: HeaderMap, body: Json<Value>| async move {
                log.lock().unwrap().push((uri.to_string(), headers, body.0));
                (
                    StatusCode::from_u16(status).unwrap(),
                    [
                        (header::CONTENT_TYPE, content_type),
                        (header::HeaderName::from_static(SESSION_HEADER), "s-1"),
                    ],
                    answer,
                )
            },
        );
        let model = Model {
            url: serve(gateway).await,
            key: "sk-key".into(),
            community: None,
        };
        let bridges = Bridges::parse(r#"[{"name":"odoo","server":"odoo_c-1"}]"#).unwrap();
        let gateway = Arc::new(Gateway::new(model).unwrap());
        (serve(router(gateway, bridges)).await, seen)
    }

    async fn call(service: &str, name: &str, body: &str) -> (u16, Option<String>, String) {
        let request = reqwest::Client::new()
            .post(format!("{service}/mcp/{name}"))
            .header("mcp-session-id", "s-0")
            .header("x-litellm-api-key", "from-the-agent")
            .header("authorization", "Bearer from-the-agent")
            .body(body.to_owned());
        let answer = request.send().await.unwrap();
        let session = answer
            .headers()
            .get(SESSION_HEADER)
            .map(|v| v.to_str().unwrap().to_owned());
        (
            answer.status().as_u16(),
            session,
            answer.text().await.unwrap(),
        )
    }

    fn messages(body: &str) -> Value {
        serde_json::from_str::<Value>(body).unwrap()["messages"].clone()
    }

    const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

    #[test]
    fn only_a_clear_list_is_accepted() {
        let parse = |list: &str| Bridges::parse(list).map(|bridges| bridges.0.len()).ok();
        assert_eq!(parse("[]"), Some(0));
        assert_eq!(
            parse(r#"[{"name":"odoo","server":"odoo_0193-ab"},{"name":"crm","server":"Crm1"}]"#),
            Some(2)
        );
        for list in [
            "",
            "{}",
            r#"[{"name":"odoo"}]"#,
            r#"[{"name":"Odoo","server":"odoo"}]"#,
            r#"[{"name":"odoo","server":""}]"#,
            r#"[{"name":"odoo","server":"../v1/keys"}]"#,
            r#"[{"name":"odoo","server":"a/b"}]"#,
            r#"[{"name":"odoo","server":"odoo","url":"http://x"}]"#,
            r#"[{"name":"odoo","server":"a"},{"name":"odoo","server":"b"}]"#,
        ] {
            assert_eq!(parse(list), None, "{list}");
        }
    }

    #[tokio::test]
    async fn a_call_reaches_the_server_with_the_agents_key_only() {
        let (service, seen) = service(
            200,
            "text/event-stream",
            "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\r\ndata: \"result\":{\"tools\":[]}}\r\n\r\n",
        )
        .await;
        let (status, session, body) = call(&service, "odoo", LIST).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(session.as_deref(), Some("s-1"));
        assert_eq!(
            messages(&body),
            json!([{"jsonrpc": "2.0", "id": 1, "result": {"tools": []}}])
        );
        let (path, headers, sent) = seen.lock().unwrap().remove(0);
        assert_eq!(path, "/odoo_c-1/mcp");
        assert_eq!(headers["authorization"], "Bearer sk-key");
        assert_eq!(headers["mcp-session-id"], "s-0");
        assert!(!headers.contains_key("x-litellm-api-key"));
        assert_eq!(sent, serde_json::from_str::<Value>(LIST).unwrap());
    }

    #[tokio::test]
    async fn only_tool_calls_pass() {
        let (service, seen) = service(202, "application/json", "").await;
        for refused in [
            r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":7,"result":{}}"#,
        ] {
            let (status, _, body) = call(&service, "odoo", refused).await;
            assert_eq!(status, 200);
            let refusal = &messages(&body)[0];
            assert_eq!(refusal["id"], 7, "{refused}");
            assert_eq!(refusal["error"]["code"], METHOD_NOT_FOUND);
        }
        let (status, _, body) = call(&service, "odoo", r#"{"method":"sampling/x"}"#).await;
        assert_eq!((status, messages(&body)), (200, json!([])));
        assert!(seen.lock().unwrap().is_empty(), "a refused call went out");

        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (status, _, body) = call(&service, "odoo", note).await;
        assert_eq!((status, messages(&body)), (200, json!([])));
        assert_eq!(seen.lock().unwrap().len(), 1);

        for (name, body, expected) in [
            ("finance", LIST, 404),
            ("odoo_c-1", LIST, 404),
            ("odoo", "[]", 400),
            ("odoo", "not json", 400),
        ] {
            assert_eq!(
                call(&service, name, body).await.0,
                expected,
                "{name} {body}"
            );
        }
        let long = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{}"}}}}"#,
            "a".repeat(MAX_REQUEST_BYTES)
        );
        assert_eq!(call(&service, "odoo", &long).await.0, 413);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn requests_of_the_server_stay_out() {
        let (service, _) = service(
            200,
            "application/json",
            r#"[{"jsonrpc":"2.0","id":"s","method":"sampling/createMessage"},
                {"jsonrpc":"2.0","method":"notifications/progress"},
                {"jsonrpc":"2.0","id":1,"result":{}}]"#,
        )
        .await;
        let (_, _, body) = call(&service, "odoo", LIST).await;
        assert_eq!(
            messages(&body),
            json!([{"jsonrpc":"2.0","method":"notifications/progress"},
                   {"jsonrpc":"2.0","id":1,"result":{}}])
        );
    }

    #[tokio::test]
    async fn a_failure_is_an_error_for_the_request_without_the_gateways_text() {
        for (status, content_type, answer) in [
            (401, "application/json", "refused sk-key"),
            (307, "application/json", "elsewhere"),
            (200, "application/json", "sk-key"),
            (200, "text/event-stream", "data: sk-key\n\n"),
        ] {
            let (service, _) = service(status, content_type, answer).await;
            let (code, _, body) = call(&service, "odoo", LIST).await;
            assert_eq!(code, 200, "{answer}");
            let failure = &messages(&body)[0];
            assert_eq!(failure["id"], 1);
            assert_eq!(failure["error"]["code"], NOT_DELIVERED);
            assert!(!body.contains("sk-key"), "{body}");
        }
    }

    #[tokio::test]
    async fn a_flood_of_calls_is_held_back() {
        let (service, seen) = service(202, "application/json", "").await;
        let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        for _ in 0..CALLS_PER_WINDOW {
            assert_eq!(call(&service, "odoo", note).await.0, 200);
        }
        assert_eq!(call(&service, "odoo", note).await.0, 429);
        assert_eq!(seen.lock().unwrap().len(), CALLS_PER_WINDOW as usize);
    }

    #[test]
    fn only_a_plain_tool_name_is_logged() {
        let call = |name: Value| json!({"params": {"name": name}});
        assert_eq!(
            tool_name(&call(json!("search_contacts"))),
            "search_contacts"
        );
        for name in [json!("a b"), json!("x\ny"), json!(7), json!("a".repeat(65))] {
            assert_eq!(tool_name(&call(name)), "unreadable");
        }
    }
}
