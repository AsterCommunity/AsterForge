//! Connection-session lifecycle fencing, callback leases, and bounded callback-queue metrics.

use std::{
    fmt,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use aster_forge_cloud_files_core::{SessionGeneration, SessionState};

use crate::{Result, WindowsCloudFilesError};

/// Bounded callback-ingress counters for one native connection generation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowsCallbackQueueMetrics {
    accepted_callbacks: u64,
    queued_fetch_data: u64,
    queued_cancel_observations: u64,
    queued_preflights: u64,
    queued_observations: u64,
    fetch_queue_full: u64,
    cancel_observation_queue_full: u64,
    preflight_queue_full: u64,
    observation_queue_full: u64,
    receiver_disconnected: u64,
    closing_rejections: u64,
    invalid_snapshot_rejections: u64,
    panic_failures: u64,
}

impl WindowsCallbackQueueMetrics {
    /// Returns callbacks accepted into bounded ingress during this generation.
    #[must_use]
    pub const fn accepted_callbacks(self) -> u64 {
        self.accepted_callbacks
    }
    /// Returns hydration fetch requests queued for async completion.
    #[must_use]
    pub const fn queued_fetch_data(self) -> u64 {
        self.queued_fetch_data
    }
    /// Returns native cancellation observations queued for reconciliation.
    #[must_use]
    pub const fn queued_cancel_observations(self) -> u64 {
        self.queued_cancel_observations
    }
    /// Returns blocking native preflight requests queued for durable product decisions.
    #[must_use]
    pub const fn queued_preflights(self) -> u64 {
        self.queued_preflights
    }
    /// Returns completed native filesystem observations queued for reconciliation.
    #[must_use]
    pub const fn queued_observations(self) -> u64 {
        self.queued_observations
    }
    /// Returns hydration fetch requests rejected because the queue was full.
    #[must_use]
    pub const fn fetch_queue_full(self) -> u64 {
        self.fetch_queue_full
    }
    /// Returns cancellation observations dropped because the queue was full.
    #[must_use]
    pub const fn cancel_observation_queue_full(self) -> u64 {
        self.cancel_observation_queue_full
    }
    /// Returns blocking preflight requests failed because the queue was full.
    #[must_use]
    pub const fn preflight_queue_full(self) -> u64 {
        self.preflight_queue_full
    }
    /// Returns completed observations dropped because the queue was full.
    #[must_use]
    pub const fn observation_queue_full(self) -> u64 {
        self.observation_queue_full
    }
    /// Returns callbacks dropped because the ingress receiver disconnected.
    #[must_use]
    pub const fn receiver_disconnected(self) -> u64 {
        self.receiver_disconnected
    }
    /// Returns requests rejected because the connection generation was closing.
    #[must_use]
    pub const fn closing_rejections(self) -> u64 {
        self.closing_rejections
    }
    /// Returns requests rejected because their callback snapshot was stale or invalid.
    #[must_use]
    pub const fn invalid_snapshot_rejections(self) -> u64 {
        self.invalid_snapshot_rejections
    }
    /// Returns callbacks failed because ingress or dispatch panicked.
    #[must_use]
    pub const fn panic_failures(self) -> u64 {
        self.panic_failures
    }
}

#[derive(Debug)]
struct ConnectionLifecycle {
    state: SessionState,
    active_callbacks: usize,
}

#[derive(Debug, Default)]
struct AtomicWindowsCallbackQueueMetrics {
    accepted_callbacks: AtomicU64,
    queued_fetch_data: AtomicU64,
    queued_cancel_observations: AtomicU64,
    queued_preflights: AtomicU64,
    queued_observations: AtomicU64,
    fetch_queue_full: AtomicU64,
    cancel_observation_queue_full: AtomicU64,
    preflight_queue_full: AtomicU64,
    observation_queue_full: AtomicU64,
    receiver_disconnected: AtomicU64,
    closing_rejections: AtomicU64,
    invalid_snapshot_rejections: AtomicU64,
    panic_failures: AtomicU64,
}

