//! Explicitly owned audit persistence using the product-neutral DB store.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aster_forge_db::{AuditLogCreate, DbError, record_audit_logs_in};
use aster_forge_runtime::{
    BufferFlushError, BufferStopReport, BufferedBatchConfig, BufferedWriterEvent,
    BufferedWriterSnapshot, BufferedWriterState, ManagedBatchWriter, OverflowPolicy,
    RecordAdmission, RecordError, RuntimeComponentBundle, RuntimeComponentBundleRegistration,
    RuntimeComponentKind, RuntimeComponentRegistry, StartupPhaseFailurePolicy, WriteFailure,
    WriteFailureClass, runtime_component,
};
use sea_orm::DatabaseConnection;
use tokio::sync::mpsc;
use tokio::time::Instant;

#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
use serde::Serialize;

use crate::{AUDIT_LOGS_COMPONENT, AUDIT_MANAGER_COMPONENT, AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE};

/// Why [`AuditWriter::record`] did not accept a record.
///
/// Carries no record contents, so logging it (`Debug` or `Display`) never leaks audit details;
/// the rejected record is dropped. Products map the variants to their own logs or metrics.
///
/// `Debug` and `Display` show only the failure class of [`Self::DirectFailed`]: database error
/// text can echo row values (a unique-constraint violation quotes the duplicate key). The original
/// failure stays reachable through the variant. [`Self::Invalid`] carries the validation error,
/// whose messages name the field and limit, never the value.
#[non_exhaustive]
pub enum AuditRecordError {
    /// The record failed validation and was never admitted.
    Invalid(DbError),
    /// The writer has not started or is draining.
    NotRunning,
    /// The queue and the direct-write lane are full.
    Full,
    /// The record was accepted for a direct write, which failed. The writer keeps it
    /// unconfirmed and may persist it later; do not write it again.
    DirectFailed(WriteFailure<DbError>),
}

impl AuditRecordError {
    /// Maps a runtime admission failure, dropping the rejected record.
    fn from_rejection(error: RecordError<AuditLogCreate, DbError>) -> Self {
        match error {
            RecordError::Invalid { error, .. } => Self::Invalid(error),
            RecordError::NotRunning(_) => Self::NotRunning,
            RecordError::Full(_) => Self::Full,
            RecordError::DirectFailed(failure) => Self::DirectFailed(failure),
        }
    }
}

impl std::fmt::Debug for AuditRecordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => formatter.debug_tuple("Invalid").field(error).finish(),
            Self::NotRunning => formatter.write_str("NotRunning"),
            Self::Full => formatter.write_str("Full"),
            Self::DirectFailed(failure) => formatter
                .debug_struct("DirectFailed")
                .field("class", &failure.class)
                .finish_non_exhaustive(),
        }
    }
}

impl std::fmt::Display for AuditRecordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(error) => write!(formatter, "audit record rejected as invalid: {error}"),
            Self::NotRunning => formatter.write_str("audit writer is not running"),
            Self::Full => formatter.write_str("audit writer is full"),
            Self::DirectFailed(failure) => write!(
                formatter,
                "audit record direct write failed ({:?})",
                failure.class
            ),
        }
    }
}

impl std::error::Error for AuditRecordError {}

/// Default queue capacity; an additional single overflow record can be pending.
pub const DEFAULT_AUDIT_LOG_QUEUE_CAPACITY: usize = 4096;
/// Default immediate-flush threshold.
pub const DEFAULT_AUDIT_LOG_BATCH_SIZE: usize = 100;
/// Default partial-batch delay.
pub const DEFAULT_AUDIT_LOG_DELAYED_FLUSH_AFTER: Duration = Duration::from_secs(1);
/// Explicit writer startup phase, before product lifecycle audit hooks.
pub const AUDIT_WRITER_START_PHASE: &str = "audit_writer_start";

/// Product-neutral audit buffering configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditLogBufferConfig {
    /// Maximum unacknowledged queued records, including an in-flight batch; zero becomes one.
    pub queue_capacity: usize,
    /// Immediate-flush threshold and maximum transaction chunk size; zero becomes one.
    pub batch_size: usize,
    /// Maximum wait from first queued record before a partial batch is attempted.
    pub delayed_flush_after: Duration,
}

