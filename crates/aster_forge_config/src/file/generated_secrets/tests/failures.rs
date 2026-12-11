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
