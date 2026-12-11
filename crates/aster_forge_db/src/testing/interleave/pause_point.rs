//! [`PausePoint`]: an armed point, the test's handle for waiting on, passing and disarming it.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::shared::{Shared, TaskEntry};
use super::{InterleaveError, Paused};
use std::sync::Arc;
use std::time::Duration;

/// An armed pause point.
///
/// Dropping it disarms the point like [`PausePoint::disarm`].
#[derive(Debug)]
pub struct PausePoint {
    pub(super) shared: Arc<Shared>,
    pub(super) point: &'static str,
    pub(super) arming: u64,
    pub(super) timeout: Duration,
}

impl PausePoint {
    /// Name of the point.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.point
    }

    /// Waits for the next paused hit of this point, in arrival order, and
    /// returns a guard that keeps that task paused until released.
    ///
    /// Hits let through by [`PausePoint::pass`] never pause and are not
    /// returned here.
    ///
    /// # Errors
    ///
    /// - [`InterleaveError::NotReached`] when no hit arrives within the
    ///   scenario timeout.
    /// - [`InterleaveError::Unreachable`] as soon as no scenario task is
    ///   running.
    /// - [`InterleaveError::NotArmed`] when the point was disarmed.
    ///
    /// # Panics
    ///
    /// Panics when the Tokio runtime has no time driver, like
    /// `tokio::time::timeout`.
    pub async fn reached(&self) -> Result<Paused, InterleaveError> {
        let wait = async {
            loop {
                let changed = self.shared.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(outcome) = self.claim_next() {
                    return outcome;
                }
                changed.await;
            }
        };
        if let Ok(outcome) = tokio::time::timeout(self.timeout, wait).await {
            outcome
        } else {
            Err(InterleaveError::NotReached {
                point: self.point,
                timeout: self.timeout,
                paused: self.shared.lock().paused_tasks(),
            })
        }
    }

    fn claim_next(&self) -> Option<Result<Paused, InterleaveError>> {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let Some(armed) = state
            .points
            .get_mut(self.point)
            .filter(|armed| armed.arming == self.arming)
        else {
            return Some(Err(InterleaveError::NotArmed { point: self.point }));
        };
        while let Some(hit) = armed.unclaimed.pop_front() {
            // Skip hits whose task finished or was aborted: an abort takes
            // effect only at the task's next poll, so its hit may still be
            // registered. It stays paused until the future is dropped.
            if let Some(paused) = state.paused.get(&hit).filter(|paused| {
                state
                    .tasks
                    .get(&paused.task)
                    .is_some_and(TaskEntry::running)
            }) {
                return Some(Ok(Paused {
                    shared: Arc::clone(&self.shared),
                    hit,
                    point: self.point,
                    task: Arc::clone(&paused.label),
                    number: paused.number,
                }));
            }
        }
        if !state.tasks.values().any(TaskEntry::running) {
            return Some(Err(InterleaveError::Unreachable { point: self.point }));
        }
        None
    }

    /// Lets the next `count` hits continue without waiting for a release.
    ///
    /// Hits already paused but not yet returned by [`PausePoint::reached`]
    /// are released first, in arrival order; the rest of `count` applies to
    /// hits that arrive later. Use it to let another task through a point
    /// while an earlier hit stays paused, or to release a hit before it
    /// happens. No-op once the point is disarmed.
    pub fn pass(&self, count: usize) {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let Some(armed) = state
            .points
            .get_mut(self.point)
            .filter(|armed| armed.arming == self.arming)
        else {
            return;
        };
        let mut remaining = count;
        let mut cancelled = Vec::new();
        while remaining > 0 {
            let Some(hit) = armed.unclaimed.pop_front() else {
                break;
            };
            let Some(paused) = state.paused.get(&hit) else {
                continue;
            };
            if state
                .tasks
                .get(&paused.task)
                .is_some_and(TaskEntry::running)
            {
                state.paused.remove(&hit);
                remaining -= 1;
            } else {
                // An aborted task's hit stays paused until its future is
                // dropped and must not use up a pass meant for a live task.
                cancelled.push(hit);
            }
        }
        for hit in cancelled.into_iter().rev() {
            armed.unclaimed.push_front(hit);
        }
        armed.passes = armed.passes.saturating_add(remaining);
        drop(guard);
        self.shared.changed.notify_waiters();
    }

    /// Number of times scenario tasks reached this point since it was armed,
    /// whether they paused or passed.
    #[must_use]
    pub fn hits(&self) -> usize {
        self.shared
            .lock()
            .points
            .get(self.point)
            .filter(|armed| armed.arming == self.arming)
            .map_or(0, |armed| armed.hits)
    }

    /// Disarms the point: later hits pass straight through, and hits paused
    /// but not yet claimed by [`PausePoint::reached`] are released.
    ///
    /// Hits already claimed stay paused until their [`Paused`] guard is
    /// released or dropped. The point can be armed again afterwards.
    pub fn disarm(&self) {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let is_current = state
            .points
            .get(self.point)
            .is_some_and(|armed| armed.arming == self.arming);
        if !is_current {
            return;
        }
        if let Some(armed) = state.points.remove(self.point) {
            for hit in armed.unclaimed {
                state.paused.remove(&hit);
            }
        }
        drop(guard);
        self.shared.changed.notify_waiters();
    }
}

impl Drop for PausePoint {
    fn drop(&mut self) {
        self.disarm();
    }
}
