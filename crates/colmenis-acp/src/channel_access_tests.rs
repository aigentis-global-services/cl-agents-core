//! Channel-based instruction access, exercised through both production
//! listener boundaries against a loopback relay.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::config::RespondTo;
use crate::{pool, relay, setup_mode, InboundAuthorGate, OwnerCache};

/// What the fake relay stores and how often each kind was asked for.
#[derive(Default)]
struct RelayState {
    /// Responses to kind:39002 queries by `#d`; a missing entry is HTTP 400.
    rosters: HashMap<String, Value>,
    /// Responses to kind:0 queries by author; a missing entry is HTTP 400.
    profiles: HashMap<String, Value>,
    roster_filters: Vec<Value>,
    profile_queries: usize,
}

impl RelayState {
    fn answer(&mut self, filter: &Value) -> Option<Value> {
        match filter["kinds"][0].as_u64() {
            Some(39002) => {
                self.roster_filters.push(filter.clone());
                self.rosters.get(filter["#d"][0].as_str()?).cloned()
            }
            Some(0) => {
                self.profile_queries += 1;
                self.profiles.get(filter["authors"][0].as_str()?).cloned()
            }
            _ => None,
        }
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map_or(0, |value| value.trim().parse().unwrap());
        if bytes.len() >= end + 4 + length {
            return Some((head, bytes[end + 4..].to_vec()));
        }
    }
}

async fn serve(state: Arc<Mutex<RelayState>>, relay_self: Option<String>) -> relay::RestClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let Some((head, body)) = read_request(&mut socket).await else {
                continue;
            };
            let answer = if head.starts_with("post /query") {
                let filters: Value = serde_json::from_slice(&body).unwrap();
                state.lock().unwrap().answer(&filters[0])
            } else {
                Some(
                    relay_self
                        .as_ref()
                        .map_or(json!({}), |key| json!({ "self": key })),
                )
            };
            let (status, body) = match answer {
                Some(body) => ("200 OK", body.to_string()),
                None => ("400 Bad Request", String::new()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    relay::RestClient {
        http: reqwest::Client::new(),
        base_url,
        keys: Keys::generate(),
        auth_tag_json: None,
    }
}

#[derive(Clone, Copy, Debug)]
enum Listener {
    Normal,
    Setup,
}

const LISTENERS: [Listener; 2] = [Listener::Normal, Listener::Setup];

struct World {
    relay_keys: Keys,
    agent: String,
    listed: Uuid,
    state: Arc<Mutex<RelayState>>,
    rest: relay::RestClient,
    gate: InboundAuthorGate,
    owner_cache: OwnerCache,
    channels: HashMap<Uuid, &'static str>,
    allowlist: HashSet<String>,
    respond_to: RespondTo,
}

impl World {
    async fn new() -> Self {
        Self::with_relay_identity(true).await
    }

    async fn with_relay_identity(advertised: bool) -> Self {
        let relay_keys = Keys::generate();
        let agent = Keys::generate().public_key().to_hex();
        let listed = Uuid::new_v4();
        let state = Arc::new(Mutex::new(RelayState::default()));
        let identity = advertised.then(|| relay_keys.public_key().to_hex());
        let rest = serve(state.clone(), identity).await;
        let gate =
            InboundAuthorGate::connect(&rest, &agent, &HashSet::from([listed]), "test").await;
        Self {
            relay_keys,
            agent,
            listed,
            state,
            rest,
            gate,
            owner_cache: OwnerCache::new(Some(Keys::generate().public_key().to_hex())),
            channels: HashMap::from([(listed, "stream")]),
            allowlist: HashSet::new(),
            respond_to: RespondTo::Allowlist,
        }
    }

    /// A person with a profile, already known not to be a sibling agent.
    fn person(&self) -> Keys {
        let keys = Keys::generate();
        self.set_profile(&keys, json!([profile(&keys, vec![])]));
        keys
    }

    fn set_profile(&self, keys: &Keys, response: Value) {
        let author = keys.public_key().to_hex();
        self.owner_cache.cache_sibling(author.clone(), false);
        self.state.lock().unwrap().profiles.insert(author, response);
    }

    fn roster(&self, channel: Uuid, members: &[(&Keys, &str)]) -> Event {
        signed_roster(&self.relay_keys, channel, "stream", members)
    }

    fn set_roster(&self, channel: Uuid, response: Value) {
        self.state
            .lock()
            .unwrap()
            .rosters
            .insert(channel.to_string(), response);
    }

    fn set_members(&self, channel: Uuid, members: &[(&Keys, &str)]) {
        self.set_roster(channel, json!([self.roster(channel, members)]));
    }

    fn roster_queries(&self) -> usize {
        self.state.lock().unwrap().roster_filters.len()
    }

    async fn admits(&mut self, listener: Listener, channel: Uuid, author: &Keys) -> bool {
        self.admits_event(listener, channel, mention(author, &self.agent, channel))
            .await
    }

    async fn admits_event(&mut self, listener: Listener, channel: Uuid, event: Event) -> bool {
        let channel_info = pool::ChannelInfoResolver::new(
            self.channels
                .iter()
                .map(|(id, channel_type)| {
                    let info = relay::ChannelInfo {
                        name: "channel".into(),
                        channel_type: (*channel_type).into(),
                        description: None,
                    };
                    (*id, info)
                })
                .collect(),
            self.rest.clone(),
        );
        let event = relay::ColmenisEvent {
            connection_generation: 0,
            channel_id: channel,
            event,
        };
        match listener {
            Listener::Normal => {
                crate::authorize_normal_listener_event(
                    &mut self.gate,
                    event,
                    &self.respond_to,
                    &self.allowlist,
                    &self.owner_cache,
                    &channel_info,
                    &self.rest,
                )
                .await
            }
            Listener::Setup => {
                setup_mode::authorize_setup_listener_event(
                    &mut self.gate,
                    event,
                    &self.respond_to,
                    &self.allowlist,
                    &self.owner_cache,
                    &channel_info,
                    &self.rest,
                )
                .await
            }
        }
        .is_some()
    }
}

fn tag<const N: usize>(values: [&str; N]) -> Tag {
    Tag::parse(values).unwrap()
}

fn profile(keys: &Keys, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::Metadata, "{}")
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap()
}