impl AtomicWindowsCallbackQueueMetrics {
    fn snapshot(&self) -> WindowsCallbackQueueMetrics {
        WindowsCallbackQueueMetrics {
            accepted_callbacks: self.accepted_callbacks.load(Ordering::Relaxed),
            queued_fetch_data: self.queued_fetch_data.load(Ordering::Relaxed),
            queued_cancel_observations: self.queued_cancel_observations.load(Ordering::Relaxed),
            queued_preflights: self.queued_preflights.load(Ordering::Relaxed),
            queued_observations: self.queued_observations.load(Ordering::Relaxed),
            fetch_queue_full: self.fetch_queue_full.load(Ordering::Relaxed),
            cancel_observation_queue_full: self
                .cancel_observation_queue_full
                .load(Ordering::Relaxed),
            preflight_queue_full: self.preflight_queue_full.load(Ordering::Relaxed),
            observation_queue_full: self.observation_queue_full.load(Ordering::Relaxed),
            receiver_disconnected: self.receiver_disconnected.load(Ordering::Relaxed),
            closing_rejections: self.closing_rejections.load(Ordering::Relaxed),
            invalid_snapshot_rejections: self.invalid_snapshot_rejections.load(Ordering::Relaxed),
            panic_failures: self.panic_failures.load(Ordering::Relaxed),
        }
    }

    #[cfg(any(windows, test))]
    fn increment(&self, event: QueueMetricEvent) {
        let counter = match event {
            QueueMetricEvent::Accepted => &self.accepted_callbacks,
            QueueMetricEvent::QueuedFetch => &self.queued_fetch_data,
            QueueMetricEvent::QueuedCancel => &self.queued_cancel_observations,
            QueueMetricEvent::QueuedPreflight => &self.queued_preflights,
            QueueMetricEvent::QueuedObservation => &self.queued_observations,
            QueueMetricEvent::FetchFull => &self.fetch_queue_full,
            QueueMetricEvent::CancelFull => &self.cancel_observation_queue_full,
            QueueMetricEvent::PreflightFull => &self.preflight_queue_full,
            QueueMetricEvent::ObservationFull => &self.observation_queue_full,
            QueueMetricEvent::Disconnected => &self.receiver_disconnected,
            QueueMetricEvent::Closing => &self.closing_rejections,
            QueueMetricEvent::Invalid => &self.invalid_snapshot_rejections,
            QueueMetricEvent::Panic => &self.panic_failures,
        };
        // Saturate on every supported toolchain, including versions predating `try_update`.
        let mut value = counter.load(Ordering::Relaxed);
        while let Err(current) = counter.compare_exchange_weak(
            value,
            value.saturating_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            value = current;
        }
    }
}

#[derive(Debug)]
struct ConnectionSessionInner {
    generation: SessionGeneration,
    lifecycle: Mutex<ConnectionLifecycle>,
    queue_metrics: AtomicWindowsCallbackQueueMetrics,
}

/// Shareable lifecycle fence for one active native connection generation.
#[derive(Debug, Clone)]
pub struct WindowsConnectionSession {
    inner: Arc<ConnectionSessionInner>,
}

impl WindowsConnectionSession {
    /// Starts one accepting connection generation.
    #[must_use]
    pub fn new(generation: SessionGeneration) -> Self {
        Self {
            inner: Arc::new(ConnectionSessionInner {
                generation,
                lifecycle: Mutex::new(ConnectionLifecycle {
                    state: SessionState::Accepting,
                    active_callbacks: 0,
                }),
                queue_metrics: AtomicWindowsCallbackQueueMetrics::default(),
            }),
        }
    }

    /// Returns the durable generation fence owned by this connection.
    #[must_use]
    pub fn generation(&self) -> SessionGeneration {
        self.inner.generation
    }

    /// Returns the current lifecycle state.
    #[must_use]
    pub fn state(&self) -> SessionState {
        lock_lifecycle(&self.inner).state
    }

    /// Returns the number of accepted callback requests still owned by downstream work.
    #[must_use]
    pub fn active_callbacks(&self) -> usize {
        lock_lifecycle(&self.inner).active_callbacks
    }

