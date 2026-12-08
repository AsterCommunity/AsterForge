//! What a failed lane holds, and when its write runs again.

use std::time::Duration;

use aster_forge_utils::backoff::{cap_delay, exponential_delay, randomized_jitter};
use tokio::time::Instant;

use super::{WriteFailure, WriteFailureClass};

/// The wait after the first failure; each further failure doubles it.
const INITIAL_DELAY: Duration = Duration::from_millis(250);
/// The longest wait, jitter included, so a flush with a deadline of a few seconds sees a retry.
const MAX_DELAY: Duration = Duration::from_secs(5);
/// The [`WriteFailureClass::Suspect`] failure of one write that gives it up.
const MAX_SUSPECT_FAILURES: u32 = 10;

/// The scheduled retry of a failed write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferedWriterRetry {
    /// How often this write has failed in a row.
    pub failures: u32,
    /// When it runs again; in the past while that attempt is in flight.
    pub next_attempt_at: Instant,
}

/// When a lane's next write may start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    Ready,
    At(Instant),
    /// Only a state change can make the lane ready.
    Idle,
}

impl Turn {
    pub(super) const fn at(self) -> Option<Instant> {
        match self {
            Self::At(at) => Some(at),
            Self::Ready | Self::Idle => None,
        }
    }
}

/// The failure at the front of a lane.
pub(super) struct LaneFailure<E> {
    pub(super) failure: WriteFailure<E>,
    /// The records of the failed write; a retry writes exactly these.
    pub(super) records: usize,
    /// `None` when the lane stays blocked.
    pub(super) retry: Option<BufferedWriterRetry>,
    suspect_failures: u32,
}

impl<E> LaneFailure<E> {
    /// A failure nothing retries.
    pub(super) const fn blocked(failure: WriteFailure<E>, records: usize) -> Self {
        Self {
            failure,
            records,
            retry: None,
            suspect_failures: 0,
        }
    }

    /// The failure of a write that `previous` had already failed, if it was a retry. A draining
    /// writer never waits, so a failure there schedules nothing.
    ///
    /// The kept class covers every attempt: after a [`WriteFailureClass::Suspect`] one, which may
    /// have committed, a `Retryable` or `Permanent` failure decides only whether the write is
    /// retried. The kept class stays `Suspect`.
    pub(super) fn after(
        previous: Option<&Self>,
        mut failure: WriteFailure<E>,
        records: usize,
        draining: bool,
    ) -> Self {
        let failures = previous
            .and_then(|previous| previous.retry)
            .map_or(0, |retry| retry.failures)
            .saturating_add(1);
        let mut suspect_failures = previous.map_or(0, |previous| previous.suspect_failures);
        let retried = match failure.class {
            WriteFailureClass::Retryable => true,
            WriteFailureClass::Suspect => {
                suspect_failures = suspect_failures.saturating_add(1);
                suspect_failures < MAX_SUSPECT_FAILURES
            }
            WriteFailureClass::Permanent | WriteFailureClass::UnknownCommit => false,
        };
        if suspect_failures > 0 && failure.class != WriteFailureClass::UnknownCommit {
            failure.class = WriteFailureClass::Suspect;
        }
        Self {
            failure,
            records,
            retry: (retried && !draining).then(|| BufferedWriterRetry {
                failures,
                next_attempt_at: Instant::now() + delay(failures),
            }),
            suspect_failures,
        }
    }

    pub(super) fn turn(&self, draining: bool, now: Instant) -> Turn {
        match self.retry {
            None => Turn::Idle,
            Some(retry) if draining || retry.next_attempt_at <= now => Turn::Ready,
            Some(retry) => Turn::At(retry.next_attempt_at),
        }
    }
}

/// The jittered wait after the `failures`th failure in a row (from 1).
fn delay(failures: u32) -> Duration {
    let raw = exponential_delay(INITIAL_DELAY, failures.saturating_sub(1));
    cap_delay(
        randomized_jitter(cap_delay(raw, MAX_DELAY), 80, 120),
        MAX_DELAY,
    )
}
