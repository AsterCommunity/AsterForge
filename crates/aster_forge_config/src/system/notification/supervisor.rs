use aster_forge_events::{
    EventConnectionObservation, EventConnectionObserver, EventConnectionState,
};
use aster_forge_logging::{EscapedChain, FailureEdge};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use async_trait::async_trait;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::Instant as RetryInstant;
use tokio_util::sync::CancellationToken;

use crate::{ConfigCoreError, Result};

use super::check::{ConfigCheck, PeriodicCheck, due_after};
use super::message::{
    ConfigReloadDecision, ConfigReloadMessage, ConfigReloadWorkerConfig,
    handle_config_reload_notification,
};
use super::notifier::{ConfigChangeNotifier, ConfigNotification, SharedConfigChangeNotifier};

/// Observability event emitted after handling a config reload notification, or a change found
/// without one.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigReloadObservation {
    /// What started the reload.
    pub source: ConfigReloadSource,
    /// Handling decision.
    pub decision: ConfigReloadDecision,
    /// Whether the handling path succeeded.
    pub status: ConfigReloadStatus,
    /// Number of changed keys advertised by the reload hint.
    pub changed_keys: u64,
    /// Time spent handling this notification.
    pub duration_seconds: f64,
}

impl ConfigReloadObservation {
    fn new(
        source: ConfigReloadSource,
        decision: ConfigReloadDecision,
        status: ConfigReloadStatus,
        changed_keys: usize,
        duration_seconds: f64,
    ) -> Self {
        Self {
            source,
            decision,
            status,
            changed_keys: u64::try_from(changed_keys).unwrap_or(u64::MAX),
            duration_seconds,
        }
    }
}

/// What started a reload, for [`ConfigReloadObservation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigReloadSource {
    /// A reload notification from another instance.
    Notification,
    /// A change the stored-configuration check found ([`ConfigCheck`]).
    PeriodicCheck,
}

impl ConfigReloadSource {
    /// The stable, low-cardinality metrics label: `pubsub` or `periodic_check`.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Notification => "pubsub",
            Self::PeriodicCheck => PERIODIC_CHECK,
        }
    }
}

/// Whether a reload succeeded, for [`ConfigReloadObservation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigReloadStatus {
    /// The reload callback succeeded, or the notification was ignored.
    Ok,
    /// The reload callback failed.
    Error,
}

impl ConfigReloadStatus {
    /// The stable metrics label: `ok` or `error`.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }

    /// `Ok` for a success, `Error` for a failure.
    pub(super) const fn of<T, E>(result: &std::result::Result<T, E>) -> Self {
        if result.is_ok() {
            Self::Ok
        } else {
            Self::Error
        }
    }
}

/// Receives config reload observability events.
pub trait ConfigReloadObserver: Send + Sync {
    /// Records one reload observation.
    fn observe_config_reload(&self, observation: ConfigReloadObservation);
}

impl<F> ConfigReloadObserver for F
where
    F: Fn(ConfigReloadObservation) + Send + Sync,
{
    fn observe_config_reload(&self, observation: ConfigReloadObservation) {
        self(observation);
    }
}

/// The `subscription` of the config reload subscription's `event_subscription` span.
const CONFIG_RELOAD_SUBSCRIPTION: &str = "config_reload";
/// The observation label and log `operation` of the stored-configuration check.
pub(super) const PERIODIC_CHECK: &str = "periodic_check";

pub(super) type ConfigReloadReconnectPolicy = aster_forge_events::EventReconnectPolicy;

pub(super) fn default_config_reload_reconnect_policy() -> ConfigReloadReconnectPolicy {
    ConfigReloadReconnectPolicy {
        initial_delay: Duration::from_millis(250),
        max_delay: Duration::from_secs(30),
        stable_reset_after: Duration::from_secs(30),
        jitter_min_percent: 50,
        jitter_max_percent: 100,
    }
}

