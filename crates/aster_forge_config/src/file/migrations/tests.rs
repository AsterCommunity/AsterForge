#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::path::{Path, PathBuf};

use aster_forge_test::temp::TestTempDir;
use aster_forge_utils::time::ManualClock;
use chrono::{TimeZone as _, Utc};

use aster_forge_logging::{Level, StartupNotes};

use super::*;
use crate::file::environment::EnvironmentKeys;

/// [`migrate_config`] with its notes added to `notes`, as a test reads them.
fn migrate_noting(
    path: &Path,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
    clock: &dyn aster_forge_utils::time::TimeSource,
    notes: &mut StartupNotes,
) -> Result<(), ConfigMigrationError> {
    absorb(notes, migrate_config(path, plan, env_sets_key, clock)?);
    Ok(())
}

/// [`migrate_config_read_only`] with its notes added to `notes`, as a test reads them.
fn read_only_noting(
    path: &Path,
    plan: &ConfigMigrations<'_>,
    env_sets_key: impl Fn(&[&str]) -> bool,
    notes: &mut StartupNotes,
) -> Result<Option<String>, ConfigMigrationError> {
    let read = migrate_config_read_only(path, plan, env_sets_key)?;
    absorb(notes, read.notes);
    Ok(read.content)
}

/// Adds every note of `from` to `into`, at its level.
fn absorb(into: &mut StartupNotes, mut from: StartupNotes) {
    for (level, text) in from.take() {
        if level == Level::Warn {
            into.warn(text);
        } else {
            into.info(text);
        }
    }
}

const NO_NOTES: [(Level, String); 0] = [];

const BACKUP_SUFFIX: &str = ".bak-20261208T010203Z";

const NONE: [String; 0] = [];

fn clock() -> ManualClock {
    ManualClock::new(Utc.with_ymd_and_hms(2026, 12, 8, 1, 2, 3).unwrap())
}

fn no_env(_: &[&str]) -> bool {
    false
}

const RENAME: ConfigMigration = ConfigMigration::Rename {
    from: &["auth", "mfa_secret_key"],
    to: &["auth", "master_key"],
};

const REMOVE_TOPIC_REASON: &str = "the reload channel is derived from the namespace";

const REMOVE_TOPIC: ConfigMigration = ConfigMigration::Remove {
    key: &["config_sync", "topic"],
    reason: REMOVE_TOPIC_REASON,
};

fn plan(migrations: &[ConfigMigration]) -> ConfigMigrations<'_> {
    ConfigMigrations {
        env_prefix: "ASTER",
        migrations,
    }
}

fn config(directory: &TestTempDir, content: &str) -> PathBuf {
    let path = directory.join("config.toml");
    std::fs::write(&path, content).unwrap();
    path
}

fn migrate(path: &Path, migrations: &[ConfigMigration]) -> Result<Migrated, ConfigMigrationError> {
    run_migrations(path, &plan(migrations), no_env, &clock())
}

fn backups(directory: &TestTempDir) -> Vec<String> {
    let mut names = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".bak-"))
        .collect::<Vec<_>>();
    names.sort_unstable();
    names
}

/// A rename moves the value with the comment above it, saves the old file first, and is not
/// applied again.
#[test]
fn rename_moves_the_value_and_backs_up_the_file() {
    let directory = TestTempDir::new("config-migrations-rename");
    let before = "[server]\nport = 3000\n\n[auth]\n# Seals MFA secrets.\nmfa_secret_key = \"k\"\nother = 1\n";
    let path = config(&directory, before);

    let report = migrate(&path, &[RENAME]).unwrap();

    assert_eq!(
        report.applied,
        ["renamed auth.mfa_secret_key to auth.master_key"]
    );
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        after,
        "[server]\nport = 3000\n\n[auth]\nother = 1\n# Seals MFA secrets.\nmaster_key = \"k\"\n"
    );
    let backup = report.backup.unwrap();
    assert_eq!(
        backup,
        directory.join(format!("config.toml{BACKUP_SUFFIX}"))
    );
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), before);
    assert_private(&backup);

    let again = migrate(&path, &[RENAME]).unwrap();
    assert_eq!(again.applied, NONE);
    assert!(again.backup.is_none());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
}

