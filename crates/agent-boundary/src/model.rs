//! Model calls: forwards the inference routes to the gateway with the key the
//! caller does not have.
//!
//! Colmenis: every call the harness makes to the gateway for the agent carries
//! LiteLLM request tags (`x-litellm-tags`), so its spend is attributed to the
//! community (`colmenis-community:<id>`) and, during a channel's turn, to the
//! channel (`colmenis-channel:<uuid>`). An agent process reaches the model
//! routes under `/turn/<token>` (see [`crate::worker`]), which names its turn;
//! the routes without it still work, tagged with the community only. The
//! caller's own tags never pass.

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, Router};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use crate::knowledge::Turns;

/// A community id: empty is none, anything else must be a UUID, which also
/// keeps the separator of the tag list out of it.
fn parse_community(value: &str) -> Result<Option<Uuid>, &'static str> {
    match value.trim() {
        "" => Ok(None),
        value => Uuid::parse_str(value).map(Some).map_err(|_| "not a UUID"),
    }
}

/// LiteLLM's request header for spend tags, comma separated.
pub(crate) const TAGS_HEADER: &str = "x-litellm-tags";
/// Prefix of the model routes of one agent process's turn.
pub(crate) const TURN_PREFIX: &str = "/turn";

/// The model gateway and the agent's key for it.
pub struct Model {
    /// Base URL without `/v1`.
    pub url: String,
    /// The virtual key.
    pub key: String,
    /// Colmenis: the BuilderLab community the agent belongs to, tagged on
    /// every call ([`crate::COMMUNITY_ENV`]); `None` tags no community.
    pub community: Option<Uuid>,
}

impl Model {
    /// Read [`crate::COMMUNITY_ENV`]: unset or empty is none, anything else
    /// must be a UUID.
    pub fn community_from_env() -> std::io::Result<Option<Uuid>> {
        let value = std::env::var(crate::COMMUNITY_ENV).map_err(|e| match e {
            std::env::VarError::NotPresent => None,
            std::env::VarError::NotUnicode(_) => Some("not text"),
        });
        let community = match value {
            Err(None) => Ok(None),
            Err(Some(why)) => Err(why),
            Ok(value) => parse_community(&value),
        };
        community.map_err(|why| std::io::Error::other(format!("{}: {why}", crate::COMMUNITY_ENV)))
    }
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

struct Routes {
    gateway: Arc<Gateway>,
    turns: Arc<Turns>,
}

pub(crate) fn router(gateway: Arc<Gateway>, turns: Arc<Turns>) -> Router {
    let mut router = Router::new();
    for route in ROUTES {
        let forward = move |State(routes): State<Arc<Routes>>,
                            RawQuery(query): RawQuery,
                            headers: HeaderMap,
                            body: Bytes| async move {
            routes
                .gateway
                .forward(route, query, &headers, body, None)
                .await
        };
        let in_turn = move |State(routes): State<Arc<Routes>>,
                            Path(token): Path<String>,
                            RawQuery(query): RawQuery,
                            headers: HeaderMap,
                            body: Bytes| async move {
            // A token that names no turn now still reaches the model.
            let channel = routes.turns.channel(&token);
            routes
                .gateway
                .forward(route, query, &headers, body, channel)
                .await
        };
        router = router
            .route(route, post(forward))
            .route(&format!("{TURN_PREFIX}/{{token}}{route}"), post(in_turn));
    }
    router
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Arc::new(Routes { gateway, turns }))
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

    /// The same, with the spend tags of the community and of `channel`.
    pub(crate) fn tagged(&self, route: &str, channel: Option<Uuid>) -> reqwest::RequestBuilder {
        let request = self.post(route);
        match self.tags(channel) {
            Some(tags) => request.header(TAGS_HEADER, tags),
            None => request,
        }
    }

    /// `colmenis-community:<id>` and `colmenis-channel:<uuid>`, those known.
    fn tags(&self, channel: Option<Uuid>) -> Option<String> {
        let community = self
            .model
            .community
            .map(|id| format!("colmenis-community:{}", id.hyphenated()));
        let channel = channel.map(|id| format!("colmenis-channel:{}", id.hyphenated()));
        let tags: Vec<String> = community.into_iter().chain(channel).collect();
        (!tags.is_empty()).then(|| tags.join(","))
    }

    async fn forward(
        &self,
        route: &str,
        query: Option<String>,
        headers: &HeaderMap,
        body: Bytes,
        channel: Option<Uuid>,
    ) -> Response {
        let mut request = match query {
            Some(query) => self.tagged(&format!("{route}?{query}"), channel),
            None => self.tagged(route, channel),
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
            community: None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/messages?beta=true",
            listener.local_addr().unwrap()
        );
        let app = router(
            Arc::new(Gateway::new(model).unwrap()),
            Arc::new(Turns::default()),
        );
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
        assert!(!head.contains(TAGS_HEADER), "no community, no tags: {head}");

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

    /// Colmenis: model calls carry the community's tag, and the channel's
    /// during a turn in a channel; the caller cannot set its own.
    #[tokio::test]
    async fn model_calls_are_tagged_with_the_community_and_the_turns_channel() {
        type Seen = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;
        let seen = Seen::default();
        let log = seen.clone();
        let gateway =
            Router::new().fallback(move |uri: axum::http::Uri, headers: HeaderMap| async move {
                let tags = headers
                    .get(TAGS_HEADER)
                    .map(|value| value.to_str().unwrap().to_owned());
                log.lock().unwrap().push((uri.to_string(), tags));
                "{}"
            });
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(upstream, gateway).await.unwrap() });

        let community = Uuid::new_v4();
        let channel = Uuid::new_v4();
        let model = Model {
            url: upstream_url,
            key: "sk-key".into(),
            community: Some(community),
        };
        let turns = Arc::new(Turns::default());
        let token = turns.token(0);
        let _turn = turns.begin(0, Some(channel));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = format!("http://{}", listener.local_addr().unwrap());
        let app = router(Arc::new(Gateway::new(model).unwrap()), turns.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        for path in [
            "/v1/chat/completions".to_owned(),
            format!("{TURN_PREFIX}/{token}/v1/chat/completions"),
            format!("{TURN_PREFIX}/not-a-turn/v1/messages?beta=true"),
        ] {
            let answer = reqwest::Client::new()
                .post(format!("{service}{path}"))
                .header(TAGS_HEADER, "colmenis-community:spoofed")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(answer.status(), 200, "{path}");
        }
        let community_tag = format!("colmenis-community:{community}");
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (
                    "/v1/chat/completions".to_owned(),
                    Some(community_tag.clone())
                ),
                (
                    "/v1/chat/completions".to_owned(),
                    Some(format!("{community_tag},colmenis-channel:{channel}"))
                ),
                ("/v1/messages?beta=true".to_owned(), Some(community_tag)),
            ]
        );
    }

    #[test]
    fn the_community_is_a_uuid_or_unset() {
        let id = Uuid::new_v4();
        assert_eq!(parse_community(""), Ok(None));
        assert_eq!(parse_community(" "), Ok(None));
        assert_eq!(parse_community(&id.to_string()), Ok(Some(id)));
        assert!(parse_community("acme,colmenis-channel:x").is_err());
    }
}