/// A reconnecting config reload subscription, built by [`ConfigSyncRuntime::reload_subscription`]
/// and run by [`Self::run`].
///
/// It never carries configuration values over pub/sub: a matching notification only tells this
/// process to reload from its authoritative store.
///
/// `reconcile` runs after every successful subscription, including the initial connection. This
/// closes the race between the product's startup snapshot load and the moment pub/sub begins
/// receiving notifications. After a disconnect it also repairs any changes missed while the
/// transport was unavailable.
///
/// A disconnect is any of: subscribe failure, transport stream error or ending, and local broadcast
/// lag (the receiver fell behind and events were dropped). Each one is observed, waited out with
/// bounded exponential backoff (250 ms initial, 30 s cap, jittered; the failure counter resets
/// after a subscription stays stable for 30 s), then followed by a fresh subscription and
/// reconcile. Failed reloads or reconciliations schedule one reconcile retry with the same delay
/// bounds, independent of transport health. Only a successful reconcile clears this pending work;
/// a later key-specific reload cannot prove that all previously missed changes and derived caches
/// are current.
///
/// A notification can be lost while the subscription stays up. So the store of the
/// [`ConfigCheck`] is read after waits of at most [`CONFIG_CHECK_INTERVAL`](super::CONFIG_CHECK_INTERVAL),
/// connected or not (one query for all rows), and compared with its cache. Keys that differ go to
/// `reload` in one call, with this process's own runtime ID as the origin and the source
/// `Other("periodic_check")`; when none differ, nothing is called. A failed read calls nothing
/// either: the check alone is retried, with the delay bounds above. No check runs while a
/// reconcile retry is pending, which covers it. The check and the reconcile are required, so no
/// subscription keeps stale configuration until a restart.
///
/// A notified reload that loads every row also applies changes of keys its message does not name,
/// and the check then finds no difference. So invalidate derived state by what the cache reports
/// as changed (the return value of `replace`), not by the message's keys. The check does not see
/// derived state either: build it from the cache after `replace`, under one lock with it, or a
/// concurrent local write can leave it older than the cache.
///
/// The event subscription supervisor from `aster_forge_events` runs until `shutdown` is cancelled
/// or when sending an update fails because its receiver was dropped; this subscription keeps the
/// receiver alive, so a supervisor that ends while `shutdown` is still active is an unexpected
/// end. [`Self::run`] logs it and restarts supervision over the same notifier source after a
/// bounded backoff, so reload handling and the periodic check do not stop until a restart.
///
/// [`ConfigSyncRuntime::reload_subscription`]: super::ConfigSyncRuntime::reload_subscription
#[must_use = "the subscription runs only when `run` is awaited"]
pub struct ConfigReloadSubscription<'a, R, F> {
    /// `None` for a disabled runtime, which waits for shutdown and never reads the store.
    notifier: Option<SharedConfigChangeNotifier>,
    config: ConfigReloadWorkerConfig,
    reconnect_policy: ConfigReloadReconnectPolicy,
    check: ConfigCheck<'a>,
    reconcile: R,
    reload: F,
    reload_observer: Option<&'a dyn ConfigReloadObserver>,
    connection_observer: Option<&'a dyn EventConnectionObserver>,
}

impl<'a, R, F> ConfigReloadSubscription<'a, R, F> {
    pub(super) fn new(
        notifier: Option<SharedConfigChangeNotifier>,
        config: ConfigReloadWorkerConfig,
        check: ConfigCheck<'a>,
        reconcile: R,
        reload: F,
        reconnect_policy: ConfigReloadReconnectPolicy,
    ) -> Self {
        Self {
            notifier,
            config,
            reconnect_policy,
            check,
            reconcile,
            reload,
            reload_observer: None,
            connection_observer: None,
        }
    }

    /// Reports each handled notification, and each change the check found, to `observer`.
    pub fn reload_observer(mut self, observer: &'a dyn ConfigReloadObserver) -> Self {
        self.reload_observer = Some(observer);
        self
    }

    /// Reports each transport connection transition to `observer`.
    pub fn connection_observer(mut self, observer: &'a dyn EventConnectionObserver) -> Self {
        self.connection_observer = Some(observer);
        self
    }

