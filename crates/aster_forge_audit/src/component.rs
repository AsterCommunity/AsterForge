//! The audit runtime component (#606): one component around the product's [`AuditWriter`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aster_forge_runtime::{BufferStopReport, CommitRisk, DrainDeadline};
use aster_forge_runtime::{
    PhaseError, RuntimeComponentBundle, RuntimeComponentKind, RuntimeComponentRegistry,
    StartupPhaseFailurePolicy, WriteFailureClass,
};
use tokio::time::Instant;

use crate::{AuditLogDraft, AuditLogStoreError, AuditRecordError, AuditWriter};

/// Stable component name of the audit runtime component: name it among the dependencies of the
/// database component, which must close after the writer drained.
pub const AUDIT_COMPONENT: &str = "audit";
/// Startup phase that starts the writer.
pub const AUDIT_WRITER_START_PHASE: &str = "audit_writer_start";
/// Startup phase that records the process start.
pub const SERVER_START_AUDIT_PHASE: &str = "server_start_audit";
/// Shutdown phase that records the process shutdown.
pub const SERVER_SHUTDOWN_AUDIT_PHASE: &str = "server_shutdown_audit";
/// Shutdown phase that drains and stops the writer.
pub const AUDIT_WRITER_DRAIN_PHASE: &str = "audit_writer_drain";
/// How long the writer drains at shutdown by default ([`AuditComponent::drain_timeout`]).
pub const DEFAULT_AUDIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The process lifecycle event a product's audit entry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerLifecycle {
    /// The process started: recorded right after the writer starts.
    Start,
    /// The process stops: recorded once every component the audit component names has shut
    /// down, before the writer drains.
    Shutdown,
}

/// What a product records for a lifecycle event: its own action and details, built from its
/// state, or `None` when its audit scope is off. A plain function, called once per event; the
/// writer mints the event's idempotency key at admission ([`AuditLogDraft`]).
pub type LifecycleRecord<S> = fn(&S, ServerLifecycle) -> Option<AuditLogDraft>;

/// The audit runtime component (#606): starts the product's writer, records the process start
/// and shutdown, and drains the writer, in one component, [`AUDIT_COMPONENT`].
///
/// Its phases, in order:
///
/// 1. startup [`AUDIT_WRITER_START_PHASE`] (required): starts the writer;
/// 2. startup [`SERVER_START_AUDIT_PHASE`] (required): records the start entry the product's
///    [`LifecycleRecord`] builds;
/// 3. shutdown [`SERVER_SHUTDOWN_AUDIT_PHASE`]: after every component in `after` has shut down
///    (the mail outbox, so its sent and failed audits come first, and the background task
///    groups), records the shutdown entry, only if a start entry was produced and recorded: neither
///    a startup that aborted before it nor a declined start entry (`None`) leaves a shutdown
///    without a start;
/// 4. shutdown [`AUDIT_WRITER_DRAIN_PHASE`]: drains and stops the writer within the drain
///    timeout, then joins its worker. Name [`AUDIT_COMPONENT`] among the database component's
///    dependencies, so the database closes after it.
///
/// A lifecycle record the writer refuses at startup (an invalid entry, a store clock that reads
/// an unstorable time) fails the required start phase: the runtime does not start, as with any
/// other configuration the product got wrong. A record the writer accepted but could not write
/// at once ([`AuditRecordError::DirectFailed`], [`AuditRecordError::DirectPending`]) is kept and
/// retried by the writer, so it does not fail the phase. At shutdown nothing is refused any more:
/// a failed shutdown record is logged at WARN and the drain goes on.
///
/// Startup phases run in registration order (dependencies order only the shutdown): register
/// the audit component before the components it names in `after`, so the writer runs before
/// they start recording. A producer that records earlier is refused as `NotRunning`; the writer
/// logs the first such refusal at WARN (repeats at DEBUG, recovery at INFO) and counts it in
/// `refused_not_running`. The drain timeout here bounds the runtime's drain; `finish_audit`'s,
/// after the runtime returned, only stops an already drained writer and saves what is left.
#[must_use = "a component does nothing until it is registered"]
pub struct AuditComponent<S> {
    writer: Arc<AuditWriter>,
    after: &'static [&'static str],
    drain_timeout: Duration,
    state: S,
    record: LifecycleRecord<S>,
}

