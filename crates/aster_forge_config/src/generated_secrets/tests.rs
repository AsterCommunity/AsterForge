use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_logging::{Level, StartupNotes};
use aster_forge_test::temp::TestTempDir;

use super::*;

const ENV: &[&str] = &["auth", "mfa_secret_key"];

fn fixed(value: &'static str) -> impl Fn() -> String {
    move || value.to_string()
}

fn no_env(_: &[&str]) -> bool {
    false
}

const NO_NOTES: [(Level, String); 0] = [];

/// The notes so far, with their levels, for assertions.
fn noted(notes: &StartupNotes) -> Vec<(Level, String)> {
    notes
        .entries()
        .map(|(level, text)| (level, text.to_owned()))
        .collect()
}

fn mfa(generate: &dyn Fn() -> String) -> GeneratedSecret<'_> {
    GeneratedSecret {
        table: &["auth"],
        key: "mfa_secret_key",
        generate,
    }
}

#[cfg(unix)]
fn assert_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[cfg(not(unix))]
fn assert_private(_path: &Path) {}

/// A meeting point for `parties` threads that fails instead of hanging when
/// one of them ends without arriving.
struct Rendezvous {
    state: std::sync::Mutex<(usize, bool)>,
    changed: std::sync::Condvar,
    parties: usize,
}

const ABANDONED: &str = "another start ended before the meeting point";

impl Rendezvous {
    fn new(parties: usize) -> Self {
        Self {
            state: std::sync::Mutex::new((0, false)),
            changed: std::sync::Condvar::new(),
            parties,
        }
    }

    fn arrival(self: &Arc<Self>) -> Arrival {
        Arrival {
            meeting: Arc::clone(self),
            arrived: false,
        }
    }
}

/// One party's arrival; dropping it without arriving abandons the meeting.
struct Arrival {
    meeting: Arc<Rendezvous>,
    arrived: bool,
}

impl Arrival {
    fn arrive(&mut self) {
        self.arrived = true;
        let meeting = &self.meeting;
        let mut state = meeting
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 += 1;
        meeting.changed.notify_all();
        let (state, timeout) = meeting
            .changed
            .wait_timeout_while(state, Duration::from_secs(30), |(count, abandoned)| {
                *count < meeting.parties && !*abandoned
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let abandoned = state.1;
        drop(state);
        assert!(!abandoned, "{ABANDONED}");
        assert!(!timeout.timed_out(), "the meeting timed out");
    }

    const fn arrived(&self) -> bool {
        self.arrived
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        if !self.arrived {
            let mut state = self
                .meeting
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.1 = true;
            self.meeting.changed.notify_all();
        }
    }
}

/// Joins every thread; if any failed, re-raises the first failure that is not
/// just a consequence of another one abandoning the meeting.
fn join_reporting_the_first_failure<T>(threads: Vec<std::thread::JoinHandle<T>>) -> Vec<T> {
    let results: Vec<_> = threads
        .into_iter()
        .map(std::thread::JoinHandle::join)
        .collect();
    let is_abandoned = |payload: &Box<dyn std::any::Any + Send>| {
        payload
            .downcast_ref::<String>()
            .is_some_and(|message| message.contains(ABANDONED))
    };
    let mut failures: Vec<_> = Vec::new();
    let mut values = Vec::new();
    for result in results {
        match result {
            Ok(value) => values.push(value),
            Err(payload) => failures.push(payload),
        }
    }
    if let Some(index) = failures
        .iter()
        .position(|payload| !is_abandoned(payload))
        .or((!failures.is_empty()).then_some(0))
    {
        std::panic::resume_unwind(failures.swap_remove(index));
    }
    values
}

mod creation;
mod failures;
#[cfg(unix)]
mod file_access;
mod locking;
mod reads;
mod writes;
