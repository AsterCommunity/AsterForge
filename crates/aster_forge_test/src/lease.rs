//! Process leases: the liveness primitive behind every ownership decision in this crate.
//!
//! Each test process that uses a container holds one lease for its whole lifetime: an
//! exclusively locked file `lease-<token>.lock` in the per-user lifecycle directory. The
//! operating system releases the lock when the process exits, however it exits, so "the
//! owner of token T is alive" is exactly "someone holds the lock on T's lease file". Unlike a
//! PID, a token is never reused, and the check needs no process table (it works the same on
//! Windows), so a recycled PID can neither keep a dead owner alive nor make a live one look
//! dead.
//!
//! Tokens are recorded wherever ownership matters: as users of a shared container slot, in the
//! `owner` label of a dedicated container, and as the holder of a database registry row.
//!
//! A lease is published atomically: it is created and locked under a temporary name and only
//! then renamed into place, so a checker never sees an unlocked lease file of a live process.
//! A checker that finds a lease file unlocked has proven its owner gone; it deletes the file
//! while still holding the lock. A missing lease file therefore also means "gone".

use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "smtp"
))]
/// Abandoned temporary lease files younger than this are left alone: their creator may still
/// be between create and rename.
const TEMPORARY_LEASE_GRACE: Duration = Duration::from_mins(1);

pub(crate) struct Lease {
    token: String,
    /// Held open for the process lifetime: the lock on it is the lease.
    _file: File,
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "smtp"
))]
/// Token of this process's lease, acquiring the lease on first use.
///
/// # Panics
///
/// Panics when the lease file cannot be created, locked, or published.
pub(crate) fn token() -> &'static str {
    static LEASE: std::sync::OnceLock<Lease> = std::sync::OnceLock::new();
    &LEASE
        .get_or_init(|| acquire(crate::lifecycle::lifecycle_path()))
        .token
}

fn acquire(directory: &Path) -> Lease {
    let mut failures = Vec::new();
    for _ in 0..3 {
        let token = uuid::Uuid::new_v4().simple().to_string();
        match publish(directory, &token, || {}) {
            Ok(file) => return Lease { token, _file: file },
            Err(error) => failures.push(error.to_string()),
        }
    }
    panic!(
        "failed to acquire a test process lease in {}: {}",
        directory.display(),
        failures.join("; ")
    );
}

/// Creates and locks `lease-<token>.tmp`, then renames it to `lease-<token>.lock`.
///
/// If a sweeper removed the temporary file before it was locked (it looked abandoned), the
/// rename fails and the caller retries under a fresh token.
fn publish(directory: &Path, token: &str, before_rename: impl FnOnce()) -> std::io::Result<File> {
    let temporary = directory.join(format!("lease-{token}.tmp"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.lock_exclusive()?;
    before_rename();
    std::fs::rename(&temporary, lease_path(directory, token))?;
    Ok(file)
}

fn lease_path(directory: &Path, token: &str) -> PathBuf {
    directory.join(format!("lease-{token}.lock"))
}

/// A live lease for a fresh token, standing in for another running process in tests.
#[cfg(all(test, any(feature = "postgres", feature = "postgres-native-tls")))]
pub(crate) fn hold_another() -> (String, Lease) {
    let lease = acquire(crate::lifecycle::lifecycle_path());
    (lease.token.clone(), lease)
}

/// Whether `token` has the shape of a lease token; anything else names no lease.
fn is_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "smtp"
))]
/// Whether the process holding `token` may still be running.
///
/// `false` is a proof: the lease file is missing or was unlocked (and is removed here). Any
/// error that prevents the check counts as alive, so an unverifiable owner is never treated
/// as gone. The caller's own token is alive: a second open of one's own lease conflicts with
/// the held lock on every supported platform.
pub(crate) fn is_alive(token: &str) -> bool {
    is_alive_in(crate::lifecycle::lifecycle_path(), token)
}

fn is_alive_in(directory: &Path, token: &str) -> bool {
    if !is_token(token) {
        return false;
    }
    let path = lease_path(directory, token);
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    match file.try_lock_exclusive() {
        Ok(()) => {
            // Still holding the lock: the owner is gone and its token is never reused.
            let _ = std::fs::remove_file(&path);
            false
        }
        Err(_) => true,
    }
}