fn mention(author: &Keys, agent: &str, channel: Uuid) -> Event {
    EventBuilder::new(Kind::Custom(9), "do it")
        .tags([tag(["h", &channel.to_string()]), tag(["p", agent])])
        .sign_with_keys(author)
        .unwrap()
}

fn roster_event(signer: &Keys, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::Custom(39002), "")
        .tags(tags)
        .allow_self_tagging()
        .sign_with_keys(signer)
        .unwrap()
}

fn signed_roster(
    signer: &Keys,
    channel: Uuid,
    channel_type: &str,
    members: &[(&Keys, &str)],
) -> Event {
    let mut tags = vec![tag(["d", &channel.to_string()]), tag(["t", channel_type])];
    tags.extend(
        members
            .iter()
            .map(|(keys, role)| tag(["p", &keys.public_key().to_hex(), "", role])),
    );
    roster_event(signer, tags)
}

#[tokio::test]
async fn a_member_is_admitted_in_the_listed_channel_only() {
    for listener in LISTENERS {
        let mut world = World::new().await;
        let listed = world.listed;
        let other = Uuid::new_v4();
        world.channels.insert(other, "stream");
        for role in ["owner", "admin", "member", "guest"] {
            let person = world.person();
            world.set_members(listed, &[(&person, role)]);
            world.set_members(other, &[(&person, role)]);
            world.gate.set_channel_access_ttl_for_test(Duration::ZERO);
            assert!(
                world.admits(listener, listed, &person).await,
                "{listener:?}: {role}"
            );
            let queries = world.roster_queries();
            assert!(!world.admits(listener, other, &person).await);
            assert_eq!(
                world.roster_queries(),
                queries,
                "a channel that is not listed needs no roster query"
            );
        }
        let filter = world.state.lock().unwrap().roster_filters[0].clone();
        assert_eq!(
            filter["authors"],
            json!([world.relay_keys.public_key().to_hex()])
        );
    }
}

/// The channel is the delivering subscription's. An `h` tag that names the
/// listed channel gives nothing elsewhere.
#[tokio::test]
async fn an_h_tag_cannot_claim_the_listed_channel() {
    let mut world = World::new().await;
    let listed = world.listed;
    let other = Uuid::new_v4();
    world.channels.insert(other, "stream");
    let person = world.person();
    world.set_members(listed, &[(&person, "member")]);
    let forged = mention(&person, &world.agent, listed);
    assert!(!world.admits_event(Listener::Normal, other, forged).await);
}

#[tokio::test]
async fn a_stranger_to_the_channel_is_refused() {
    let mut world = World::new().await;
    let listed = world.listed;
    let (member, stranger) = (world.person(), world.person());
    world.set_members(listed, &[(&member, "member")]);
    assert!(!world.admits(Listener::Normal, listed, &stranger).await);
    assert_eq!(world.state.lock().unwrap().profile_queries, 0);
}