    /// Runs the subscription until `shutdown` is cancelled.
    ///
    /// It depends on `aster_forge_events::supervise_event_subscription` running until `shutdown`
    /// is cancelled (it also ends when its updates receiver is dropped, which this loop never
    /// does because it keeps the receiver alive). A supervisor that ends while `shutdown` is
    /// still active, or an updates channel that closes without the supervisor ending, is an
    /// unexpected end: it is logged at WARN (repeats at DEBUG, recovery at INFO) and supervision
    /// is restarted over the same notifier source after a bounded, jittered, shutdown-aware
    /// backoff. Reload handling, retries and the periodic check keep running across the restart.
    /// The loop returns `Ok(())` only once `shutdown` is cancelled; a disabled runtime waits for
    /// shutdown and never subscribes.
    ///
    /// Shutdown cancels the retry waits, a restart wait, a running check and in-flight
    /// callbacks. Callbacks must be safe to drop and repeat after partially completed work:
    /// `reload` reads the authoritative store again (an empty key list means reload all config),
    /// and `reconcile` reloads the full snapshot and invalidates every derived configuration
    /// cache.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when publishing, subscription, reconciliation, or reload
    /// handling fails.
    pub async fn run<RFut, Fut>(mut self, shutdown: CancellationToken) -> Result<()>
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let Some(notifier) = self.notifier.take() else {
            shutdown.cancelled().await;
            return Ok(());
        };
        let source = Arc::new(ConfigNotifierSubscriptionSource { notifier });
        let policy = self.reconnect_policy;
        self.run_supervised(shutdown, move |shutdown, updates_tx| {
            aster_forge_events::supervise_event_subscription(
                CONFIG_RELOAD_SUBSCRIPTION,
                source.clone(),
                policy,
                shutdown,
                updates_tx,
            )
        })
        .await
    }

    /// The enabled-runtime loop over `make_supervisor`, which builds one supervisor attempt.
    /// Production passes `supervise_event_subscription` over the shared notifier source; tests
    /// pass a scripted supervisor so an unexpected end can be provoked deterministically.
    pub(super) async fn run_supervised<RFut, Fut, Supervisor, MakeSupervisor>(
        mut self,
        shutdown: CancellationToken,
        mut make_supervisor: MakeSupervisor,
    ) -> Result<()>
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
        MakeSupervisor: FnMut(CancellationToken, ConfigUpdatesSender) -> Supervisor,
        Supervisor: Future<Output = ()>,
    {
        let policy = self.reconnect_policy;
        let mut restart = SupervisorRestart::new();
        let mut retry = ConfigReloadRetry::default();
        let mut check = PeriodicCheck::new(self.check);
        // Reload and reconcile failures repeat on every retry while the store is down: the first
        // warns, the repeats are DEBUG and the first success after them is INFO (P3).
        let reload_edge = FailureEdge::new();

        let (updates_tx, receiver) = mpsc::channel(1);
        // Boxed and pinned so an unexpected end can replace the future without unsafe pin
        // projection; one allocation per supervisor attempt.
        let mut supervisor: Option<Pin<Box<Supervisor>>> =
            Some(Box::pin(make_supervisor(shutdown.clone(), updates_tx)));
        let mut updates_rx: Option<ConfigUpdatesReceiver> = Some(receiver);
        restart.started();

        loop {
            let update = tokio::select! {
                biased;
                () = shutdown.cancelled() => return Ok(()),
                () = retry.wait() => {
                    retry.deadline = None;
                    match self
                        .reload_retry_step(&shutdown, &mut retry, &reload_edge)
                        .await
                    {
                        LoopSignal::Continue => continue,
                        LoopSignal::Shutdown => return Ok(()),
                    }
                }
                () = check.due(), if retry.deadline.is_none() => {
                    match self
                        .periodic_check_step(&shutdown, &mut check, &mut retry, &reload_edge)
                        .await
                    {
                        LoopSignal::Continue => continue,
                        LoopSignal::Shutdown => return Ok(()),
                    }
                }
                () = restart.due() => {
                    let (updates_tx, receiver) = mpsc::channel(1);
                    supervisor = Some(Box::pin(make_supervisor(shutdown.clone(), updates_tx)));
                    updates_rx = Some(receiver);
                    restart.started();
                    continue;
                }
                () = wait_supervisor(&mut supervisor) => {
                    if shutdown.is_cancelled() {
                        return Ok(());
                    }
                    supervisor = None;
                    updates_rx = None;
                    restart.schedule(policy);
                    continue;
                }
                update = recv_update(&mut updates_rx) => if let Some(update) = update {
                    update
                } else {
                    if shutdown.is_cancelled() {
                        return Ok(());
                    }
                    // The supervisor dropped its sender without ending: treat it like an
                    // unexpected end so supervision is restored.
                    supervisor = None;
                    updates_rx = None;
                    restart.schedule(policy);
                    continue;
                },
            };
            restart.running();
            let signal = match update {
                aster_forge_events::EventSubscriptionUpdate::Connection(observation) => {
                    self.connection_step(observation, &shutdown, &mut retry, &reload_edge)
                        .await
                }
                aster_forge_events::EventSubscriptionUpdate::Item(message) => {
                    self.reload_step(message, &shutdown, &mut retry, &reload_edge)
                        .await
                }
            };
            if signal == LoopSignal::Shutdown {
                return Ok(());
            }
        }
    }

    /// The retry arm: reconcile again, then keep or clear the pending work.
    async fn reload_retry_step<RFut>(
        &mut self,
        shutdown: &CancellationToken,
        retry: &mut ConfigReloadRetry,
        reload_edge: &FailureEdge,
    ) -> LoopSignal
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
    {
        retry.deadline = None;
        match await_config_callback(shutdown, (self.reconcile)()).await {
            CallbackOutcome::Shutdown => LoopSignal::Shutdown,
            CallbackOutcome::Panicked => {
                report_callback_panic(reload_edge, "reload_retry");
                retry.schedule(self.reconnect_policy);
                LoopSignal::Continue
            }
            CallbackOutcome::Value(result) => {
                retry.finish(&result, reload_edge, "reload_retry", self.reconnect_policy);
                LoopSignal::Continue
            }
        }
    }

    /// The periodic-check arm: compare the live store against the snapshot and reload.
    async fn periodic_check_step<Fut>(
        &mut self,
        shutdown: &CancellationToken,
        check: &mut PeriodicCheck<'_>,
        retry: &mut ConfigReloadRetry,
        reload_edge: &FailureEdge,
    ) -> LoopSignal
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let checked = check.run(
            &self.config,
            &mut self.reload,
            self.reload_observer,
            reload_edge,
            self.reconnect_policy,
        );
        match await_config_callback(shutdown, checked).await {
            CallbackOutcome::Shutdown => LoopSignal::Shutdown,
            CallbackOutcome::Panicked => {
                report_callback_panic(reload_edge, PERIODIC_CHECK);
                retry.schedule(self.reconnect_policy);
                LoopSignal::Continue
            }
            CallbackOutcome::Value(result) => {
                if let Err(error) = result {
                    report_reload_failure(reload_edge, &error, PERIODIC_CHECK);
                    retry.schedule(self.reconnect_policy);
                }
                LoopSignal::Continue
            }
        }
    }

    /// The connection arm: observe the transition, and reconcile once the subscription is up.
    async fn connection_step<RFut>(
        &mut self,
        observation: aster_forge_events::EventConnectionObservation,
        shutdown: &CancellationToken,
        retry: &mut ConfigReloadRetry,
        reload_edge: &FailureEdge,
    ) -> LoopSignal
    where
        R: FnMut() -> RFut,
        RFut: Future<Output = Result<()>>,
    {
        observe_config_sync_connection(self.connection_observer, observation, reload_edge);
        if !matches!(
            observation.state,
            EventConnectionState::Connected | EventConnectionState::Recovered
        ) {
            return LoopSignal::Continue;
        }
        match await_config_callback(shutdown, (self.reconcile)()).await {
            CallbackOutcome::Shutdown => LoopSignal::Shutdown,
            CallbackOutcome::Panicked => {
                report_callback_panic(reload_edge, "reconcile");
                retry.schedule(self.reconnect_policy);
                LoopSignal::Continue
            }
            CallbackOutcome::Value(result) => {
                retry.finish(&result, reload_edge, "reconcile", self.reconnect_policy);
                if result.is_ok() {
                    aster_forge_logging::debug!(
                        "runtime config reconciled after subscription connected"
                    );
                }
                LoopSignal::Continue
            }
        }
    }

    /// The reload arm: one remote notification, applied through the product callback.
    async fn reload_step<Fut>(
        &mut self,
        message: ConfigReloadMessage,
        shutdown: &CancellationToken,
        retry: &mut ConfigReloadRetry,
        reload_edge: &FailureEdge,
    ) -> LoopSignal
    where
        F: FnMut(ConfigReloadMessage) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let operation = process_config_reload_message(
            &self.config,
            message,
            &mut self.reload,
            self.reload_observer,
        );
        match await_config_callback(shutdown, operation).await {
            CallbackOutcome::Shutdown => LoopSignal::Shutdown,
            CallbackOutcome::Panicked => {
                report_callback_panic(reload_edge, "reload");
                retry.schedule(self.reconnect_policy);
                LoopSignal::Continue
            }
            CallbackOutcome::Value(result) => {
                // A reload's success ends no failure run: only the reconcile or retry that
                // clears the pending work does (in the retry arm).
                if let Err(error) = result {
                    report_reload_failure(reload_edge, &error, "reload");
                    retry.schedule(self.reconnect_policy);
                }
                LoopSignal::Continue
            }
        }
    }
}

