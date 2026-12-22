//! Directory sync failures, read-only files and the umask.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

/// `report.content` is the file, never the environment: with a value in the
/// file and an override set, the content holds the file's value, so the
/// product must still apply its environment overrides after loading it.
#[test]
fn the_report_holds_the_file_value_not_the_override() {
    let dir = TestTempDir::new("generated-secrets-env-content");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\nmfa_secret_key = \"file-value\"\n").unwrap();
    let generate = fixed!("generated");
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        |key| key == ENV,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(report.content, "[auth]\nmfa_secret_key = \"file-value\"\n");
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
    let generate = fixed!("generated-value");
    let error = ensure_noting_with_hooks(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
        &mut Pauses {
            fail_directory_sync: true,
            ..Pauses::default()
        },
    )
    .unwrap_err();
    let GeneratedSecretsError::File(ConfigFileError::DirectorySync { directory, .. }) = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(directory, &dir.path().to_path_buf());
    let text = error.to_string();
    assert!(
        text.ends_with("so the change may not survive a crash"),
        "{text}"
    );
    assert!(std::error::Error::source(&error).is_some());
    assert!(!text.contains("generated-value"), "{text}");
    // The rename happened; a restart finds the key and syncs again.
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("generated-value")
    );
    let restart = ensure_noting(
        &path,
        &[mfa(fixed!("other"))],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(restart.written(), [] as [&str; 0]);
    assert!(restart.content.contains("generated-value"));
}

/// A start that only reads keys another start wrote keeps going when its own
/// directory sync fails (read-only mounts), and says so in its report, not in
/// a log (logging is not set up yet).
#[test]
fn a_failed_directory_sync_before_reading_is_reported() {
    let dir = TestTempDir::new("generated-secrets-dir-sync-reader");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let _report = ensure_noting(
        &path,
        &[mfa(fixed!("written"))],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let mut notes = StartupNotes::without_config_file();
    let report = logs
        .capture(|| {
            ensure_noting_with_hooks(
                &path,
                &[mfa(fixed!("must-not-generate"))],
                "",
                no_env,
                &mut notes,
                &mut Pauses {
                    fail_directory_sync: true,
                    ..Pauses::default()
                },
            )
        })
        .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert!(report.content.contains("written"));
    let notes = notes.take();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].0, Level::Warn);
    assert!(
        notes[0].1.starts_with(&format!(
            "could not sync the directory holding {} before using it (",
            path.display()
        )),
        "{notes:?}"
    );
    assert!(notes[0].1.ends_with("); it is used as it is"), "{notes:?}");
    assert_eq!(logs.text(), "");

    // The same read without a sync failure has nothing to report.
    let mut quiet = StartupNotes::without_config_file();
    let _report = ensure_noting(
        &path,
        &[mfa(fixed!("must-not-generate"))],
        "",
        no_env,
        &mut quiet,
    )
    .unwrap();
    assert_eq!(quiet.take(), NO_NOTES);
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
    let result = ensure_noting(
        &path,
        &[mfa(fixed!("generated"))],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    );
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    if privileged {
        return;
    }
    let error = result.unwrap_err();
    assert!(
        matches!(
            error,
            GeneratedSecretsError::File(ConfigFileError::ReadOnly { .. })
        ),
        "{error:?}"
    );
}

/// When the lock cannot be opened after the fast path found a write needed, a `change.needed`
/// refusal of the re-read file is reported instead of the lock error: the operator sees the
/// configuration problem (here a secret's table path is not a table), not only the directory.
#[test]
fn a_change_refusal_on_the_lock_failure_reread_is_not_swallowed() {
    let dir = TestTempDir::new("generated-secrets-lock-failure-needed");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[other]\nkey = 1\n").unwrap();
    let lock = dir.path().join("config.toml.lock");
    let corrupt = path.clone();
    let error = ensure_noting_with_hooks(
        &path,
        &[mfa(fixed!("generated"))],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
        &mut Pauses {
            before_lock: Some(Box::new(move || {
                std::fs::write(&corrupt, "auth = \"not-a-table\"\n").unwrap();
                std::fs::create_dir(&lock).unwrap();
            })),
            ..Pauses::default()
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            GeneratedSecretsError::File(ConfigFileError::NotATable { ref name, .. }) if name == "auth"
        ),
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
            "file::generated_secrets::tests::failures::umask_child",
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
    let _report = ensure_noting(
        &path,
        &[mfa(fixed!("generated"))],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
}

/// Where the filesystem ignores modes (FAT or exFAT without a private mask), the files Forge
/// writes would keep their group's and other users' access: the write is refused before a secret
/// reaches them, the configuration is left as it was, and the error says how to fix the mount
/// (#497). Each case is a new file, or a rewrite through the temporary file or the lock.
#[cfg(unix)]
#[test]
fn a_filesystem_that_ignores_modes_refuses_the_write() {
    for (case, existing, ignored) in [
        ("new file", None, ".tmp-"),
        ("rewrite", Some("[auth]\n"), ".tmp-"),
        ("lock", Some("[auth]\n"), ".lock"),
    ] {
        let dir = TestTempDir::new("generated-secrets-mode-ignored");
        let path = dir.join("config.toml");
        if let Some(existing) = existing {
            std::fs::write(&path, existing).unwrap();
        }
        let error = ensure_noting_with_hooks(
            &path,
            &[mfa(fixed!("generated-value"))],
            "",
            no_env,
            &mut StartupNotes::without_config_file(),
            &mut Pauses {
                mode_ignored: Some(ignored),
                ..Pauses::default()
            },
        )
        .unwrap_err();
        let GeneratedSecretsError::File(ConfigFileError::NotPrivate { path: named, mode }) = &error
        else {
            panic!("{case}: {error:?}");
        };
        assert_eq!(*mode, 0o755, "{case}");
        let name = named.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("config.toml") && name.contains(ignored),
            "{case}: {name}"
        );
        let text = error.to_string();
        assert!(text.contains("keeps mode 0755"), "{case}: {text}");
        assert!(text.contains("fmask=0077"), "{case}: {text}");
        assert!(!text.contains("generated-value"), "{case}: {text}");
        assert_eq!(
            std::fs::read_to_string(&path).ok().as_deref(),
            existing,
            "{case}"
        );
        let mut others: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "config.toml")
            .collect();
        others.sort();
        assert_eq!(others, ["config.toml.lock"], "{case}: no temporary file");
    }
}