#[tokio::test]
async fn leaving_and_joining_take_effect_when_the_cache_expires() {
    let mut world = World::new().await;
    let listed = world.listed;
    let (leaves, joins) = (world.person(), world.person());
    world.set_members(listed, &[(&leaves, "member")]);
    assert!(world.admits(Listener::Normal, listed, &leaves).await);

    world.set_members(listed, &[(&joins, "member")]);
    assert!(world.admits(Listener::Normal, listed, &leaves).await);
    assert!(!world.admits(Listener::Normal, listed, &joins).await);

    world.gate.set_channel_access_ttl_for_test(Duration::ZERO);
    assert!(!world.admits(Listener::Normal, listed, &leaves).await);
    assert!(world.admits(Listener::Normal, listed, &joins).await);
}

#[tokio::test]
async fn a_busy_listed_channel_reuses_one_lookup() {
    let mut world = World::new().await;
    let listed = world.listed;
    let (member, stranger) = (world.person(), world.person());
    world.set_members(listed, &[(&member, "member")]);
    for _ in 0..5 {
        assert!(world.admits(Listener::Normal, listed, &member).await);
        assert!(!world.admits(Listener::Normal, listed, &stranger).await);
    }
    assert_eq!(world.roster_queries(), 1);
    assert_eq!(world.state.lock().unwrap().profile_queries, 1);

    // A failed lookup is remembered too, so an outage is not asked about on
    // every message.
    let mut world = World::new().await;
    let listed = world.listed;
    let person = world.person();
    for _ in 0..5 {
        assert!(!world.admits(Listener::Normal, listed, &person).await);
    }
    assert_eq!(world.roster_queries(), 1);
}

#[tokio::test]
async fn agents_are_refused() {
    for listener in LISTENERS {
        let mut world = World::new().await;
        let listed = world.listed;
        let bot = world.person();

        let owned = Keys::generate();
        let auth: Vec<String> = serde_json::from_str(
            &colmenis_sdk::nip_oa::compute_auth_tag(&Keys::generate(), &owned.public_key(), "")
                .unwrap(),
        )
        .unwrap();
        world.set_profile(
            &owned,
            json!([profile(&owned, vec![Tag::parse(auth).unwrap()])]),
        );

        // An attribution that does not verify is not proof of a person.
        let unclear = Keys::generate();
        world.set_profile(
            &unclear,
            json!([profile(&unclear, vec![tag(["auth", "x"])])]),
        );

        world.set_members(
            listed,
            &[(&bot, "bot"), (&owned, "member"), (&unclear, "member")],
        );
        for agent in [&bot, &owned, &unclear] {
            assert!(!world.admits(listener, listed, agent).await);
        }
    }
}

#[tokio::test]
async fn a_listed_dm_admits_nobody() {
    for listener in LISTENERS {
        let mut world = World::new().await;
        let listed = world.listed;
        let person = world.person();
        world.set_members(listed, &[(&person, "member")]);
        world.channels.insert(listed, "dm");
        assert!(!world.admits(listener, listed, &person).await);
        assert_eq!(world.roster_queries(), 0);

        // Nor when only the relay's signed roster says that it is a DM.
        world.channels.insert(listed, "stream");
        let roster = signed_roster(&world.relay_keys, listed, "dm", &[(&person, "member")]);
        world.set_roster(listed, json!([roster]));
        assert!(!world.admits(listener, listed, &person).await);
        assert_eq!(world.roster_queries(), 1);
    }
}

