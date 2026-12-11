//! What an incomplete drain reports for each lane, from the writer's final snapshot.

use aster_forge_runtime::{
    BufferStopReport, BufferedWriterSnapshot, BufferedWriterState, CommitRisk, DrainDeadline,
    RecordRefusals, WriteFailure, WriteFailureClass,
};

use super::{AuditWriterPhaseError, drain_incomplete};
use crate::AuditLogStoreError;

fn failure(class: WriteFailureClass) -> WriteFailure<AuditLogStoreError> {
    WriteFailure::new(class, AuditLogStoreError::IdempotencyConflict)
}

fn report(
    drain: DrainDeadline,
    batch_failure: Option<WriteFailureClass>,
    batch_may_have_committed: usize,
    direct_failure: Option<WriteFailureClass>,
    direct_commit: CommitRisk,
) -> BufferStopReport<AuditLogStoreError> {
    BufferStopReport {
        drain,
        snapshot: BufferedWriterSnapshot {
            state: BufferedWriterState::Stopped,
            queued: 1,
            direct_pending: 1,
            persisted: 0,
            direct_persisted: 0,
            observer_events_dropped: 0,
            oldest_pending_age: None,
            retries: 0,
            refused: RecordRefusals::default(),
            batch_failure: batch_failure.map(failure),
            batch_retry: None,
            batch_held_for: None,
            batch_failure_records: 1,
            batch_may_have_committed,
            direct_failure: direct_failure.map(failure),
            direct_retry: None,
            direct_held_for: None,
            direct_commit,
        },
    }
}

/// Each lane reports its last failure's class, or `UnknownCommit` once any attempt may have
/// committed, whatever the last one says; the drain's deadline is reported as it ended.
#[test]
fn each_lane_reports_what_its_attempts_may_have_left() {
    let cases = [
        (
            report(
                DrainDeadline::Elapsed,
                Some(WriteFailureClass::NotCommitted),
                0,
                None,
                CommitRisk::Clear,
            ),
            (
                DrainDeadline::Elapsed,
                Some(WriteFailureClass::NotCommitted),
                None,
            ),
        ),
        (
            report(
                DrainDeadline::Met,
                Some(WriteFailureClass::NotCommitted),
                1,
                Some(WriteFailureClass::NotCommitted),
                CommitRisk::MayHaveCommitted,
            ),
            (
                DrainDeadline::Met,
                Some(WriteFailureClass::UnknownCommit),
                Some(WriteFailureClass::UnknownCommit),
            ),
        ),
        (
            report(
                DrainDeadline::Elapsed,
                None,
                0,
                Some(WriteFailureClass::NotCommitted),
                CommitRisk::Clear,
            ),
            (
                DrainDeadline::Elapsed,
                None,
                Some(WriteFailureClass::NotCommitted),
            ),
        ),
    ];
    for (report, expected) in cases {
        let AuditWriterPhaseError::DrainIncomplete {
            remaining,
            drain,
            batch_failure,
            direct_failure,
        } = drain_incomplete(2, report)
        else {
            panic!("an incomplete drain");
        };
        assert_eq!(remaining, 2);
        assert_eq!((drain, batch_failure, direct_failure), expected);
    }
}
