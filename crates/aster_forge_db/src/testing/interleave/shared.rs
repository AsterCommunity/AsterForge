//! The state a scenario shares with its handles and tasks: armed points, paused hits and running
//! tasks, behind one lock, with the notification every waiter re-checks on.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]

use super::PausedTask;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::Notify;

#[derive(Debug)]
pub(super) struct Shared {
    pub(super) state: Mutex<State>,
    /// Signalled after every state change; waiters re-check their condition.
    pub(super) changed: Notify,
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while holding the lock, but a poisoned lock must not
        // turn a test failure into a cascade of unrelated ones.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a hit of `point` by the task in `context`. Returns the hit id
    /// when the task must pause, `None` when the point is unarmed or passes.
    pub(super) fn register_hit(&self, point: &'static str, context: &TaskContext) -> Option<u64> {
        let mut guard = self.lock();
        let state = &mut *guard;
        let running = state
            .tasks
            .get(&context.task)
            .is_some_and(TaskEntry::running);
        let armed = state.points.get_mut(point)?;
        armed.hits += 1;
        let number = armed.hits;
        // An aborted task still inside its last poll must not use up a pass
        // meant for a live task; it waits unclaimed until it is dropped.
        let hit = if running && armed.passes > 0 {
            armed.passes -= 1;
            None
        } else {
            state.next_id += 1;
            let hit = state.next_id;
            if running {
                armed.unclaimed.push_back(hit);
            }
            state.paused.insert(
                hit,
                PausedHit {
                    point,
                    task: context.task,
                    label: Arc::clone(&context.label),
                    number,
                },
            );
            Some(hit)
        };
        drop(guard);
        self.changed.notify_waiters();
        hit
    }

    pub(super) async fn wait_released(&self, hit: u64) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.lock().paused.contains_key(&hit) {
                return;
            }
            changed.await;
        }
    }

    /// Marks `task` as aborted before Tokio drops its future.
    pub(super) fn cancel(&self, task: u64) {
        if let Some(entry) = self.lock().tasks.get_mut(&task) {
            entry.cancelled = true;
        }
        self.changed.notify_waiters();
    }

    /// Releases `hit` if it is still paused.
    pub(super) fn release(&self, hit: u64) {
        let mut guard = self.lock();
        let state = &mut *guard;
        let Some(paused) = state.paused.remove(&hit) else {
            return;
        };
        if let Some(armed) = state.points.get_mut(paused.point) {
            armed.unclaimed.retain(|unclaimed| *unclaimed != hit);
        }
        drop(guard);
        self.changed.notify_waiters();
    }
}

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) next_id: u64,
    pub(super) points: HashMap<&'static str, Armed>,
    /// Hits currently waiting, by hit id.
    pub(super) paused: HashMap<u64, PausedHit>,
    /// Scenario tasks whose future has not been dropped yet, by task id.
    pub(super) tasks: HashMap<u64, TaskEntry>,
}

#[derive(Debug)]
pub(super) struct TaskEntry {
    /// Aborted through its handle; the future may not be dropped yet.
    pub(super) cancelled: bool,
}

impl TaskEntry {
    pub(super) fn running(&self) -> bool {
        !self.cancelled
    }
}

impl State {
    pub(super) fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub(super) fn paused_tasks(&self) -> Vec<PausedTask> {
        let mut paused: Vec<(u64, PausedTask)> = self
            .paused
            .iter()
            .filter(|(_, hit)| self.tasks.get(&hit.task).is_some_and(TaskEntry::running))
            .map(|(id, hit)| {
                (
                    *id,
                    PausedTask {
                        task: hit.label.to_string(),
                        point: hit.point,
                        hit: hit.number,
                    },
                )
            })
            .collect();
        paused.sort_by_key(|(id, _)| *id);
        paused.into_iter().map(|(_, task)| task).collect()
    }
}

#[derive(Debug)]
pub(super) struct Armed {
    /// Distinguishes this arming from earlier ones of the same point, so a
    /// stale handle cannot disarm or pass a re-armed point.
    pub(super) arming: u64,
    pub(super) hits: usize,
    pub(super) passes: usize,
    /// Paused hits not yet returned by `reached`, in arrival order.
    pub(super) unclaimed: VecDeque<u64>,
}

#[derive(Debug)]
pub(super) struct PausedHit {
    pub(super) point: &'static str,
    pub(super) task: u64,
    pub(super) label: Arc<str>,
    pub(super) number: usize,
}

#[derive(Debug, Clone)]
pub(super) struct TaskContext {
    pub(super) shared: Arc<Shared>,
    pub(super) task: u64,
    pub(super) label: Arc<str>,
}

/// Removes a hit whose waiting task is dropped before it is released.
pub(super) struct HitGuard<'a> {
    pub(super) shared: &'a Shared,
    pub(super) hit: u64,
}

impl Drop for HitGuard<'_> {
    fn drop(&mut self) {
        self.shared.release(self.hit);
    }
}

/// The task-local value of a scenario task: the context its pause points read,
/// and its registration, dropped with the future.
pub(super) struct ScopedTask {
    pub(super) context: TaskContext,
    pub(super) _running: RunningTask,
}

/// Keeps a spawned task registered as running until its future is dropped.
pub(super) struct RunningTask {
    pub(super) shared: Arc<Shared>,
    pub(super) task: u64,
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        self.shared.lock().tasks.remove(&self.task);
        self.shared.changed.notify_waiters();
    }
}
