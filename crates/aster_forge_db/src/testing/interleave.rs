//! Test support: deterministic interleavings through pause points.
//!
//! A race between two operations depends on one of them stopping between two
//! steps while the other runs. Production code marks those steps with
//! [`pause_point!`](crate::pause_point); a test builds a [`Scenario`], arms the
//! points it needs and drives the tasks into the order it wants to check:
//!
//! ```ignore
//! let scenario = Scenario::new();
//! let after_read = scenario.arm("policy_snapshot.after_read")?;
//! let a = scenario.spawn("a", refresh(db.clone(), snapshot.clone(), user));
//! let a_paused = after_read.reached().await?; // A has read and waits
//! update_group(&db, user, "g2").await;
//! after_read.pass(1); // B must not stop at the same point
//! scenario.spawn("b", refresh(db.clone(), snapshot.clone(), user)).join().await??;
//! a_paused.release();
//! a.join().await??;
//! // The race reproduced: A wrote its older read over B's newer one.
//! assert_eq!(snapshot.get(user).as_deref(), Some("g1"));
//! ```
//!
//! # Scoping
//!
//! There is no global registry. [`Scenario::spawn`] (or
//! [`Scenario::spawn_local`], for a future that is not `Send`) runs its future
//! inside a Tokio task-local context that carries the scenario; a pause point
//! looks up that context and finds nothing in a task the scenario did not
//! spawn. Points armed by one test therefore never stop a task of another test
//! running in parallel, even with the same point name, and every point outside
//! a scenario is a no-op.
//!
//! The context follows the future, so a point reached anywhere inside it
//! (nested calls, `join!`, `select!`) belongs to the scenario. It does **not**
//! cross `tokio::spawn`, `spawn_local`, `spawn_blocking` or threads: a point
//! inside a task the operation spawns itself is a no-op. Spawn such an inner
//! operation from the test through the scenario instead. A point that can never
//! pause shows up as a [`InterleaveError::NotReached`] timeout naming it.
//!
//! # Lifetimes and failure behavior
//!
//! - The test's waits, [`PausePoint::reached`] and [`ScenarioTask::join`], are
//!   bounded by the scenario timeout ([`DEFAULT_TIMEOUT`] unless
//!   [`Scenario::with_timeout`] changes it) and fail with an error naming the
//!   point or task and listing the tasks that are paused at that moment. They
//!   use `tokio::time`, so the runtime needs its time driver (`#[tokio::test]`
//!   enables it).
//! - A paused task itself has no timeout: it waits for the test. A hit stays
//!   paused until its [`Paused`] guard is released or dropped, the point is
//!   disarmed or dropped (for hits nobody claimed yet), or the paused future
//!   is dropped. Dropping a [`ScenarioTask`] aborts its task, so a test cannot
//!   leave a paused task behind.
//! - [`PausePoint::reached`] fails with [`InterleaveError::Unreachable`] at
//!   once when no scenario task is running, whatever ended them. Only
//!   [`ScenarioTask::join`] tells completion, cancellation and panic apart and
//!   reports the panic message; tasks paused elsewhere stay paused until the
//!   test releases them.
//! - A pause holds only the future that reached the point. If that future is
//!   one branch of a `select!` and another branch wins, the branch is dropped
//!   and the task continues although the test still holds a [`Paused`] guard.
//!   Put the point on the operation's sequential path when the task must not
//!   proceed until released.

mod pause_point;
mod scenario;
mod shared;
mod task;

pub use pause_point::PausePoint;
pub use scenario::Scenario;
pub use task::{Paused, ScenarioTask};

use shared::{HitGuard, ScopedTask};
use std::fmt;
use std::time::Duration;

/// Default bound for every wait in a [`Scenario`].
///
/// Generous enough for loaded CI runners; a test that expects a timeout should
/// set a short one with [`Scenario::with_timeout`].
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

tokio::task_local! {
    static CURRENT: ScopedTask;
}

/// Waits at the pause point `point` if the current task belongs to a
/// [`Scenario`] that has the point armed, and returns at once otherwise.
///
/// [`pause_point!`](crate::pause_point) expands to this call when the
/// `test-support` feature is on. Production code should use the macro, which
/// disappears in builds without the feature.
pub async fn pause(point: &'static str) {
    let Ok(context) = CURRENT.try_with(|scoped| scoped.context.clone()) else {
        return;
    };
    let Some(hit) = context.shared.register_hit(point, &context) else {
        return;
    };
    // Removes the hit if the task is cancelled while it waits here.
    let _cancelled = HitGuard {
        shared: &context.shared,
        hit,
    };
    context.shared.wait_released(hit).await;
}

