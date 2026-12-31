//! Knowledge searches: the worker names a base and asks a question; the
//! harness knows which bases the agent has and calls the gateway with its key.
//!
//! One name is not in the list: [`CHANNEL_BASE`], the files of the channel whose
//! message started the caller's turn. The harness resolves it from what it
//! dispatched to the caller's agent process ([`Turns`]), never from what the
//! caller sends, so a command cannot name another channel's index.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, Router};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::model::Gateway;
use crate::service::Calls;
use crate::KNOWLEDGE_ENV;

/// The base that is the channel of the current turn, when there is one.
pub const CHANNEL_BASE: &str = "channel";
/// The header in which a command names its agent process, see [`Turns`].
pub(crate) const TURN_HEADER: &str = "colmenis-turn";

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

/// The knowledge bases an agent may search, by name.
#[derive(Debug, Default, PartialEq)]
pub struct Bases(BTreeMap<String, Base>);

/// Where a base of the list lives.
#[derive(Debug, Clone, PartialEq)]
enum Base {
    /// A Bedrock knowledge base: ten uppercase letters or digits.
    Bedrock(String),
    /// Colmenis addition (community knowledge ADR D118): an own base of the
    /// community, `kb_<uuid>` in the gateway, lowercase and hyphenated.
    Own(Uuid),
}

impl Base {
    /// Only these two forms: the id becomes part of a URL.
    fn parse(id: &str) -> Option<Self> {
        if let Some(uuid) = id.strip_prefix(OWN_BASE_PREFIX) {
            let parsed = Uuid::try_parse(uuid).ok()?;
            // One spelling per base: the runtime writes it this way.
            return (parsed.hyphenated().to_string() == uuid).then_some(Self::Own(parsed));
        }
        let bedrock = id.len() == 10
            && id
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        bedrock.then(|| Self::Bedrock(id.to_owned()))
    }
}

/// The prefix of an own base's id in the gateway (D118).
const OWN_BASE_PREFIX: &str = "kb_";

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
        struct Entry {
            name: String,
            id: String,
        }
        let list: Vec<Entry> = serde_json::from_str(list).map_err(|e| e.to_string())?;
        let mut bases = BTreeMap::new();
        for Entry { name, id } in list {
            if !crate::is_name(&name) {
                return Err(format!("{name:?} is not a name"));
            }
            if name == CHANNEL_BASE {
                return Err(format!("{CHANNEL_BASE} is the channel of the turn"));
            }
            let Some(base) = Base::parse(&id) else {
                return Err(format!("{name} has no valid id"));
            };
            if bases.insert(name.clone(), base).is_some() {
                return Err(format!("{name} is there twice"));
            }
        }
        Ok(Self(bases))
    }
}

/// The channel each of the harness's agent processes is answering now.
///
/// Every process gets its own random token ([`Turns::token`], in
/// [`crate::TURN_ENV`]) and its commands send it back ([`TURN_HEADER`]). The
/// harness says which channel a process works for at the start of each turn
/// ([`Turns::begin`]); DMs, scheduled tasks and other turns without a channel
/// have none. A token is not a credential: at most it names a channel the agent
/// is answering in at that moment, and the gateway lists only the agent's
/// channels on its key.
#[derive(Default)]
pub struct Turns(Mutex<HashMap<usize, Slot>>);

/// Colmenis addition (not part of upstream): who started a turn, for the
/// requester of an agent draft (`crate::drafts`, guided agent creation D95).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOrigin {
    /// The author of the event that started the turn (64-hex), as the harness
    /// resolved it: relay-signed and forwarded events count as their real author.
    pub author: String,
    /// That event's id (64-hex).
    pub event_id: String,
}

/// Colmenis addition (linked channels ADR D135): which bases of the list a
/// turn may search besides [`CHANNEL_BASE`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TurnBases {
    /// Every base of the list.
    #[default]
    All,
    /// None of them: the channel of the turn is linked with another community
    /// or organization, and the link does not allow community knowledge.
    ChannelOnly,
}

/// What a search of a base of the list answers in a [`TurnBases::ChannelOnly`] turn.
const LINKED_REFUSAL: &str = "community knowledge bases are not available in a linked channel: \
                              in this turn you may search only `channel`, the files of this \
                              channel";