impl AuditLogBufferConfig {
    /// Creates bounded audit buffering settings.
    #[must_use]
    pub const fn new(
        queue_capacity: usize,
        batch_size: usize,
        delayed_flush_after: Duration,
    ) -> Self {
        Self {
            queue_capacity,
            batch_size,
            delayed_flush_after,
        }
    }
}

impl Default for AuditLogBufferConfig {
    fn default() -> Self {
        Self::new(
            DEFAULT_AUDIT_LOG_QUEUE_CAPACITY,
            DEFAULT_AUDIT_LOG_BATCH_SIZE,
            DEFAULT_AUDIT_LOG_DELAYED_FLUSH_AFTER,
        )
    }
}

/// Caller-owned audit writer. Construction starts no workers, timers, or database operations.
///
/// Queued admission acknowledges memory only. Mandatory audit should use the DB store in the
/// business transaction, or explicitly await `flush` and map failures at the product boundary.
/// A failed or interrupted write remains available through `unconfirmed`; never replay an unknown
/// commit without reconciling it first. Stop/join this writer before closing the database.
pub struct AuditWriter {
    db: DatabaseConnection,
    writer: ManagedBatchWriter<AuditLogCreate, DbError>,
}

/// Why [`AuditWriter::start`] refused to start.
#[derive(Debug, thiserror::Error)]
pub enum AuditWriterStartError {
    /// `audit_logs` lacks a Forge migration ([`DbError::SchemaOutdated`]) or the catalog check
    /// failed. Starting anyway would move every flushed record into the recovery file.
    #[error("audit log schema check failed: {0}")]
    Schema(#[source] DbError),
    /// The writer is already started, draining or stopped.
    #[error("audit writer cannot start from {0:?}")]
    State(BufferedWriterState),
}

impl AuditWriter {
    /// Uses default bounds and a bounded direct-overflow lane.
    #[must_use]
    pub fn new(db: DatabaseConnection) -> Self {
        Self::with_config(
            db,
            AuditLogBufferConfig::default(),
            OverflowPolicy::DirectWrite,
            None,
        )
    }

    /// Configures overflow and optional bounded event delivery. Observer code is never invoked
    /// by this writer; a slow, panicking, or absent event consumer cannot block persistence.
    #[must_use]
    pub fn with_config(
        db: DatabaseConnection,
        config: AuditLogBufferConfig,
        overflow: OverflowPolicy,
        events: Option<mpsc::Sender<BufferedWriterEvent>>,
    ) -> Self {
        let writer_db = db.clone();
        let writer = ManagedBatchWriter::new(
            BufferedBatchConfig::new(
                config.queue_capacity,
                config.batch_size,
                config.delayed_flush_after,
            ),
            overflow,
            events,
            move |requests: Vec<AuditLogCreate>| {
                let db = db.clone();
                async move {
                    // A single transaction per chunk makes failure atomic and exposes uncertain
                    // commit outcomes. Disable internal retries: the owner decides whether to retry.
                    let retry = aster_forge_db::retry::RetryConfig {
                        max_retries: 0,
                        ..aster_forge_db::retry::RetryConfig::deadlock()
                    };
                    aster_forge_db::transaction::with_transaction_retry(
                        &db,
                        &retry,
                        move |txn| {
                            let requests = requests.clone();
                            Box::pin(async move { record_audit_logs_in(txn, requests).await })
                        },
                        DbError::is_retryable,
                    )
                    .await
                    .map_err(classify_failure)
                }
            },
        );
        Self {
            db: writer_db,
            writer,
        }
    }

