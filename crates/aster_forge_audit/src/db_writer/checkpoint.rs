//! Delta reads of the audit writer's cumulative counters (#914).
//!
//! [`AuditWriter::snapshot`](super::AuditWriter::snapshot) reports cumulative counters. A health
//! check that needs "what changed since last time" keeps one [`AuditWriterCheckpoint`] and calls
//! [`AuditWriter::snapshot_since`](super::AuditWriter::snapshot_since) on every check, instead of
//! diffing snapshots itself and guessing when the writer was rebuilt.

use aster_forge_runtime::{BufferedWriterState, WriteFailureClass};

use super::AuditWriterSnapshot;

/// A point in an [`AuditWriter`](super::AuditWriter)'s cumulative counters, taken by
/// [`AuditWriter::checkpoint`](super::AuditWriter::checkpoint) and advanced by
/// [`AuditWriter::snapshot_since`](super::AuditWriter::snapshot_since) (#914).
///
/// The checkpoint remembers the writer it was taken from: passed to another writer (a rebuilt
/// one), the next [`AuditWriter::snapshot_since`](super::AuditWriter::snapshot_since) counts that
/// writer's totals so far from zero instead of saturating a foreign baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditWriterCheckpoint {
    writer_id: u128,
    refused_full: u64,
    refused_not_running: u64,
    refused_invalid: u64,
    refused_clock: u64,
    truncated: u64,
    key_conflicts: u64,
}

impl AuditWriterCheckpoint {
    /// The checkpoint of `snapshot`, taken from the writer identified by `writer_id`.
    pub(super) fn new(writer_id: u128, snapshot: &AuditWriterSnapshot) -> Self {
        Self {
            writer_id,
            refused_full: snapshot.writer.refused.full,
            refused_not_running: snapshot.writer.refused.not_running,
            refused_invalid: snapshot.refused_invalid,
            refused_clock: snapshot.refused_clock,
            truncated: snapshot.truncated,
            key_conflicts: snapshot.key_conflicts,
        }
    }

    /// The change from this checkpoint to `snapshot` (saturating), with the snapshot's current
    /// state and lane failures; advances this checkpoint to `snapshot`.
    pub(super) fn advance(
        &mut self,
        writer_id: u128,
        snapshot: &AuditWriterSnapshot,
    ) -> AuditWriterDelta {
        let current = Self::new(writer_id, snapshot);
        let known = self.writer_id == writer_id;
        let growth = |now: u64, before: u64| {
            if known {
                now.saturating_sub(before)
            } else {
                now
            }
        };
        let delta = AuditWriterDelta {
            refused_full: growth(current.refused_full, self.refused_full),
            refused_not_running: growth(current.refused_not_running, self.refused_not_running),
            refused_invalid: growth(current.refused_invalid, self.refused_invalid),
            refused_clock: growth(current.refused_clock, self.refused_clock),
            truncated: growth(current.truncated, self.truncated),
            key_conflicts: growth(current.key_conflicts, self.key_conflicts),
            state: snapshot.writer.state,
            batch_failure: snapshot
                .writer
                .batch_failure
                .as_ref()
                .map(|failure| failure.class),
            direct_failure: snapshot
                .writer
                .direct_failure
                .as_ref()
                .map(|failure| failure.class),
        };
        *self = current;
        delta
    }
}

/// The change in an [`AuditWriter`](super::AuditWriter)'s counters since its
/// [`AuditWriterCheckpoint`], with the current lifecycle state and lane failures (#914).
///
/// The counts are differences of the cumulative counters [`AuditWriterSnapshot`] reports:
/// consecutive deltas add up to the cumulative change. `state`, `batch_failure` and
/// `direct_failure` are the writer's values at the same read, not differences. `batch_failure`
/// and `direct_failure` name the failure class of a lane that is failing right now, `None` while
/// a lane is clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditWriterDelta {
    /// Records refused with [`AuditRecordError::Full`](super::AuditRecordError::Full) since the
    /// checkpoint. Includes injected refusals when the `test-support` feature is enabled.
    pub refused_full: u64,
    /// Records refused with [`AuditRecordError::NotRunning`](super::AuditRecordError::NotRunning)
    /// since the checkpoint. Includes injected refusals when the `test-support` feature is
    /// enabled.
    pub refused_not_running: u64,
    /// Records refused with [`AuditRecordError::Invalid`](super::AuditRecordError::Invalid)
    /// since the checkpoint.
    pub refused_invalid: u64,
    /// Records refused with [`AuditRecordError::Clock`](super::AuditRecordError::Clock) since the
    /// checkpoint.
    pub refused_clock: u64,
    /// Records whose free text was changed to fit ([`crate::AuditLogTruncation`]) since the
    /// checkpoint.
    pub truncated: u64,
    /// Records stored under a key of their own since the checkpoint.
    pub key_conflicts: u64,
    /// The writer's lifecycle state at this read.
    pub state: BufferedWriterState,
    /// The batch lane's current failure class, if it holds a failure.
    pub batch_failure: Option<WriteFailureClass>,
    /// The direct lane's current failure class, if it holds a failure.
    pub direct_failure: Option<WriteFailureClass>,
}