    /// Returns a point-in-time bounded callback ingress snapshot.
    #[must_use]
    pub fn queue_metrics(&self) -> WindowsCallbackQueueMetrics {
        self.inner.queue_metrics.snapshot()
    }

    #[cfg(any(windows, test))]
    fn record_queue_event(&self, event: QueueMetricEvent) {
        self.inner.queue_metrics.increment(event);
    }

    #[cfg(any(windows, test))]
    pub(crate) fn record_accepted_callback(&self) {
        self.record_queue_event(QueueMetricEvent::Accepted);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_queued_fetch(&self) {
        self.record_queue_event(QueueMetricEvent::QueuedFetch);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_queued_cancel(&self) {
        self.record_queue_event(QueueMetricEvent::QueuedCancel);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_fetch_queue_full(&self) {
        self.record_queue_event(QueueMetricEvent::FetchFull);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_cancel_queue_full(&self) {
        self.record_queue_event(QueueMetricEvent::CancelFull);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_queued_preflight(&self) {
        self.record_queue_event(QueueMetricEvent::QueuedPreflight);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_queued_observation(&self) {
        self.record_queue_event(QueueMetricEvent::QueuedObservation);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_preflight_queue_full(&self) {
        self.record_queue_event(QueueMetricEvent::PreflightFull);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_observation_queue_full(&self) {
        self.record_queue_event(QueueMetricEvent::ObservationFull);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_receiver_disconnected(&self) {
        self.record_queue_event(QueueMetricEvent::Disconnected);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_closing_rejection(&self) {
        self.record_queue_event(QueueMetricEvent::Closing);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_invalid_snapshot(&self) {
        self.record_queue_event(QueueMetricEvent::Invalid);
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record_panic_failure(&self) {
        self.record_queue_event(QueueMetricEvent::Panic);
    }

    /// Accepts one callback only while this exact generation is accepting new work.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn begin_callback(
        &self,
        callback_generation: SessionGeneration,
    ) -> Result<WindowsCallbackLease> {
        if callback_generation != self.inner.generation {
            return Err(WindowsCloudFilesError::StaleConnectionGeneration {
                expected: self.inner.generation.get(),
                actual: callback_generation.get(),
            });
        }
        let mut lifecycle = lock_lifecycle(&self.inner);
        if lifecycle.state != SessionState::Accepting {
            return Err(WindowsCloudFilesError::ConnectionNotAccepting {
                state: lifecycle.state,
            });
        }
        lifecycle.active_callbacks = lifecycle
            .active_callbacks
            .checked_add(1)
            .ok_or(WindowsCloudFilesError::ActiveCallbackCountOverflow)?;
        drop(lifecycle);
        Ok(WindowsCallbackLease {
            session: self.inner.clone(),
            released: false,
        })
    }

    /// Moves `Accepting -> Closing`, rejecting all later callback ingress.
    ///
    /// Returns `true` only for the first close request. Repeated calls are idempotent.
    #[must_use]
    pub fn begin_closing(&self) -> bool {
        let mut lifecycle = lock_lifecycle(&self.inner);
        if lifecycle.state == SessionState::Accepting {
            lifecycle.state = SessionState::Closing;
            true
        } else {
            false
        }
    }

    /// Records successful native disconnect and begins draining accepted work.
    ///
    /// The session closes immediately when no callback leases remain; otherwise the final lease
    /// release performs `Draining -> Closed`.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn mark_disconnected(&self) -> Result<()> {
        let mut lifecycle = lock_lifecycle(&self.inner);
        match lifecycle.state {
            SessionState::Closing => {
                lifecycle.state = if lifecycle.active_callbacks == 0 {
                    SessionState::Closed
                } else {
                    SessionState::Draining
                };
                Ok(())
            }
            SessionState::Draining | SessionState::Closed => Ok(()),
            SessionState::Accepting => Err(WindowsCloudFilesError::InvalidConnectionTransition {
                from: SessionState::Accepting,
                to: SessionState::Draining,
            }),
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy)]
enum QueueMetricEvent {
    Accepted,
    QueuedFetch,
    QueuedCancel,
    QueuedPreflight,
    QueuedObservation,
    FetchFull,
    CancelFull,
    PreflightFull,
    ObservationFull,
    Disconnected,
    Closing,
    Invalid,
    Panic,
}

/// Non-cloneable ownership proof for one callback accepted before the closing fence.
pub struct WindowsCallbackLease {
    session: Arc<ConnectionSessionInner>,
    released: bool,
}

impl WindowsCallbackLease {
    /// Returns the generation that accepted the callback.
    #[must_use]
    pub fn generation(&self) -> SessionGeneration {
        self.session.generation
    }

    /// Releases the accepted callback count explicitly.
    pub fn release(mut self) {
        self.release_inner();
    }

    /// Checks whether this exact accepted callback may complete against `session`.
    #[must_use]
    pub fn accepts_completion(&self, session: &WindowsConnectionSession) -> bool {
        !self.released
            && Arc::ptr_eq(&self.session, &session.inner)
            && lock_lifecycle(&self.session).state != SessionState::Closed
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        let mut lifecycle = lock_lifecycle(&self.session);
        lifecycle.active_callbacks = lifecycle.active_callbacks.saturating_sub(1);
        if lifecycle.state == SessionState::Draining && lifecycle.active_callbacks == 0 {
            lifecycle.state = SessionState::Closed;
        }
        self.released = true;
    }
}

impl fmt::Debug for WindowsCallbackLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WindowsCallbackLease")
            .field("generation", &self.session.generation)
            .field("released", &self.released)
            .finish()
    }
}

impl Drop for WindowsCallbackLease {
    fn drop(&mut self) {
        self.release_inner();
    }
}

fn lock_lifecycle(inner: &ConnectionSessionInner) -> MutexGuard<'_, ConnectionLifecycle> {
    match inner.lifecycle.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::{SessionGeneration, WindowsConnectionSession};

    #[test]
    fn callback_queue_metrics_count_each_bounded_ingress_outcome() {
        let generation = SessionGeneration::new(1).expect("generation fixture should be valid");
        let session = WindowsConnectionSession::new(generation);
        session.record_accepted_callback();
        session.record_queued_fetch();
        session.record_queued_cancel();
        session.record_queued_preflight();
        session.record_queued_observation();
        session.record_fetch_queue_full();
        session.record_cancel_queue_full();
        session.record_preflight_queue_full();
        session.record_observation_queue_full();
        session.record_receiver_disconnected();
        session.record_closing_rejection();
        session.record_invalid_snapshot();
        session.record_panic_failure();
        let metrics = session.queue_metrics();
        assert_eq!(metrics.accepted_callbacks(), 1);
        assert_eq!(metrics.queued_fetch_data(), 1);
        assert_eq!(metrics.queued_cancel_observations(), 1);
        assert_eq!(metrics.queued_preflights(), 1);
        assert_eq!(metrics.queued_observations(), 1);
        assert_eq!(metrics.fetch_queue_full(), 1);
        assert_eq!(metrics.cancel_observation_queue_full(), 1);
        assert_eq!(metrics.preflight_queue_full(), 1);
        assert_eq!(metrics.observation_queue_full(), 1);
        assert_eq!(metrics.receiver_disconnected(), 1);
        assert_eq!(metrics.closing_rejections(), 1);
        assert_eq!(metrics.invalid_snapshot_rejections(), 1);
        assert_eq!(metrics.panic_failures(), 1);

        session
            .inner
            .queue_metrics
            .accepted_callbacks
            .store(u64::MAX, Ordering::Relaxed);
        session.record_accepted_callback();
        assert_eq!(session.queue_metrics().accepted_callbacks(), u64::MAX);
    }

    #[test]
    fn callback_queue_metrics_do_not_lose_concurrent_updates() {
        let generation = SessionGeneration::new(1).expect("generation fixture should be valid");
        let session = WindowsConnectionSession::new(generation);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let session = session.clone();
                scope.spawn(move || {
                    for _ in 0..1_000 {
                        session.record_accepted_callback();
                    }
                });
            }
        });
        assert_eq!(session.queue_metrics().accepted_callbacks(), 8_000);
    }
}
