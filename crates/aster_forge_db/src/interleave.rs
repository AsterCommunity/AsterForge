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

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::task::futures::TaskLocalFuture;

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
        describe_undropped(*.spawned, *.dropped)
    )]
    TaskTimeout {
        /// Label of the task.
        task: String,
        /// The scenario timeout that expired.
        timeout: Duration,
        /// Tasks paused when the wait gave up, including this one if it was.
        paused: Vec<PausedTask>,
        /// How the task was spawned, which decides what `dropped: false`
        /// means.
        spawned: TaskSpawn,
        /// Whether the aborted future was dropped, releasing what it held,
        /// within a second timeout. `false` means a poll did not yield (for
        /// example blocking code), so the task may still be running; for a
        /// [`TaskSpawn::Local`] task it also means that its `LocalSet` is not
        /// running, typically because the test joins the task outside
        /// [`LocalSet::run_until`](tokio::task::LocalSet::run_until).
        dropped: bool,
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

fn describe_undropped(spawned: TaskSpawn, dropped: bool) -> &'static str {
    match (dropped, spawned) {
        (true, _) => "",
        (false, TaskSpawn::Runtime) => "; its future was still running after the abort",
        (false, TaskSpawn::Local) => {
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

/// One race test's set of armed pause points and the tasks that can hit them.
///
/// Create one per test. Its handles ([`PausePoint`], [`Paused`],
/// [`ScenarioTask`]) share the scenario's state, so they may outlive the
/// `Scenario` value itself.
#[derive(Debug)]
pub struct Scenario {
    shared: Arc<Shared>,
    timeout: Duration,
}

impl Default for Scenario {
    fn default() -> Self {
        Self::new()
    }
}

impl Scenario {
    /// Creates a scenario with no armed points and the [`DEFAULT_TIMEOUT`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                changed: Notify::new(),
            }),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Sets the bound for every wait made through this scenario's handles.
    ///
    /// Applies to points armed and tasks spawned afterwards.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Arms `point`: from now on every scenario task that reaches it pauses
    /// until the test releases that hit.
    ///
    /// Disarm the point with [`PausePoint::disarm`] or by dropping the handle;
    /// it can then be armed again, with hit numbering restarting at 1.
    ///
    /// # Errors
    ///
    /// [`InterleaveError::AlreadyArmed`] when the point is armed in this
    /// scenario already. Other scenarios are unaffected.
    pub fn arm(&self, point: &'static str) -> Result<PausePoint, InterleaveError> {
        let mut state = self.shared.lock();
        if state.points.contains_key(point) {
            return Err(InterleaveError::AlreadyArmed { point });
        }
        let arming = state.next_id();
        state.points.insert(
            point,
            Armed {
                arming,
                hits: 0,
                passes: 0,
                unclaimed: VecDeque::new(),
            },
        );
        drop(state);
        Ok(PausePoint {
            shared: Arc::clone(&self.shared),
            point,
            arming,
            timeout: self.timeout,
        })
    }

    /// Spawns `future` on the Tokio runtime as a scenario task labelled `task`.
    ///
    /// Pause points reached while the future runs belong to this scenario.
    /// The label names the task in errors and in [`Paused::task`]. A future
    /// that is not `Send` (one holding actix-web's `HttpRequest`, say) goes
    /// through [`Scenario::spawn_local`] instead.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime, like `tokio::spawn`.
    #[track_caller]
    pub fn spawn<F>(&self, task: &str, future: F) -> ScenarioTask<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (future, registration) = self.register(task, TaskSpawn::Runtime, future);
        ScenarioTask {
            handle: tokio::spawn(future),
            registration,
        }
    }

    /// Spawns a future that need not be `Send` on the current thread's
    /// [`LocalSet`](tokio::task::LocalSet), as a scenario task labelled `task`.
    ///
    /// Everything else is [`Scenario::spawn`]: the task registers, pauses,
    /// cancels and times out exactly like a `Send` task, and its
    /// [`ScenarioTask`] behaves the same. Use it for an operation whose future
    /// holds a `!Send` value across a pause point, typically an actix-web
    /// handler holding its `HttpRequest`.
    ///
    /// The task runs only while its `LocalSet` runs, so the test awaits
    /// [`PausePoint::reached`] and [`ScenarioTask::join`] inside it. An actix
    /// test (`#[actix_web::test]`, `#[actix_rt::test]`) already runs its body
    /// in one; a `#[tokio::test]` wraps its body in
    /// [`LocalSet::run_until`](tokio::task::LocalSet::run_until). Dropping the
    /// `LocalSet` drops its unfinished tasks, which [`ScenarioTask::join`]
    /// then reports as [`InterleaveError::TaskCancelled`].
    ///
    /// # Panics
    ///
    /// Panics outside a `LocalSet` (or a `LocalRuntime`), like
    /// `tokio::task::spawn_local`; the scenario is left without the task.
    #[track_caller]
    pub fn spawn_local<F>(&self, task: &str, future: F) -> ScenarioTask<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        let (future, registration) = self.register(task, TaskSpawn::Local, future);
        ScenarioTask {
            handle: tokio::task::spawn_local(future),
            registration,
        }
    }

    /// Registers a task as running and scopes `future` to it; the caller only
    /// spawns the result, in the public method itself so that `#[track_caller]`
    /// reaches the spawn. The running mark is part of the scoped future, so the
    /// task stops counting as running however that future ends: completion,
    /// panic, abort, or drop before its first poll (including a spawn that
    /// panics).
    fn register<F: Future>(
        &self,
        task: &str,
        spawned: TaskSpawn,
        future: F,
    ) -> (TaskLocalFuture<ScopedTask, F>, Registration) {
        let label: Arc<str> = Arc::from(task);
        let id = {
            let mut state = self.shared.lock();
            let id = state.next_id();
            state.tasks.insert(id, TaskEntry { cancelled: false });
            id
        };
        let scoped = ScopedTask {
            context: TaskContext {
                shared: Arc::clone(&self.shared),
                task: id,
                label: Arc::clone(&label),
            },
            _running: RunningTask {
                shared: Arc::clone(&self.shared),
                task: id,
            },
        };
        let registration = Registration {
            task: id,
            label,
            spawned,
            shared: Arc::clone(&self.shared),
            timeout: self.timeout,
        };
        (CURRENT.scope(scoped, future), registration)
    }
}