/// One update the event subscription supervisor sends to the reload loop.
type ConfigUpdate = aster_forge_events::EventSubscriptionUpdate<ConfigReloadMessage>;
/// The channel a supervisor attempt sends its updates on.
type ConfigUpdatesSender = mpsc::Sender<ConfigUpdate>;
/// The receiver the reload loop keeps alive for its current supervisor attempt.
type ConfigUpdatesReceiver = mpsc::Receiver<ConfigUpdate>;

/// Restart state for a supervisor that ended unexpectedly while `shutdown` was active.
///
/// The events supervisor's contract is to run until `shutdown` is cancelled or its updates
/// receiver is dropped. An end before then is a supervision outage: restart it with the same
/// bounded, jittered backoff as a transport reconnect, and report it at the failure edge (first
/// end WARN, repeats DEBUG, the first update from a restarted supervisor INFO).
struct SupervisorRestart {
    edge: FailureEdge,
    attempt: u32,
    started_at: Option<RetryInstant>,
    deadline: Option<RetryInstant>,
}

impl SupervisorRestart {
    const fn new() -> Self {
        Self {
            edge: FailureEdge::new(),
            attempt: 0,
            started_at: None,
            deadline: None,
        }
    }

    /// One supervisor attempt started now.
    fn started(&mut self) {
        self.started_at = Some(RetryInstant::now());
        self.deadline = None;
    }

