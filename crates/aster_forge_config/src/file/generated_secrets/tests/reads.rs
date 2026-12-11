//! The read-only path, inline tables, empty secrets and file permissions.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

/// Nothing to write: a read-only file, a symlink or an unwritable directory
/// does not fail startup, and no lock file appears.
#[test]
fn nothing_missing_needs_no_lock_and_no_write_access() {
    let dir = TestTempDir::new("generated-secrets-nothing-missing");
    let generate = fixed!("generated");

    let complete = dir.join("complete.toml");
    std::fs::write(&complete, "[auth]\nmfa_secret_key = \"present\"\n").unwrap();
    let mut permissions = std::fs::metadata(&complete).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&complete, permissions).unwrap();
    let report = ensure_noting(
        &complete,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(report.content, "[auth]\nmfa_secret_key = \"present\"\n");
    assert!(!dir.join("complete.toml.lock").exists());

    #[cfg(unix)]
    {
        let target = dir.join("mounted.toml");
        std::fs::write(&target, "[auth]\n").unwrap();
        let link = dir.join("linked.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let report = ensure_noting(
            &link,
            &[mfa(generate)],
            "",
            |key| key == ENV,
            &mut StartupNotes::without_config_file(),
        )
        .unwrap();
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
    let generate = fixed!("generated");
    let error = ensure_noting(
        &path,
        &[GeneratedSecret {
            table: &["auth", "nested"],
            key: "key",
            generate,
        }],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(&error, GeneratedSecretsError::File(ConfigFileError::NotATable { name, .. }) if name == "auth.nested"),
        "{error:?}"
    );
}

#[test]
fn inline_tables_are_read_and_extended() {
    let dir = TestTempDir::new("generated-secrets-inline");
    let path = dir.join("config.toml");
    let generate = fixed!("generated");
    std::fs::write(&path, "auth = { mfa_secret_key = \"present\" }\n").unwrap();
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), [] as [&str; 0]);

    std::fs::write(&path, "auth = { jwt_secret = \"kept\" }\n").unwrap();
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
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
    let generate = fixed!("generated");
    assert!(matches!(
        ensure_noting(
            &path,
            &[mfa(generate)],
            "",
            no_env,
            &mut StartupNotes::without_config_file()
        ),
        Err(GeneratedSecretsError::File(
            ConfigFileError::NotARegularFile { .. }
        ))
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
        "# settings\n[auth]\n# the MFA key\nmfa_secret_key   =   \"generated-value\" # keep this note\nother = 1\n"
    );
    let again = ensure_noting(
        &path,
        &[mfa(fixed!("other-value"))],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(again.written(), [] as [&str; 0]);
}

/// Only the secrets without an environment override are generated and
/// written; the overridden one is neither generated nor persisted.
#[test]
fn an_override_skips_only_its_own_secret() {
    static JWT_CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = TestTempDir::new("generated-secrets-partial-env");
    let path = dir.join("config.toml");
    let jwt = || {
        JWT_CALLS.fetch_add(1, Ordering::SeqCst);
        "jwt-generated".to_string()
    };
    let generate = fixed!("mfa-generated");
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
        |key| key == ["auth", "jwt_secret"],
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(JWT_CALLS.load(Ordering::SeqCst), 0);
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
    let generate = fixed!("generated");
    let _report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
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
    let generate = fixed!("generated");
    let result = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    );
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    if privileged {
        return;
    }
    let error = result.unwrap_err();
    assert!(
        matches!(
            &error,
            GeneratedSecretsError::File(ConfigFileError::Io {
                operation: "open lock",
                ..
            })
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
    let generate = fixed!("quote\" backslash\\ hash# end");
    let _report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    let document = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert_eq!(
        document["auth"]["mfa_secret_key"].as_str(),
        Some("quote\" backslash\\ hash# end")
    );
}

/// An override in any spelling config-rs reads (here lowercase, with `.` for `__`) skips its
/// secret: through `EnvironmentKeys`, nothing is generated or written.
#[test]
fn an_override_in_any_spelling_config_rs_reads_skips_the_secret() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = TestTempDir::new("generated-secrets-env-spelling");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[auth]\n").unwrap();
    let generate = || {
        CALLS.fetch_add(1, Ordering::SeqCst);
        "generated".to_string()
    };
    let environment = crate::file::environment::EnvironmentKeys::from_names(
        "ASTER",
        ["aster__auth.mfa_secret_key"],
    );

    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        "",
        |key| environment.sets(key),
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();

    assert_eq!(report.written(), [] as [String; 0]);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[auth]\n");
    assert!(!dir.join("config.toml.lock").exists());
}
