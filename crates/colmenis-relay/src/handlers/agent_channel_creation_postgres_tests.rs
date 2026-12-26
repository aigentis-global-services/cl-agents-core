//! Colmenis addition (COL-450): a kind:9007 signed by an agent key is refused
//! unless the community's `agent_channel_creation` is `direct`. People are
//! not affected, and community guests keep their own refusal.

use std::sync::Arc;

use colmenis_core::TenantContext;
use colmenis_db::community_roster::OperatorRosterRole;
use colmenis_db::AgentChannelCreation;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, http_auth, state};
use crate::handlers::ingest::{
    ingest_event, IngestAuth, IngestError, IngestResult, AGENT_CHANNEL_CREATION_DENIED,
    COMMUNITY_GUEST_DENIED,
};
use crate::state::AppState;

struct Fixture {
    state: Arc<AppState>,
    tenant: TenantContext,
    person: Keys,
    /// An agent whose owner is `person` (`users.agent_owner_pubkey`).
    agent: Keys,
}

impl Fixture {
    async fn new() -> Self {
        let state = state().await;
        let tenant = community(&state, "agent-channel-creation").await;
        let (person, agent) = (Keys::generate(), Keys::generate());
        make_agent(&state, &tenant, &agent, &person).await;
        Self {
            state,
            tenant,
            person,
            agent,
        }
    }

    async fn set(&self, value: AgentChannelCreation) {
        self.state
            .db
            .set_community_agent_channel_creation(self.tenant.community(), value)
            .await
            .expect("set agent channel creation")
            .expect("active community");
    }

    async fn create(&self, keys: &Keys, auth: IngestAuth) -> (Uuid, Event, IngestOutcome) {
        let channel_id = Uuid::new_v4();
        let event = EventBuilder::new(Kind::Custom(9007), "")
            .tags([
                Tag::parse(["h", &channel_id.to_string()]).unwrap(),
                Tag::parse(["name", &format!("agent-{}", channel_id.simple())]).unwrap(),
            ])
            .sign_with_keys(keys)
            .expect("sign 9007");
        let result = ingest_event(&self.state, &self.tenant, event.clone(), auth).await;
        (channel_id, event, result)
    }

    /// Whether the channel row or the kind:9007 was stored.
    async fn stored(&self, channel_id: Uuid, event: &Event) -> (bool, bool) {
        let pool = self.state.db.pool();
        let channel: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM channels WHERE community_id = $1 AND id = $2)",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(channel_id)
        .fetch_one(pool)
        .await
        .expect("read channel");
        let stored_event: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM events WHERE community_id = $1 AND id = $2)",
        )
        .bind(self.tenant.community().as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(pool)
        .await
        .expect("read event");
        (channel, stored_event)
    }
}

type IngestOutcome = Result<IngestResult, IngestError>;

async fn make_agent(state: &AppState, tenant: &TenantContext, agent: &Keys, owner: &Keys) {
    for keys in [owner, agent] {
        state
            .db
            .ensure_user(tenant.community(), keys.public_key().as_bytes())
            .await
            .expect("ensure user");
    }
    assert!(state
        .db
        .set_agent_owner(
            tenant.community(),
            agent.public_key().as_bytes(),
            owner.public_key().as_bytes(),
        )
        .await
        .expect("set agent owner"));
}

fn rejected_with(result: IngestOutcome, message: &str) {
    match result {
        Err(IngestError::Rejected(reason)) => assert_eq!(reason, message),
        other => panic!("expected {message:?}, got {:?}", other.map(|_| ())),
    }
}

fn accepted(result: IngestOutcome, what: &str) {
    if let Err(error) = result {
        panic!("{what}: {error:?}");
    }
}

