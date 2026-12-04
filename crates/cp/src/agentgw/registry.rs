// SPDX-License-Identifier: AGPL-3.0-only
//! The agents connected right now. One session per node: a new one replaces the old one only
//! after it has completed the handshake.
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use bn_proto::agent::envelope::Payload;
use tokio::sync::mpsc;
use uuid::Uuid;

const QUEUE: usize = 32;
const FLAP_WINDOW: Duration = Duration::from_secs(60);
/// More session changes than this within the window raise a warning event.
const FLAP_LIMIT: usize = 3;

struct Handle {
    session: u64,
    tx: mpsc::Sender<Payload>,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<Uuid, Handle>,
    history: HashMap<Uuid, Vec<Instant>>,
    next: u64,
}

#[derive(Default)]
pub struct Registry {
    inner: Mutex<Inner>,
}

pub struct Registered {
    pub session: u64,
    /// Ends (returns `None`) when the session is replaced or the node is disconnected.
    pub rx: mpsc::Receiver<Payload>,
    /// True exactly once, when the node starts changing sessions too often.
    pub started_flapping: bool,
}

impl Registry {
    pub fn register(&self, node_id: Uuid) -> Registered {
        let mut inner = self.inner.lock().expect("session registry lock");
        inner.next += 1;
        let session = inner.next;
        let (tx, rx) = mpsc::channel(QUEUE);
        inner.sessions.insert(node_id, Handle { session, tx });
        let history = inner.history.entry(node_id).or_default();
        history.retain(|t| t.elapsed() < FLAP_WINDOW);
        history.push(Instant::now());
        let started_flapping = history.len() == FLAP_LIMIT + 1;
        Registered { session, rx, started_flapping }
    }

    /// Removes the session unless a newer one has already taken its place.
    pub fn unregister(&self, node_id: Uuid, session: u64) {
        let mut inner = self.inner.lock().expect("session registry lock");
        if inner.sessions.get(&node_id).is_some_and(|h| h.session == session) {
            inner.sessions.remove(&node_id);
        }
    }

    pub fn disconnect(&self, node_id: Uuid) {
        self.inner.lock().expect("session registry lock").sessions.remove(&node_id);
    }

    pub fn disconnect_all(&self) {
        self.inner.lock().expect("session registry lock").sessions.clear();
    }

    pub fn is_connected(&self, node_id: Uuid) -> bool {
        self.inner.lock().expect("session registry lock").sessions.contains_key(&node_id)
    }

    /// Queues a message. An agent that does not drain its queue is disconnected so that it comes
    /// back and receives fresh state.
    pub fn send(&self, node_id: Uuid, payload: Payload) -> bool {
        let mut inner = self.inner.lock().expect("session registry lock");
        let Some(handle) = inner.sessions.get(&node_id) else { return false };
        if handle.tx.try_send(payload).is_ok() {
            return true;
        }
        inner.sessions.remove(&node_id);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_session_replaces_the_old_one() {
        let registry = Registry::default();
        let node = Uuid::new_v4();
        let mut first = registry.register(node);
        let second = registry.register(node);
        assert!(matches!(first.rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)));
        // The old session ending afterwards must not remove the new one.
        registry.unregister(node, first.session);
        assert!(registry.is_connected(node));
        registry.unregister(node, second.session);
        assert!(!registry.is_connected(node));
    }

    #[test]
    fn flapping_is_reported_once() {
        let registry = Registry::default();
        let node = Uuid::new_v4();
        let flags: Vec<bool> = (0..6).map(|_| registry.register(node).started_flapping).collect();
        assert_eq!(flags, [false, false, false, true, false, false]);
    }

    #[test]
    fn a_stuck_agent_is_dropped() {
        let registry = Registry::default();
        let node = Uuid::new_v4();
        let _session = registry.register(node);
        for _ in 0..QUEUE {
            assert!(registry.send(node, Payload::Ack(Default::default())));
        }
        assert!(!registry.send(node, Payload::Ack(Default::default())));
        assert!(!registry.is_connected(node));
    }
}