    /// Verifies the `audit_logs` schema, then starts the owned worker exactly once; normally
    /// called by the runtime component.
    ///
    /// # Errors
    /// Returns [`AuditWriterStartError::Schema`] when a Forge migration has not run, and
    /// [`AuditWriterStartError::State`] when already started, draining, or stopped.
    pub async fn start(&self) -> Result<(), AuditWriterStartError> {
        aster_forge_db::verify_audit_log_schema(&self.db)
            .await
            .map_err(AuditWriterStartError::Schema)?;
        self.writer
            .start()
            .await
            .map_err(AuditWriterStartError::State)
    }
    /// Admits an audit record. `Queued` acknowledges memory only; `DirectPersisted` acknowledges
    /// just this overflow record. A cancelled direct waiter does not revoke accepted admission.
    ///
    /// A rejected record is dropped: the error never carries (or prints) its contents. Do not
    /// retry it or write it another way. After [`AuditRecordError::DirectFailed`] the writer still
    /// owns the record and may persist it later, so a second write risks a duplicate. Callers that
    /// truly need a retry clone the request before calling.
    ///
    /// # Errors
    /// [`AuditRecordError`] when the record is invalid, the writer is not running or full, or an
    /// accepted direct write failed (the record then stays unconfirmed in this writer).
    pub async fn record(
        &self,
        request: AuditLogCreate,
    ) -> Result<RecordAdmission, AuditRecordError> {
        if let Err(error) = request.validate() {
            return Err(AuditRecordError::Invalid(error));
        }
        self.writer
            .record(request)
            .await
            .map_err(AuditRecordError::from_rejection)
    }
    /// Atomically closes admission while keeping accepted records available for drain.
    /// Call after all product producers and the server-shutdown audit hook have finished.
    pub fn begin_drain(&self) {
        self.writer.begin_drain();
    }
    /// Awaits persistence of records accepted before this future's first poll, without closing
    /// admission. Batch and direct writes are acknowledged separately; later records and their
    /// failures do not extend this scope. An expired deadline schedules no new forced write,
    /// while an already acknowledged scope succeeds immediately, even with an expired deadline.
    /// Failed records stay in memory; cancelling this future leaves persistence owned by the worker.
    ///
    /// # Errors
    /// Returns lifecycle, original classified persistence, or deadline errors.
    pub async fn flush(&self, deadline: Instant) -> Result<(), BufferFlushError<DbError>> {
        self.writer.flush(deadline).await
    }
    /// Closes admission, attempts drain, then cancels and joins the worker before returning.
    /// Inspect remaining counts/failures before deciding product exit behavior. Repeated and
    /// concurrent calls are safe; database handles must remain open until this completes.
    pub async fn stop(&self, deadline: Instant) -> BufferStopReport<DbError> {
        self.writer.stop(deadline).await
    }
    /// Explicitly resumes only retry-safe failures; unknown commits and permanent failures stay
    /// blocked. Does not restart a stopped writer or silently replay retained records.
    pub fn retry_failed(&self) {
        self.writer.retry_failed();
    }
    /// Returns per-instance state, acknowledgment counters, and original classified failures.
    #[must_use]
    pub fn snapshot(&self) -> BufferedWriterSnapshot<DbError> {
        self.writer.snapshot()
    }
    /// Copies unacknowledged records for product-controlled reconciliation. Stop the writer
    /// first for a stable recovery snapshot; these records must not be assumed absent from DB.
    #[must_use]
    pub fn unconfirmed(&self) -> Vec<AuditLogCreate> {
        self.writer.unconfirmed()
    }
}

#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
#[derive(Serialize)]
struct AuditRecoveryEnvelope {
    version: u32,
    requires_database_reconciliation: bool,
    queued: usize,
    direct_pending: usize,
    batch_failure_records: usize,
    batch_failure_class: Option<&'static str>,
    direct_failure_class: Option<&'static str>,
    records: Vec<AuditRecoveryRecord>,
}

#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
#[derive(Serialize)]
struct AuditRecoveryRecord {
    user_id: i64,
    action: String,
    entity_type: String,
    entity_id: Option<i64>,
    entity_name: Option<String>,
    details: Option<String>,
    ip_address: Option<String>,
    user_agent: Option<String>,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    correlation_id: Option<String>,
}

#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
impl From<AuditLogCreate> for AuditRecoveryRecord {
    fn from(record: AuditLogCreate) -> Self {
        Self {
            user_id: record.user_id,
            action: record.action,
            entity_type: record.entity_type,
            entity_id: record.entity_id,
            entity_name: record.entity_name,
            details: record.details,
            ip_address: record.ip_address,
            user_agent: record.user_agent,
            created_at: record.created_at.to_rfc3339(),
            correlation_id: record
                .correlation_id
                .map(aster_forge_utils::correlation::CorrelationId::into_string),
        }
    }
}

#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
fn failure_classification<E>(failure: Option<&WriteFailure<E>>) -> Option<&'static str> {
    failure.map(|failure| match failure.class {
        WriteFailureClass::Retryable => "Retryable",
        WriteFailureClass::Permanent => "Permanent",
        WriteFailureClass::UnknownCommit => "UnknownCommit",
    })
}