#[cfg(any(
    feature = "redis",
    feature = "redis-native-tls",
    feature = "postgres",
    feature = "postgres-native-tls",
    feature = "mysql",
    feature = "mysql-native-tls",
    feature = "smtp"
))]
/// Removes the lease files of processes that are gone.
///
/// Called with reclamation scans, so lease files stay bounded by the number of live
/// processes plus those that exited since the last scan.
pub(crate) fn sweep() {
    sweep_in(crate::lifecycle::lifecycle_path(), TEMPORARY_LEASE_GRACE);
}

fn sweep_in(directory: &Path, grace: Duration) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("lease-") else {
            continue;
        };
        if let Some(token) = rest.strip_suffix(".lock") {
            is_alive_in(directory, token);
        } else if let Some(token) = rest.strip_suffix(".tmp")
            && is_token(token)
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age >= grace))
        {
            let path = entry.path();
            if let Ok(file) = OpenOptions::new().read(true).write(true).open(&path)
                && file.try_lock_exclusive().is_ok()
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{acquire, is_alive_in, lease_path, publish, sweep_in};
    use std::path::PathBuf;
    use std::time::Duration;

    fn directory(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "aster-forge-lease-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn a_held_lease_is_alive_even_to_its_own_process() {
        let directory = directory("held");
        let lease = acquire(&directory);
        assert!(is_alive_in(&directory, &lease.token));
        assert!(
            is_alive_in(&directory, &lease.token),
            "checking twice changes nothing"
        );
        assert!(lease_path(&directory, &lease.token).exists());
        drop(lease);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_released_lease_is_dead_and_removed() {
        let directory = directory("released");
        let lease = acquire(&directory);
        let token = lease.token.clone();
        drop(lease);
        assert!(!is_alive_in(&directory, &token));
        assert!(
            !lease_path(&directory, &token).exists(),
            "the dead lease is removed"
        );
        assert!(!is_alive_in(&directory, &token), "a missing lease is dead");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn malformed_tokens_name_no_lease() {
        let directory = directory("malformed");
        for token in ["", "../x", "ABCDEFG", &"a".repeat(31), &"a".repeat(33)] {
            assert!(!is_alive_in(&directory, token), "{token:?}");
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_lease_of_an_exited_process_is_dead() {
        // A child process takes a lease in the same directory and exits without cleanup.
        let directory = directory("exited");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lease::tests::child_takes_a_lease",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("ASTER_FORGE_LEASE_CHILD_DIR", &directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let token = String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| {
                // The harness may print the test name on the same line.
                line.split_once("lease-token=")
                    .map(|(_, token)| token.trim().to_owned())
            })
            .expect("the child prints its token");
        assert!(
            lease_path(&directory, &token).exists(),
            "the child left its lease file"
        );
        assert!(!is_alive_in(&directory, &token));
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// Child side of [`a_lease_of_an_exited_process_is_dead`]; a no-op in a normal run.
    #[test]
    fn child_takes_a_lease() {
        let Some(directory) = std::env::var_os("ASTER_FORGE_LEASE_CHILD_DIR") else {
            return;
        };
        let lease = acquire(std::path::Path::new(&directory));
        println!("lease-token={}", lease.token);
        // Exit with the lock still held, as a killed process would.
        std::mem::forget(lease);
    }

    #[test]
    fn sweep_removes_dead_leases_and_stale_temporaries_only() {
        let directory = directory("sweep");
        let live = acquire(&directory);
        let dead = acquire(&directory);
        let dead_token = dead.token.clone();
        drop(dead);
        let stale = directory.join(format!("lease-{}.tmp", "b".repeat(32)));
        std::fs::write(&stale, b"").unwrap();
        let unrelated = directory.join("slot.json");
        std::fs::write(&unrelated, b"{}").unwrap();

        // A temporary file inside the grace period may belong to a creator mid-publish.
        sweep_in(&directory, Duration::from_hours(1));
        assert!(stale.exists());
        sweep_in(&directory, Duration::ZERO);
        assert!(!stale.exists());
        assert!(!lease_path(&directory, &dead_token).exists());
        assert!(lease_path(&directory, &live.token).exists());
        assert!(unrelated.exists());
        drop(live);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_lease_whose_temporary_was_swept_is_never_published() {
        // A sweeper removed the temporary file before the rename: the lease must not appear
        // under its final name, so the creator retries under a fresh token instead of holding
        // a lock on a file nobody can find.
        let directory = directory("swept");
        let token = "c".repeat(32);
        let temporary = directory.join(format!("lease-{token}.tmp"));
        let published = publish(&directory, &token, || {
            std::fs::remove_file(&temporary).unwrap();
        });
        assert!(published.is_err());
        assert!(!lease_path(&directory, &token).exists());
        assert!(!is_alive_in(&directory, &token));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
