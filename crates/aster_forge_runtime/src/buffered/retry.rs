//! What a failed lane holds, when its write runs again, and how many records a batch may have.

use std::time::Duration;

use aster_forge_utils::backoff::{cap_delay, exponential_delay, randomized_jitter};
use tokio::time::Instant;

use super::{BufferedWriterState, SinkReplay, WriteFailure, WriteFailureCause, WriteFailureClass};

/// The wait after the first failure; each further failure doubles it, except while draining.
const INITIAL_DELAY: Duration = Duration::from_millis(250);
/// The longest wait, jitter included, so a flush with a deadline of a few seconds sees a retry.
const MAX_DELAY: Duration = Duration::from_secs(5);
/// How long a lane is held before its failures are ERRORs.
const ERROR_AFTER: Duration = Duration::from_mins(1);
/// The time between two ERRORs of one hold.
const ERROR_EVERY: Duration = Duration::from_mins(5);
/// The stored batches in a row after which a reduced batch limit doubles.
const STORED_TO_GROW: u32 = 8;

/// The scheduled retry of a failed write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferedWriterRetry {
    /// How often the lane has failed in a row.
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

/// How loud one failure of a lane is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Alert {
    /// The hold's first failure.
    Warn,
    /// A failed retry between two alerts.
    Debug,
    /// A panic, a lane blocked for good, or a long hold.
    Error,
}

/// The failure at the front of a lane: one hold, from its first failure to the next stored write.
pub(super) struct LaneFailure<E> {
    /// The last attempt's failure.
    pub(super) failure: WriteFailure<E>,
    /// The records of the last attempt.
    pub(super) records: usize,
    /// When the hold began.
    pub(super) since: Instant,
    /// `None` when nothing writes the records again.
    pub(super) retry: Option<BufferedWriterRetry>,
    /// Whether the hold logged anything above DEBUG.
    pub(super) announced: bool,
    last_error: Option<Instant>,
    /// Whether a panic of this hold was an ERROR.
    panic_logged: bool,
}

/// When a failed lane retries ([`LaneFailure::after`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryPace {
    /// After the jittered exponential delay.
    Backoff,
    /// After the shortest wait: a draining writer has little time left.
    Soon,
}

impl RetryPace {
    /// The pace of a writer in `lifecycle`.
    pub(super) fn of(lifecycle: BufferedWriterState) -> Self {
        if lifecycle == BufferedWriterState::Draining {
            Self::Soon
        } else {
            Self::Backoff
        }
    }
}

/// Whether ending a lane's retries is news ([`LaneFailure::end`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaneEnd {
    /// Its retries ended, or its write was interrupted: log it.
    News,
    /// It was blocked, and reported when it failed.
    AlreadyReported,
}

/// Whether a failure was already reported another way ([`LaneFailure::alert`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reported {
    /// Returned to its caller, or covered by an earlier failure's report.
    Elsewhere,
    NotYet,
}

impl<E> LaneFailure<E> {
    /// The failure of an attempt, the next one of `previous`'s hold if there is one. Only an
    /// unknown commit of a sink that must not write it again is final. `pace` is when it retries.
    pub(super) fn after(
        previous: Option<&Self>,
        failure: WriteFailure<E>,
        records: usize,
        replay: SinkReplay,
        pace: RetryPace,
    ) -> Self {
        let now = Instant::now();
        let failures = previous
            .and_then(|previous| previous.retry)
            .map_or(0, |retry| retry.failures)
            .saturating_add(1);
        let repeatable =
            failure.class == WriteFailureClass::NotCommitted || replay == SinkReplay::Idempotent;
        Self {
            failure,
            records,
            since: previous.map_or(now, |previous| previous.since),
            retry: repeatable.then(|| BufferedWriterRetry {
                failures,
                next_attempt_at: retry_at(now, pace, failures),
            }),
            announced: previous.is_some_and(|previous| previous.announced),
            last_error: previous.and_then(|previous| previous.last_error),
            panic_logged: previous.is_some_and(|previous| previous.panic_logged),
        }
    }

    /// Whether a lane with this failure makes progress without outside help.
    pub(super) fn proceeds(lane: Option<&Self>) -> bool {
        lane.is_none_or(|lane| lane.retry.is_some())
    }

