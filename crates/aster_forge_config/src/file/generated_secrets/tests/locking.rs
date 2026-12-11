//! Concurrent starts: the rendezvous harness and readers waiting for a writer.
#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A start that fails before the meeting point (here: its configuration path
/// is a directory) ends the meeting for everyone, and the test reports that
/// start's own error instead of hanging or reporting the abandoned meeting.
#[test]
fn a_start_failing_before_the_meeting_does_not_hang_the_others() {
    let dir = TestTempDir::new("generated-secrets-rendezvous");
    let good = Arc::new(dir.join("config.toml"));
    let bad = Arc::new(dir.join("not-a-file"));
    std::fs::create_dir(&*bad).unwrap();
    let meeting = Arc::new(Rendezvous::new(3));
    let starts: Vec<_> = [Arc::clone(&good), Arc::clone(&good), Arc::clone(&bad)]
        .into_iter()
        .map(|path| {
            let meeting = Arc::clone(&meeting);
            std::thread::spawn(move || {
                let mut arrival = meeting.arrival();
                let generate = fixed!("generated");
                // Like the concurrent test: the failing start panics here.
                ensure_noting_with_hooks(
                    &path,
                    &[mfa(generate)],
                    "",
                    no_env,
                    &mut StartupNotes::without_config_file(),
                    &mut Pauses {
                        before_lock: Some(Box::new(|| arrival.arrive())),
                        ..Pauses::default()
                    },
                )
                .unwrap()
            })
        })
        .collect();
    let started = std::time::Instant::now();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        join_reporting_the_first_failure(starts)
    }))
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(20), "no hang");
    let message = failure
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(message.contains("NotARegularFile"), "{message}");
}

/// Runs a writer that pauses between its rename and its directory sync, and
/// a reader (through `reader_path`) that starts once the rename is visible.
/// The reader must reach the shared-lock wait while the writer still holds
/// the lock, and must return only after the writer's directory sync. Every
/// step is a handshake; timeouts only end a failing test.
fn reader_waits_for_the_writer(path: &Path, reader_path: &Path) {
    let timeout = Duration::from_secs(10);
    let synced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (renamed, wait_renamed) = std::sync::mpsc::channel();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let (contended, wait_contended) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let writer = scope.spawn({
            let synced = Arc::clone(&synced);
            move || {
                let generate = fixed!("written-value");
                ensure_noting_with_hooks(
                    path,
                    &[mfa(generate)],
                    "",
                    no_env,
                    &mut StartupNotes::without_config_file(),
                    &mut Pauses {
                        after_rename: Some(Box::new(move || {
                            renamed.send(()).unwrap();
                            // Bounded: a failing test drops `release` and
                            // this returns instead of hanging the scope.
                            let _ = gate.recv_timeout(timeout);
                        })),
                        after_sync: Some(Box::new(move || {
                            synced.store(true, Ordering::SeqCst);
                        })),
                        ..Pauses::default()
                    },
                )
                .unwrap()
            }
        });
        // Owned here, so a failing assertion below drops it and unblocks the
        // writer before the scope joins it.
        let release = release;
        wait_renamed.recv_timeout(timeout).unwrap();
        // The new file is visible already.
        assert!(
            std::fs::read_to_string(reader_path)
                .unwrap()
                .contains("written-value")
        );
        let reader = scope.spawn({
            let synced = Arc::clone(&synced);
            move || {
                let generate = fixed!("must-not-generate");
                let report = ensure_noting_with_hooks(
                    reader_path,
                    &[mfa(generate)],
                    "",
                    no_env,
                    &mut StartupNotes::without_config_file(),
                    &mut Pauses {
                        // Runs only when the reader's non-blocking attempt at
                        // the shared lock found it held by the writer.
                        shared_lock_contended: Some(Box::new(move || {
                            contended.send(()).unwrap();
                        })),
                        ..Pauses::default()
                    },
                )
                .unwrap();
                // The shared lock is granted only after the writer released
                // its exclusive lock, which it does after the sync.
                assert!(
                    synced.load(Ordering::SeqCst),
                    "the reader returned before the writer's directory sync"
                );
                report
            }
        });
        // Proof that the shared lock actually contended with the writer's
        // exclusive lock before the writer is released; a reader that skips
        // the lock, or takes it without contention, never sends this.
        wait_contended
            .recv_timeout(timeout)
            .expect("the reader's shared lock never contended with the writer");
        release.send(()).unwrap();
        let written = writer.join().unwrap();
        let read = reader.join().unwrap();
        assert_eq!(written.written(), ["auth.mfa_secret_key"]);
        assert_eq!(read.written(), [] as [&str; 0]);
        assert_eq!(read.content, written.content);
    });
}

/// Review regression: a start that finds the key already present must not
/// use it while the writer that renamed it in has not yet synced the
/// directory.
#[test]
fn a_reader_waits_for_a_writer_between_rename_and_directory_sync() {
    let dir = TestTempDir::new("generated-secrets-durable");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    reader_waits_for_the_writer(&path, &path);
}

/// The lock belongs to the resolved target: a reader through a symlink (or
/// another spelling of the path) waits on the writer's lock instead of
/// looking for a lock of its own spelling.
#[cfg(unix)]
#[test]
fn a_reader_through_a_symlink_waits_on_the_writers_lock() {
    let dir = TestTempDir::new("generated-secrets-durable-alias");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let alias = dir.join("alias.toml");
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    reader_waits_for_the_writer(&path, &alias);
    assert!(!dir.join("alias.toml.lock").exists());

    let dotted = dir.path().join(".").join("config.toml");
    assert_eq!(lock_path(&dotted).unwrap(), lock_path(&path).unwrap());
    assert_eq!(lock_path(&alias).unwrap(), lock_path(&path).unwrap());
}

/// A missing file's lock resolves through its directory, so the first
/// writer and later readers agree before the file exists.
#[test]
fn a_missing_file_resolves_its_lock_through_its_directory() {
    let dir = TestTempDir::new("generated-secrets-lock-path");
    let path = dir.join("config.toml");
    let before = lock_path(&path).unwrap();
    std::fs::write(&path, "").unwrap();
    assert_eq!(lock_path(&path).unwrap(), before);
    assert!(before.ends_with("config.toml.lock"));
}

/// With nothing missing and no lock file (no writer ever ran), the reader
/// takes no lock and creates no file.
#[test]
fn a_complete_file_without_a_lock_file_is_read_without_locking() {
    let dir = TestTempDir::new("generated-secrets-no-lock");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\nmfa_secret_key = \"present\"\n").unwrap();
    let generate = fixed!("generated");
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert!(!dir.join("config.toml.lock").exists());
}

/// Review finding: a start that found the key missing, then waited for the
/// lock while another start (or the operator) completed the file and made it
/// read-only, uses the complete file instead of failing on the read-only
/// check, which applies only when it must write.
#[test]
fn a_file_completed_and_made_read_only_while_waiting_for_the_lock_is_used() {
    let dir = TestTempDir::new("generated-secrets-completed-while-waiting");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let generate = fixed!("must-not-generate");
    let report = ensure_noting_with_hooks(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
        &mut Pauses {
            before_lock: Some(Box::new(|| {
                std::fs::write(&path, "[auth]\nmfa_secret_key = \"from-operator\"\n").unwrap();
                let mut permissions = std::fs::metadata(&path).unwrap().permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&path, permissions).unwrap();
            })),
            ..Pauses::default()
        },
    )
    .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(
        report.content,
        "[auth]\nmfa_secret_key = \"from-operator\"\n"
    );
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "restores write access so the temporary directory can be removed"
    )]
    {
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
    }
}