/// Persists unconfirmed audit records after a drain attempt. The output is for operator
/// reconciliation only and is never replayed by Forge.
///
/// # Errors
/// Returns filesystem, privacy validation, or serialization errors. No file is written when the
/// writer has no unconfirmed records.
#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
pub fn preserve_unconfirmed(writer: &AuditWriter, directory: &Path) -> io::Result<Option<PathBuf>> {
    let snapshot = writer.snapshot();
    if snapshot.state != BufferedWriterState::Stopped {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stop the audit writer before preserving records",
        ));
    }
    let records = writer.unconfirmed();
    if records.is_empty() {
        return Ok(None);
    }
    let envelope = AuditRecoveryEnvelope {
        version: 1,
        requires_database_reconciliation: true,
        queued: snapshot.queued,
        direct_pending: snapshot.direct_pending,
        batch_failure_records: snapshot.batch_failure_records,
        batch_failure_class: failure_classification(snapshot.batch_failure.as_ref()),
        direct_failure_class: failure_classification(snapshot.direct_failure.as_ref()),
        records: records.into_iter().map(Into::into).collect(),
    };
    let payload = serde_json::to_vec_pretty(&envelope)
        .map_err(|error| io::Error::other(format!("serialize audit recovery: {error}")))?;
    crate::recovery_file::write_private(directory, &payload).map(Some)
}

/// Stops the writer, preserves any unconfirmed records, and returns the service result.
///
/// # Errors
/// Returns the original service error when drain succeeds. Incomplete drain returns an error
/// including the original service failure and the recovery path or preservation failure.
#[cfg(any(feature = "db-writer", feature = "db-writer-native-tls"))]
pub async fn finish_audit<T>(
    result: Result<T, io::Error>,
    writer: &AuditWriter,
    directory: &Path,
    drain_timeout: Duration,
) -> Result<T, io::Error> {
    let now = Instant::now();
    let deadline = now.checked_add(drain_timeout);
    let report = writer.stop(deadline.unwrap_or(now)).await;
    let remaining = report.snapshot.queued + report.snapshot.direct_pending;
    match preserve_unconfirmed(writer, directory) {
        Ok(Some(path)) => Err(io::Error::other(format!(
            "{}; {remaining} unconfirmed audit records saved to {} for database reconciliation",
            result.err().map_or_else(
                || "audit drain incomplete".into(),
                |error| error.to_string()
            ),
            path.display(),
        ))),
        Err(error) => Err(io::Error::other(format!(
            "{}; failed to preserve {remaining} unconfirmed audit records: {error}",
            result.err().map_or_else(
                || "audit drain incomplete".into(),
                |error| error.to_string()
            ),
        ))),
        Ok(None) if deadline.is_none() && result.is_ok() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "audit drain timeout exceeds clock range",
        )),
        Ok(None) => result,
    }
}

fn classify_failure(error: DbError) -> WriteFailure<DbError> {
    let class = if error.commit_outcome_is_unknown() {
        WriteFailureClass::UnknownCommit
    } else if error.is_retryable() {
        WriteFailureClass::Retryable
    } else {
        WriteFailureClass::Permanent
    };
    WriteFailure::new(class, error)
}

/// Registers explicit writer startup and drain/stop on the existing audit graph.
///
/// Register this bundle BEFORE lifecycle audit hooks so startup can record through the writer.
/// `audit_manager` stops after `audit_logs` (and its producer/mail dependencies); database close
/// must depend on `AUDIT_MANAGER_COMPONENT`. The timeout belongs to the writer, so the runtime
/// must not externally time out this phase before it joins its worker.
/// Drain failures are reported as failed runtime phases, independently of lifecycle-hook policy.
/// An unrepresentable timeout stops immediately and reports a configuration error after joining.
pub fn audit_writer_component(
    writer: Arc<AuditWriter>,
    drain_timeout: Duration,
) -> RuntimeComponentBundleRegistration<impl RuntimeComponentBundle> {
    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        let startup_writer = writer.clone();
        registry
            .component(AUDIT_MANAGER_COMPONENT)
            .kind(RuntimeComponentKind::Product)
            .depends_on(AUDIT_LOGS_COMPONENT)
            .startup(
                AUDIT_WRITER_START_PHASE,
                StartupPhaseFailurePolicy::Required,
                move || {
                    let writer = startup_writer.clone();
                    async move { writer.start().await.map_err(|error| error.to_string()) }
                },
            )
            .shutdown(AUDIT_MANAGER_FLUSH_SHUTDOWN_PHASE, None, move || {
                let writer = writer.clone();
                async move { stop_writer(&writer, drain_timeout).await }
            });
    })
}