#[test]
fn the_refusal_carries_the_prefix_the_cli_recognizes() {
    assert!(AGENT_CHANNEL_CREATION_DENIED.starts_with("restricted: agent_channel_creation: "));
    assert_eq!(
        AGENT_CHANNEL_CREATION_DENIED,
        "restricted: agent_channel_creation: agents propose channels as drafts; \
         the person who asked creates the channel"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agent_cannot_create_a_channel_by_default_and_nothing_is_stored() {
    let f = Fixture::new().await;

    let (channel_id, event, result) = f.create(&f.agent, http_auth(&f.agent)).await;
    rejected_with(result, AGENT_CHANNEL_CREATION_DENIED);
    assert_eq!(f.stored(channel_id, &event).await, (false, false));
    assert!(!f
        .state
        .db
        .is_member(
            f.tenant.community(),
            channel_id,
            &f.agent.public_key().to_bytes()
        )
        .await
        .expect("membership read"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agent_creates_channels_when_the_community_allows_it_directly() {
    let f = Fixture::new().await;
    f.set(AgentChannelCreation::Direct).await;

    let (channel_id, event, result) = f.create(&f.agent, http_auth(&f.agent)).await;
    accepted(result, "agent creates a channel under direct");
    assert_eq!(f.stored(channel_id, &event).await, (true, true));

    // Back to draft: the next kind:9007 sees the change (no cache).
    f.set(AgentChannelCreation::Draft).await;
    let (_, _, result) = f.create(&f.agent, http_auth(&f.agent)).await;
    rejected_with(result, AGENT_CHANNEL_CREATION_DENIED);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn people_create_channels_under_either_setting() {
    let f = Fixture::new().await;

    let (channel_id, event, result) = f.create(&f.person, http_auth(&f.person)).await;
    accepted(result, "a person creates a channel under draft");
    assert_eq!(f.stored(channel_id, &event).await, (true, true));

    f.set(AgentChannelCreation::Direct).await;
    let (_, _, result) = f.create(&f.person, http_auth(&f.person)).await;
    accepted(result, "a person creates a channel under direct");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_community_guest_keeps_the_guest_refusal() {
    let f = Fixture::new().await;
    let (guest, guest_agent) = (Keys::generate(), Keys::generate());
    make_agent(&f.state, &f.tenant, &guest_agent, &f.person).await;
    for keys in [&guest, &guest_agent] {
        let _ = f
            .state
            .db
            .upsert_relay_member_as_operator(
                f.tenant.community(),
                &keys.public_key().to_hex(),
                OperatorRosterRole::Guest,
                Uuid::new_v4(),
                &f.state.relay_keypair,
            )
            .await
            .expect("roster upsert");
    }

    let (_, _, result) = f.create(&guest, http_auth(&guest)).await;
    rejected_with(result, COMMUNITY_GUEST_DENIED);
    // A guest that is also an agent key gets the guest refusal: it is checked
    // first.
    let (_, _, result) = f.create(&guest_agent, http_auth(&guest_agent)).await;
    rejected_with(result, COMMUNITY_GUEST_DENIED);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_session_admitted_with_an_owner_is_an_agent_without_a_stored_owner() {
    let f = Fixture::new().await;
    // No users.agent_owner_pubkey: only the socket knows the owner (NIP-OA).
    let agent = Keys::generate();
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let (ctrl, _ctrl_rx) = tokio::sync::mpsc::channel(4);
    let (terminal, _terminal_rx) = tokio::sync::mpsc::channel(1);
    let cancel = tokio_util::sync::CancellationToken::new();
    let conn_id = Uuid::new_v4();
    f.state.conn_manager.register(
        conn_id,
        tx,
        ctrl,
        terminal,
        None,
        cancel.clone(),
        f.tenant.community(),
        Arc::new(std::sync::atomic::AtomicU8::new(0)),
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        3,
        crate::state::CommunityConnectionControl::new(cancel.clone()),
    );
    f.state
        .conn_manager
        .set_authenticated_pubkey(conn_id, agent.public_key().to_bytes().to_vec());
    let websocket = |conn_id| {
        let IngestAuth::Http { pubkey, scopes, .. } = http_auth(&agent) else {
            unreachable!("http_auth builds HTTP auth");
        };
        IngestAuth::Nip42 {
            pubkey,
            scopes,
            channel_ids: None,
            conn_id,
        }
    };

    assert!(!f.state.conn_manager.has_admitted_owner(conn_id));
    let (_, _, result) = f.create(&agent, websocket(conn_id)).await;
    accepted(result, "a socket without an owner is a person's");

    f.state
        .conn_manager
        .set_admitted_owner(conn_id, f.person.public_key().to_bytes());
    assert!(f.state.conn_manager.has_admitted_owner(conn_id));
    let (channel_id, event, result) = f.create(&agent, websocket(conn_id)).await;
    rejected_with(result, AGENT_CHANNEL_CREATION_DENIED);
    assert_eq!(f.stored(channel_id, &event).await, (false, false));
}
