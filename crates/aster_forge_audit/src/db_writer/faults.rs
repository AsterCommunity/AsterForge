//! Deterministic fault injection for [`AuditWriter`](super::AuditWriter) (feature `test-support`,
//! #913).
//!
//! Product tests drive the writer's refusal counters and lane failures on demand, without touching
//! `aster_forge_audit_logs`. [`AuditWriter::faults`](super::AuditWriter::faults) returns a
//! cloneable [`AuditWriterFaults`] handle sharing one armed fault with the writer: arm a fault,
//! record or attempt a write, and clear it to resume normal operation.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use aster_forge_db::{DbError, DriverError, DriverStage};
use aster_forge_runtime::{RecordRefusals, WriteFailure, WriteFailureClass};

use super::AuditRecordError;
use crate::AuditLogStoreError;

/// Encoded [`AuditWriterFault`] values in [`FaultState::armed`].
const NONE: u8 = 0;
const FULL: u8 = 1;
const NOT_RUNNING: u8 = 2;
const NOT_COMMITTED: u8 = 3;
const UNKNOWN_COMMIT: u8 = 4;

/// A fault armed on an [`AuditWriter`](super::AuditWriter) built with feature `test-support`
/// (#913): it makes the writer refuse or fail on demand, deterministically, without changing
/// `aster_forge_audit_logs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditWriterFault {
    /// Every [`AuditWriter::record`](super::AuditWriter::record) is refused with
    /// [`AuditRecordError::Full`] at admission and counted in
    /// `snapshot().writer.refused.full`.
    Full,
    /// Every record is refused with [`AuditRecordError::NotRunning`] at admission and counted
    /// in `snapshot().writer.refused.not_running`; the writer's own lifecycle state is not
    /// changed, so clearing the fault resumes normal operation.
    NotRunning,
    /// Every write attempt fails with a [`WriteFailure`] of this class before reaching the
    /// database: queued records stay in the queue and the lanes report their failures
    /// (`batch_failure`, and `direct_failure` once an overflow record is attempted).
    WriteFailure(WriteFailureClass),
}

impl AuditWriterFault {
    /// The encoded value stored in [`FaultState::armed`].
    const fn code(self) -> u8 {
        match self {
            Self::Full => FULL,
            Self::NotRunning => NOT_RUNNING,
            Self::WriteFailure(WriteFailureClass::NotCommitted) => NOT_COMMITTED,
            Self::WriteFailure(WriteFailureClass::UnknownCommit) => UNKNOWN_COMMIT,
        }
    }

    /// The fault `code` stands for, or `None` for the unarmed code.
    const fn from_code(code: u8) -> Option<Self> {
        match code {
            FULL => Some(Self::Full),
            NOT_RUNNING => Some(Self::NotRunning),
            NOT_COMMITTED => Some(Self::WriteFailure(WriteFailureClass::NotCommitted)),
            UNKNOWN_COMMIT => Some(Self::WriteFailure(WriteFailureClass::UnknownCommit)),
            _ => None,
        }
    }
}

/// A cheap, cloneable handle to the fault control of an
/// [`AuditWriter`](super::AuditWriter) (feature `test-support`; enable it in `[dev-dependencies]`
/// only). Clones share the armed fault with the writer.
#[derive(Clone)]
pub struct AuditWriterFaults {
    state: Arc<FaultState>,
}

impl std::fmt::Debug for AuditWriterFaults {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuditWriterFaults")
            .field("armed", &self.armed())
            .finish_non_exhaustive()
    }
}

impl AuditWriterFaults {
    pub(super) fn new(state: Arc<FaultState>) -> Self {
        Self { state }
    }

    /// Arms `fault`, replacing any previously armed one. The next admission or write attempt
    /// sees it immediately.
    pub fn arm(&self, fault: AuditWriterFault) {
        self.state.arm(fault);
    }

    /// Disarms the armed fault; the writer continues with normal admission and writes (records
    /// held by an injected [`AuditWriterFault::WriteFailure`] are stored by a later attempt).
    pub fn clear(&self) {
        self.state.clear();
    }

    /// The armed fault, if any.
    #[must_use]
    pub fn armed(&self) -> Option<AuditWriterFault> {
        self.state.armed()
    }
}

/// The one fault slot and injected refusal counters an [`AuditWriter`](super::AuditWriter) shares
/// with its sink and its handles.
#[derive(Default)]
pub(super) struct FaultState {
    armed: AtomicU8,
    refused_full: AtomicU64,
    refused_not_running: AtomicU64,
}

impl FaultState {
    fn arm(&self, fault: AuditWriterFault) {
        self.armed.store(fault.code(), Ordering::SeqCst);
    }

    fn clear(&self) {
        self.armed.store(NONE, Ordering::SeqCst);
    }

    fn armed(&self) -> Option<AuditWriterFault> {
        AuditWriterFault::from_code(self.armed.load(Ordering::SeqCst))
    }

    /// Refuses a record at admission when a refusal fault is armed, counting it in the injected
    /// refusal counters the snapshot adds to the buffered writer's own.
    pub(super) fn refuse(&self) -> Option<AuditRecordError> {
        match self.armed.load(Ordering::SeqCst) {
            FULL => {
                self.refused_full.fetch_add(1, Ordering::Relaxed);
                Some(AuditRecordError::Full)
            }
            NOT_RUNNING => {
                self.refused_not_running.fetch_add(1, Ordering::Relaxed);
                Some(AuditRecordError::NotRunning)
            }
            _ => None,
        }
    }

    /// The failure an armed write fault gives the sink, if any.
    pub(super) fn sink_failure(&self) -> Option<WriteFailure<AuditLogStoreError>> {
        match self.armed.load(Ordering::SeqCst) {
            NOT_COMMITTED => Some(injected_write_failure(WriteFailureClass::NotCommitted)),
            UNKNOWN_COMMIT => Some(injected_write_failure(WriteFailureClass::UnknownCommit)),
            _ => None,
        }
    }

    /// Refusals injected by [`Self::refuse`] so far.
    pub(super) fn injected_refusals(&self) -> RecordRefusals {
        RecordRefusals {
            full: self.refused_full.load(Ordering::Relaxed),
            not_running: self.refused_not_running.load(Ordering::Relaxed),
        }
    }
}

/// The failure a [`AuditWriterFault::WriteFailure`] injects: the store and driver errors print
/// fixed text, and the `injected_fault` reason tells it apart from a real database failure.
fn injected_write_failure(class: WriteFailureClass) -> WriteFailure<AuditLogStoreError> {
    const MESSAGE: &str = "audit writer injected write failure";
    let error = match class {
        WriteFailureClass::NotCommitted => {
            AuditLogStoreError::Database(DbError::Driver(DriverError::new(
                DriverStage::Operation,
                sea_orm::DbErr::Custom(MESSAGE.to_owned()),
            )))
        }
        WriteFailureClass::UnknownCommit => {
            AuditLogStoreError::Database(DbError::CommitOutcomeUnknown(DriverError::new(
                DriverStage::Commit,
                sea_orm::DbErr::Custom(MESSAGE.to_owned()),
            )))
        }
    };
    WriteFailure {
        reason: Some("injected_fault"),
        ..WriteFailure::new(class, error)
    }
}