/// Errors reported by the scenario API.
///
/// Every message names the pause point or task involved, so a failing race
/// test says what it was waiting for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InterleaveError {
    /// The point is already armed in this scenario.
    #[error("pause point `{point}` is already armed in this scenario")]
    AlreadyArmed {
        /// Name of the pause point.
        point: &'static str,
    },
    /// The point was disarmed, so waiting for it cannot succeed.
    #[error("pause point `{point}` is no longer armed")]
    NotArmed {
        /// Name of the pause point.
        point: &'static str,
    },
    /// No task paused at the point before the timeout.
    #[error(
        "pause point `{point}` was not reached within {timeout:?} ({})",
        describe_paused(.paused)
    )]
    NotReached {
        /// Name of the pause point.
        point: &'static str,
        /// The scenario timeout that expired.
        timeout: Duration,
        /// Tasks paused elsewhere when the wait gave up.
        paused: Vec<PausedTask>,
    },
    /// Every scenario task has finished, so nothing can reach the point.
    #[error("pause point `{point}` cannot be reached: no scenario task is running")]
    Unreachable {
        /// Name of the pause point.
        point: &'static str,
    },
    /// The task did not finish before the timeout and was aborted.
    #[error(
        "task `{task}` did not finish within {timeout:?} ({}){}",
        describe_paused(.paused),
        describe_undropped(*.spawned, *.future)
    )]
    TaskTimeout {
        /// Label of the task.
        task: String,
        /// The scenario timeout that expired.
        timeout: Duration,
        /// Tasks paused when the wait gave up, including this one if it was.
        paused: Vec<PausedTask>,
        /// How the task was spawned, which decides what
        /// [`AbortedFuture::NotDropped`] means.
        spawned: TaskSpawn,
        /// Whether the aborted future was dropped, releasing what it held,
        /// within a second timeout. [`AbortedFuture::NotDropped`] means a poll did not yield (for
        /// example blocking code), so the task may still be running; for a
        /// [`TaskSpawn::Local`] task it also means that its `LocalSet` is not
        /// running, typically because the test joins the task outside
        /// [`LocalSet::run_until`](tokio::task::LocalSet::run_until).
        future: AbortedFuture,
    },
    /// The task panicked. The panic hook already printed its message and location to the test's
    /// output, as for any panic; the error does not copy the payload.
    #[error("task `{task}` panicked")]
    TaskPanicked {
        /// Label of the task.
        task: String,
    },
    /// The task was aborted before it finished.
    #[error("task `{task}` was cancelled before it finished")]
    TaskCancelled {
        /// Label of the task.
        task: String,
    },
}

/// A task waiting at a pause point, as listed in timeout errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PausedTask {
    /// Label of the paused task.
    pub task: String,
    /// The point it waits at.
    pub point: &'static str,
    /// Which hit of the point's current arming it is, starting at 1.
    pub hit: usize,
}

impl fmt::Display for PausedTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "task `{}` paused at `{}` (hit {})",
            self.task, self.point, self.hit
        )
    }
}

/// How a scenario task was spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSpawn {
    /// [`Scenario::spawn`]: on the Tokio runtime, which polls it on its own.
    Runtime,
    /// [`Scenario::spawn_local`]: on a `LocalSet`, which polls it only while
    /// the set runs.
    Local,
}

/// Whether a timed-out task's aborted future was dropped ([`InterleaveError::TaskTimeout`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortedFuture {
    /// The future was dropped, releasing what it held.
    Dropped,
    /// The future was not dropped within the timeout.
    NotDropped,
}

fn describe_undropped(spawned: TaskSpawn, future: AbortedFuture) -> &'static str {
    match (future, spawned) {
        (AbortedFuture::Dropped, _) => "",
        (AbortedFuture::NotDropped, TaskSpawn::Runtime) => {
            "; its future was still running after the abort"
        }
        (AbortedFuture::NotDropped, TaskSpawn::Local) => {
            "; its future was not dropped after the abort: a poll did not yield, or its \
             `LocalSet` is not running (join a local task inside the `LocalSet`)"
        }
    }
}

fn describe_paused(paused: &[PausedTask]) -> String {
    if paused.is_empty() {
        return "no task is paused".to_owned();
    }
    let tasks: Vec<String> = paused.iter().map(ToString::to_string).collect();
    tasks.join(", ")
}

#[cfg(test)]
mod tests {
    mod local;
    mod scenario;
    #[cfg(feature = "sqlite")]
    mod snapshot_race;
}
