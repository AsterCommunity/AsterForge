//! Creating a missing file from the product's template.

use super::*;

const TEMPLATE: &str = "# Product configuration\n[server]\nport = 8080 # the port\n\n[auth]\n# signs sessions\nissuer = \"product\"\n";

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The file is the template, comments included, plus the secrets; the directories both products
/// keep it in are created.
#[test]
fn a_missing_file_is_created_from_the_template_with_its_directories() {
    let dir = TestTempDir::new("generated-secrets-create");
    let path = dir.join("instance").join("data").join("config.toml");
    let generate = fixed("generated-value");
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap();
    assert!(report.created());
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(report.file_access(), None);
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        on_disk,
        format!("{TEMPLATE}mfa_secret_key = \"generated-value\"\n")
    );
    assert_eq!(report.content(), on_disk);
    assert_private(&path);
    assert_eq!(
        file_names(path.parent().unwrap()),
        ["config.toml", "config.toml.lock"]
    );

    let again = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap();
    assert!(!again.created());
    assert!(again.is_empty());
}

/// The file is created although there is no secret to write, and the overridden secret is neither
/// generated nor written.
#[test]
fn the_file_is_created_when_the_environment_supplies_every_secret() {
    let dir = TestTempDir::new("generated-secrets-create-env");
    let path = dir.join("config.toml");
    let calls = AtomicUsize::new(0);
    let generate = || {
        calls.fetch_add(1, Ordering::SeqCst);
        "generated".to_string()
    };
    let report =
        ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, |key| key == ENV).unwrap();
    assert!(report.created());
    assert!(!report.is_empty());
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        report.to_string(),
        format!("created {} with the default configuration", path.display())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);
    assert_private(&path);
}

/// None of its keys reach a file that exists; an empty file exists.
#[test]
fn an_existing_file_takes_nothing_from_the_template() {
    let dir = TestTempDir::new("generated-secrets-create-existing");
    let path = dir.join("config.toml");
    let generate = fixed("v");
    for existing in ["", "[server]\n"] {
        std::fs::write(&path, existing).unwrap();
        let report = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap();
        assert!(!report.created());
        let document = report.content().parse::<DocumentMut>().unwrap();
        assert!(document["auth"].get("issuer").is_none());
        assert!(report.content().starts_with(existing));
        assert!(!report.content().contains("port"));
    }
}

