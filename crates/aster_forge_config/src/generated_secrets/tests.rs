use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aster_forge_test::temp::TestTempDir;

use super::*;

const ENV: &str = "ASTER__AUTH__MFA_SECRET_KEY";

fn fixed(value: &'static str) -> impl Fn() -> String {
    move || value.to_string()
}

fn no_env(_: &str) -> bool {
    false
}

fn mfa(generate: &dyn Fn() -> String) -> GeneratedSecret<'_> {
    GeneratedSecret {
        table: &["auth"],
        key: "mfa_secret_key",
        env_var: ENV,
        generate,
    }
}

#[test]
fn a_missing_file_is_created_with_only_the_generated_secrets() {
    let dir = TestTempDir::new("generated-secrets-missing");
    let path = dir.join("config.toml");
    let generate = fixed("generated-value");
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, report.content());
    assert_eq!(on_disk, "[auth]\nmfa_secret_key = \"generated-value\"\n");
    assert_private(&path);
}

#[test]
fn existing_content_comments_and_keys_are_kept() {
    let dir = TestTempDir::new("generated-secrets-existing");
    let path = dir.join("config.toml");
    let original = "# Product configuration\n[server]\nport = 8080 # inline comment\n\n[auth]\n# the signing key\njwt_secret = \"kept\"\n";
    std::fs::write(&path, original).unwrap();
    let jwt = fixed("must-not-replace");
    let generate = fixed("generated-value");
    let report = ensure_generated_secrets(
        &path,
        &[
            GeneratedSecret {
                table: &["auth"],
                key: "jwt_secret",
                env_var: "ASTER__AUTH__JWT_SECRET",
                generate: &jwt,
            },
            mfa(&generate),
        ],
        no_env,
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{original}mfa_secret_key = \"generated-value\"\n")
    );
    assert_private(&path);

    // A second run finds everything present and does not touch the file.
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
}

#[test]
fn nested_tables_are_created_and_dotted_names_reported() {
    let dir = TestTempDir::new("generated-secrets-nested");
    let path = dir.join("config.toml");
    let generate = fixed("v");
    let report = ensure_generated_secrets(
        &path,
        &[GeneratedSecret {
            table: &["storage", "credentials"],
            key: "master_key",
            env_var: "X",
            generate: &generate,
        }],
        no_env,
    )
    .unwrap();
    assert_eq!(report.written(), ["storage.credentials.master_key"]);
    assert!(report.content().contains("[storage.credentials]"));
}

#[test]
fn an_environment_override_is_never_written_back() {
    let dir = TestTempDir::new("generated-secrets-env");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let calls = AtomicUsize::new(0);
    let generate = || {
        calls.fetch_add(1, Ordering::SeqCst);
        "generated".to_string()
    };
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], |name| name == ENV).unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no value is even generated"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[auth]\n");
}

