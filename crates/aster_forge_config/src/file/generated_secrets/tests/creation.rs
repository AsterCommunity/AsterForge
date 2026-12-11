//! Creating a missing file from the product's template.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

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
    let generate = fixed!("generated-value");
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        TEMPLATE,
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert!(report.created());
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        on_disk,
        format!("{TEMPLATE}mfa_secret_key = \"generated-value\"\n")
    );
    assert_eq!(report.content, on_disk);
    assert_private(&path);
    assert_eq!(
        file_names(path.parent().unwrap()),
        ["config.toml", "config.toml.lock"]
    );

    let mut notes = StartupNotes::without_config_file();
    let again = ensure_noting(&path, &[mfa(generate)], TEMPLATE, no_env, &mut notes).unwrap();
    assert!(!again.created());
    assert_eq!(notes.take(), NO_NOTES);
}

/// The file is created although there is no secret to write, and the overridden secret is neither
/// generated nor written.
#[test]
fn the_file_is_created_when_the_environment_supplies_every_secret() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = TestTempDir::new("generated-secrets-create-env");
    let path = dir.join("config.toml");
    let generate = || {
        CALLS.fetch_add(1, Ordering::SeqCst);
        "generated".to_string()
    };
    let mut notes = StartupNotes::without_config_file();
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        TEMPLATE,
        |key| key == ENV,
        &mut notes,
    )
    .unwrap();
    assert!(report.created());
    assert_eq!(report.written(), [] as [&str; 0]);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    assert_eq!(
        notes.take(),
        [(
            Level::Info,
            format!("created {} with the default configuration", path.display())
        )]
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);
    assert_private(&path);
}