    /// The current attempt ended unexpectedly: log at the edge and schedule the next attempt
    /// after the policy's bounded jittered delay for this attempt.
    fn schedule(&mut self, policy: ConfigReloadReconnectPolicy) {
        if self
            .started_at
            .is_some_and(|started| started.elapsed() >= policy.stable_reset_after)
        {
            // The previous attempt ran a full stable interval: end its failure run and start a
            // fresh attempt sequence so its end reports at WARN and does not inherit backoff.
            self.attempt = 0;
            match self.edge.recovered() {
                aster_forge_logging::Recovery::RunEnded
                | aster_forge_logging::Recovery::Unchanged => {}
            }
        }
        self.attempt = self.attempt.saturating_add(1);
        let delay = policy
            .reconnect_delay(self.attempt)
            .max(Duration::from_millis(1));
        self.deadline = Some(due_after(delay));
        let backoff_ms = duration_to_u64_millis_saturating(delay);
        if self.edge.failed() == aster_forge_logging::FailureRun::Started {
            aster_forge_logging::warn!(
                reason = "subscription_supervisor_ended",
                reconnect_attempt = self.attempt,
                backoff_ms,
                "config reload subscription supervisor ended unexpectedly; restarting it with \
                 backoff"
            );
        } else {
            aster_forge_logging::debug!(
                reason = "subscription_supervisor_ended",
                reconnect_attempt = self.attempt,
                backoff_ms,
                "config reload subscription supervisor ended again; restarting it with backoff"
            );
        }
    }

    /// A restarted supervisor delivered an update: supervision is running again.
    fn running(&mut self) {
        if self.edge.recovered() == aster_forge_logging::Recovery::RunEnded {
            aster_forge_logging::info!("config reload subscription supervisor recovered");
        }
    }

    /// Ends when a scheduled restart is due; pending when no restart is scheduled.
    async fn due(&self) {
        match self.deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    }
}

/// Waits for the current supervisor attempt to resolve; pending while none is running.
async fn wait_supervisor<Supervisor: Future<Output = ()>>(
    supervisor: &mut Option<Pin<Box<Supervisor>>>,
) {
    match supervisor {
        Some(supervisor) => supervisor.as_mut().await,
        None => std::future::pending::<()>().await,
    }
}

/// Waits for the current supervisor attempt's next update; pending while none is running.
async fn recv_update(updates: &mut Option<ConfigUpdatesReceiver>) -> Option<ConfigUpdate> {
    match updates {
        Some(updates) => updates.recv().await,
        None => std::future::pending::<Option<ConfigUpdate>>().await,
    }
}

