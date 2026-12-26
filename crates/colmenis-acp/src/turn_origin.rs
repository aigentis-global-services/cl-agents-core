//! Colmenis addition (not part of upstream): who each admitted event is from,
//! as the inbound author gate resolved it (`effective_prompt_author`: relay
//! signed and forwarded events count as their real author).
//!
//! The queue keeps events, not their authors, so the listener records the
//! author here when it admits an event, and the turn that event starts reads
//! it back. The boundary names that person as the requester of an agent draft
//! sent in the turn (cl-agents-workspace
//! `docs/architecture/guided-agent-creation-adr.md`, D95), never the model.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

/// Events remembered; the oldest is forgotten first. Far more than wait in a
/// queue at once.
const CAPACITY: usize = 4096;

/// The author and id of the event that started a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct Origin {
    /// Lowercase 64-hex public key.
    pub author: String,
    /// Lowercase 64-hex event id.
    pub event_id: String,
}

#[derive(Default)]
struct Authors {
    by_event: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Authors {
    fn record(&mut self, event_id: &str, author: &str, capacity: usize) {
        if self
            .by_event
            .insert(event_id.to_owned(), author.to_owned())
            .is_none()
        {
            self.order.push_back(event_id.to_owned());
        }
        while self.order.len() > capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.by_event.remove(&oldest);
            }
        }
    }

    fn of(&self, event_id: &str) -> Option<Origin> {
        let author = self.by_event.get(event_id)?;
        Some(Origin {
            author: author.clone(),
            event_id: event_id.to_owned(),
        })
    }
}

fn authors() -> std::sync::MutexGuard<'static, Authors> {
    static AUTHORS: OnceLock<Mutex<Authors>> = OnceLock::new();
    AUTHORS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Remember that `event_id` is from `author`.
pub(crate) fn record(event_id: &str, author: &str) {
    authors().record(event_id, author, CAPACITY);
}

/// The origin of a turn started by `event_id`, when its author was recorded.
pub(crate) fn of(event_id: &str) -> Option<Origin> {
    authors().of(event_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_admitted_event_names_its_author() {
        let event = "e".repeat(64);
        let author = "a".repeat(64);
        record(&event, &author);
        assert_eq!(
            of(&event),
            Some(Origin {
                author,
                event_id: event
            })
        );
        assert_eq!(of(&"f".repeat(64)), None);
    }

    #[test]
    fn the_oldest_events_are_forgotten_first() {
        let mut authors = Authors::default();
        authors.record("1", "a", 2);
        authors.record("2", "b", 2);
        // Recording an event again keeps its place.
        authors.record("1", "a", 2);
        authors.record("3", "c", 2);
        assert_eq!(authors.of("1"), None);
        assert_eq!(authors.of("2").unwrap().author, "b");
        assert_eq!(authors.of("3").unwrap().author, "c");
        assert_eq!(authors.order.len(), 2);
    }
}
