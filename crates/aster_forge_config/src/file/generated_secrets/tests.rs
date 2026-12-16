#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_logging::{Level, StartupNotes};
use aster_forge_test::temp::TestTempDir;

use super::*;
use crate::file::write::{lock_path, parent_dir};

const ENV: &[&str] = &["auth", "mfa_secret_key"];

/// A generator of the fixed `value`: a closure that captures nothing, so a function pointer.
macro_rules! fixed {
    ($value:literal) => {
        || $value.to_string()
    };
}

fn no_env(_: &[&str]) -> bool {
    false
}

/// The pause points of a test's write, and a directory sync that fails: the test's
/// [`RewriteHooks`].
#[derive(Default)]
pub(super) struct Pauses<'a> {
    /// After the lock-free read found something to write, before the lock.
    pub(super) before_lock: Option<Box<dyn FnOnce() + 'a>>,
    /// After the temporary file is written and synced, before it is renamed or linked into place.
    pub(super) before_publish: Option<Box<dyn FnOnce() + 'a>>,
    /// After the file is in place, before the directory sync, while the lock is held.
    pub(super) after_rename: Option<Box<dyn FnOnce() + 'a>>,
    /// After the directory sync, before the lock is released.
    pub(super) after_sync: Option<Box<dyn FnOnce() + 'a>>,
    /// On the read path, when the shared lock was found held by a writer, before waiting for it.
    pub(super) shared_lock_contended: Option<Box<dyn FnOnce() + 'a>>,
    /// Makes every directory sync fail, to test both failure policies.
    pub(super) fail_directory_sync: bool,
    /// Files whose name contains this keep mode `0755` after Forge sets `0600`, as on a
    /// filesystem that ignores modes.
    #[cfg(unix)]
    pub(super) mode_ignored: Option<&'static str>,
}

fn run(pause: &mut Option<Box<dyn FnOnce() + '_>>) {
    if let Some(pause) = pause.take() {
        pause();
    }
}

impl RewriteHooks for Pauses<'_> {
    fn shared_lock_contended(&mut self) {
        run(&mut self.shared_lock_contended);
    }

    fn before_lock(&mut self) {
        run(&mut self.before_lock);
    }

    fn before_publish(&mut self) {
        run(&mut self.before_publish);
    }

    fn after_rename(&mut self) {
        run(&mut self.after_rename);
    }

    fn after_sync(&mut self) {
        run(&mut self.after_sync);
    }

    fn sync_directory(&self, directory: &std::path::Path) -> std::io::Result<()> {
        if self.fail_directory_sync {
            return Err(std::io::Error::other("injected directory sync failure"));
        }
        NoHooks.sync_directory(directory)
    }

    #[cfg(unix)]
    fn file_mode(&self, path: &std::path::Path, file: &std::fs::File) -> std::io::Result<u32> {
        assert_eq!(
            file.metadata()?.len(),
            0,
            "the mode is checked before writing"
        );
        let ignored = self.mode_ignored.is_some_and(|name| {
            path.file_name()
                .is_some_and(|file_name| file_name.to_string_lossy().contains(name))
        });
        if ignored {
            return Ok(0o755);
        }
        NoHooks.file_mode(path, file)
    }
}

/// [`ensure_generated_secrets`] with the notes kept in `notes`, as a test reads them: the notes
/// it was given and its own are back in `notes` after a success, and printed to stderr after an
/// error, as in production.
fn ensure_noting(
    path: &std::path::Path,
    secrets: &[GeneratedSecret<'_>],
    template: &str,
    env_sets_key: impl Fn(&[&str]) -> bool,
    notes: &mut StartupNotes,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    ensure_noting_with_hooks(path, secrets, template, env_sets_key, notes, &mut NoHooks)
}

/// [`ensure_noting`] with `hooks`.
fn ensure_noting_with_hooks(
    path: &std::path::Path,
    secrets: &[GeneratedSecret<'_>],
    template: &str,
    env_sets_key: impl Fn(&[&str]) -> bool,
    notes: &mut StartupNotes,
    hooks: &mut dyn RewriteHooks,
) -> Result<GeneratedSecretsReport, GeneratedSecretsError> {
    let given = std::mem::replace(notes, StartupNotes::without_config_file());
    let mut report = ensure_with_hooks(path, secrets, template, env_sets_key, given, hooks)?;
    *notes = std::mem::replace(&mut report.notes, StartupNotes::without_config_file());
    Ok(report)
}

const NO_NOTES: [(Level, String); 0] = [];

fn mfa(generate: fn() -> String) -> GeneratedSecret<'static> {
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