/// What one handled select arm leaves the loop to do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LoopSignal {
    Continue,
    Shutdown,
}

/// What one product callback invocation ended with.
///
/// `Shutdown` still exits the task. `Panicked` is isolated here and retried through the same
/// paths as a failed callback: the periodic check and the reconnect reconcile rerun the whole
/// callback, so a panicking callback heals instead of taking the subscription down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallbackOutcome<T> {
    Shutdown,
    Panicked,
    Value(T),
}

/// Runs `callback` with its panics isolated: a panic during any poll becomes
/// [`CallbackOutcome::Panicked`], a panic while dropping the future is caught too, and the
/// dropped future is simply gone — the callback reruns from scratch on the next retry or
/// periodic check.
struct IsolatedCallback<F> {
    inner: Option<Pin<Box<F>>>,
}

impl<F: Future> Future for IsolatedCallback<F> {
    type Output = CallbackOutcome<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(CallbackOutcome::Panicked);
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.as_mut().poll(cx))) {
            Ok(poll) => poll.map(CallbackOutcome::Value),
            Err(_) => Poll::Ready(CallbackOutcome::Panicked),
        }
    }
}

impl<F> Drop for IsolatedCallback<F> {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let _caught_drop_panic =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(inner)));
        }
    }
}

async fn await_config_callback<T>(
    shutdown: &CancellationToken,
    callback: impl Future<Output = T>,
) -> CallbackOutcome<T> {
    let isolated = IsolatedCallback {
        inner: Some(Box::pin(callback)),
    };
    tokio::select! {
        biased;
        () = shutdown.cancelled() => CallbackOutcome::Shutdown,
        result = isolated => result,
    }
}

#[derive(Default)]
struct ConfigReloadRetry {
    deadline: Option<RetryInstant>,
    attempt: u32,
}

impl ConfigReloadRetry {
    /// A reconcile or the retry itself ended: success clears the pending work, failure keeps it.
    fn finish(
        &mut self,
        result: &Result<()>,
        edge: &FailureEdge,
        operation: &'static str,
        policy: ConfigReloadReconnectPolicy,
    ) {
        if let Err(error) = result {
            report_reload_failure(edge, error, operation);
            self.schedule(policy);
        } else {
            report_reload_success(edge);
            *self = Self::default();
        }
    }

    fn schedule(&mut self, policy: ConfigReloadReconnectPolicy) {
        // Further notifications must not postpone recovery or reset its backoff.
        if self.deadline.is_none() {
            self.attempt = self.attempt.saturating_add(1);
            let delay = policy
                .reconnect_delay(self.attempt)
                .max(Duration::from_millis(1));
            self.deadline = Some(due_after(delay));
        }
    }

    async fn wait(&self) {
        if let Some(deadline) = self.deadline {
            tokio::time::sleep_until(deadline).await;
        } else {
            std::future::pending::<()>().await;
        }
    }
}

async fn process_config_reload_message<F, Fut>(
    config: &ConfigReloadWorkerConfig,
    message: ConfigReloadMessage,
    reload: &mut F,
    observer: Option<&dyn ConfigReloadObserver>,
) -> Result<ConfigReloadDecision>
where
    F: FnMut(ConfigReloadMessage) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let changed_keys = message.keys.len();
    let started = Instant::now();
    let result = handle_config_reload_notification(config, message, reload).await;
    match &result {
        Ok(ConfigReloadDecision::Reloaded) => {
            observe_config_reload(
                observer,
                ConfigReloadSource::Notification,
                ConfigReloadDecision::Reloaded,
                ConfigReloadStatus::Ok,
                changed_keys,
                started,
            );
            aster_forge_logging::debug!(
                changed_keys,
                "runtime config reloaded after remote notification"
            );
        }
        Ok(
            decision @ (ConfigReloadDecision::IgnoredNamespace
            | ConfigReloadDecision::IgnoredOrigin),
        ) => {
            observe_config_reload(
                observer,
                ConfigReloadSource::Notification,
                *decision,
                ConfigReloadStatus::Ok,
                changed_keys,
                started,
            );
            aster_forge_logging::debug!(
                decision = decision.as_label(),
                changed_keys,
                "runtime config notification ignored"
            );
        }
        Err(_) => {
            // The caller reports the error, edge-triggered across its retries.
            observe_config_reload(
                observer,
                ConfigReloadSource::Notification,
                ConfigReloadDecision::Reloaded,
                ConfigReloadStatus::Error,
                changed_keys,
                started,
            );
        }
    }
    result
}

