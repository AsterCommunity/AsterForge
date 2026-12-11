//! The lanes' shared state and when each lane may write next.

use std::collections::VecDeque;

use tokio::sync::oneshot;
use tokio::time::Instant;

use super::retry::{BatchLimit, LaneFailure, Turn};
use super::worker::Lane;
use super::{
    BufferedBatchConfig, BufferedWriterState, CommitRisk, RecordAdmission, RecordRefusals,
    WriteFailure,
};

/// A record and when it was admitted.
pub(super) struct Admitted<T> {
    pub(super) item: T,
    pub(super) at: Instant,
}

impl<T> Admitted<T> {
    pub(super) fn now(item: T) -> Self {
        Self {
            item,
            at: Instant::now(),
        }
    }
}

pub(super) struct Direct<T, E> {
    pub(super) record: Admitted<T>,
    pub(super) reply: Option<oneshot::Sender<Result<RecordAdmission, WriteFailure<E>>>>,
    pub(super) failure: Option<LaneFailure<E>>,
    pub(super) commit: CommitRisk,
}

pub(super) struct State<T, E> {
    pub(super) lifecycle: BufferedWriterState,
    pub(super) queue: VecDeque<Admitted<T>>,
    pub(super) direct: Option<Direct<T, E>>,
    pub(super) failure: Option<LaneFailure<E>>,
    pub(super) limit: BatchLimit,
    /// Front records of `queue` that an attempt may have committed.
    pub(super) may_have_committed: usize,
    /// Highest batch acknowledgment requested by a flush or owed to a failed batch. Only the sole
    /// worker advances persisted counters; originals (including in-flight items) remain queued
    /// until then.
    pub(super) flush_through: u64,
    pub(super) persisted: u64,
    pub(super) direct_persisted: u64,
    pub(super) retries: u64,
    pub(super) refused: RecordRefusals,
    pub(super) observer_dropped: u64,
}

impl<T, E> State<T, E> {
    pub(super) fn new(batch_size: usize) -> Self {
        Self {
            lifecycle: BufferedWriterState::Created,
            queue: VecDeque::new(),
            direct: None,
            failure: None,
            limit: BatchLimit::new(batch_size),
            may_have_committed: 0,
            flush_through: 0,
            persisted: 0,
            direct_persisted: 0,
            retries: 0,
            refused: RecordRefusals::default(),
            observer_dropped: 0,
        }
    }

    pub(super) const fn batch_persisted(&self) -> u64 {
        // Every direct write that persisted is counted in both.
        self.persisted.saturating_sub(self.direct_persisted)
    }

    pub(super) fn batch_watermark(&self) -> u64 {
        // Capture admission using batch progress alone: a direct acknowledgment cannot pay for
        // an unacknowledged queued record. Failed records also remain part of this watermark.
        self.batch_persisted()
            .saturating_add(self.queue.len() as u64)
    }

    pub(super) fn draining(&self) -> bool {
        self.lifecycle == BufferedWriterState::Draining
    }

    /// The failures of both lanes.
    pub(super) fn failures(&mut self) -> impl Iterator<Item = (Lane, &mut LaneFailure<E>)> {
        let direct = self.direct.as_mut().and_then(|d| d.failure.as_mut());
        let batch = self.failure.as_mut().map(|failure| (Lane::Batch, failure));
        batch
            .into_iter()
            .chain(direct.map(|failure| (Lane::Direct, failure)))
    }

    pub(super) fn oldest_pending(&self) -> Option<Instant> {
        let direct = self.direct.as_ref().map(|direct| direct.record.at);
        let queued = self.queue.front().map(|record| record.at);
        direct.into_iter().chain(queued).min()
    }

    pub(super) fn batch_turn(&self, config: &BufferedBatchConfig, now: Instant) -> Turn {
        let Some(front) = self.queue.front() else {
            return Turn::Idle;
        };
        if let Some(failure) = &self.failure {
            return failure.turn(now);
        }
        if self.batch_persisted() < self.flush_through
            || self.draining()
            || self.queue.len() >= config.batch_size
        {
            return Turn::Ready;
        }
        match front.at.checked_add(config.delayed_flush_after) {
            Some(due) if due <= now => Turn::Ready,
            Some(due) => Turn::At(due),
            None => Turn::Idle,
        }
    }

    pub(super) fn direct_turn(&self, now: Instant) -> Turn {
        match &self.direct {
            None => Turn::Idle,
            Some(direct) => direct
                .failure
                .as_ref()
                .map_or(Turn::Ready, |failure| failure.turn(now)),
        }
    }

    pub(super) fn next_batch_size(&self) -> usize {
        // Forced partial batches, retries included, stop at the captured watermark. Later
        // admissions retain their own threshold/delay instead of being pulled into an earlier
        // transaction.
        let remaining = self.flush_through.saturating_sub(self.batch_persisted());
        let records = if remaining == 0 {
            self.limit.current()
        } else {
            let remaining = usize::try_from(remaining).unwrap_or(usize::MAX);
            self.limit.current().min(remaining)
        };
        records.min(self.queue.len())
    }
}
