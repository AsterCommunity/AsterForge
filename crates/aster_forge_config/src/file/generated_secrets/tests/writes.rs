//! Creating and extending the file, overrides, typed errors and refused file kinds.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[test]
fn an_empty_template_creates_a_file_with_only_the_generated_secrets() {
    let dir = TestTempDir::new("generated-secrets-missing");
    let path = dir.join("config.toml");
    let generate = fixed!("generated-value");
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, report.content);
    assert_eq!(on_disk, "[auth]\nmfa_secret_key = \"generated-value\"\n");
    assert_private(&path);
}

#[test]
fn existing_content_comments_and_keys_are_kept() {
    let dir = TestTempDir::new("generated-secrets-existing");
    let path = dir.join("config.toml");
    let original = "# Product configuration\n[server]\nport = 8080 # inline comment\n\n[auth]\n# the signing key\njwt_secret = \"kept\"\n";
    std::fs::write(&path, original).unwrap();
    let jwt = fixed!("must-not-replace");
    let generate = fixed!("generated-value");
    let report = ensure_noting(
        &path,
        &[
            GeneratedSecret {
                table: &["auth"],
                key: "jwt_secret",
                generate: jwt,
            },
            mfa(generate),
        ],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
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
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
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
    let generate = fixed!("v");
    let report = ensure_noting(
        &path,
        &[GeneratedSecret {
            table: &["storage", "credentials"],
            key: "master_key",
            generate,
        }],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), ["storage.credentials.master_key"]);
    assert!(report.content.contains("[storage.credentials]"));
}

/// The notes are the only channel (it runs before logging exists): one per created file and
/// generated key, naming the key and the file, never a value, and nothing is logged.
#[test]
fn the_notes_tell_the_operator_and_nothing_is_logged() {
    let dir = TestTempDir::new("generated-secrets-report");
    let path = dir.join("config.toml");
    let generate = fixed!("do-not-print");
    let secrets = [
        mfa(generate),
        GeneratedSecret {
            table: &["auth"],
            key: "jwt_secret",
            generate,
        },
    ];
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let mut notes = StartupNotes::without_config_file();
    let report = logs
        .capture(|| ensure_noting(&path, &secrets, "", |key| key == ENV, &mut notes))
        .unwrap();
    // The overridden key is neither generated nor noted.
    assert_eq!(report.written(), ["auth.jwt_secret"]);
    let file = path.display();
    assert_eq!(
        notes.take(),
        [
            (
                Level::Info,
                format!("created {file} with the default configuration")
            ),
            (
                Level::Info,
                format!("generated auth.jwt_secret and saved it in {file}")
            ),
        ]
    );
    assert!(!format!("{notes:?}{report:?}").contains("do-not-print"));

    let mut again = StartupNotes::without_config_file();
    let _report = logs
        .capture(|| ensure_noting(&path, &secrets, "", |key| key == ENV, &mut again))
        .unwrap();
    assert_eq!(again.take(), NO_NOTES);
    assert_eq!(logs.text(), "");
}

#[test]
fn an_environment_override_is_never_written_back() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = TestTempDir::new("generated-secrets-env");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let generate = || {
        CALLS.fetch_add(1, Ordering::SeqCst);
        "generated".to_string()
    };
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        |key| key == ENV,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(
        CALLS.load(Ordering::SeqCst),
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
                // A different value in each thread, from a closure that captures nothing.
                let generate = || format!("value-from-{:?}", std::thread::current().id());
                let report = ensure_noting_with_hooks(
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
            report.content, on_disk,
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
    let generate = fixed!("generated");
    std::fs::write(&path, "secret = \"do-not-print\"\n[auth\n").unwrap();
    let error = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(
            &error,
            GeneratedSecretsError::File(ConfigFileError::InvalidToml { span: Some(_), .. })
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
    let error = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(&error, GeneratedSecretsError::File(ConfigFileError::NotATable { name, .. }) if name == "auth"),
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
    let generate = fixed!("generated");
    let error = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            GeneratedSecretsError::File(ConfigFileError::ReadOnly { .. })
        ),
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
    let generate = fixed!("generated");
    let error = ensure_noting(
        &symlink,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            GeneratedSecretsError::File(ConfigFileError::NotARegularFile { .. })
        ),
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
    let generate = fixed!("generated");
    for path in [&hard_link, &target] {
        let error = ensure_noting(
            path,
            &[mfa(generate)],
            "",
            no_env,
            &mut StartupNotes::without_config_file(),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                GeneratedSecretsError::File(ConfigFileError::NotARegularFile { .. })
            ),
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
    let generate = fixed!("generated");
    let report = ensure_noting(
        &hard_link,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "[auth]\n");
}

#[test]
fn reports_and_specs_never_print_values() {
    let generate = fixed!("generated-secret-value");
    let spec = mfa(generate);
    assert!(!format!("{spec:?}").contains("generated-secret-value"));
    let report = GeneratedSecretsReport {
        content: "mfa_secret_key = \"generated-secret-value\"".into(),
        created: true,
        written: vec!["auth.mfa_secret_key".into()],
        notes: StartupNotes::without_config_file(),
    };
    assert!(!format!("{report:?}").contains("generated-secret-value"));
}

/// The write-back edits the document, never re-serializes a typed section: credentialed
/// endpoints (`[database] url`, `[cache] endpoint`, `[config_sync] endpoint` as inline tables
/// with raw credentials) survive byte for byte, credentials included, where serializing a
/// `CredentialedUrl` would have dropped them (#626).
#[test]
fn credentialed_endpoints_survive_the_write_back_unchanged() {
    let dir = TestTempDir::new("generated-secrets-credentials");
    let path = dir.join("config.toml");
    let original = r#"[database]
url = { base_url = "postgres://db.internal:5432/app", username = "raw-user@example.com", password = "raw#[]{}secret" }

[cache]
backend = "redis"
endpoint = { base_url = "redis://cache.internal:6379/0", password = "cache%2Fsecret" }

[config_sync]
backend = "redis"
endpoint = "redis://:url%40secret@events.internal:6379/0"

[auth]
"#;
    std::fs::write(&path, original).unwrap();
    let generate = fixed!("generated-value");
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{original}mfa_secret_key = \"generated-value\"\n")
    );
}