/// What a [`ScenarioTask`] knows about its task besides the join handle.
#[derive(Debug)]
struct Registration {
    task: u64,
    label: Arc<str>,
    spawned: TaskSpawn,
    shared: Arc<Shared>,
    timeout: Duration,
}

/// An armed pause point.
///
/// Dropping it disarms the point like [`PausePoint::disarm`].
#[derive(Debug)]
pub struct PausePoint {
    shared: Arc<Shared>,
    point: &'static str,
    arming: u64,
    timeout: Duration,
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

/// A task paused at a point, claimed through [`PausePoint::reached`].
///
/// The task stays paused until [`Paused::release`] or until this guard is
/// dropped, provided the paused future itself is not dropped first (see the
/// module docs on `select!`).
#[derive(Debug)]
#[must_use = "dropping a `Paused` guard releases the task immediately"]
pub struct Paused {
    shared: Arc<Shared>,
    hit: u64,
    point: &'static str,
    task: Arc<str>,
    number: usize,
}

impl Paused {
    /// Name of the point the task waits at.
    #[must_use]
    pub fn point(&self) -> &'static str {
        self.point
    }

    /// Label of the paused task.
    #[must_use]
    pub fn task(&self) -> &str {
        &self.task
    }

    /// Which hit of the point's current arming this is, starting at 1.
    #[must_use]
    pub fn hit(&self) -> usize {
        self.number
    }

    /// Lets the task continue. Releasing a task that was cancelled meanwhile
    /// is a no-op.
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.shared.release(self.hit);
    }
}

/// A task spawned by [`Scenario::spawn`] or [`Scenario::spawn_local`].
///
/// Dropping the handle aborts the task, so no paused task outlives the test.
/// Both kinds behave the same; a local task makes progress only while its
/// `LocalSet` runs (see [`Scenario::spawn_local`]).
#[derive(Debug)]
#[must_use = "dropping a `ScenarioTask` aborts the task"]
pub struct ScenarioTask<T> {
    handle: JoinHandle<T>,
    registration: Registration,
}

