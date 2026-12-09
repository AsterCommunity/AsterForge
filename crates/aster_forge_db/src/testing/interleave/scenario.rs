//! [`Scenario`]: arms pause points and spawns the tasks that can hit them.

use super::shared::{Armed, RunningTask, ScopedTask, Shared, State, TaskContext, TaskEntry};
use super::task::Registration;
use super::{CURRENT, DEFAULT_TIMEOUT, InterleaveError, PausePoint, ScenarioTask, TaskSpawn};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::futures::TaskLocalFuture;

/// One race test's set of armed pause points and the tasks that can hit them.
///
/// Create one per test. Its handles ([`PausePoint`], [`Paused`](super::Paused),
/// [`ScenarioTask`]) share the scenario's state, so they may outlive the
/// `Scenario` value itself.
#[derive(Debug)]
pub struct Scenario {
    pub(super) shared: Arc<Shared>,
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
    /// The label names the task in errors and in [`Paused::task`](super::Paused::task). A future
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