// The component's timeout is internal: dropping an externally timed phase could close the
// database while its worker is still alive. Even an unrepresentable deadline must stop/join.
async fn stop_writer(writer: &AuditWriter, timeout: Duration) -> Result<(), String> {
    let now = Instant::now();
    let deadline = now.checked_add(timeout);
    let report = writer.stop(deadline.unwrap_or(now)).await;
    let remaining = report.snapshot.queued + report.snapshot.direct_pending;
    if deadline.is_none() {
        return Err(format!(
            "audit drain timeout exceeds clock range; remaining={remaining}; worker joined, database dependency may close"
        ));
    }
    if remaining == 0 {
        return Ok(());
    }
    Err(format!(
        "audit drain incomplete: remaining={remaining}, deadline_elapsed={}, batch_failure={:?}, direct_failure={:?}; worker joined, database dependency may close; reconcile retained records before replay",
        report.deadline_elapsed, report.snapshot.batch_failure, report.snapshot.direct_failure
    ))
}

/// Composes owned writer startup, product lifecycle hooks, and mandatory shutdown drain.
///
/// Unlike a manual collection of hooks, this bundle always registers writer startup first.
/// Lifecycle records keep their product-defined semantics and error policy. With
/// `mail-outbox-dependency`, mail drain finishes before the shutdown record is admitted.
/// Do not also register `audit_component`/`audit_manager_component`, which own the same phase.
pub fn audit_component_with_writer<T, StartFn, StartFut, ShutdownFn, ShutdownFut>(
    resources: T,
    writer: Arc<AuditWriter>,
    drain_timeout: Duration,
    record_server_start: StartFn,
    record_server_shutdown: ShutdownFn,
) -> RuntimeComponentBundleRegistration<impl RuntimeComponentBundle>
where
    T: Clone + Send + 'static,
    StartFn: FnOnce(T) -> StartFut + Send + Sync + 'static,
    StartFut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    ShutdownFn: FnOnce(T) -> ShutdownFut + Send + Sync + 'static,
    ShutdownFut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    audit_component_with_writer_after(
        resources,
        writer,
        drain_timeout,
        crate::DEFAULT_SERVER_SHUTDOWN_AUDIT_DEPENDENCIES,
        record_server_start,
        record_server_shutdown,
    )
}

/// Owned audit bundle with explicit producer dependencies, for example a follower with tasks
/// but no mail outbox. Writer startup still precedes product hooks; stop follows every declared
/// producer. Use this rather than registering placeholder components to satisfy default edges.
pub fn audit_component_with_writer_after<T, StartFn, StartFut, ShutdownFn, ShutdownFut>(
    resources: T,
    writer: Arc<AuditWriter>,
    drain_timeout: Duration,
    shutdown_dependencies: &'static [&'static str],
    record_server_start: StartFn,
    record_server_shutdown: ShutdownFn,
) -> RuntimeComponentBundleRegistration<impl RuntimeComponentBundle>
where
    T: Clone + Send + 'static,
    StartFn: FnOnce(T) -> StartFut + Send + Sync + 'static,
    StartFut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    ShutdownFn: FnOnce(T) -> ShutdownFut + Send + Sync + 'static,
    ShutdownFut: std::future::Future<Output = Result<(), String>> + Send + 'static,
{
    let owner = audit_writer_component(writer, drain_timeout);
    let start = crate::server_start_audit_component(resources.clone(), record_server_start);
    let shutdown = crate::server_shutdown_audit_component_after(
        resources,
        shutdown_dependencies,
        record_server_shutdown,
    );
    runtime_component(move |registry: &mut RuntimeComponentRegistry| {
        registry
            .register_bundle(owner)
            .register_bundle(start)
            .register_bundle(shutdown);
    })
}

#[cfg(test)]
mod tests {
    /// The record error stays small (Clippy's default 128-byte `result_large_err` threshold)
    /// and carries no record.
    #[test]
    fn record_error_stays_small() {
        let size = std::mem::size_of::<super::AuditRecordError>();
        assert!(size <= 128, "AuditRecordError is {size} bytes");
    }

