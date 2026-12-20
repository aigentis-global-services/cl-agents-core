//! Replaces the relay connection before its NIP-FI assertion expires.
//!
//! The relay closes a connection when the assertion it was opened with expires.
//! Reconnecting after that works, but an event that arrives in the gap with an
//! older timestamp than the replay cursor would be missed, several times an
//! hour. So the next connection is opened and subscribed while the current one
//! still delivers, and the current one is read to its end before it is dropped.
//! Events both deliver are dropped as duplicates by the usual `seen_ids` check.
//!
//! Inert without an agent identity.
use super::*;
use crate::agent_identity::{for_relay, AgentIdentity};
use std::sync::Arc;
use tokio::task::JoinSet;

type Connection = (WsStream, VecDeque<RelayMessage>);

/// Delay between attempts to open the next connection.
const ATTEMPT_INTERVAL: Duration = Duration::from_secs(10);
/// How long the old connection is still read after the new one subscribed.
const OVERLAP: Duration = Duration::from_secs(1);

pub(super) struct Rotation {
    identity: Option<Arc<AgentIdentity>>,
    relay_url: String,
    keys: Keys,
    auth_tag: Option<nostr::Tag>,
    not_before: tokio::time::Instant,
    /// The attempt in flight, aborted on drop.
    attempt: JoinSet<Result<Connection, RelayError>>,
}

impl Rotation {
    pub(super) fn new(relay_url: &str, keys: &Keys, auth_tag: Option<&nostr::Tag>) -> Self {
        Self {
            identity: for_relay(relay_url),
            relay_url: relay_url.to_owned(),
            keys: keys.clone(),
            auth_tag: auth_tag.cloned(),
            not_before: tokio::time::Instant::now(),
            attempt: JoinSet::new(),
        }
    }

    /// The connection to switch to, once one is due and open. Pending forever
    /// without an identity. Cancel-safe: an attempt in flight carries on.
    pub(super) async fn next(&mut self) -> Connection {
        let Some(identity) = self.identity.clone() else {
            return std::future::pending().await;
        };
        loop {
            if self.attempt.is_empty() {
                identity.replacement_due().await;
                tokio::time::sleep_until(self.not_before).await;
                self.not_before = tokio::time::Instant::now() + ATTEMPT_INTERVAL;
                let (url, keys, tag) = (
                    self.relay_url.clone(),
                    self.keys.clone(),
                    self.auth_tag.clone(),
                );
                self.attempt
                    .spawn(async move { do_connect(&url, &keys, tag.as_ref()).await });
            }
            match self.attempt.join_next().await {
                Some(Ok(Ok(connection))) => return connection,
                Some(Ok(Err(e))) => {
                    warn!("could not open the next relay connection, keeping this one: {e}");
                }
                Some(Err(e)) => warn!("relay connection task failed: {e}"),
                None => {}
            }
        }
    }
}

/// Make `next` the live connection, then finish the old one.
#[allow(clippy::too_many_arguments)]
pub(super) async fn switch(
    next: Connection,
    ws: &mut WsStream,
    event_tx: &mpsc::Sender<Option<ColmenisEvent>>,
    observer_control_tx: &mpsc::Sender<Event>,
    cmd_rx: &mut mpsc::Receiver<RelayCommand>,
    state: &mut BgState,
    keys: &Keys,
    relay_url: &str,
    agent_pubkey_hex: &str,
    auth_tag: Option<&nostr::Tag>,
) -> ReconnectOutcome {
    // A planned replacement, not a lost connection: without this line the
    // resubscribe below reads like an outage every half assertion lifetime.
    info!("replacing the relay connection before its assertion expires");
    let (new_ws, buffer) = next;
    let mut old = std::mem::replace(ws, new_ws);
    state.connection_generation = state.connection_generation.saturating_add(1);
    state.requeue_observer_in_flight();
    let alive = process_handshake_buffer(
        ws,
        buffer,
        event_tx,
        observer_control_tx,
        state,
        keys,
        relay_url,
        agent_pubkey_hex,
        auth_tag,
    )
    .await;
    let outcome = if alive {
        match resubscribe_after_reconnect(ws, cmd_rx, state, agent_pubkey_hex, true).await {
            ResubscribeResult::Ok => ReconnectOutcome::Ok,
            ResubscribeResult::RetryConnection => ReconnectOutcome::Failed,
            ResubscribeResult::Shutdown => return ReconnectOutcome::Shutdown,
        }
    } else {
        ReconnectOutcome::Failed
    };

    // Events and receipts only: anything else the old connection still says is
    // about subscriptions that now live on the new one.
    for closing in [false, true] {
        if closing {
            let _ = ws_send_timeout(&mut old, Message::Close(None), 1).await;
        }
        let until = tokio::time::Instant::now() + OVERLAP;
        while let Ok(Some(Ok(message))) = tokio::time::timeout_at(until, old.next()).await {
            let Message::Text(text) = &message else {
                continue;
            };
            let control = match parse_relay_message(text) {
                Ok(RelayMessage::Event {
                    subscription_id,
                    event,
                }) => (subscription_id == OBSERVER_CONTROL_SUB_ID).then(|| event.id.to_hex()),
                Ok(RelayMessage::Ok { accepted: true, .. }) => None,
                _ => continue,
            };
            handle_ws_message(
                message,
                &mut old,
                event_tx,
                observer_control_tx,
                state,
                keys,
                relay_url,
                agent_pubkey_hex,
                auth_tag,
            )
            .await;
            if let Some(id) = control {
                state.seen_ids.insert(id);
            }
        }
    }
    debug!("previous relay connection drained and closed");
    outcome
}

#[cfg(test)]
mod tests;