#[test]
fn concurrent_starts_agree_on_one_key_and_never_corrupt_the_file() {
    let dir = TestTempDir::new("generated-secrets-race");
    let path = Arc::new(dir.join("config.toml"));
    std::fs::write(&*path, "# shared\n[server]\nport = 1\n").unwrap();
    // Every start passes the lock-free read (and finds the key missing)
    // before any of them takes the lock, so all but the first must find the
    // key on their re-read under the lock.
    let meeting = Arc::new(Rendezvous::new(8));
    let starts: Vec<_> = (0..8)
        .map(|index| {
            let (path, meeting) = (Arc::clone(&path), Arc::clone(&meeting));
            std::thread::spawn(move || {
                // Fails the meeting if this start ends before arriving, so the
                // others stop waiting and the original error is reported.
                let mut arrival = meeting.arrival();
                let generate = move || format!("value-from-{index}");
                let report = ensure_with_pauses(
                    &path,
                    &[mfa(&generate)],
                    no_env,
                    &mut Pauses {
                        before_lock: Some(Box::new(|| arrival.arrive())),
                        ..Pauses::default()
                    },
                )
                .unwrap();
                assert!(arrival.arrived(), "start {index} found the key missing");
                report
            })
        })
        .collect();
    let reports = join_reporting_the_first_failure(starts);
    assert_eq!(
        reports
            .iter()
            .filter(|report| !report.written().is_empty())
            .count(),
        1,
        "exactly one start generated the key"
    );
    let on_disk = std::fs::read_to_string(&*path).unwrap();
    for report in &reports {
        assert_eq!(
            report.content(),
            on_disk,
            "every start loads the persisted key"
        );
    }
    let document = on_disk.parse::<DocumentMut>().unwrap();
    let key = document["auth"]["mfa_secret_key"].as_str().unwrap();
    assert!(key.starts_with("value-from-"));
    assert!(on_disk.starts_with("# shared\n[server]\nport = 1\n"));
    // No temporary files are left behind.
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn invalid_toml_and_non_table_paths_are_typed_errors_without_values() {
    let dir = TestTempDir::new("generated-secrets-invalid");
    let path = dir.join("config.toml");
    let generate = fixed("generated");
    std::fs::write(&path, "secret = \"do-not-print\"\n[auth\n").unwrap();
    let error = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap_err();
    assert!(
        matches!(
            &error,
            GeneratedSecretsError::InvalidToml { span: Some(_), .. }
        ),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("is not valid TOML (at bytes "),
        "{error}"
    );
    assert!(!error.to_string().contains("do-not-print"));
    assert!(!format!("{error:?}").contains("do-not-print"));

    std::fs::write(&path, "auth = \"not a table\"\n").unwrap();
    let error = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap_err();
    assert!(
        matches!(&error, GeneratedSecretsError::NotATable { name, .. } if name == "auth"),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "auth = \"not a table\"\n",
        "nothing written on error"
    );
}

#[test]
fn a_read_only_file_is_a_clear_error() {
    let dir = TestTempDir::new("generated-secrets-readonly");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    let generate = fixed("generated");
    let error = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap_err();
    assert!(
        matches!(error, GeneratedSecretsError::ReadOnly { .. }),
        "{error:?}"
    );
    assert!(error.to_string().contains("read-only"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[auth]\n");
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

#[cfg(unix)]
#[test]
fn a_symlink_is_refused_instead_of_being_detached() {
    let dir = TestTempDir::new("generated-secrets-symlink");
    let target = dir.join("real.toml");
    std::fs::write(&target, "[auth]\n").unwrap();
    let symlink = dir.join("symlink.toml");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let generate = fixed("generated");
    let error = ensure_generated_secrets(&symlink, &[mfa(&generate)], no_env).unwrap_err();
    assert!(
        matches!(error, GeneratedSecretsError::NotARegularFile { .. }),
        "{error:?}"
    );
    assert!(
        std::fs::symlink_metadata(&symlink)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "[auth]\n");
}

#[cfg(unix)]
#[test]
fn a_hard_linked_file_is_refused_instead_of_being_detached() {
    let dir = TestTempDir::new("generated-secrets-hardlink");
    let target = dir.join("real.toml");
    std::fs::write(&target, "[auth]\n").unwrap();
    let hard_link = dir.join("hardlink.toml");
    std::fs::hard_link(&target, &hard_link).unwrap();
    let generate = fixed("generated");
    for path in [&hard_link, &target] {
        let error = ensure_generated_secrets(path, &[mfa(&generate)], no_env).unwrap_err();
        assert!(
            matches!(error, GeneratedSecretsError::NotARegularFile { .. }),
            "{error:?}"
        );
    }
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "[auth]\n");
    assert_eq!(std::fs::read_to_string(&hard_link).unwrap(), "[auth]\n");
}

/// Known limitation, documented in the module: std has no stable link count
/// on Windows, so a hard-linked configuration is written through this name
/// and the other link keeps the old content. Compiled and run only on
/// Windows; Forge CI runs this crate on Linux, so this expectation is not
/// exercised in CI.
#[cfg(windows)]
#[test]
fn a_hard_link_is_not_detected_on_windows() {
    let dir = TestTempDir::new("generated-secrets-windows-hardlink");
    let target = dir.join("real.toml");
    std::fs::write(&target, "[auth]\n").unwrap();
    let hard_link = dir.join("hardlink.toml");
    std::fs::hard_link(&target, &hard_link).unwrap();
    let generate = fixed("generated");
    let report = ensure_generated_secrets(&hard_link, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "[auth]\n");
}

#[test]
fn reports_and_specs_never_print_values() {
    let generate = fixed("generated-secret-value");
    let spec = mfa(&generate);
    assert!(!format!("{spec:?}").contains("generated-secret-value"));
    let report = GeneratedSecretsReport {
        content: "mfa_secret_key = \"generated-secret-value\"".into(),
        written: vec!["auth.mfa_secret_key".into()],
    };
    assert!(!format!("{report:?}").contains("generated-secret-value"));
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

/// Nothing to write: a read-only file, a symlink or an unwritable directory
/// does not fail startup, and no lock file appears.
#[test]
fn nothing_missing_needs_no_lock_and_no_write_access() {
    let dir = TestTempDir::new("generated-secrets-nothing-missing");
    let generate = fixed("generated");

    let complete = dir.join("complete.toml");
    std::fs::write(&complete, "[auth]\nmfa_secret_key = \"present\"\n").unwrap();
    let mut permissions = std::fs::metadata(&complete).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&complete, permissions).unwrap();
    let report = ensure_generated_secrets(&complete, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(report.content(), "[auth]\nmfa_secret_key = \"present\"\n");
    assert!(!dir.join("complete.toml.lock").exists());

    #[cfg(unix)]
    {
        let target = dir.join("mounted.toml");
        std::fs::write(&target, "[auth]\n").unwrap();
        let link = dir.join("linked.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let report =
            ensure_generated_secrets(&link, &[mfa(&generate)], |name| name == ENV).unwrap();
        assert!(report.written().is_empty(), "the env override supplies it");
        assert!(!dir.join("linked.toml.lock").exists());
    }

    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "restores write access so the temporary directory can be removed"
    )]
    {
        let mut permissions = std::fs::metadata(&complete).unwrap().permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&complete, permissions).unwrap();
    }
}

#[test]
fn a_non_table_on_the_path_is_reported_on_the_read_only_path_too() {
    let dir = TestTempDir::new("generated-secrets-non-table-fast");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\nnested = 1\n").unwrap();
    let generate = fixed("generated");
    let error = ensure_generated_secrets(
        &path,
        &[GeneratedSecret {
            table: &["auth", "nested"],
            key: "key",
            env_var: "X",
            generate: &generate,
        }],
        no_env,
    )
    .unwrap_err();
    assert!(
        matches!(&error, GeneratedSecretsError::NotATable { name, .. } if name == "auth.nested"),
        "{error:?}"
    );
}

#[test]
fn inline_tables_are_read_and_extended() {
    let dir = TestTempDir::new("generated-secrets-inline");
    let path = dir.join("config.toml");
    let generate = fixed("generated");
    std::fs::write(&path, "auth = { mfa_secret_key = \"present\" }\n").unwrap();
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);

    std::fs::write(&path, "auth = { jwt_secret = \"kept\" }\n").unwrap();
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    let document = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert_eq!(document["auth"]["jwt_secret"].as_str(), Some("kept"));
    assert_eq!(
        document["auth"]["mfa_secret_key"].as_str(),
        Some("generated")
    );
}

#[cfg(unix)]
#[test]
fn a_bare_file_name_syncs_the_current_directory() {
    assert_eq!(parent_dir(Path::new("config.toml")), Path::new("."));
    assert_eq!(parent_dir(Path::new("data/config.toml")), Path::new("data"));
    assert_eq!(parent_dir(Path::new("/etc/config.toml")), Path::new("/etc"));
}

/// A missing file with nothing to generate (every secret overridden, or none
/// requested) is not created and needs no lock or write access.
#[test]
fn a_missing_file_with_nothing_to_generate_stays_missing() {
    let dir = TestTempDir::new("generated-secrets-missing-nothing");
    let path = dir.join("config.toml");
    let generate = fixed("generated");
    for secrets in [vec![mfa(&generate)], Vec::new()] {
        let report = ensure_generated_secrets(&path, &secrets, |name| name == ENV).unwrap();
        assert_eq!(report.written(), [] as [&str; 0]);
        assert_eq!(report.content(), "");
        assert!(!path.exists());
        assert!(!dir.join("config.toml.lock").exists());
    }
}

#[cfg(unix)]
#[test]
fn a_fifo_is_refused_without_blocking() {
    let dir = TestTempDir::new("generated-secrets-fifo");
    let path = dir.join("config.toml");
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let generate = fixed("generated");
    assert!(matches!(
        ensure_generated_secrets(&path, &[mfa(&generate)], no_env),
        Err(GeneratedSecretsError::NotARegularFile { .. })
    ));
}

/// An empty value is a missing secret: it is generated and replaced where
/// it stands, keeping the rest of the file; a non-empty value is kept.
#[test]
fn an_empty_secret_is_generated_in_place() {
    let dir = TestTempDir::new("generated-secrets-empty");
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "# settings\n[auth]\n# the MFA key\nmfa_secret_key   =   \"\" # keep this note\nother = 1\n",
    )
    .unwrap();
    let generate = fixed("generated-value");
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# settings\n[auth]\n# the MFA key\nmfa_secret_key   =   \"generated-value\" # keep this note\nother = 1\n"
    );
    let again = ensure_generated_secrets(&path, &[mfa(&fixed("other-value"))], no_env).unwrap();
    assert_eq!(again.written(), [] as [&str; 0]);
}