/// Two migrations in the same second must not collide on the timestamped backup name; the
/// second gets a numbered suffix and both backups keep their own contents.
#[test]
fn same_second_backups_take_a_numbered_suffix() {
    let directory = TestTempDir::new("config-migrations-same-second-backup");
    let before = "[auth]\nmfa_secret_key = \"k\"\n\n[config_sync]\ntopic = \"t\"\n";
    let path = config(&directory, before);
    let first = migrate(&path, &[RENAME]).unwrap();
    let after_first = std::fs::read_to_string(&path).unwrap();
    let second = migrate(&path, &[REMOVE_TOPIC]).unwrap();

    let first_backup = first.backup.expect("first backup");
    let second_backup = second.backup.expect("second backup");
    assert_eq!(
        first_backup,
        directory.join(format!("config.toml{BACKUP_SUFFIX}"))
    );
    assert_eq!(
        second_backup,
        directory.join(format!("config.toml{BACKUP_SUFFIX}-1"))
    );
    assert_eq!(std::fs::read_to_string(&first_backup).unwrap(), before);
    assert_eq!(
        std::fs::read_to_string(&second_backup).unwrap(),
        after_first
    );
    assert_eq!(
        backups(&directory),
        [
            format!("config.toml{BACKUP_SUFFIX}"),
            format!("config.toml{BACKUP_SUFFIX}-1")
        ]
    );
}

/// Where the filesystem ignores modes, the backup would keep the old file (and its secrets)
/// readable by others: the migration is refused before the old content is copied, the backup is
/// removed, and the configuration is left as it was (#497).
#[cfg(unix)]
#[test]
fn a_backup_on_a_filesystem_that_ignores_modes_is_refused() {
    /// Reports mode `0755` for the backup, as a filesystem that ignores modes does.
    struct BackupModeIgnored;

    impl write::RewriteHooks for BackupModeIgnored {
        fn file_mode(&self, path: &Path, file: &std::fs::File) -> std::io::Result<u32> {
            assert_eq!(
                file.metadata()?.len(),
                0,
                "the mode is checked before writing"
            );
            if path.to_string_lossy().ends_with(BACKUP_SUFFIX) {
                return Ok(0o755);
            }
            NoHooks.file_mode(path, file)
        }
    }

    let directory = TestTempDir::new("config-migrations-backup-mode-ignored");
    let before = "[auth]\nmfa_secret_key = \"k\"\n";
    let path = config(&directory, before);
    let error = write::rewrite(
        &path,
        &Migrations(&plan(&[RENAME])),
        Some(&clock()),
        &mut BackupModeIgnored,
    )
    .err()
    .unwrap();
    let ConfigMigrationError::File(ConfigFileError::NotPrivate { path: named, mode }) = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(
        named,
        &directory.join(format!("config.toml{BACKUP_SUFFIX}"))
    );
    assert_eq!(*mode, 0o755);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert_eq!(backups(&directory), [] as [String; 0]);
}

/// A rename creates the new key's tables, and moves a whole table.
#[test]
fn rename_moves_tables_and_creates_the_target_table() {
    let directory = TestTempDir::new("config-migrations-rename-table");
    let path = config(&directory, "[old]\nvalue = 1\n");

    migrate(
        &path,
        &[ConfigMigration::Rename {
            from: &["old"],
            to: &["new", "nested"],
        }],
    )
    .unwrap();

    let document = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<DocumentMut>()
        .unwrap();
    assert_eq!(document["new"]["nested"]["value"].as_integer(), Some(1));
    assert!(document.get("old").is_none());
}

