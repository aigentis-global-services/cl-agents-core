use super::super::tests::{next_test_frame, test_channel_filter};
use super::*;
use crate::agent_identity::{tests::TestIdentity, IDENTITY_HEADER};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

type Server = WebSocketStream<TcpStream>;

/// Accept one connection and sign it in. Returns the identity header it sent.
#[allow(clippy::result_large_err)] // tungstenite's handshake callback type
async fn accept(listener: &TcpListener) -> (Server, Option<String>) {
    let (stream, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("a connection")
        .unwrap();
    let mut header = None;
    let callback = |request: &Request, response: Response| {
        let value = request.headers().get(IDENTITY_HEADER);
        header = value.map(|v| v.to_str().unwrap().to_owned());
        Ok(response)
    };
    let mut server = tokio_tungstenite::accept_hdr_async(stream, callback)
        .await
        .unwrap();
    send(&mut server, json!(["AUTH", "challenge"])).await;
    let auth = next_test_frame(&mut server).await;
    assert_eq!(auth[0], "AUTH");
    send(&mut server, json!(["OK", auth[1]["id"], true, ""])).await;
    (server, header)
}

async fn send(server: &mut Server, frame: Value) {
    server
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn subscribed(server: &mut Server, sub: &str) -> Value {
    loop {
        let frame = next_test_frame(server).await;
        if frame[0] == "REQ" && frame[1] == sub {
            return frame;
        }
    }
}

fn event(content: &str, created_at: u64) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .custom_created_at(nostr::Timestamp::from(created_at))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

struct Harness {
    relay: HarnessRelay,
    listener: TcpListener,
    identity: TestIdentity,
    server: Server,
    header: Option<String>,
    channel: Uuid,
}

/// A signed-in harness subscribed to one channel, opened with `first`, which
/// lasts `secs`.
async fn harness(secs: u64) -> Harness {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let identity = TestIdentity::install(&url);
    identity.issue("first", secs);
    let keys = Keys::generate();
    let pubkey = keys.public_key().to_hex();
    let (relay, (mut server, header)) = tokio::join!(
        HarnessRelay::connect(&url, &keys, &pubkey, None),
        accept(&listener)
    );
    let mut relay = relay.unwrap();
    let channel = Uuid::new_v4();
    relay
        .subscribe_channel(channel, test_channel_filter())
        .await
        .unwrap();
    relay.subscribe_observer_controls().await.unwrap();
    subscribed(&mut server, &channel_sub_id(channel)).await;
    subscribed(&mut server, OBSERVER_CONTROL_SUB_ID).await;
    Harness {
        relay,
        listener,
        identity,
        server,
        header,
        channel,
    }
}

async fn received(relay: &mut HarnessRelay) -> Vec<String> {
    let mut contents = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_millis(300), relay.next_event()).await {
        contents.push(event.event.content.to_string());
    }
    contents
}

/// The next connection is signed in and subscribed while the current one still
/// delivers; what arrives meanwhile is delivered once, whatever its timestamp.
#[tokio::test]
async fn a_connection_is_replaced_without_a_gap_or_a_repeat() {
    let mut h = harness(8).await;
    assert_eq!(h.header.as_deref(), Some("Bearer first"));
    let sub = channel_sub_id(h.channel);
    let now = unix_now_secs();
    send(&mut h.server, json!(["EVENT", sub, event("one", now)])).await;

    h.identity.issue("second", 300);
    // Due at 6 s: a quarter of the first assertion's life before its end.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (mut next, header) = accept(&h.listener).await;
    assert_eq!(header.as_deref(), Some("Bearer second"));
    let mut controls = h.relay.take_observer_control_rx().unwrap();

    subscribed(&mut next, &sub).await;
    subscribed(&mut next, OBSERVER_CONTROL_SUB_ID).await;
    // Reached only the old connection, too old for the new one's replay cursor.
    let late = event("late", now - 100);
    let both = event("both", now + 1);
    let control = event("control", now + 1);
    send(&mut h.server, json!(["EVENT", sub, late])).await;
    for server in [&mut h.server, &mut next] {
        send(server, json!(["EVENT", sub, both])).await;
        send(server, json!(["EVENT", OBSERVER_CONTROL_SUB_ID, control])).await;
    }
    // The old connection is closed, not abandoned.
    loop {
        match timeout(Duration::from_secs(5), h.server.next()).await {
            Ok(Some(Ok(Message::Close(_)))) => break,
            Ok(Some(Ok(_))) => {}
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
    drop(h.server);
    send(&mut next, json!(["EVENT", sub, event("after", now + 2)])).await;
    assert_eq!(
        received(&mut h.relay).await,
        ["one", "late", "both", "after"]
    );
    assert_eq!(controls.recv().await.unwrap().content, "control");
    assert!(controls.try_recv().is_err(), "a control frame acts once");
    h.relay.shutdown().await;
}

/// With no assertion to present, a closed connection is not retried until the
/// identity has one again, and then resumes from the last event.
#[tokio::test]
async fn an_expired_connection_waits_for_the_next_assertion() {
    let mut h = harness(6).await;
    let sub = channel_sub_id(h.channel);
    let now = unix_now_secs();
    send(&mut h.server, json!(["EVENT", sub, event("one", now)])).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    h.server.close(None).await.unwrap();
    timeout(Duration::from_secs(4), h.listener.accept())
        .await
        .expect_err("nothing to present, so no attempt");

    // Then at once: waiting climbed no backoff ladder.
    h.identity.issue("second", 300);
    let (mut next, header) = timeout(Duration::from_millis(700), accept(&h.listener))
        .await
        .expect("reconnects as soon as it can");
    assert_eq!(header.as_deref(), Some("Bearer second"));
    let req = subscribed(&mut next, &sub).await;
    assert_eq!(req[2]["since"], now - SINCE_SKEW_SECS);
    h.relay.shutdown().await;
}

#[tokio::test]
async fn http_requests_carry_the_assertion_to_this_relay_only() {
    let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
    let log = seen.clone();
    let app = axum::Router::new().route(
        "/query",
        axum::routing::post(move |headers: axum::http::HeaderMap| async move {
            let value = headers.get(IDENTITY_HEADER);
            log.lock()
                .unwrap()
                .push(value.map(|v| v.to_str().unwrap().to_owned()));
            "[]"
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let rest = RestClient {
        http: reqwest::Client::new(),
        base_url: base_url.clone(),
        keys: Keys::generate(),
        auth_tag_json: None,
    };
    rest.query(&[]).await.unwrap();
    let other = TestIdentity::install("ws://127.0.0.1:1");
    other.issue("other", 300);
    rest.query(&[]).await.unwrap();
    let identity = TestIdentity::install(&base_url);
    // The first request waits for the first assertion.
    let (result, ()) = tokio::join!(rest.query(&[]), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        identity.issue("mine", 300);
    });
    result.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [None, None, Some("Bearer mine".to_owned())]
    );
}