impl<T> ScenarioTask<T> {
    /// Label the task was spawned with.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.registration.label
    }

    /// Whether the task has finished, in any way.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// Aborts the task, releasing any hit it is paused at.
    ///
    /// The task stops counting as running at once: its hits are no longer
    /// returned by [`PausePoint::reached`], although Tokio drops the future
    /// only at its next poll.
    pub fn abort(&self) {
        self.registration.shared.cancel(self.registration.task);
        self.handle.abort();
    }

    /// Waits for the task to finish and returns its output.
    ///
    /// # Errors
    ///
    /// - [`InterleaveError::TaskTimeout`] when the task does not finish within
    ///   the scenario timeout. The error lists the paused tasks, which usually
    ///   shows what it waited for. The task is then aborted, and `join` waits
    ///   up to the timeout again for the abort to drop its future. The error's
    ///   `dropped` field says whether that happened; only then are the
    ///   resources the task held released. A task stuck in a poll that does
    ///   not yield (blocking code) cannot be dropped and reports `false`, and
    ///   so does a local task whose `LocalSet` is not running: join a
    ///   [`Scenario::spawn_local`] task inside its `LocalSet`.
    /// - [`InterleaveError::TaskPanicked`] when the task panicked (the panic hook printed the
    ///   message).
    /// - [`InterleaveError::TaskCancelled`] when the task was aborted.
    ///
    /// # Panics
    ///
    /// Panics when the Tokio runtime has no time driver, like
    /// `tokio::time::timeout`.
    pub async fn join(mut self) -> Result<T, InterleaveError> {
        match tokio::time::timeout(self.registration.timeout, &mut self.handle).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(error)) if error.is_panic() => Err(InterleaveError::TaskPanicked {
                task: self.registration.label.to_string(),
            }),
            Ok(Err(_)) => Err(InterleaveError::TaskCancelled {
                task: self.registration.label.to_string(),
            }),
            Err(_) => {
                let paused = self.registration.shared.lock().paused_tasks();
                self.abort();
                // An abort takes effect when the task next yields; wait for
                // that, bounded, and report whether it happened.
                let dropped = tokio::time::timeout(self.registration.timeout, &mut self.handle)
                    .await
                    .is_ok();
                Err(InterleaveError::TaskTimeout {
                    task: self.registration.label.to_string(),
                    timeout: self.registration.timeout,
                    paused,
                    spawned: self.registration.spawned,
                    dropped,
                })
            }
        }
    }
}

impl<T> Drop for ScenarioTask<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    /// Signalled after every state change; waiters re-check their condition.
    changed: Notify,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // No code panics while holding the lock, but a poisoned lock must not
        // turn a test failure into a cascade of unrelated ones.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a hit of `point` by the task in `context`. Returns the hit id
    /// when the task must pause, `None` when the point is unarmed or passes.
    fn register_hit(&self, point: &'static str, context: &TaskContext) -> Option<u64> {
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

    async fn wait_released(&self, hit: u64) {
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
    fn cancel(&self, task: u64) {
        if let Some(entry) = self.lock().tasks.get_mut(&task) {
            entry.cancelled = true;
        }
        self.changed.notify_waiters();
    }

    /// Releases `hit` if it is still paused.
    fn release(&self, hit: u64) {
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
struct State {
    next_id: u64,
    points: HashMap<&'static str, Armed>,
    /// Hits currently waiting, by hit id.
    paused: HashMap<u64, PausedHit>,
    /// Scenario tasks whose future has not been dropped yet, by task id.
    tasks: HashMap<u64, TaskEntry>,
}

#[derive(Debug)]
struct TaskEntry {
    /// Aborted through its handle; the future may not be dropped yet.
    cancelled: bool,
}

impl TaskEntry {
    fn running(&self) -> bool {
        !self.cancelled
    }
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn paused_tasks(&self) -> Vec<PausedTask> {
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
struct Armed {
    /// Distinguishes this arming from earlier ones of the same point, so a
    /// stale handle cannot disarm or pass a re-armed point.
    arming: u64,
    hits: usize,
    passes: usize,
    /// Paused hits not yet returned by `reached`, in arrival order.
    unclaimed: VecDeque<u64>,
}

#[derive(Debug)]
struct PausedHit {
    point: &'static str,
    task: u64,
    label: Arc<str>,
    number: usize,
}

#[derive(Debug, Clone)]
struct TaskContext {
    shared: Arc<Shared>,
    task: u64,
    label: Arc<str>,
}

/// Removes a hit whose waiting task is dropped before it is released.
struct HitGuard<'a> {
    shared: &'a Shared,
    hit: u64,
}

impl Drop for HitGuard<'_> {
    fn drop(&mut self) {
        self.shared.release(self.hit);
    }
}

/// The task-local value of a scenario task: the context its pause points read,
/// and its registration, dropped with the future.
struct ScopedTask {
    context: TaskContext,
    _running: RunningTask,
}

/// Keeps a spawned task registered as running until its future is dropped.
struct RunningTask {
    shared: Arc<Shared>,
    task: u64,
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        self.shared.lock().tasks.remove(&self.task);
        self.shared.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    // They open SQLite databases.
    #[cfg(feature = "sqlite")]
    mod commit_outcome;
    mod local;
    mod scenario;
    #[cfg(feature = "sqlite")]
    mod snapshot_race;
}