impl<S: Send + Sync + 'static> AuditComponent<S> {
    /// The audit component of `writer`. `after` names every component whose work the shutdown
    /// record must follow (`&[]` for none); `record` builds the product's lifecycle entries from
    /// `state`.
    pub const fn new(
        writer: Arc<AuditWriter>,
        after: &'static [&'static str],
        state: S,
        record: LifecycleRecord<S>,
    ) -> Self {
        Self {
            writer,
            after,
            drain_timeout: DEFAULT_AUDIT_DRAIN_TIMEOUT,
            state,
            record,
        }
    }

    /// How long the writer drains at shutdown ([`DEFAULT_AUDIT_DRAIN_TIMEOUT`] by default). The
    /// drain phase owns this timeout: it stops the writer and joins its worker even when the
    /// time runs out, so the database never closes under a live worker.
    pub const fn drain_timeout(mut self, drain_timeout: Duration) -> Self {
        self.drain_timeout = drain_timeout;
        self
    }
}

impl<S: Send + Sync + 'static> RuntimeComponentBundle for AuditComponent<S> {
    fn register(
        self,
        registry: &mut RuntimeComponentRegistry,
        _: aster_forge_runtime::Registration,
    ) {
        let Self {
            writer,
            after,
            drain_timeout,
            state,
            record,
        } = self;
        let state = Arc::new(state);
        // Whether a start entry was produced and recorded (accepted or kept for a retry): the
        // shutdown entry is written only then, so neither an aborted startup nor a declined start
        // entry leaves a shutdown without a start.
        let started = Arc::new(AtomicBool::new(false));
        let shutdown_started = Arc::clone(&started);
        let (start_writer, start_record_writer, shutdown_record_writer) =
            (writer.clone(), writer.clone(), writer.clone());
        let shutdown_state = state.clone();
        registry
            .component(AUDIT_COMPONENT)
            .kind(RuntimeComponentKind::Product)
            .depends_on_all(after)
            .startup(
                AUDIT_WRITER_START_PHASE,
                StartupPhaseFailurePolicy::Required,
                move || {
                    let writer = start_writer.clone();
                    async move {
                        writer
                            .start()
                            .await
                            .map_err(|state| AuditWriterPhaseError::NotStartable { state })?;
                        Ok(())
                    }
                },
            )
            .startup(
                SERVER_START_AUDIT_PHASE,
                StartupPhaseFailurePolicy::Required,
                move || {
                    let writer = start_record_writer.clone();
                    let entry = record(&state, ServerLifecycle::Start);
                    let started = Arc::clone(&started);
                    async move {
                        // Only an entry that was produced and accepted or retained counts: a
                        // declined start (`None`) writes no shutdown entry either.
                        let produced = entry.is_some();
                        record_start(&writer, entry).await?;
                        if produced {
                            started.store(true, Ordering::Release);
                        }
                        Ok(())
                    }
                },
            )
            .shutdown(SERVER_SHUTDOWN_AUDIT_PHASE, None, move || {
                let writer = shutdown_record_writer.clone();
                let entry = shutdown_started
                    .load(Ordering::Acquire)
                    .then(|| record(&shutdown_state, ServerLifecycle::Shutdown))
                    .flatten();
                async move {
                    record_shutdown(&writer, entry).await;
                    Ok(())
                }
            })
            .shutdown(AUDIT_WRITER_DRAIN_PHASE, None, move || {
                let writer = writer.clone();
                async move { stop_writer(&writer, drain_timeout).await }
            });
    }
}