/// Reports one isolated observer/callback panic: WARN when the failure run starts, DEBUG on
/// repeats. The payload never enters the log; the field is the classified reason.
fn report_callback_panic(edge: &FailureEdge, stage: &'static str) {
    if edge.failed() == aster_forge_logging::FailureRun::Started {
        aster_forge_logging::warn!(
            stage,
            reason = "callback_panicked",
            "config sync callback panicked; the subscription continues and the callback reruns \
             on the next retry or periodic check"
        );
    } else {
        aster_forge_logging::debug!(
            stage,
            reason = "callback_panicked",
            "config sync callback panicked again"
        );
    }
}

fn observe_config_sync_connection(
    observer: Option<&dyn EventConnectionObserver>,
    observation: EventConnectionObservation,
    edge: &FailureEdge,
) {
    let EventConnectionObservation {
        state,
        reconnect_attempt,
        backoff,
    } = observation;
    if let Some(observer) = observer
        && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            observer.observe_event_connection(observation);
        }))
        .is_err()
    {
        report_callback_panic(edge, "connection_observer");
    }
    // The event supervisor reports the outage once, in its `event_subscription` span (WARN at the
    // first failure, INFO at recovery): these transitions are DEBUG only.
    match state {
        EventConnectionState::Connected => {}
        EventConnectionState::Recovered => {
            aster_forge_logging::debug!(reconnect_attempt, "config reload subscription recovered");
        }
        EventConnectionState::Disconnected => {
            aster_forge_logging::debug!(
                reconnect_attempt,
                "config reload subscription disconnected"
            );
        }
        EventConnectionState::Reconnecting => {
            aster_forge_logging::debug!(
                reconnect_attempt,
                backoff_ms = duration_to_u64_millis_saturating(backoff),
                "waiting before config reload subscription reconnect"
            );
        }
    }
}

/// A reload or reconcile failed: `operation` is `"reload"` (a notification), `"reconcile"` (after
/// the subscription connected), `"periodic_check"` (the stored-configuration check) or
/// `"reload_retry"` (the scheduled retry). The error is the product's store or callback error,
/// whose text Forge does not control.
pub(super) fn report_reload_failure(
    edge: &FailureEdge,
    error: &ConfigCoreError,
    operation: &'static str,
) {
    let chain = EscapedChain::new(error);
    if edge.failed() == aster_forge_logging::FailureRun::Started {
        aster_forge_logging::warn!(
            error = ?chain,
            operation,
            "runtime config reload failed; retrying with backoff"
        );
    } else {
        aster_forge_logging::debug!(
            error = ?chain,
            operation,
            "runtime config reload failed again; retrying with backoff"
        );
    }
}

/// A reload, reconcile or check succeeded: the end of a failure run is INFO.
pub(super) fn report_reload_success(edge: &FailureEdge) {
    if edge.recovered() == aster_forge_logging::Recovery::RunEnded {
        aster_forge_logging::info!("runtime config reload recovered");
    }
}

pub(super) fn observe_config_reload(
    observer: Option<&dyn ConfigReloadObserver>,
    source: ConfigReloadSource,
    decision: ConfigReloadDecision,
    status: ConfigReloadStatus,
    changed_keys: usize,
    started: Instant,
) {
    if let Some(observer) = observer {
        observer.observe_config_reload(ConfigReloadObservation::new(
            source,
            decision,
            status,
            changed_keys,
            started.elapsed().as_secs_f64(),
        ));
    }
}
struct ConfigNotifierSubscriptionSource<N: ?Sized> {
    notifier: Arc<N>,
}

#[async_trait]
impl<N> aster_forge_events::EventSubscriptionSource for ConfigNotifierSubscriptionSource<N>
where
    N: ConfigChangeNotifier + ?Sized,
{
    type Item = ConfigReloadMessage;
    type Subscription = ConfigNotification;
    type Error = ConfigCoreError;

    async fn subscribe(&self) -> Result<Self::Subscription> {
        self.notifier.subscribe().await
    }

    async fn receive(&self, subscription: &mut Self::Subscription) -> Result<Self::Item> {
        subscription.recv().await
    }
}
