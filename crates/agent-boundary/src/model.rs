//! Model calls: forwards the inference routes to the gateway with the key the
//! caller does not have.

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, Router};
use std::sync::Arc;
use std::time::Duration;

/// The model gateway and the agent's key for it.
pub struct Model {
    /// Base URL without `/v1`.
    pub url: String,
    /// The virtual key.
    pub key: String,
}

/// Everything a caller can reach. The gateway's other routes manage keys.
const ROUTES: [&str; 3] = [
    "/v1/chat/completions",
    "/v1/messages",
    "/v1/messages/count_tokens",
];
const REQUEST_HEADERS: [&str; 5] = [
    "accept",
    "anthropic-beta",
    "anthropic-version",
    "content-type",
    "user-agent",
];
/// Long conversations with images.
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Gateway {
    http: reqwest::Client,
    model: Model,
}

pub(crate) fn router(gateway: Arc<Gateway>) -> Router {
    let mut router = Router::new();
    for route in ROUTES {
        let forward = move |State(gateway): State<Arc<Gateway>>,
                            RawQuery(query): RawQuery,
                            headers: HeaderMap,
                            body: Bytes| async move {
            gateway.forward(route, query, &headers, body).await
        };
        router = router.route(route, post(forward));
    }
    router
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(gateway)
}

fn passes_back(header: &str) -> bool {
    matches!(
        header,
        "content-type" | "retry-after" | "request-id" | "x-request-id" | "x-should-retry"
    ) || header.starts_with("anthropic-ratelimit-")
        || header.starts_with("x-ratelimit-")
}

impl Gateway {
    pub(crate) fn new(model: Model) -> std::io::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            // The key must not follow a redirect.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(std::io::Error::other)?;
        Ok(Self { http, model })
    }

    /// A call to `route` with the agent's key.
    pub(crate) fn post(&self, route: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{route}", self.model.url.trim_end_matches('/'));
        self.http.post(url).bearer_auth(&self.model.key)
    }

    async fn forward(
        &self,
        route: &str,
        query: Option<String>,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Response {
        let mut request = match query {
            Some(query) => self.post(&format!("{route}?{query}")),
            None => self.post(route),
        }
        .body(body);
        for name in REQUEST_HEADERS {
            for value in headers.get_all(name) {
                request = request.header(name, value);
            }
        }
        let answer = match request.send().await {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!("the model gateway did not answer: {}", error.without_url());
                return (StatusCode::BAD_GATEWAY, "the model gateway did not answer")
                    .into_response();
            }
        };
        let status = answer.status();
        let mut passed = HeaderMap::new();
        for (name, value) in answer.headers() {
            if passes_back(name.as_str()) {
                passed.append(name.clone(), value.clone());
            }
        }
        let body = if status.is_success() {
            Body::from_stream(answer.bytes_stream())
        } else {
            // A gateway may name the key it refused.
            let text = answer.text().await.unwrap_or_default();
            Body::from(text.replace(&self.model.key, "[redacted]"))
        };
        (status, passed, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answers arrive piece by piece, and only listed headers pass.
    #[tokio::test]
    async fn an_answer_is_streamed_as_it_arrives() {
        let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = Model {
            url: format!("http://{}", gateway.local_addr().unwrap()),
            key: "sk-key".into(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/messages?beta=true",
            listener.local_addr().unwrap()
        );
        let app = router(Arc::new(Gateway::new(model).unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let request = reqwest::Client::new()
            .post(url)
            .header("x-api-key", "from-the-agent")
            .header("authorization", "Bearer from-the-agent")
            .header("anthropic-version", "2023-06-01")
            .body("{}");
        let answer = tokio::spawn(request.send());
        let (mut socket, _) = gateway.accept().await.unwrap();
        let mut head = vec![0; 8192];
        let read = socket.read(&mut head).await.unwrap();
        let head = String::from_utf8_lossy(&head[..read]).to_lowercase();
        assert!(head.starts_with("post /v1/messages?beta=true "), "{head}");
        assert!(head.contains("authorization: bearer sk-key\r\n"), "{head}");
        assert!(head.contains("anthropic-version: 2023-06-01\r\n"), "{head}");
        assert!(!head.contains("from-the-agent"), "{head}");

        let start = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-litellm-key: x\r\n\
                     transfer-encoding: chunked\r\n\r\n5\r\nfirst\r\n";
        socket.write_all(start.as_bytes()).await.unwrap();
        let mut answer = answer.await.unwrap().unwrap();
        assert_eq!(answer.headers()["content-type"], "text/event-stream");
        assert!(!answer.headers().contains_key("x-litellm-key"));
        // The gateway has not finished.
        assert_eq!(answer.chunk().await.unwrap().unwrap(), "first");
        socket.write_all(b"4\r\nlast\r\n0\r\n\r\n").await.unwrap();
        assert_eq!(answer.chunk().await.unwrap().unwrap(), "last");
    }
}
