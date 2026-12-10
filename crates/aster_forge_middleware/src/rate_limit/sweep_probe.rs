//! Observes in-process sweeps through their TRACE events (#615): the limiter carries no test
//! counter, so tests read what an operator would.

use std::future::Future;

use aster_forge_logging::test_support::CapturedLogs;

/// The sweep events of everything run through it.
#[derive(Clone, Default)]
pub(crate) struct SweepProbe {
    logs: CapturedLogs,
}

impl SweepProbe {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Runs `action` with this probe capturing, on the current thread.
    pub(crate) fn capture<T>(&self, action: impl FnOnce() -> T) -> T {
        self.logs.capture(action)
    }

    /// Runs `future` with this probe capturing every poll.
    pub(crate) async fn run<F: Future>(&self, future: F) -> F::Output {
        self.logs.capture_future(future).await
    }

    /// `(trigger, tracked_keys)` of every sweep so far, in order.
    fn sweeps_seen(&self) -> Vec<(String, usize)> {
        self.logs
            .events()
            .into_iter()
            .filter(|event| event.message == "rate limit buckets swept")
            .map(|event| {
                (
                    event.field("trigger").expect("trigger").to_owned(),
                    event
                        .field("tracked_keys")
                        .expect("tracked_keys")
                        .parse()
                        .expect("a count"),
                )
            })
            .collect()
    }

    /// How many sweeps a check ran because the interval had passed.
    pub(crate) fn sweeps(&self) -> u64 {
        let count = self
            .sweeps_seen()
            .iter()
            .filter(|(trigger, _)| trigger == "interval")
            .count();
        u64::try_from(count).expect("a small count")
    }

    /// The keys the last automatic (interval) sweep kept, as its event reports: what the request
    /// path removed on its own, read without sweeping. Panics when no automatic sweep ran.
    pub(crate) fn tracked_keys(&self) -> usize {
        self.sweeps_seen()
            .iter()
            .rev()
            .find(|(trigger, _)| trigger == "interval")
            .map(|(_, tracked)| *tracked)
            .expect("an automatic sweep ran")
    }

    /// The keys an explicit `retain_recent` keeps: runs it (removing what is already expired)
    /// and reads the count its event reports. For the explicit sweep's own tests only: it sweeps,
    /// so it cannot show what the automatic sweep removed.
    pub(crate) fn retained_keys(&self, retain_recent: impl FnOnce()) -> usize {
        self.capture(retain_recent);
        self.sweeps_seen()
            .iter()
            .rev()
            .find(|(trigger, _)| trigger == "explicit")
            .map(|(_, tracked)| *tracked)
            .expect("retain_recent reports its sweep")
    }
}
