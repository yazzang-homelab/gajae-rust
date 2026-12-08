//! Arrival-only vs queue-mutation waiters for steering and follow-up queues.
//!
//! Mirrors upstream `packages/agent/src/agent.ts`:
//! - `#steeringWaiters` / `waitForSteeringArrival`
//! - `#followUpWaiters` / `waitForFollowUpArrival` / `notifyFollowUpWaiters` (#7873)
//! - `#queueChangeWaiters` / `waitForQueueChange` (#7920, #378e24f034)

use gjc_core::Cancel;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct SignalSlot {
    epoch: AtomicU64,
    notify: Notify,
}

impl SignalSlot {
    fn fire(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn wait(&self, cancel: &Cancel) {
        if cancel.is_cancelled() {
            return;
        }
        let observed = self.epoch.load(Ordering::Acquire);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register interest before re-checking the counter to avoid missed wakeups.
            notified.as_mut().enable();
            if self.epoch.load(Ordering::Acquire) != observed || cancel.is_cancelled() {
                return;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = notified => {
                    if self.epoch.load(Ordering::Acquire) != observed {
                        return;
                    }
                }
            }
        }
    }
}

/// Separate arrival-only waiters (for wait-style tools like `job` poll) from
/// queue-mutation waiters (for snapshot consumers observing removals, reorders,
/// clears, restores, and disowns).
#[derive(Default)]
pub struct AgentQueueSignals {
    steering_arrival: SignalSlot,
    follow_up_arrival: SignalSlot,
    queue_change: SignalSlot,
}

impl AgentQueueSignals {
    pub fn new() -> Self {
        Self::default()
    }

    /// Notify waiters that a steering message arrived.
    pub fn notify_steering_arrival(&self) {
        self.steering_arrival.fire();
    }

    /// Notify waiters that a follow-up message arrived (or a deferred SDK follow-up was admitted).
    pub fn notify_follow_up_arrival(&self) {
        self.follow_up_arrival.fire();
    }

    /// Notify waiters that queue state changed (removal, reorder, clear, restore, disown, dequeue).
    pub fn notify_queue_change(&self) {
        self.queue_change.fire();
    }

    /// Resolves when a steering message arrives after the wait starts, or when `cancel` fires.
    pub async fn wait_for_steering_arrival(&self, cancel: &Cancel) {
        self.steering_arrival.wait(cancel).await;
    }

    /// Resolves when a follow-up message arrives after the wait starts, or when `cancel` fires.
    pub async fn wait_for_follow_up_arrival(&self, cancel: &Cancel) {
        self.follow_up_arrival.wait(cancel).await;
    }

    /// Resolves when queue state mutates after the wait starts, or when `cancel` fires.
    pub async fn wait_for_queue_change(&self, cancel: &Cancel) {
        self.queue_change.wait(cancel).await;
    }
}