#[tokio::test]
async fn an_unusable_roster_refuses() {
    let mut world = World::new().await;
    let listed = world.listed;
    let person = world.person();
    let key = person.public_key().to_hex();
    world.gate.set_channel_access_ttl_for_test(Duration::ZERO);

    // No answer at all: HTTP error.
    assert!(!world.admits(Listener::Normal, listed, &person).await);

    let relay_keys = world.relay_keys.clone();
    let d = listed.to_string();
    let good = world.roster(listed, &[(&person, "member")]);
    let mut tampered = serde_json::to_value(world.roster(listed, &[])).unwrap();
    tampered["tags"] = serde_json::to_value(&good).unwrap()["tags"].clone();
    let raw = |tags: Vec<Tag>| json!([roster_event(&relay_keys, tags)]);
    let member = || tag(["p", &key, "", "member"]);
    for (case, response) in [
        ("not an array", json!({})),
        ("no roster", json!([])),
        (
            "not an event",
            json!([{ "tags": [["p", key, "", "member"]] }]),
        ),
        ("two rosters", json!([good, good])),
        (
            "not signed by the relay",
            json!([signed_roster(
                &person,
                listed,
                "stream",
                &[(&person, "member")]
            )]),
        ),
        ("broken signature", json!([tampered])),
        (
            "another channel",
            json!([world.roster(Uuid::new_v4(), &[(&person, "member")])]),
        ),
        ("no channel", raw(vec![member()])),
        (
            "two channels",
            raw(vec![tag(["d", &d]), tag(["d", "x"]), member()]),
        ),
        ("no role", raw(vec![tag(["d", &d]), tag(["p", &key])])),
        (
            "unknown role",
            raw(vec![tag(["d", &d]), tag(["p", &key, "", "robot"])]),
        ),
        (
            "a malformed member",
            raw(vec![
                tag(["d", &d]),
                member(),
                tag(["p", "x", "", "member"]),
            ]),
        ),
        (
            "two roles",
            raw(vec![tag(["d", &d]), member(), tag(["p", &key, "", "bot"])]),
        ),
    ] {
        world.set_roster(listed, response);
        assert!(
            !world.admits(Listener::Normal, listed, &person).await,
            "{case}"
        );
    }

    world.set_roster(listed, json!([good]));
    assert!(world.admits(Listener::Normal, listed, &person).await);
}

#[tokio::test]
async fn an_unusable_profile_refuses() {
    let mut world = World::new().await;
    let listed = world.listed;
    let person = world.person();
    world.set_members(listed, &[(&person, "member")]);
    world.gate.set_channel_access_ttl_for_test(Duration::ZERO);

    let good = profile(&person, vec![]);
    let other = profile(&Keys::generate(), vec![]);
    for (case, response) in [
        ("not an array", json!({})),
        ("no profile", json!([])),
        ("not an event", json!([{ "tags": [] }])),
        ("two profiles", json!([good, good])),
        ("another author", json!([other])),
        (
            "another kind",
            json!([mention(&person, &world.agent, listed)]),
        ),
    ] {
        world.set_profile(&person, response);
        assert!(
            !world.admits(Listener::Normal, listed, &person).await,
            "{case}"
        );
    }
    world.state.lock().unwrap().profiles.clear();
    assert!(!world.admits(Listener::Normal, listed, &person).await);

    world.set_profile(&person, json!([good]));
    assert!(world.admits(Listener::Normal, listed, &person).await);
}

#[tokio::test]
async fn a_relay_without_an_identity_refuses() {
    let mut world = World::with_relay_identity(false).await;
    let listed = world.listed;
    let person = world.person();
    world.set_members(listed, &[(&person, "member")]);
    assert!(!world.admits(Listener::Normal, listed, &person).await);
    assert_eq!(world.roster_queries(), 0);
}

#[tokio::test]
async fn people_and_channels_combine() {
    for listener in LISTENERS {
        let mut world = World::new().await;
        let listed = world.listed;
        let other = Uuid::new_v4();
        world.channels.insert(other, "stream");
        let (member, allowed, stranger) = (world.person(), world.person(), world.person());
        world.allowlist.insert(allowed.public_key().to_hex());
        world.set_members(listed, &[(&member, "member")]);

        assert!(world.admits(listener, other, &allowed).await);
        assert!(world.admits(listener, listed, &allowed).await);
        assert_eq!(world.roster_queries(), 0, "a listed person needs no roster");
        assert!(world.admits(listener, listed, &member).await);
        assert!(!world.admits(listener, other, &member).await);
        assert!(!world.admits(listener, listed, &stranger).await);

        for mode in [RespondTo::OwnerOnly, RespondTo::Nobody] {
            world.respond_to = mode;
            assert!(!world.admits(listener, listed, &member).await);
        }
    }
}

/// A workflow acts for its owner, in this channel as anywhere.
#[tokio::test]
async fn a_workflow_is_judged_by_its_owner() {
    let mut world = World::new().await;
    let listed = world.listed;
    let (member, stranger) = (world.person(), world.person());
    world.set_members(listed, &[(&member, "member")]);
    for (owner, admitted) in [(&member, true), (&stranger, false)] {
        let event = crate::author_gate_tests::relay_signed_workflow_dispatch(
            &world.relay_keys,
            &owner.public_key().to_hex(),
            &world.agent,
        );
        assert_eq!(
            world.admits_event(Listener::Normal, listed, event).await,
            admitted
        );
    }
}