/// Both names set is refused and the file is left alone.
#[test]
fn rename_refuses_when_both_keys_are_set() {
    let directory = TestTempDir::new("config-migrations-conflict");
    let before = "[auth]\nmfa_secret_key = \"do-not-print-1\"\nmaster_key = \"do-not-print-2\"\n";
    let path = config(&directory, before);

    let error = migrate(&path, &[RENAME]).unwrap_err();

    assert!(
        matches!(&error, ConfigMigrationError::Conflict { from, to, .. }
            if from.to_string() == "auth.mfa_secret_key" && to.to_string() == "auth.master_key"),
        "{error:?}"
    );
    assert!(!error.to_string().contains("do-not-print"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert_eq!(backups(&directory), NONE);
}

/// A variable that sets an old key is refused with the fix, file or no file, in every spelling
/// config-rs reads.
#[test]
fn environment_variables_of_old_keys_are_refused_with_the_fix() {
    let directory = TestTempDir::new("config-migrations-env");
    let path = directory.join("config.toml");
    let refuse = |migration: ConfigMigration, variable: &str| {
        let environment = EnvironmentKeys::from_names("ASTER", [variable]);
        migrate_noting(
            &path,
            &plan(&[migration]),
            |key| environment.sets(key),
            &clock(),
            &mut StartupNotes::without_config_file(),
        )
        .unwrap_err()
    };

    for variable in [
        "ASTER__AUTH__MFA_SECRET_KEY",
        "ASTER__AUTH.MFA_SECRET_KEY",
        "aster__auth__mfa_secret_key",
    ] {
        assert_eq!(
            refuse(RENAME, variable).to_string(),
            "the environment sets auth.mfa_secret_key (ASTER__AUTH__MFA_SECRET_KEY, in any case \
             and with `.` or `__`), which is no longer read: it was renamed to auth.master_key; \
             set ASTER__AUTH__MASTER_KEY instead",
            "{variable}"
        );
    }

    let error = refuse(REMOVE_TOPIC, "Aster__Config_Sync__Topic");
    assert!(
        matches!(&error, ConfigMigrationError::Environment { key, name, fix }
            if key.to_string() == "config_sync.topic"
                && name == "ASTER__CONFIG_SYNC__TOPIC"
                && *fix == EnvironmentFix::Removed { reason: REMOVE_TOPIC_REASON }),
        "{error:?}"
    );

    let error = refuse(LEGACY_LOGGING_OUTPUTS, "aster__logging.file");
    assert!(
        matches!(&error, ConfigMigrationError::Environment { key, name, fix }
            if key.to_string() == "logging.file"
                && name == "ASTER__LOGGING__FILE"
                && *fix == EnvironmentFix::Replaced { replacement: "[[logging.outputs]]" }),
        "{error:?}"
    );

    // A variable below a renamed table sets it.
    let error = refuse(
        ConfigMigration::Rename {
            from: &["log"],
            to: &["logging"],
        },
        "ASTER__LOG__LEVEL",
    );
    assert!(
        matches!(&error, ConfigMigrationError::Environment { key, .. } if key.to_string() == "log"),
        "{error:?}"
    );

    // The new names are not refused.
    let environment = EnvironmentKeys::from_names(
        "ASTER",
        ["ASTER__AUTH__MASTER_KEY", "ASTER__LOGGING__LEVEL"],
    );
    migrate_noting(
        &path,
        &plan(&[RENAME, REMOVE_TOPIC, LEGACY_LOGGING_OUTPUTS]),
        |key| environment.sets(key),
        &clock(),
        &mut StartupNotes::without_config_file(),
    )
    .unwrap();
    assert!(!path.exists(), "nothing is written");
}

/// A removed key goes, with its reason in the report.
#[test]
fn remove_deletes_the_key() {
    let directory = TestTempDir::new("config-migrations-remove");
    let path = config(
        &directory,
        "[config_sync]\nbackend = \"redis\"\ntopic = \"aster.config_reload\"\n",
    );

    let report = migrate(&path, &[REMOVE_TOPIC]).unwrap();

    assert_eq!(
        report.applied,
        ["removed config_sync.topic (the reload channel is derived from the namespace)"]
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[config_sync]\nbackend = \"redis\"\n"
    );
}

/// A file without the old keys, or no file, is only read: no backup, no lock file.
#[test]
fn nothing_to_migrate_reads_only() {
    let directory = TestTempDir::new("config-migrations-none");
    let missing = directory.join("missing.toml");
    assert_eq!(
        migrate(&missing, &[RENAME, REMOVE_TOPIC]).unwrap().applied,
        NONE
    );
    assert!(!missing.exists());

    let content = "[auth]\nmaster_key = \"k\"\n\n[logging]\nlevel = \"info\"\n";
    let path = config(&directory, content);
    make_read_only(&path);
    let report = migrate(&path, &[RENAME, REMOVE_TOPIC, LEGACY_LOGGING_OUTPUTS]).unwrap();
    assert_eq!(report.applied, NONE);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    assert_eq!(backups(&directory), NONE);
    assert!(!directory.join("config.toml.lock").exists());
}

/// A read-only file that needs a migration is refused, not changed.
#[cfg(unix)]
#[test]
fn a_read_only_file_that_needs_a_migration_is_refused() {
    let directory = TestTempDir::new("config-migrations-read-only");
    let before = "[auth]\nmfa_secret_key = \"k\"\n";
    let path = config(&directory, before);
    make_read_only(&path);

    let error = migrate(&path, &[RENAME]).unwrap_err();

    assert!(
        matches!(
            error,
            ConfigMigrationError::File(ConfigFileError::ReadOnly { .. })
        ),
        "{error:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert_eq!(backups(&directory), NONE);
}

/// Migrations apply in order, each to the result of the ones before it: a renamed table is then
/// transformed.
#[test]
fn migrations_apply_in_order() {
    let directory = TestTempDir::new("config-migrations-order");
    let path = config(&directory, "[log]\nlevel = \"debug\"\nformat = \"json\"\n");

    let report = migrate(
        &path,
        &[
            ConfigMigration::Rename {
                from: &["log"],
                to: &["logging"],
            },
            LEGACY_LOGGING_OUTPUTS,
        ],
    )
    .unwrap();

    assert_eq!(
        report.applied,
        [
            "renamed log to logging",
            "replaced logging.format with [[logging.outputs]]"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[logging]\nlevel = \"debug\"\n\n[[logging.outputs]]\nkind = \"console\"\nformat = \"json\"\n"
    );
}

fn logging(old: &str) -> (TestTempDir, PathBuf, Result<Migrated, ConfigMigrationError>) {
    let directory = TestTempDir::new("config-migrations-logging");
    let path = config(&directory, old);
    let result = migrate(&path, &[LEGACY_LOGGING_OUTPUTS]);
    (directory, path, result)
}

fn migrated_logging(old: &str) -> String {
    let (_directory, path, result) = logging(old);
    result.unwrap();
    std::fs::read_to_string(&path).unwrap()
}

/// The section earlier releases generated (no file) becomes one console output.
#[test]
fn legacy_logging_without_a_file_becomes_a_console_output() {
    assert_eq!(
        migrated_logging(
            "[logging]\nlevel = \"info\"\nformat = \"text\"\nfile = \"\"\nenable_rotation = true\nmax_backups = 5\n"
        ),
        "[logging]\nlevel = \"info\"\n\n[[logging.outputs]]\nkind = \"console\"\nformat = \"text\"\n"
    );
}

/// A file becomes a file output: rotation and retention carried over, as the Drive docs map them.
#[test]
fn legacy_logging_with_a_file_becomes_a_file_output() {
    assert_eq!(
        migrated_logging(
            "[logging]\nlevel = \"info\"\nformat = \"json\"\nfile = \"/var/log/asterdrive.log\"\nenable_rotation = true\nmax_backups = 7\n"
        ),
        "[logging]\nlevel = \"info\"\n\n[[logging.outputs]]\nkind = \"file\"\npath = \"/var/log/asterdrive.log\"\nformat = \"json\"\nrotation = \"daily\"\nretention = 7\n"
    );
    assert_eq!(
        migrated_logging(
            "[logging]\nfile = \"logs/aster.log\"\nenable_rotation = false\nmax_backups = 7\n"
        ),
        "[logging]\n\n[[logging.outputs]]\nkind = \"file\"\npath = \"logs/aster.log\"\nformat = \"text\"\nrotation = \"never\"\n"
    );
}

/// An inline `[logging]` gets an inline output list.
#[test]
fn legacy_logging_in_an_inline_table() {
    let migrated = migrated_logging("logging = { level = \"warn\", format = \"json\" }\n");
    let document = migrated.parse::<DocumentMut>().unwrap();
    let outputs = document["logging"]["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 1);
    let output = outputs.get(0).unwrap().as_inline_table().unwrap();
    assert_eq!(
        output.get("kind").and_then(|kind| kind.as_str()),
        Some("console")
    );
    assert_eq!(
        output.get("format").and_then(|format| format.as_str()),
        Some("json")
    );
    assert_eq!(document["logging"]["level"].as_str(), Some("warn"));
    assert!(document["logging"].get("format").is_none());
}

/// What the new shape cannot carry is refused, naming the key and not the value; the file stays.
#[test]
fn legacy_logging_refusals_name_the_key() {
    for (old, key) in [
        ("[logging]\nformat = \"do-not-print\"\n", "logging.format"),
        ("[logging]\nfile = 7\n", "logging.file"),
        (
            "[logging]\nenable_rotation = \"yes\"\n",
            "logging.enable_rotation",
        ),
        (
            "[logging]\nfile = \"a.log\"\nmax_backups = 0\n",
            "logging.max_backups",
        ),
        (
            "[logging]\nformat = \"json\"\n\n[[logging.outputs]]\nkind = \"console\"\n",
            "logging.outputs",
        ),
    ] {
        let (directory, path, result) = logging(old);
        let error = result.unwrap_err();
        assert!(
            matches!(&error, ConfigMigrationError::Refused { key: refused, replacement, .. }
                if refused.to_string() == key && *replacement == "[[logging.outputs]]"),
            "{old}: {error:?}"
        );
        assert!(!error.to_string().contains("do-not-print"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
        assert_eq!(backups(&directory), NONE);
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a transform's signature: this one never refuses"
)]
fn leaves_its_key(_: &mut dyn TableLike) -> Result<(), TransformRefusal> {
    Ok(())
}

/// A transform that leaves its keys, or a migration without keys, is a declaration bug.
#[test]
fn wrong_declarations_are_refused() {
    let directory = TestTempDir::new("config-migrations-declaration");
    let path = config(&directory, "[section]\nold = 1\n");

    let error = migrate(
        &path,
        &[
            RENAME,
            ConfigMigration::Transform(SectionTransform {
                table: &["section"],
                keys: &["old"],
                replacement: "new",
                transform: leaves_its_key,
            }),
        ],
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            ConfigMigrationError::Declaration {
                index: 1,
                problem: DeclarationProblem::TransformLeftKey
            }
        ),
        "{error:?}"
    );

    for (migration, expected) in [
        (
            ConfigMigration::Rename {
                from: &[],
                to: &["a"],
            },
            DeclarationProblem::EmptyKeyPath,
        ),
        (
            ConfigMigration::Rename {
                from: &["a"],
                to: &["a"],
            },
            DeclarationProblem::SameKey,
        ),
        (
            ConfigMigration::Remove {
                key: &[],
                reason: "",
            },
            DeclarationProblem::EmptyKeyPath,
        ),
        (
            ConfigMigration::Transform(SectionTransform {
                table: &["section"],
                keys: &[],
                replacement: "new",
                transform: leaves_its_key,
            }),
            DeclarationProblem::NoKeys,
        ),
    ] {
        let error = migrate(&path, &[migration]).unwrap_err();
        assert!(
            matches!(error, ConfigMigrationError::Declaration { index: 0, problem } if problem == expected),
            "{error:?}"
        );
    }
    let error = migrate_noting(
        &path,
        &ConfigMigrations {
            env_prefix: "",
            migrations: &[RENAME],
        },
        no_env,
        &clock(),
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(error, ConfigMigrationError::EmptyEnvironmentPrefix),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[section]\nold = 1\n"
    );
}

/// The rename runs before generated secrets, so the existing key is moved, not generated anew.
/// The notes flow as a product's loader passes them (#613): the migration returns its notes,
/// generating secrets takes them, and its report hands back both steps' notes for
/// `Logging::init`.
#[cfg(feature = "generated-secrets")]
#[test]
fn a_renamed_secret_is_moved_before_secrets_are_generated() {
    use crate::file::generated_secrets::{GeneratedSecret, ensure_generated_secrets};

    let directory = TestTempDir::new("config-migrations-then-secrets");
    let path = config(&directory, "[auth]\nmfa_secret_key = \"kept\"\n");

    let notes = migrate_config(&path, &plan(&[RENAME]), no_env, &clock()).unwrap();
    let report = ensure_generated_secrets(
        &path,
        &[GeneratedSecret {
            table: &["auth"],
            key: "master_key",
            generate: || "generated".to_owned(),
        }],
        "",
        no_env,
        notes,
    )
    .unwrap();

    assert_eq!(report.written(), NONE);
    let (content, mut notes) = report.into_parts();
    assert!(content.contains("master_key = \"kept\""));
    let notes: Vec<_> = notes
        .take()
        .into_iter()
        .map(|(level, text)| (level, text.replace(&path.display().to_string(), "<file>")))
        .collect();
    assert_eq!(
        notes.iter().map(|(level, _)| *level).collect::<Vec<_>>(),
        [Level::Info, Level::Info],
        "{notes:?}"
    );
    assert!(notes[0].1.starts_with("migrated <file>: "), "{notes:?}");
    assert!(
        notes[1].1.starts_with("saved the previous <file> as "),
        "{notes:?}"
    );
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

fn make_read_only(path: &Path) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// The read-only entry point reads the file and migrates its content in memory: nothing is
/// written, locked or backed up, so a read-only file is fine.
#[test]
fn migrate_config_read_only_writes_nothing() {
    let directory = TestTempDir::new("config-migrations-read-only");
    let before = "[auth]\nmfa_secret_key = \"do-not-print\"\n";
    let path = config(&directory, before);
    make_read_only(&path);

    let mut notes = StartupNotes::without_config_file();
    let migrated = read_only_noting(&path, &plan(&[RENAME]), no_env, &mut notes)
        .unwrap()
        .unwrap();

    assert_eq!(migrated, "[auth]\nmaster_key = \"do-not-print\"\n");
    assert_eq!(
        notes.take(),
        [(
            Level::Info,
            format!(
                "{} has a key the next start migrates: renamed auth.mfa_secret_key to \
                 auth.master_key",
                path.display()
            )
        )]
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert_eq!(backups(&directory), NONE);
    assert!(!directory.join("config.toml.lock").exists());

    // Already migrated: the content as it is, byte for byte.
    let current = "[auth]\n# kept\nmaster_key = 1\n";
    let path = directory.join("current.toml");
    std::fs::write(&path, current).unwrap();
    let mut quiet = StartupNotes::without_config_file();
    let unchanged = read_only_noting(&path, &plan(&[RENAME]), no_env, &mut quiet)
        .unwrap()
        .unwrap();
    assert_eq!(quiet.take(), NO_NOTES);
    assert_eq!(unchanged, current);
}

/// A missing file needs no migration: nothing is created, not even its directory.
#[test]
fn migrate_config_creates_nothing_for_a_missing_file() {
    let directory = TestTempDir::new("config-migrations-missing");
    let report = migrate(&directory.join("data").join("config.toml"), &[RENAME]).unwrap();
    assert_eq!(report.applied, NONE);
    assert!(report.backup.is_none() && report.unsynced_directory.is_none());
    assert!(!directory.join("data").exists());
}

/// No file is `None`, for the product to decide; anything but a regular file and invalid TOML
/// are the typed file errors; the environment and declarations are refused first, file or no
/// file.
#[test]
fn migrate_config_read_only_reports_missing_files_and_refusals() {
    let directory = TestTempDir::new("config-migrations-read-only-errors");
    let missing = directory.join("absent.toml");
    assert!(
        read_only_noting(
            &missing,
            &plan(&[RENAME]),
            no_env,
            &mut StartupNotes::without_config_file()
        )
        .unwrap()
        .is_none()
    );

    let error = read_only_noting(
        directory.path(),
        &plan(&[RENAME]),
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            ConfigMigrationError::File(ConfigFileError::NotARegularFile { .. })
        ),
        "{error:?}"
    );

    let invalid = config(&directory, "[auth\nmfa_secret_key = \"do-not-print\"\n");
    let error = read_only_noting(
        &invalid,
        &plan(&[RENAME]),
        no_env,
        &mut StartupNotes::without_config_file(),
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            ConfigMigrationError::File(ConfigFileError::InvalidToml { .. })
        ),
        "{error:?}"
    );
    assert!(!error.to_string().contains("do-not-print"));

    let env_sets_old = |key: &[&str]| key == ["auth", "mfa_secret_key"];
    for path in [&missing, &invalid] {
        let error = read_only_noting(
            path,
            &plan(&[RENAME]),
            env_sets_old,
            &mut StartupNotes::without_config_file(),
        )
        .unwrap_err();
        assert!(
            matches!(error, ConfigMigrationError::Environment { .. }),
            "{error:?}"
        );
    }
}

/// The notes are the only channel: one per change and one for the backup, naming the file and
/// keys, never a value, and `migrate_config` logs nothing (it runs before logging exists).
#[test]
fn the_notes_tell_the_operator_and_nothing_is_logged() {
    let directory = TestTempDir::new("config-migrations-report");
    let path = config(
        &directory,
        "[auth]\nmfa_secret_key = \"do-not-print\"\n\n[config_sync]\ntopic = \"do-not-print\"\n",
    );
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    let run = |path: &Path, notes: &mut StartupNotes| {
        logs.capture(|| {
            migrate_noting(
                path,
                &plan(&[RENAME, REMOVE_TOPIC]),
                no_env,
                &clock(),
                notes,
            )
        })
        .unwrap();
    };

    let mut notes = StartupNotes::without_config_file();
    run(&path, &mut notes);
    let file = path.display();
    let backup = directory.join(format!("config.toml{BACKUP_SUFFIX}"));
    assert_eq!(
        notes.take(),
        [
            (
                Level::Info,
                format!("migrated {file}: renamed auth.mfa_secret_key to auth.master_key")
            ),
            (
                Level::Info,
                format!("migrated {file}: removed config_sync.topic ({REMOVE_TOPIC_REASON})")
            ),
            (
                Level::Info,
                format!("saved the previous {file} as {}", backup.display())
            ),
        ]
    );
    assert!(!format!("{notes:?}").contains("do-not-print"));

    let mut again = StartupNotes::without_config_file();
    run(&path, &mut again);
    assert_eq!(again.take(), NO_NOTES);
    // A missing file needs nothing and says nothing.
    let mut absent = StartupNotes::without_config_file();
    run(&directory.join("absent.toml"), &mut absent);
    assert_eq!(absent.take(), NO_NOTES);
    assert_eq!(logs.text(), "");
}