/// None of its keys reach a file that exists; an empty file exists.
#[test]
fn an_existing_file_takes_nothing_from_the_template() {
    let dir = TestTempDir::new("generated-secrets-create-existing");
    let path = dir.join("config.toml");
    let generate = fixed!("v");
    for existing in ["", "[server]\n"] {
        std::fs::write(&path, existing).unwrap();
        let report = ensure_noting(
            &path,
            &[mfa(generate)],
            TEMPLATE,
            no_env,
            &mut StartupNotes::without_config_file(),
        )
        .unwrap();
        assert!(!report.created());
        let document = report.content.parse::<DocumentMut>().unwrap();
        assert!(document["auth"].get("issuer").is_none());
        assert!(report.content.starts_with(existing));
        assert!(!report.content.contains("port"));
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
        .map(|_| {
            let (path, meeting) = (Arc::clone(&path), Arc::clone(&meeting));
            std::thread::spawn(move || {
                let mut arrival = meeting.arrival();
                // A different value in each thread, from a closure that captures nothing.
                let generate = || format!("value-from-{:?}", std::thread::current().id());
                ensure_noting_with_hooks(
                    &path,
                    &[mfa(generate)],
                    TEMPLATE,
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
    let reports = join_reporting_the_first_failure(starts);
    assert_eq!(reports.iter().filter(|report| report.created()).count(), 1);
    let on_disk = std::fs::read_to_string(&*path).unwrap();
    assert!(on_disk.starts_with(TEMPLATE));
    for report in &reports {
        assert_eq!(report.content, on_disk);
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
    let generate = fixed!("generated");
    let create = |template: &str, overridden: bool| {
        ensure_noting(
            &path,
            &[mfa(generate)],
            template,
            |_| overridden,
            &mut StartupNotes::without_config_file(),
        )
        .unwrap_err()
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
    let generate = fixed!("generated");
    let template = "[auth]\n# the MFA key\nmfa_secret_key = \"\"\nother = 1\n";
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        template,
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(
        report.content,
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
    let generate = fixed!("generated");
    let error = ensure_noting(
        &path,
        &[mfa(generate)],
        TEMPLATE,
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
    assert!(!dir.join("absent.toml").exists());
    assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
}

/// A new directory that may not survive a crash fails the start before a secret is generated.
#[test]
fn a_failed_sync_of_a_new_directory_is_an_error() {
    let dir = TestTempDir::new("generated-secrets-create-sync");
    let path = dir.join("data").join("config.toml");
    let generate = fixed!("generated");
    let error = ensure_noting_with_hooks(
        &path,
        &[mfa(generate)],
        TEMPLATE,
        no_env,
        &mut StartupNotes::without_config_file(),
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
    let generate = fixed!("generated");
    for existing in ["[server]\n", "[auth]\nmfa_secret_key = \"present\"\n"] {
        std::fs::write(&path, existing).unwrap();
        for template in [
            "not toml [",
            "[auth]\nmfa_secret_key = \"x\"\n",
            "auth = 1\n",
        ] {
            let error = ensure_noting(
                &path,
                &[mfa(generate)],
                template,
                no_env,
                &mut StartupNotes::without_config_file(),
            )
            .unwrap_err();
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
        let generate = fixed!("generated-value");
        let report = ensure_noting_with_hooks(
            &path,
            &[mfa(generate)],
            TEMPLATE,
            no_env,
            &mut StartupNotes::without_config_file(),
            &mut Pauses {
                before_publish: Some(Box::new(|| std::fs::write(&path, operator).unwrap())),
                ..Pauses::default()
            },
        )
        .unwrap();
        assert!(!report.created(), "{name}");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(report.content, on_disk);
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
/// many FUSE mounts), the file is not created, and the error tells the operator what to do (#497).
#[test]
fn without_a_link_a_new_file_is_refused_with_what_to_do() {
    let dir = TestTempDir::new("generated-secrets-create-no-link");
    let path = dir.join("config.toml");
    let generate = fixed!("generated-value");
    let error = ensure_noting_with_hooks(
        &path,
        &[mfa(generate)],
        TEMPLATE,
        no_env,
        &mut StartupNotes::without_config_file(),
        &mut Pauses {
            before_publish: Some(Box::new(|| remove_temporary_files(dir.path()))),
            ..Pauses::default()
        },
    )
    .unwrap_err();
    let GeneratedSecretsError::File(ConfigFileError::HardLinksUnsupported { path: named, .. }) =
        &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(named, &path);
    let text = error.to_string();
    assert!(
        text.contains("create it from the product's default configuration"),
        "{text}"
    );
    assert!(text.contains("supports hard links"), "{text}");
    assert!(std::error::Error::source(&error).is_some());
    assert!(!text.contains("generated-value"), "{text}");
    assert_eq!(file_names(dir.path()), ["config.toml.lock"]);
}

/// Temporary files an interrupted writer left are removed by the next write, so a file that a
/// crash between linking and unlinking left with a second name is writable again. Only names
/// `<file>.tmp-<pid>-<uuid>` are removed.
#[test]
fn an_interrupted_writers_temporary_files_are_removed_before_writing() {
    let dir = TestTempDir::new("generated-secrets-leftovers");
    let path = dir.join("config.toml");
    std::fs::write(&path, "[server]\n").unwrap();
    let uuid = "0f8fad5b-d9cb-469f-a165-70867728950e";
    std::fs::hard_link(&path, dir.join(format!("config.toml.tmp-1-{uuid}"))).unwrap();
    std::fs::write(dir.join(format!("config.toml.tmp-22-{uuid}")), "secret").unwrap();
    // Not Forge's names: an operator's files are kept.
    for kept in [
        format!("other.toml.tmp-3-{uuid}"),
        "config.toml.tmp-edit".to_owned(),
        format!("config.toml.tmp--{uuid}"),
        format!("config.toml.tmp-4-{uuid}x"),
    ] {
        std::fs::write(dir.join(kept), "").unwrap();
    }
    let generate = fixed!("generated-value");
    let report = ensure_noting(
        &path,
        &[mfa(generate)],
        TEMPLATE,
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert_eq!(report.written(), ["auth.mfa_secret_key"]);
    assert_eq!(
        file_names(dir.path()),
        [
            "config.toml",
            "config.toml.lock",
            "config.toml.tmp--0f8fad5b-d9cb-469f-a165-70867728950e",
            "config.toml.tmp-4-0f8fad5b-d9cb-469f-a165-70867728950ex",
            "config.toml.tmp-edit",
            "other.toml.tmp-3-0f8fad5b-d9cb-469f-a165-70867728950e",
        ]
    );
}