/// Every start finds no file and no directory before any of them continues: one creates the file,
/// and all of them load it.
#[test]
fn concurrent_first_starts_use_one_file_and_one_secret() {
    let dir = TestTempDir::new("generated-secrets-create-race");
    let path = Arc::new(dir.join("data").join("config.toml"));
    let meeting = Arc::new(Rendezvous::new(8));
    let starts: Vec<_> = (0..8)
        .map(|index| {
            let (path, meeting) = (Arc::clone(&path), Arc::clone(&meeting));
            std::thread::spawn(move || {
                let mut arrival = meeting.arrival();
                let generate = move || format!("value-from-{index}");
                ensure_with_pauses(
                    &path,
                    &[mfa(&generate)],
                    TEMPLATE,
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
    let reports = join_reporting_the_first_failure(starts);
    assert_eq!(reports.iter().filter(|report| report.created()).count(), 1);
    let on_disk = std::fs::read_to_string(&*path).unwrap();
    assert!(on_disk.starts_with(TEMPLATE));
    for report in &reports {
        assert_eq!(report.content(), on_disk);
        assert_eq!(report.created(), !report.written().is_empty());
    }
    assert_eq!(
        file_names(path.parent().unwrap()),
        ["config.toml", "config.toml.lock"]
    );
}

/// An unusable template is refused before anything is created, also for a secret the environment
/// supplies, and the error holds no value.
#[test]
fn an_unusable_template_is_refused_and_nothing_is_created() {
    let dir = TestTempDir::new("generated-secrets-create-template");
    let path = dir.join("data").join("config.toml");
    let generate = fixed("generated");
    let create = |template: &str, overridden: bool| {
        ensure_generated_secrets(&path, &[mfa(&generate)], template, |_| overridden).unwrap_err()
    };

    let invalid = create("key = \"do-not-print\"\n[auth\n", false);
    assert!(
        matches!(
            invalid,
            GeneratedSecretsError::Template(TemplateError::InvalidToml { span: Some(_) })
        ),
        "{invalid:?}"
    );
    assert!(!format!("{invalid}{invalid:?}").contains("do-not-print"));

    // The template's own path is named, not the configuration file, which does not exist.
    let not_a_table = create("auth = \"do-not-print\"\n", false);
    assert!(
        matches!(&not_a_table, GeneratedSecretsError::Template(TemplateError::NotATable { name }) if name == "auth"),
        "{not_a_table:?}"
    );
    assert!(!format!("{not_a_table}{not_a_table:?}").contains("do-not-print"));
    // What is wrong is the error's own text: products print only `{error}`.
    assert_eq!(
        not_a_table.to_string(),
        "`auth` in the template must be a table"
    );

    for overridden in [false, true] {
        let error = create("[auth]\nmfa_secret_key = \"do-not-print\"\n", overridden);
        assert!(
            matches!(&error, GeneratedSecretsError::Template(TemplateError::SetsSecret { key }) if key == "auth.mfa_secret_key"),
            "{error:?}"
        );
        assert!(!format!("{error}{error:?}").contains("do-not-print"));
    }
    assert!(!dir.join("data").exists());
}

/// A template may show an empty secret: it is generated in place, under its comment.
#[test]
fn an_empty_secret_in_the_template_is_generated_in_place() {
    let dir = TestTempDir::new("generated-secrets-create-empty");
    let path = dir.join("config.toml");
    let generate = fixed("generated");
    let template = "[auth]\n# the MFA key\nmfa_secret_key = \"\"\nother = 1\n";
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], template, no_env).unwrap();
    assert_eq!(
        report.content(),
        "[auth]\n# the MFA key\nmfa_secret_key = \"generated\"\nother = 1\n"
    );
}

/// A symlink to nothing is no missing file: creating one would replace the link.
#[cfg(unix)]
#[test]
fn a_dangling_symlink_is_refused() {
    let dir = TestTempDir::new("generated-secrets-create-dangling");
    let path = dir.join("config.toml");
    std::os::unix::fs::symlink(dir.join("absent.toml"), &path).unwrap();
    let generate = fixed("generated");
    let error = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap_err();
    assert!(
        matches!(
            error,
            GeneratedSecretsError::File(ConfigFileError::NotARegularFile { .. })
        ),
        "{error:?}"
    );
    assert!(!dir.join("absent.toml").exists());
    assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
}

/// A new directory that may not survive a crash fails the start before a secret is generated.
#[test]
fn a_failed_sync_of_a_new_directory_is_an_error() {
    let dir = TestTempDir::new("generated-secrets-create-sync");
    let path = dir.join("data").join("config.toml");
    let generate = fixed("generated");
    let error = ensure_with_pauses(
        &path,
        &[mfa(&generate)],
        TEMPLATE,
        no_env,
        &mut Pauses {
            fail_directory_sync: true,
            ..Pauses::default()
        },
    )
    .unwrap_err();
    let GeneratedSecretsError::File(ConfigFileError::Io {
        operation: "sync directory",
        path: directory,
        ..
    }) = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(directory, dir.path());
    assert!(!path.exists());
}

/// A broken template fails every start, not only a fresh install, and the existing file is left
/// as it is.
#[test]
fn an_unusable_template_is_refused_when_the_file_exists_too() {
    let dir = TestTempDir::new("generated-secrets-template-every-start");
    let path = dir.join("config.toml");
    let generate = fixed("generated");
    for existing in ["[server]\n", "[auth]\nmfa_secret_key = \"present\"\n"] {
        std::fs::write(&path, existing).unwrap();
        for template in [
            "not toml [",
            "[auth]\nmfa_secret_key = \"x\"\n",
            "auth = 1\n",
        ] {
            let error =
                ensure_generated_secrets(&path, &[mfa(&generate)], template, no_env).unwrap_err();
            assert!(
                matches!(error, GeneratedSecretsError::Template(_)),
                "{error:?}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        }
    }
    assert_eq!(
        file_names(dir.path()),
        ["config.toml"],
        "no lock file either"
    );
}

/// A file something outside Forge creates while a start publishes a new one (a deployment script,
/// an older binary) is never replaced: the start uses it and adds only the missing secrets.
#[test]
fn a_file_created_outside_the_lock_while_publishing_is_kept() {
    let dir = TestTempDir::new("generated-secrets-create-outside");
    for (name, operator, generated) in [
        (
            "complete.toml",
            "[auth]\nmfa_secret_key = \"operator\"\n",
            false,
        ),
        ("partial.toml", "[server]\nport = 1\n", true),
    ] {
        let path = dir.join(name);
        let generate = fixed("generated-value");
        let report = ensure_with_pauses(
            &path,
            &[mfa(&generate)],
            TEMPLATE,
            no_env,
            &mut Pauses {
                before_publish: Some(Box::new(|| std::fs::write(&path, operator).unwrap())),
                ..Pauses::default()
            },
        )
        .unwrap();
        assert!(!report.created(), "{name}");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(report.content(), on_disk);
        assert!(on_disk.starts_with(operator), "{name}: {on_disk}");
        assert!(!on_disk.contains("Product configuration"), "{name}");
        assert_eq!(!report.written().is_empty(), generated, "{name}");
        assert_eq!(
            on_disk.contains("generated-value"),
            generated,
            "{name}: {on_disk}"
        );
    }
    let leftovers: Vec<_> = file_names(dir.path())
        .into_iter()
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Removes the start's temporary file before it is linked into place, so the link fails the way
/// it does where the filesystem has no hard links.
fn remove_temporary_files(dir: &Path) {
    for name in file_names(dir) {
        if name.contains(".tmp-") {
            std::fs::remove_file(dir.join(name)).unwrap();
        }
    }
}

/// Where the link fails for another reason than an existing file (no hard links on FAT, SMB and
/// many FUSE mounts), the file is created in place: complete, private, and no marker is left.
#[test]
fn without_a_link_the_file_is_created_in_place() {
    let dir = TestTempDir::new("generated-secrets-create-no-link");
    let path = dir.join("config.toml");
    let generate = fixed("generated-value");
    let report = ensure_with_pauses(
        &path,
        &[mfa(&generate)],
        TEMPLATE,
        no_env,
        &mut Pauses {
            before_publish: Some(Box::new(|| remove_temporary_files(dir.path()))),
            ..Pauses::default()
        },
    )
    .unwrap();
    assert!(report.created());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{TEMPLATE}mfa_secret_key = \"generated-value\"\n")
    );
    assert_private(&path);
    assert_eq!(file_names(dir.path()), ["config.toml", "config.toml.lock"]);
    assert!(
        ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env)
            .unwrap()
            .is_empty()
    );
}

/// A creation marker next to the file means a start was interrupted while creating it in place:
/// every start refuses, naming the file and the marker, even when what is there parses and holds
/// every secret, until the operator deletes one of them.
#[test]
fn an_interrupted_creation_is_refused_until_the_operator_decides() {
    let dir = TestTempDir::new("generated-secrets-create-interrupted");
    let path = dir.join("config.toml");
    let marker = dir.join("config.toml.creating");
    let generate = fixed("generated-value");
    for partial in ["[server]\nport =", "[auth]\nmfa_secret_key = \"present\"\n"] {
        std::fs::write(&path, partial).unwrap();
        std::fs::write(&marker, "").unwrap();
        let error =
            ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap_err();
        let GeneratedSecretsError::File(ConfigFileError::Incomplete {
            path: named,
            marker: named_marker,
        }) = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!((named, named_marker), (&path, &marker));
        assert!(
            error
                .to_string()
                .contains("delete it if it was never edited"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), partial);
    }

    // The operator deleted the marker: the file is used.
    std::fs::remove_file(&marker).unwrap();
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap();
    assert!(report.content().contains("present"));

    // The operator deleted the file: it is created again, and the marker is removed.
    std::fs::write(&marker, "").unwrap();
    std::fs::remove_file(&path).unwrap();
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap();
    assert!(report.created());
    assert!(!marker.exists());
}

/// Temporary files an interrupted writer left are removed by the next write, so a file that a
/// crash between linking and unlinking left with a second name is writable again. Only this
/// file's temporary names are removed.
#[test]
fn an_interrupted_writers_temporary_files_are_removed_before_writing() {
    let dir = TestTempDir::new("generated-secrets-leftovers");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[server]\n").unwrap();
    std::fs::hard_link(&path, dir.join("config.toml.tmp-1-linked")).unwrap();
    std::fs::write(dir.join("config.toml.tmp-2-stale"), "secret").unwrap();
    std::fs::write(dir.join("other.toml.tmp-3-kept"), "").unwrap();
    let generate = fixed("generated-value");
    let report = ensure_generated_secrets(&path, &[mfa(&generate)], TEMPLATE, no_env).unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(
        file_names(dir.path()),
        ["config.toml", "config.toml.lock", "other.toml.tmp-3-kept"]
    );
}
