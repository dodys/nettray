// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::types::NettrayState;

/// Name of the event emitted whenever the daemon state changes.
pub const STATE_CHANGED_EVENT: &str = "state_changed";

/// A complete daemon state snapshot with a monotonically increasing revision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateSnapshot {
    pub revision: u64,
    pub state: NettrayState,
}

/// Publishes complete state snapshots and lets clients subscribe to changes.
#[derive(Debug)]
pub struct StateHub {
    sender: Arc<watch::Sender<StateSnapshot>>,
    next_revision: Arc<AtomicU64>,
}

impl StateHub {
    pub fn new(state: NettrayState) -> Self {
        let (sender, _) = watch::channel(StateSnapshot { revision: 1, state });
        Self {
            sender: Arc::new(sender),
            next_revision: Arc::new(AtomicU64::new(2)),
        }
    }

    pub fn current(&self) -> StateSnapshot {
        self.sender.borrow().clone()
    }

    /// Publishes `state`. Unchanged states keep the current revision and do
    /// not wake subscribers.
    pub fn publish(&self, state: NettrayState) -> StateSnapshot {
        let current = self.current();
        if current.state == state {
            return current;
        }

        let revision = self.next_revision.fetch_add(1, Ordering::Relaxed);
        let snapshot = StateSnapshot { revision, state };
        self.sender.send_replace(snapshot.clone());
        snapshot
    }

    pub fn subscribe(&self) -> watch::Receiver<StateSnapshot> {
        self.sender.subscribe()
    }
}