/// Records the start entry. A refusal fails the required phase; a write the writer kept for a
/// retry does not.
async fn record_start(
    writer: &AuditWriter,
    entry: Option<AuditLogDraft>,
) -> Result<(), PhaseError> {
    let Some(entry) = entry else {
        return Ok(());
    };
    match writer.record(entry).await {
        Ok(_) => Ok(()),
        Err(error @ (AuditRecordError::DirectFailed(_) | AuditRecordError::DirectPending)) => {
            aster_forge_logging::warn!(
                error = &error as &dyn std::error::Error,
                "the server start audit entry was not written yet; the writer retries it"
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

/// Records the shutdown entry; a failure is logged, and the drain goes on.
async fn record_shutdown(writer: &AuditWriter, entry: Option<AuditLogDraft>) {
    let Some(entry) = entry else {
        return;
    };
    if let Err(error) = writer.record(entry).await {
        aster_forge_logging::warn!(
            error = &error as &dyn std::error::Error,
            "the server shutdown audit entry was not recorded"
        );
    }
}

/// Why an audit writer phase of the [`AuditComponent`] failed.
///
/// Carries counts and failure classes only, never record contents or database text. The shutdown
/// report keeps it as the failed phase's error; reach it with `downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuditWriterPhaseError {
    /// The startup phase found the writer already started or stopped.
    #[error("audit writer cannot start from state {state:?}")]
    NotStartable {
        /// Writer state when startup ran.
        state: aster_forge_runtime::BufferedWriterState,
    },
    /// The drain timeout does not fit the monotonic clock, so the writer stopped without
    /// draining. The worker was joined; the database dependency may close.
    #[error("audit drain timeout exceeds clock range; {remaining} records remain, worker joined")]
    DrainTimeoutOutOfRange {
        /// Records still unconfirmed after the worker stopped.
        remaining: usize,
    },
    /// Records remained unconfirmed after the drain. The worker was joined and the database
    /// dependency may close; reconcile retained records before any replay.
    #[error("audit drain incomplete; {remaining} records remain, worker joined")]
    DrainIncomplete {
        /// Records still unconfirmed after the worker stopped.
        remaining: usize,
        /// Whether the drain budget ran out.
        drain: DrainDeadline,
        /// What the batch lane's failed attempts left behind, if any failed.
        batch_failure: Option<WriteFailureClass>,
        /// What the overflow record's failed attempts left behind, if any failed.
        direct_failure: Option<WriteFailureClass>,
    },
}

// The component's timeout is internal: dropping an externally timed phase could close the
// database while its worker is still alive. Even an unrepresentable deadline must stop/join.
async fn stop_writer(writer: &AuditWriter, timeout: Duration) -> Result<(), PhaseError> {
    let now = Instant::now();
    let deadline = now.checked_add(timeout);
    let report = writer.stop(deadline.unwrap_or(now)).await;
    let remaining = report
        .snapshot
        .queued
        .saturating_add(report.snapshot.direct_pending);
    if deadline.is_none() {
        return Err(AuditWriterPhaseError::DrainTimeoutOutOfRange { remaining }.into());
    }
    if remaining == 0 {
        return Ok(());
    }
    Err(drain_incomplete(remaining, report).into())
}

/// What a drain that left `remaining` records unconfirmed reports: each lane's failure class,
/// `UnknownCommit` once any of its attempts may have committed, whatever the last one says.
fn drain_incomplete(
    remaining: usize,
    report: BufferStopReport<AuditLogStoreError>,
) -> AuditWriterPhaseError {
    let snapshot = report.snapshot;
    AuditWriterPhaseError::DrainIncomplete {
        remaining,
        drain: report.drain,
        batch_failure: if snapshot.batch_may_have_committed > 0 {
            Some(WriteFailureClass::UnknownCommit)
        } else {
            snapshot.batch_failure.map(|failure| failure.class)
        },
        direct_failure: match snapshot.direct_commit {
            CommitRisk::MayHaveCommitted => Some(WriteFailureClass::UnknownCommit),
            CommitRisk::Clear => snapshot.direct_failure.map(|failure| failure.class),
        },
    }
}

#[cfg(test)]
mod tests;
