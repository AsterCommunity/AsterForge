use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let starts: Vec<_> = (0..8)
        .map(|index| {
            let (path, barrier) = (Arc::clone(&path), Arc::clone(&barrier));
            std::thread::spawn(move || {
                let generate = move || format!("value-from-{index}");
                barrier.wait();
                ensure_generated_secrets(&path, &[mfa(&generate)], no_env).unwrap()
            })
        })
        .collect();
    let reports: Vec<_> = starts
        .into_iter()
        .map(|start| start.join().unwrap())
        .collect();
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
    assert!(matches!(error, GeneratedSecretsError::InvalidToml { .. }));
    assert!(!error.to_string().contains("do-not-print"));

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
fn links_are_refused_instead_of_being_detached() {
    let dir = TestTempDir::new("generated-secrets-links");
    let target = dir.join("real.toml");
    std::fs::write(&target, "[auth]\n").unwrap();
    let generate = fixed("generated");

    let symlink = dir.join("symlink.toml");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let hard_link = dir.join("hardlink.toml");
    std::fs::hard_link(&target, &hard_link).unwrap();
    for path in [&symlink, &hard_link] {
        let error = ensure_generated_secrets(path, &[mfa(&generate)], no_env).unwrap_err();
        assert!(
            matches!(error, GeneratedSecretsError::NotARegularFile { .. }),
            "{error:?}"
        );
    }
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