#[derive(Default)]
struct Slot {
    token: String,
    channel: Option<Uuid>,
    /// Colmenis addition (D135): the bases of the list this turn may search.
    bases: TurnBases,
    /// Who started the turn, when the harness knows.
    origin: Option<TurnOrigin>,
    /// Which turn set `channel`, so the end of an earlier turn keeps the next.
    turn: u64,
}

impl Turns {
    fn slots(&self) -> std::sync::MutexGuard<'_, HashMap<usize, Slot>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The token of agent process `slot`; the same for every process the
    /// harness starts in that slot.
    pub fn token(&self, slot: usize) -> String {
        let mut slots = self.slots();
        let slot = slots.entry(slot).or_default();
        if slot.token.is_empty() {
            slot.token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        }
        slot.token.clone()
    }

    /// Process `slot` starts a turn for `channel`, until the returned value is
    /// dropped or the next turn of that process begins.
    pub fn begin(self: &Arc<Self>, slot: usize, channel: Option<Uuid>) -> Turn {
        self.begin_from(slot, channel, None)
    }

    /// [`Self::begin`] for a turn started by `origin`'s event.
    pub fn begin_from(
        self: &Arc<Self>,
        slot: usize,
        channel: Option<Uuid>,
        origin: Option<TurnOrigin>,
    ) -> Turn {
        self.begin_with(slot, channel, origin, TurnBases::All)
    }

    /// Colmenis addition (D135): [`Self::begin_from`] for a turn that may
    /// search only `bases` of the list.
    pub fn begin_with(
        self: &Arc<Self>,
        slot: usize,
        channel: Option<Uuid>,
        origin: Option<TurnOrigin>,
        bases: TurnBases,
    ) -> Turn {
        let mut slots = self.slots();
        let entry = slots.entry(slot).or_default();
        entry.turn += 1;
        entry.channel = channel;
        entry.origin = origin;
        entry.bases = bases;
        Turn {
            turns: self.clone(),
            slot,
            turn: entry.turn,
        }
    }

    /// The channel of the turn of the process that holds `token`.
    pub(crate) fn channel(&self, token: &str) -> Option<Uuid> {
        if token.is_empty() {
            return None;
        }
        let slots = self.slots();
        let slot = slots.values().find(|slot| slot.token == token)?;
        slot.channel
    }
}

impl Turns {
    /// Colmenis addition (D135): the bases of the list the process that holds
    /// `token` may search. A caller that names no process of the harness may
    /// search them only while no turn is restricted, so leaving the token out
    /// does not step around a linked channel's turn.
    pub(crate) fn bases(&self, token: &str) -> TurnBases {
        let slots = self.slots();
        let caller = slots
            .values()
            .find(|slot| !token.is_empty() && slot.token == token);
        match caller {
            Some(slot) => slot.bases,
            None if slots
                .values()
                .any(|slot| slot.bases == TurnBases::ChannelOnly) =>
            {
                TurnBases::ChannelOnly
            }
            None => TurnBases::All,
        }
    }

    /// The channel and origin of the turn of the process that holds `token`;
    /// `None` for an unknown token.
    pub(crate) fn turn_of(&self, token: &str) -> Option<(Option<Uuid>, Option<TurnOrigin>)> {
        if token.is_empty() {
            return None;
        }
        let slots = self.slots();
        let slot = slots.values().find(|slot| slot.token == token)?;
        Some((slot.channel, slot.origin.clone()))
    }
}

/// A turn in progress; see [`Turns::begin`].
pub struct Turn {
    turns: Arc<Turns>,
    slot: usize,
    turn: u64,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut slots = self.turns.slots();
        if let Some(slot) = slots.get_mut(&self.slot) {
            if slot.turn == self.turn {
                slot.channel = None;
                slot.origin = None;
                slot.bases = TurnBases::All;
            }
        }
    }
}

/// What a search is for: a base of the list, or the channel of the turn.
enum Store {
    /// A Bedrock knowledge base by its ID.
    Bedrock(String),
    /// An own base of the community, `kb_<uuid>` in the gateway (D118).
    Own(Uuid),
    /// The index of a channel, `ch_<uuid>` in the gateway.
    Channel(Uuid),
}

impl Store {
    fn path(&self) -> String {
        match self {
            Self::Bedrock(id) => format!("/v1/vector_stores/{id}/search"),
            Self::Own(base) => format!("/v1/vector_stores/{OWN_BASE_PREFIX}{base}/search"),
            Self::Channel(channel) => format!("/v1/vector_stores/ch_{channel}/search"),
        }
    }