/// Only the secrets without an environment override are generated and
/// written; the overridden one is neither generated nor persisted.
#[test]
fn an_override_skips_only_its_own_secret() {
    let dir = TestTempDir::new("generated-secrets-partial-env");
    let path = dir.join("config.toml");
    let jwt_calls = AtomicUsize::new(0);
    let jwt = || {
        jwt_calls.fetch_add(1, Ordering::SeqCst);
        "jwt-generated".to_string()
    };
    let generate = fixed("mfa-generated");
    let report = ensure_generated_secrets(
        &path,
        &[
            GeneratedSecret {
                table: &["auth"],
                key: "jwt_secret",
                env_var: "ASTER__AUTH__JWT_SECRET",
                generate: &jwt,
            },
            mfa(&generate),
        ],
        |name| name == "ASTER__AUTH__JWT_SECRET",
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(jwt_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[auth]\nmfa_secret_key = \"mfa-generated\"\n"
    );
}

/// The replacement is a new private file, so a configuration that was
/// world-readable before becomes `0600` once it holds a secret, and the lock
/// file is private too.
#[cfg(unix)]
#[test]
fn a_world_readable_file_becomes_private_when_a_secret_is_written() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TestTempDir::new("generated-secrets-mode");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[server]\nport = 1\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let generate = fixed("generated");
    ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    assert_private(&path);
    assert_private(&dir.join("config.toml.lock"));
}