    /// A direct-write failure prints only its class: the database error text, which can echo
    /// row values, stays inside the variant.
    #[test]
    fn direct_failure_formats_only_its_class() {
        let failure = aster_forge_runtime::WriteFailure {
            class: aster_forge_runtime::WriteFailureClass::Permanent,
            cause: aster_forge_runtime::WriteFailureCause::Persistence(std::sync::Arc::new(
                aster_forge_db::DbError::database_operation(
                    "duplicate key value violates unique constraint: (entity_name)=(alice-secret)",
                ),
            )),
        };
        let error = super::AuditRecordError::DirectFailed(failure);
        assert_eq!(
            format!("{error:?}"),
            "DirectFailed { class: Permanent, .. }"
        );
        assert!(!format!("{error}").contains("alice-secret"), "{error}");
        let super::AuditRecordError::DirectFailed(failure) = error else {
            unreachable!("constructed above");
        };
        assert!(
            matches!(
                failure.cause,
                aster_forge_runtime::WriteFailureCause::Persistence(_)
            ),
            "the original failure stays reachable"
        );
    }

    /// Validation errors name the field and limit, never the value.
    #[test]
    fn invalid_record_errors_do_not_echo_values() {
        let mut record = aster_forge_db::AuditLogCreate {
            user_id: 1,
            action: format!("secret-{}", "x".repeat(80)),
            entity_type: "user".to_owned(),
            entity_id: None,
            entity_name: Some(format!("alice-{}", "y".repeat(300))),
            details: None,
            ip_address: Some(format!("192.0.2.1-{}", "z".repeat(200))),
            user_agent: Some(format!("agent-{}", "w".repeat(2000))),
            created_at: chrono::Utc::now(),
            correlation_id: None,
        };
        for _ in 0..4 {
            let error = super::AuditRecordError::Invalid(
                record.validate().expect_err("over the field limits"),
            );
            let shown = format!("{error} {error:?}");
            for secret in ["secret-", "alice-", "192.0.2.1", "agent-"] {
                assert!(!shown.contains(secret), "{shown}");
            }
            // Fix the reported field and validate again, reaching every length check.
            if record.action.len() > 64 {
                record.action = "ok".to_owned();
            } else if record
                .entity_name
                .as_ref()
                .is_some_and(|name| name.len() > 255)
            {
                record.entity_name = None;
            } else if record.ip_address.as_ref().is_some_and(|ip| ip.len() > 128) {
                record.ip_address = None;
            } else {
                record.user_agent = None;
            }
        }
    }

    /// Neither `Debug` nor `Display` can show record contents: the error has none.
    #[test]
    fn record_error_mapping_drops_the_record() {
        let record = aster_forge_db::AuditLogCreate {
            user_id: 1,
            action: "secret_action".to_owned(),
            entity_type: "user".to_owned(),
            entity_id: None,
            entity_name: Some("alice".to_owned()),
            details: Some(r#"{"token":"s3cr3t"}"#.to_owned()),
            ip_address: Some("192.0.2.1".to_owned()),
            user_agent: None,
            created_at: chrono::Utc::now(),
            correlation_id: None,
        };
        for rejection in [
            aster_forge_runtime::RecordError::NotRunning(record.clone()),
            aster_forge_runtime::RecordError::Full(record.clone()),
            aster_forge_runtime::RecordError::Invalid {
                item: record.clone(),
                error: aster_forge_db::DbError::non_retryable("audit log action too long"),
            },
        ] {
            let error = super::AuditRecordError::from_rejection(rejection);
            let shown = format!("{error} {error:?}");
            for secret in ["secret_action", "alice", "s3cr3t", "192.0.2.1"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }

    use super::*;
    use aster_forge_db::DatabaseErrorKind;
    use aster_forge_runtime::WriteFailureCause;

    #[test]
    fn retains_native_classification_and_unknown_commit_has_priority() {
        let retry = classify_failure(DbError::database_operation_classified(
            "deadlock",
            DatabaseErrorKind::Deadlock,
        ));
        assert_eq!(retry.class, WriteFailureClass::Retryable);
        let unknown = classify_failure(DbError::commit_outcome_unknown(
            "response lost",
            Some(DatabaseErrorKind::Deadlock),
        ));
        assert_eq!(unknown.class, WriteFailureClass::UnknownCommit);
        let WriteFailureCause::Persistence(error) = unknown.cause else {
            panic!("original error missing")
        };
        assert!(error.commit_outcome_is_unknown());
        assert_eq!(
            error.database_error_kind(),
            Some(DatabaseErrorKind::Deadlock)
        );
        assert_eq!(
            classify_failure(DbError::non_retryable("invalid record")).class,
            WriteFailureClass::Permanent
        );
    }
}