    fn request(&self, query: &str) -> Value {
        match self {
            Self::Bedrock(_) => json!({
                "query": query,
                "max_num_results": MAX_PASSAGES,
                "custom_llm_provider": "bedrock",
            }),
            // The gateway knows where a channel's index and an own base are.
            Self::Own(_) | Self::Channel(_) => {
                json!({"query": query, "max_num_results": MAX_PASSAGES})
            }
        }
    }
}

/// Where Bedrock puts the page of a passage, counted from 1.
const PAGE_ATTRIBUTE: &str = "x-amz-bedrock-kb-document-page-number";
/// Where a channel's index puts the path of a file and its page.
const PATH_ATTRIBUTE: &str = "path";
const CHANNEL_PAGE_ATTRIBUTE: &str = "page";
/// Colmenis addition (D126): where an own base's passage says where it came
/// from (a path, a page URL or `owner/repo@commit:path`) and of which kind.
const SOURCE_ATTRIBUTE: &str = "source";
const SOURCE_KIND_ATTRIBUTE: &str = "source_kind";
/// Longer sources are cut: a URL or a path in a repository has no use beyond.
const MAX_SOURCE_CHARS: usize = 512;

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
    /// Colmenis addition (D126): what kind of source an own base's passage
    /// came from, when the knowledge service says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<SourceKind>,
    pub(crate) text: String,
}

/// The kinds of source of an own base (D124, D126). Web pages and Git files
/// come from outside the organization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SourceKind {
    Upload,
    Web,
    Git,
}

impl SourceKind {
    fn of(attributes: &Value) -> Option<Self> {
        match attributes.get(SOURCE_KIND_ATTRIBUTE)?.as_str()? {
            "upload" => Some(Self::Upload),
            "web" => Some(Self::Web),
            "git" => Some(Self::Git),
            _ => None,
        }
    }
}

/// The bases a caller may search now.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Listed {
    /// The names of the list, sorted.
    pub(crate) bases: Vec<String>,
    /// Whether [`CHANNEL_BASE`] is there in this turn.
    pub(crate) channel: bool,
    /// Colmenis addition (D135): the turn is in a linked channel without
    /// community knowledge, so `bases` is empty.
    #[serde(default)]
    pub(crate) linked: bool,
}

struct Knowledge {
    gateway: Arc<Gateway>,
    bases: Bases,
    turns: Arc<Turns>,
    calls: Calls,
}

impl Knowledge {
    fn turn_channel(&self, headers: &HeaderMap) -> Option<Uuid> {
        let token = headers.get(TURN_HEADER)?.to_str().ok()?;
        self.turns.channel(token)
    }

    /// Colmenis addition (D135): the bases of the list the caller may search.
    fn turn_bases(&self, headers: &HeaderMap) -> TurnBases {
        let token = headers
            .get(TURN_HEADER)
            .and_then(|token| token.to_str().ok())
            .unwrap_or_default();
        self.turns.bases(token)
    }
}

pub(crate) fn router(gateway: Arc<Gateway>, bases: Bases, turns: Arc<Turns>) -> Router {
    Router::new()
        .route("/knowledge", get(list))
        .route("/knowledge/{name}/search", post(search))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(Arc::new(Knowledge {
            gateway,
            bases,
            turns,
            calls: Calls::default(),
        }))
}