    /// How loud this failure is. [`Reported::Elsewhere`] is a failure already reported another
    /// way: returned to its caller, or while the batch limit still recovers from an earlier one.
    /// A long hold is an ERROR only once a single record failed too, which rules out the batch's
    /// size. A write the writer's end interrupted is reported by [`Self::end`].
    pub(super) fn alert(&mut self, reported: Reported, lifecycle: BufferedWriterState) -> Alert {
        let draining = lifecycle == BufferedWriterState::Draining;
        let now = Instant::now();
        let due = self
            .last_error
            .is_none_or(|at| now.duration_since(at) >= ERROR_EVERY);
        let panicked = matches!(self.failure.cause, WriteFailureCause::Panicked);
        let long = self.records == 1 && now.duration_since(self.since) >= ERROR_AFTER;
        let alert = if self.interrupted() {
            Alert::Debug
        } else if draining && self.retry.is_none() {
            Alert::Warn
        } else if self.retry.is_none()
            || (panicked && !self.panic_logged)
            || (due && (panicked || long))
        {
            self.last_error = Some(now);
            self.panic_logged |= panicked;
            Alert::Error
        } else if reported == Reported::NotYet
            && self.retry.is_some_and(|retry| retry.failures == 1)
        {
            Alert::Warn
        } else {
            Alert::Debug
        };
        self.announced |= alert != Alert::Debug;
        alert
    }

    fn interrupted(&self) -> bool {
        matches!(
            self.failure.cause,
            WriteFailureCause::Cancelled | WriteFailureCause::NotAttempted
        )
    }

    /// Ends the retries with the writer, and says whether that is news: a blocked lane was
    /// reported when it failed.
    pub(super) fn end(&mut self) -> LaneEnd {
        if self.retry.take().is_some() || self.interrupted() {
            LaneEnd::News
        } else {
            LaneEnd::AlreadyReported
        }
    }

    /// Makes a scheduled retry due now.
    pub(super) fn hurry(&mut self) {
        if let Some(retry) = &mut self.retry {
            retry.next_attempt_at = retry.next_attempt_at.min(Instant::now());
        }
    }

    pub(super) fn turn(&self, now: Instant) -> Turn {
        match self.retry {
            None => Turn::Idle,
            Some(retry) if retry.next_attempt_at <= now => Turn::Ready,
            Some(retry) => Turn::At(retry.next_attempt_at),
        }
    }
}

/// When the retry after `failures` failures is due: after the shortest wait for
/// [`RetryPace::Soon`], otherwise after [`delay`].
#[expect(
    clippy::arithmetic_side_effects,
    reason = "an instant read now plus a delay capped at `MAX_DELAY` (5 s) cannot overflow"
)]
fn retry_at(now: Instant, pace: RetryPace, failures: u32) -> Instant {
    now + match pace {
        RetryPace::Soon => INITIAL_DELAY,
        RetryPace::Backoff => delay(failures),
    }
}

/// The jittered wait after the `failures`th failure in a row (from 1).
pub(super) fn delay(failures: u32) -> Duration {
    let raw = exponential_delay(INITIAL_DELAY, failures.saturating_sub(1));
    cap_delay(
        randomized_jitter(cap_delay(raw, MAX_DELAY), 80, 120),
        MAX_DELAY,
    )
}

/// The most records a batch may have now. A failed batch is halved, down to one record, in case
/// its size is the cause (a packet limit, a write slower than the attempt limit); stored batches
/// let it grow back.
pub(super) struct BatchLimit {
    configured: usize,
    current: usize,
    stored: u32,
    recovering: bool,
}

impl BatchLimit {
    pub(super) const fn new(configured: usize) -> Self {
        Self {
            configured,
            current: configured,
            stored: 0,
            recovering: false,
        }
    }

    pub(super) const fn current(&self) -> usize {
        self.current
    }

    /// Whether a batch failure now is already reported: the limit still recovers from an
    /// earlier one, which was.
    pub(super) const fn reported(&self) -> Reported {
        if self.recovering {
            Reported::Elsewhere
        } else {
            Reported::NotYet
        }
    }

    pub(super) fn failed(&mut self, records: usize) {
        self.current = (records.min(self.current) / 2).max(1);
        self.stored = 0;
        self.recovering = self.configured > 1;
    }

    pub(super) fn stored(&mut self) {
        self.stored = self.stored.saturating_add(1);
        if self.recovering && self.stored >= STORED_TO_GROW {
            self.recovering = self.current < self.configured;
            self.current = self.current.saturating_mul(2).min(self.configured);
            self.stored = 0;
        }
    }
}