/// Without write access to the directory the lock cannot be created: a typed
/// I/O error naming the lock file, and the configuration is unchanged.
#[cfg(unix)]
#[test]
fn an_unwritable_directory_is_an_error_when_a_secret_is_missing() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TestTempDir::new("generated-secrets-unwritable-dir");
    let config_dir = dir.join("etc");
    std::fs::create_dir(&config_dir).unwrap();
    let path = config_dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    // A privileged user ignores directory permissions; the expectation only
    // holds for an ordinary user.
    let privileged = std::fs::write(config_dir.join("probe"), "").is_ok();
    let generate = fixed("generated");
    let result = ensure_generated_secrets(&path, &[mfa(&generate)], no_env);
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    if privileged {
        return;
    }
    let error = result.unwrap_err();
    assert!(
        matches!(
            &error,
            GeneratedSecretsError::Io {
                operation: "open lock",
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[auth]\n");
}

/// Generated values are written as TOML strings, escaped where needed, and
/// read back exactly.
#[test]
fn generated_values_are_escaped_toml_strings() {
    let dir = TestTempDir::new("generated-secrets-escaping");
    let path = dir.join("config.toml");
    let generate = fixed("quote\" backslash\\ hash# end");
    ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
    let document = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert_eq!(
        document["auth"]["mfa_secret_key"].as_str(),
        Some("quote\" backslash\\ hash# end")
    );
}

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
                let generate = fixed("generated");
                // Like the concurrent test: the failing start panics here.
                ensure_with_pauses(
                    &path,
                    &[mfa(&generate)],
                    no_env,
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
                let generate = fixed("written-value");
                ensure_with_pauses(
                    path,
                    &[mfa(&generate)],
                    no_env,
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
                let generate = fixed("must-not-generate");
                let report = ensure_with_pauses(
                    reader_path,
                    &[mfa(&generate)],
                    no_env,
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
        assert_eq!(read.content(), written.content());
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
    let generate = fixed("generated");
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap();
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
    let generate = fixed("must-not-generate");
    let report = ensure_with_pauses(
        &path,
        &[mfa(&generate)],
        no_env,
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
        report.content(),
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

/// `report.content()` is the file, never the environment: with a value in the
/// file and an override set, the content holds the file's value, so the
/// product must still apply its environment overrides after loading it.
#[test]
fn the_report_holds_the_file_value_not_the_override() {
    let dir = TestTempDir::new("generated-secrets-env-content");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\nmfa_secret_key = \"file-value\"\n").unwrap();
    let generate = fixed("generated");
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], |name| name == ENV).unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(
        report.content(),
        "[auth]\nmfa_secret_key = \"file-value\"\n"
    );
}

/// Review regression (Major): when a write-back cannot sync the directory,
/// the new file is in place but may not survive a crash, so the call fails
/// with `DirectorySync`, naming the directory, instead of handing out the
/// generated key.
#[test]
fn a_failed_directory_sync_after_writing_is_an_error() {
    let dir = TestTempDir::new("generated-secrets-dir-sync-writer");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let generate = fixed("generated-value");
    let error = ensure_with_pauses(
        &path,
        &[mfa(&generate)],
        no_env,
        &mut Pauses {
            fail_directory_sync: true,
            ..Pauses::default()
        },
    )
    .unwrap_err();
    let GeneratedSecretsError::DirectorySync { directory, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(directory, &dir.path().to_path_buf());
    let text = error.to_string();
    assert!(text.ends_with("so they may not survive a crash"), "{text}");
    assert!(std::error::Error::source(&error).is_some());
    assert!(!text.contains("generated-value"), "{text}");
    // The rename happened; a restart finds the key and syncs again.
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("generated-value")
    );
    let restart = ensure_generated_secrets(&path, &[mfa(&fixed("other"))], no_env).unwrap();
    assert_eq!(restart.written(), [] as [&str; 0]);
    assert!(restart.content().contains("generated-value"));
}

/// A start that only reads keys another start wrote keeps going when its own
/// directory sync fails (read-only mounts), with a warning.
#[test]
fn a_failed_directory_sync_before_reading_only_warns() {
    let dir = TestTempDir::new("generated-secrets-dir-sync-reader");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    ensure_generated_secrets(&path, &[mfa(&fixed("written"))], no_env).unwrap();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let report = logs
        .capture(|| {
            ensure_with_pauses(
                &path,
                &[mfa(&fixed("must-not-generate"))],
                no_env,
                &mut Pauses {
                    fail_directory_sync: true,
                    ..Pauses::default()
                },
            )
        })
        .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert!(report.content().contains("written"));
    assert!(
        logs.text()
            .lines()
            .any(|line| line.contains("WARN") && line.contains("before using it")),
        "{}",
        logs.text()
    );
}

/// Review regression: an absent configuration with nothing to generate
/// (every secret overridden) resolves no lock path, so a directory that does
/// not exist is fine.
#[test]
fn an_absent_configuration_with_nothing_to_generate_resolves_no_lock() {
    let dir = TestTempDir::new("generated-secrets-absent-dir");
    let path = dir.join("missing-directory").join("config.toml");
    let report =
        ensure_generated_secrets(&path, &[mfa(&fixed("generated"))], |name| name == ENV).unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(report.content(), "");
    assert!(!dir.join("missing-directory").exists());
}

/// Review regression: with a read-only configuration in a directory the
/// lock file cannot be created in, the read-only file is reported, not the
/// directory's permission error.
#[cfg(unix)]
#[test]
fn a_read_only_file_is_not_masked_by_an_unwritable_directory() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TestTempDir::new("generated-secrets-error-precedence");
    let config_dir = dir.join("etc");
    std::fs::create_dir(&config_dir).unwrap();
    let path = config_dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let privileged = std::fs::write(config_dir.join("probe"), "").is_ok();
    let result = ensure_generated_secrets(&path, &[mfa(&fixed("generated"))], no_env);
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    if privileged {
        return;
    }
    let error = result.unwrap_err();
    assert!(
        matches!(error, GeneratedSecretsError::ReadOnly { .. }),
        "{error:?}"
    );
}

/// Review regression: the written file is exactly `0600` whatever the
/// process umask. A umask is process-wide, so it is set in a child process
/// running `umask_child` below.
#[cfg(unix)]
#[test]
fn the_written_file_is_0600_under_a_restrictive_umask() {
    let dir = TestTempDir::new("generated-secrets-umask");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "generated_secrets::tests::umask_child",
            "--exact",
            "--ignored",
            "--test-threads",
            "1",
        ])
        .env("ASTER_FORGE_UMASK_CHILD_DIR", dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    let path = dir.join("config.toml");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("mfa_secret_key")
    );
    assert_private(&path);
    assert_private(&dir.join("config.toml.lock"));
}

/// Run only by `the_written_file_is_0600_under_a_restrictive_umask`.
#[cfg(unix)]
#[test]
#[ignore = "child process of the umask test"]
fn umask_child() {
    let Some(dir) = std::env::var_os("ASTER_FORGE_UMASK_CHILD_DIR") else {
        return;
    };
    // Owner write and execute only: without the explicit mode, files would
    // be created 0400 (secrets) and the owner could not rewrite them.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o277));
    let path = Path::new(&dir).join("config.toml");
    ensure_generated_secrets(&path, &[mfa(&fixed("generated"))], no_env).unwrap();
}