async fn list(State(knowledge): State<Arc<Knowledge>>, headers: HeaderMap) -> Response {
    if !knowledge.calls.admit("knowledge_list") {
        let why = "too many calls; wait ten seconds";
        return (StatusCode::TOO_MANY_REQUESTS, why).into_response();
    }
    let linked = knowledge.turn_bases(&headers) == TurnBases::ChannelOnly;
    let bases = if linked {
        Vec::new()
    } else {
        knowledge.bases.0.keys().cloned().collect()
    };
    Json(Listed {
        bases,
        channel: knowledge.turn_channel(&headers).is_some(),
        linked,
    })
    .into_response()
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
    headers: HeaderMap,
    Json(Question { query }): Json<Question>,
) -> Response {
    if !knowledge.calls.admit("knowledge_search") {
        let why = "too many searches; wait ten seconds";
        return (StatusCode::TOO_MANY_REQUESTS, why).into_response();
    }
    // From here on the name is one of ours and safe to log.
    let (name, store) = if name == CHANNEL_BASE {
        let Some(channel) = knowledge.turn_channel(&headers) else {
            tracing::warn!("audit: refused to search a channel outside a channel's turn");
            let why = "there is no channel knowledge base in this turn: it exists only while \
                       you answer a message in a channel, not in direct messages or scheduled \
                       tasks";
            return (StatusCode::NOT_FOUND, why).into_response();
        };
        (CHANNEL_BASE, Store::Channel(channel))
    } else {
        // Colmenis addition (D135): before the name is looked up, so a linked
        // channel's turn learns nothing about the list.
        if knowledge.turn_bases(&headers) == TurnBases::ChannelOnly {
            tracing::warn!("audit: refused to search a community base in a linked channel");
            return (StatusCode::FORBIDDEN, LINKED_REFUSAL).into_response();
        }
        let Some((name, base)) = knowledge.bases.0.get_key_value(&name) else {
            tracing::warn!("audit: refused to search a knowledge base the agent does not have");
            let why = "this agent has no knowledge base with that name";
            return (StatusCode::NOT_FOUND, why).into_response();
        };
        let store = match base {
            Base::Bedrock(id) => Store::Bedrock(id.clone()),
            Base::Own(base) => Store::Own(*base),
        };
        (name.as_str(), store)
    };
    let channel = match &store {
        Store::Channel(channel) => Some(channel.to_string()),
        Store::Bedrock(_) | Store::Own(_) => None,
    };
    // Spend goes to the channel of the turn, whichever base it searches.
    let turn_channel = knowledge.turn_channel(&headers);
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        let why = format!("the question must have 1 to {MAX_QUERY_CHARS} characters");
        return (StatusCode::BAD_REQUEST, why).into_response();
    }
    match ask(&knowledge.gateway, &store, query, turn_channel).await {
        Ok(passages) => {
            let count = passages.len();
            tracing::info!(%name, ?channel, passages = count, "audit: searched a knowledge base for the agent");
            Json(Passages { passages }).into_response()
        }
        Err(why) => {
            tracing::warn!(%name, ?channel, "audit: a knowledge search failed: {why}");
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
    page_in(attributes, PAGE_ATTRIBUTE)
}

fn page_in(attributes: &Value, attribute: &str) -> Option<u32> {
    let page = attributes.get(attribute)?.as_f64()?;
    let valid = page.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(&page);
    valid.then_some(page as u32)
}

/// A channel's file is known by its path in the channel; without one, as any
/// other source.
fn channel_source(filename: &Value, attributes: &Value) -> String {
    match attributes.get(PATH_ATTRIBUTE).and_then(Value::as_str) {
        Some(path) if path.starts_with('/') && path.len() > 1 => path.to_owned(),
        _ => file_name(filename).to_owned(),
    }
}

/// An own base's passage is cited by its `source` (a path, a page URL or
/// `owner/repo@commit:path`) when that is plain text on one line; otherwise as
/// a channel's file.
fn own_source(filename: &Value, attributes: &Value) -> String {
    let source = attributes
        .get(SOURCE_ATTRIBUTE)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let plain = !source.is_empty()
        && !source
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'));
    if plain {
        source.chars().take(MAX_SOURCE_CHARS).collect()
    } else {
        channel_source(filename, attributes)
    }
}

/// The error text is ours: the gateway's may hold the key or AWS details.
async fn ask(
    gateway: &Gateway,
    store: &Store,
    query: &str,
    turn_channel: Option<Uuid>,
) -> Result<Vec<Passage>, String> {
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
        .tagged(&store.path(), turn_channel)
        .timeout(TIMEOUT)
        .json(&store.request(query));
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
        let (source, page, kind) = match store {
            Store::Bedrock(_) => (
                file_name(&found.filename).to_owned(),
                page_number(&found.attributes),
                None,
            ),
            // The knowledge service answers for own bases as for channels,
            // and also says where each passage came from (D126).
            Store::Own(_) => (
                own_source(&found.filename, &found.attributes),
                page_in(&found.attributes, CHANNEL_PAGE_ATTRIBUTE),
                SourceKind::of(&found.attributes),
            ),
            Store::Channel(_) => (
                channel_source(&found.filename, &found.attributes),
                page_in(&found.attributes, CHANNEL_PAGE_ATTRIBUTE),
                None,
            ),
        };
        Passage {
            source,
            page,
            kind,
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

    const COMMUNITY: Uuid = Uuid::from_u128(0x5);

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    /// The service with one base, before a gateway that gives one answer.
    async fn service(status: u16, answer: &'static str) -> (String, Seen) {
        let (service, seen, _) = with_turns(status, answer).await;
        (service, seen)
    }

    /// The same, with the turns the harness would mark.
    async fn with_turns(status: u16, answer: &'static str) -> (String, Seen, Arc<Turns>) {
        with_bases(r#"[{"name":"hr","id":"ABCDEFGHIJ"}]"#, status, answer).await
    }

    /// The same, with these bases.
    async fn with_bases(
        list: &str,
        status: u16,
        answer: &'static str,
    ) -> (String, Seen, Arc<Turns>) {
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
            community: Some(COMMUNITY),
        };
        let bases = Bases::parse(list).unwrap();
        let gateway = Arc::new(Gateway::new(model).unwrap());
        let turns = Arc::new(Turns::default());
        let service = serve(router(gateway, bases, turns.clone())).await;
        (service, seen, turns)
    }

    async fn ask(service: &str, name: &str, body: Value) -> (u16, String) {
        ask_as(service, None, name, body).await
    }

    /// A search by a command of the agent process that holds `token`.
    async fn ask_as(service: &str, token: Option<&str>, name: &str, body: Value) -> (u16, String) {
        let url = format!("{service}/knowledge/{name}/search");
        let mut request = reqwest::Client::new().post(url).json(&body);
        if let Some(token) = token {
            request = request.header(TURN_HEADER, token);
        }
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.text().await.unwrap())
    }

    async fn listed(service: &str, token: Option<&str>) -> Listed {
        let mut request = reqwest::Client::new().get(format!("{service}/knowledge"));
        if let Some(token) = token {
            request = request.header(TURN_HEADER, token);
        }
        request.send().await.unwrap().json().await.unwrap()
    }

    const CHANNEL_ANSWER: &str = r#"{"data":[
        {"filename":"acme.pdf","score":0.9,
         "attributes":{"path":"/contratos/2026/acme.pdf","page":2,"channel_id":"x"},
         "content":[{"type":"text","text":"Net 30."}]},
        {"filename":"s3://bucket/notes.md","attributes":{"path":"relative"},
         "content":[{"type":"text","text":"Other."}]}]}"#;

    #[tokio::test]
    async fn the_channel_base_is_the_channel_of_the_callers_turn() {
        let (service, seen, turns) = with_turns(200, CHANNEL_ANSWER).await;
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let (first, second) = (turns.token(0), turns.token(1));
        assert_ne!(first, second);
        assert_eq!(turns.token(0), first, "a slot keeps its token");
        let _in_a = turns.begin(0, Some(a));
        let _in_b = turns.begin(1, Some(b));
        let question = || json!({"query": "payment terms?"});

        let (status, body) = ask_as(&service, Some(first.as_str()), CHANNEL_BASE, question()).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"passages": [
                {"source": "/contratos/2026/acme.pdf", "page": 2, "text": "Net 30."},
                {"source": "notes.md", "text": "Other."},
            ]})
        );
        assert_eq!(
            ask_as(&service, Some(second.as_str()), CHANNEL_BASE, question())
                .await
                .0,
            200
        );
        let calls: Vec<(String, HeaderMap, Value)> = seen.lock().unwrap().drain(..).collect();
        // Colmenis: the spend goes to the community and the channel of the turn.
        let tags: Vec<&str> = calls
            .iter()
            .map(|(_, headers, _)| headers["x-litellm-tags"].to_str().unwrap())
            .collect();
        assert_eq!(
            tags,
            [
                format!("colmenis-community:{COMMUNITY},colmenis-channel:{a}"),
                format!("colmenis-community:{COMMUNITY},colmenis-channel:{b}"),
            ]
        );
        let paths: Vec<(String, Value)> = calls
            .into_iter()
            .map(|(path, _, body)| (path, body))
            .collect();
        assert_eq!(
            paths,
            [
                (
                    format!("/v1/vector_stores/ch_{a}/search"),
                    json!({"query": "payment terms?", "max_num_results": 5})
                ),
                (
                    format!("/v1/vector_stores/ch_{b}/search"),
                    json!({"query": "payment terms?", "max_num_results": 5})
                ),
            ]
        );

        // No turn, or one the caller cannot name, has no channel.
        for token in [None, Some(""), Some("guess"), Some(a.to_string().as_str())] {
            let (status, why) = ask_as(&service, token, CHANNEL_BASE, question()).await;
            assert_eq!(status, 404, "{token:?}");
            assert!(
                why.contains("only while you answer a message in a channel"),
                "{why}"
            );
        }
        for name in [format!("ch_{a}"), a.to_string(), format!("channel%2F{b}")] {
            let status = ask_as(&service, Some(first.as_str()), &name, question())
                .await
                .0;
            assert_eq!(status, 404, "{name}");
        }
        assert!(seen.lock().unwrap().is_empty(), "a refused call went out");
    }

    #[tokio::test]
    async fn a_turn_without_a_channel_or_that_ended_has_no_channel_base() {
        let (service, seen, turns) = with_turns(200, CHANNEL_ANSWER).await;
        let token = turns.token(0);
        let search = || {
            ask_as(
                &service,
                Some(token.as_str()),
                CHANNEL_BASE,
                json!({"query": "a"}),
            )
        };

        let dm_or_task = turns.begin(0, None);
        assert_eq!(search().await.0, 404);
        assert!(!listed(&service, Some(token.as_str())).await.channel);
        drop(dm_or_task);

        let channel = turns.begin(0, Some(Uuid::new_v4()));
        assert_eq!(search().await.0, 200);
        assert!(listed(&service, Some(token.as_str())).await.channel);
        drop(channel);
        assert_eq!(search().await.0, 404);

        // The end of a turn does not end the next one of the same process.
        let earlier = turns.begin(0, Some(Uuid::new_v4()));
        let next = turns.begin(0, Some(Uuid::new_v4()));
        drop(earlier);
        assert_eq!(search().await.0, 200);
        drop(next);
        assert_eq!(search().await.0, 404);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_list_has_the_bases_and_the_channel_only_in_its_turn() {
        let (service, _, turns) = with_turns(200, CHANNEL_ANSWER).await;
        let token = turns.token(3);
        let without = Listed {
            bases: vec!["hr".to_owned()],
            channel: false,
            linked: false,
        };
        assert_eq!(listed(&service, None).await, without);
        assert_eq!(listed(&service, Some(token.as_str())).await, without);
        let _turn = turns.begin(3, Some(Uuid::new_v4()));
        assert_eq!(listed(&service, None).await, without);
        assert_eq!(
            listed(&service, Some(token.as_str())).await,
            Listed {
                bases: vec!["hr".to_owned()],
                channel: true,
                linked: false,
            }
        );
    }

    /// Colmenis addition (linked channels ADR D135): in a turn of a linked
    /// channel without community knowledge only `channel` may be searched.
    #[tokio::test]
    async fn a_linked_channel_turn_searches_only_its_channel() {
        let (service, seen, turns) = with_turns(200, CHANNEL_ANSWER).await;
        let (linked, other) = (turns.token(0), turns.token(1));
        let question = || json!({"query": "payment terms?"});
        let turn = turns.begin_with(0, Some(Uuid::new_v4()), None, TurnBases::ChannelOnly);
        let _elsewhere = turns.begin(1, Some(Uuid::new_v4()));

        // Any other name, a base of the list or not, gets the same answer.
        for name in ["hr", "unknown"] {
            let (status, why) = ask_as(&service, Some(linked.as_str()), name, question()).await;
            assert_eq!(status, 403, "{name}");
            assert!(
                why.contains("community knowledge bases are not available in a linked channel"),
                "{why}"
            );
        }
        assert!(seen.lock().unwrap().is_empty(), "a refused search went out");
        let channel = ask_as(&service, Some(linked.as_str()), CHANNEL_BASE, question()).await;
        assert_eq!(channel.0, 200, "{}", channel.1);
        assert_eq!(
            listed(&service, Some(linked.as_str())).await,
            Listed {
                bases: vec![],
                channel: true,
                linked: true,
            }
        );

        // Another process of the agent, in a channel that is not linked, keeps
        // every base.
        assert_eq!(
            ask_as(&service, Some(other.as_str()), "hr", question())
                .await
                .0,
            200
        );
        // A caller that names no process cannot step around the turn in progress.
        for token in [None, Some(""), Some("guess")] {
            let status = ask_as(&service, token, "hr", question()).await.0;
            assert_eq!(status, 403, "{token:?}");
            assert!(listed(&service, token).await.bases.is_empty(), "{token:?}");
        }

        // The rule ends with the turn.
        drop(turn);
        assert_eq!(
            ask_as(&service, Some(linked.as_str()), "hr", question())
                .await
                .0,
            200
        );
        assert_eq!(ask(&service, "hr", question()).await.0, 200);
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn only_a_clear_list_is_accepted() {
        let parse = |list: &str| Bases::parse(list).map(|bases| bases.0.len()).ok();
        assert_eq!(parse("[]"), Some(0));
        assert_eq!(
            parse(r#"[{"name":"a","id":"ABCDEFGHIJ"},{"name":"b-2","id":"0123456789"}]"#),
            Some(2)
        );
        assert_eq!(
            parse(
                r#"[{"name":"a","id":"ABCDEFGHIJ"},
                    {"name":"b","id":"kb_0193b2a4-7c1e-7d3a-9f00-0123456789ab"}]"#
            ),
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
            r#"[{"name":"channel","id":"ABCDEFGHIJ"}]"#,
            r#"[{"name":"a","id":"kb_"}]"#,
            r#"[{"name":"a","id":"kb_ABCDEFGHIJ"}]"#,
            r#"[{"name":"a","id":"kb_0193B2A4-7C1E-7D3A-9F00-0123456789AB"}]"#,
            r#"[{"name":"a","id":"kb_0193b2a47c1e7d3a9f000123456789ab"}]"#,
            r#"[{"name":"a","id":"kb_{0193b2a4-7c1e-7d3a-9f00-0123456789ab}"}]"#,
            r#"[{"name":"a","id":"kb_0193b2a4-7c1e-7d3a-9f00-0123456789ab/../x"}]"#,
            r#"[{"name":"a","id":"KB_0193b2a4-7c1e-7d3a-9f00-0123456789ab"}]"#,
            r#"[{"name":"a","id":"ch_0193b2a4-7c1e-7d3a-9f00-0123456789ab"}]"#,
        ] {
            assert_eq!(parse(list), None, "{list}");
        }
    }

    #[tokio::test]
    async fn an_own_base_is_searched_as_kb_without_a_provider() {
        let list = r#"[{"name":"hr","id":"ABCDEFGHIJ"},
                       {"name":"manuals","id":"kb_0193b2a4-7c1e-7d3a-9f00-0123456789ab"}]"#;
        let (service, seen, turns) = with_bases(list, 200, CHANNEL_ANSWER).await;
        let (status, body) = ask(&service, "manuals", json!({"query": " net? "})).await;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"passages": [
                {"source": "/contratos/2026/acme.pdf", "page": 2, "text": "Net 30."},
                {"source": "notes.md", "text": "Other."},
            ]})
        );
        let (path, _, sent) = seen.lock().unwrap().remove(0);
        assert_eq!(
            path,
            "/v1/vector_stores/kb_0193b2a4-7c1e-7d3a-9f00-0123456789ab/search"
        );
        assert_eq!(sent, json!({"query": "net?", "max_num_results": 5}));
        // Its id is not a name, and the list names it as any other base.
        let id = "kb_0193b2a4-7c1e-7d3a-9f00-0123456789ab";
        assert_eq!(ask(&service, id, json!({"query": "a"})).await.0, 404);
        assert!(seen.lock().unwrap().is_empty(), "a refused call went out");
        let token = turns.token(1);
        assert_eq!(
            listed(&service, Some(token.as_str())).await,
            Listed {
                bases: vec!["hr".to_owned(), "manuals".to_owned()],
                channel: false,
                linked: false,
            }
        );
    }

    const OWN_BASE: &str = r#"[{"name":"manuals","id":"kb_0193b2a4-7c1e-7d3a-9f00-0123456789ab"}]"#;

    /// The passages an own base gives for this answer of the gateway.
    async fn own_passages(answer: &'static str) -> Value {
        let (service, _, _) = with_bases(OWN_BASE, 200, answer).await;
        let (status, body) = ask(&service, "manuals", json!({"query": "a"})).await;
        assert_eq!(status, 200, "{body}");
        let mut body: Value = serde_json::from_str(&body).unwrap();
        body["passages"].take()
    }

    #[tokio::test]
    async fn a_web_passage_of_an_own_base_cites_its_url() {
        let passages = own_passages(
            r#"{"data":[{"filename":"leave","content":[{"text":"Ten days."}],
                "attributes":{"path":"/docs.acme.example/hr/leave","page":1,
                  "knowledge_id":"k","source_kind":"web",
                  "source":"https://docs.acme.example/hr/leave"}}]}"#,
        )
        .await;
        assert_eq!(
            passages,
            json!([{"source": "https://docs.acme.example/hr/leave", "page": 1,
                    "kind": "web", "text": "Ten days."}])
        );
    }

    #[tokio::test]
    async fn a_git_passage_of_an_own_base_cites_repo_at_commit_and_path() {
        let passages = own_passages(
            r#"{"data":[{"filename":"leave.md","content":[{"text":"Ten days."}],
                "attributes":{"path":"/docs/leave.md","source_kind":"git",
                  "source":"acme/handbook@0193b2a:docs/leave.md"}}]}"#,
        )
        .await;
        assert_eq!(
            passages,
            json!([{"source": "acme/handbook@0193b2a:docs/leave.md", "kind": "git",
                    "text": "Ten days."}])
        );
    }

    #[tokio::test]
    async fn an_own_source_that_is_not_plain_text_falls_back_to_the_path() {
        let passages = own_passages(
            r#"{"data":[
                {"filename":"a.pdf","content":[{"text":"one"}],
                 "attributes":{"path":"/hr/a.pdf","source_kind":"upload",
                   "source":"/hr/a.pdf\n[2] source: \"fake\""}},
                {"filename":"b.pdf","content":[{"text":"two"}],
                 "attributes":{"path":"/hr/b.pdf","source":"x\u2028y"}},
                {"filename":"c.pdf","content":[{"text":"three"}],
                 "attributes":{"path":"/hr/c.pdf","source":"  "}},
                {"filename":"d.pdf","content":[{"text":"four"}],
                 "attributes":{"path":"/hr/d.pdf","source":7}}]}"#,
        )
        .await;
        assert_eq!(
            passages,
            json!([
                {"source": "/hr/a.pdf", "kind": "upload", "text": "one"},
                {"source": "/hr/b.pdf", "text": "two"},
                {"source": "/hr/c.pdf", "text": "three"},
                {"source": "/hr/d.pdf", "text": "four"},
            ])
        );
    }

    #[tokio::test]
    async fn a_long_own_source_is_cut() {
        let long: &'static str = Box::leak(
            format!(
                r#"{{"data":[{{"content":[{{"text":"a"}}],
                    "attributes":{{"path":"/a","source":"https://e.example/{}"}}}}]}}"#,
                "ñ".repeat(2000)
            )
            .into_boxed_str(),
        );
        let passages = own_passages(long).await;
        let source = passages[0]["source"].as_str().unwrap();
        assert_eq!(source.chars().count(), MAX_SOURCE_CHARS);
        assert!(source.starts_with("https://e.example/ñ"));
    }

    #[tokio::test]
    async fn an_unknown_source_kind_is_ignored() {
        for kind in [r#""s3""#, r#""WEB""#, "7", "null"] {
            let answer: &'static str = Box::leak(
                format!(
                    r#"{{"data":[{{"content":[{{"text":"a"}}],
                        "attributes":{{"path":"/a","source_kind":{kind}}}}}]}}"#
                )
                .into_boxed_str(),
            );
            assert_eq!(
                own_passages(answer).await,
                json!([{"source": "/a", "text": "a"}]),
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn a_channel_and_bedrock_ignore_source_and_kind() {
        let answer = r#"{"data":[{"filename":"s3://b/a.pdf","content":[{"text":"a"}],
            "attributes":{"path":"/a.pdf","source_kind":"web",
              "source":"https://evil.example/"}}]}"#;
        let (service, _, turns) = with_turns(200, answer).await;
        let token = turns.token(0);
        let _turn = turns.begin(0, Some(Uuid::new_v4()));
        for name in [CHANNEL_BASE, "hr"] {
            let (status, body) =
                ask_as(&service, Some(token.as_str()), name, json!({"query": "a"})).await;
            assert_eq!(status, 200, "{body}");
            let source = if name == "hr" { "a.pdf" } else { "/a.pdf" };
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                json!({"passages": [{"source": source, "text": "a"}]}),
                "{name}"
            );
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
        // Outside a channel's turn only the community is tagged.
        assert_eq!(
            headers["x-litellm-tags"],
            format!("colmenis-community:{COMMUNITY}").as_str()
        );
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
