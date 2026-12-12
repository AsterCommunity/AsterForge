//! Keeping an existing file that holds secrets private to the service user (Unix).
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

use super::*;
use crate::file::generated_secrets::file_access::{FileAccess, OpenReason};
use crate::file::write::read_config;

const WITH_SECRET: &str = "[auth]\nmfa_secret_key = \"do-not-print\"\n";

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn write(path: &Path, content: &str, mode: u32) {
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// The notes of one start that has nothing to generate.
fn ensure(path: &Path) -> Vec<(Level, String)> {
    let mut notes = StartupNotes::without_config_file();
    let _report = ensure_noting(
        path,
        &[mfa(fixed!("must-not-generate"))],
        "",
        no_env,
        &mut notes,
    )
    .unwrap();
    notes.take()
}

fn tightened(path: &Path, before: u32, after: u32) -> (Level, String) {
    (
        Level::Info,
        format!(
            "changed the mode of {} from {before:04o} to {after:04o}, because it holds secrets",
            path.display()
        ),
    )
}

/// Only the group's and other users' permissions go; the owner's stay as they were.
#[test]
fn an_open_file_is_tightened_once() {
    let dir = TestTempDir::new("generated-secrets-access");
    for (before, after) in [
        (0o644, 0o600),
        (0o666, 0o600),
        (0o640, 0o600),
        (0o604, 0o600),
        (0o601, 0o600),
        (0o440, 0o400),
        (0o755, 0o700),
    ] {
        let path = dir.join(format!("{before:o}.toml"));
        write(&path, WITH_SECRET, before);
        let logs = aster_forge_logging::test_support::CapturedLogs::new();
        let notes = logs.capture(|| ensure(&path));
        assert_eq!(notes, [tightened(&path, before, after)]);
        assert_eq!(logs.text(), "", "the notes are the only channel");
        assert_eq!(mode(&path), after);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WITH_SECRET);

        assert_eq!(ensure(&path), NO_NOTES);
    }
}

#[test]
fn a_private_file_is_untouched() {
    let dir = TestTempDir::new("generated-secrets-access-private");
    for private in [0o600, 0o400] {
        let path = dir.join(format!("{private:o}.toml"));
        write(&path, WITH_SECRET, private);
        let changed = std::fs::metadata(&path).unwrap();
        assert_eq!(ensure(&path), NO_NOTES);
        assert_eq!(mode(&path), private);
        let now = std::fs::metadata(&path).unwrap();
        assert_eq!(
            (now.ctime(), now.ctime_nsec()),
            (changed.ctime(), changed.ctime_nsec())
        );
    }
}

/// A secret in the file is exposed even when the environment overrides it; a file without one is
/// the operator's business.
#[test]
fn only_a_file_that_holds_a_secret_is_tightened() {
    let dir = TestTempDir::new("generated-secrets-access-holds");
    let path = dir.join("config.toml");
    let generate = fixed!("must-not-generate");
    for (content, expected) in [
        (WITH_SECRET, 0o600),
        ("auth.mfa_secret_key = \"dotted\"\n", 0o600),
        ("[auth]\nmfa_secret_key = \"\"\n", 0o644),
        ("[auth]\n", 0o644),
        ("auth = 1\n", 0o644),
        ("", 0o644),
    ] {
        write(&path, content, 0o644);
        let mut notes = StartupNotes::without_config_file();
        let _report =
            ensure_noting(&path, &[mfa(generate)], "", |key| key == ENV, &mut notes).unwrap();
        assert_eq!(notes.take().len(), usize::from(expected == 0o600));
        assert_eq!(mode(&path), expected, "{content}");
    }
}

/// A symlink counts as the file it leads to, and stays a symlink.
#[test]
fn an_owned_file_behind_a_symlink_is_tightened() {
    let dir = TestTempDir::new("generated-secrets-access-symlink");
    let target = dir.join("mounted.toml");
    write(&target, WITH_SECRET, 0o644);
    let link = dir.join("config.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(ensure(&link), [tightened(&link, 0o644, 0o600)]);
    assert_eq!(mode(&target), 0o600);
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
}

/// Another user's file is left alone, also by a process that could change it: here the file is
/// the test user's, so a change would succeed.
#[test]
fn another_users_file_is_left_alone_and_warned_about() {
    let dir = TestTempDir::new("generated-secrets-access-owner");
    let target = dir.join("mounted.toml");
    write(&target, WITH_SECRET, 0o440);
    let link = dir.join("config.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let other_user = std::fs::metadata(&target).unwrap().uid() + 1;
    for path in [&target, &link] {
        let opened = read_config(path).unwrap().unwrap().opened;
        let access = super::super::file_access::restrict(&opened, other_user).unwrap();
        assert_eq!(
            access,
            FileAccess::Open {
                mode: 0o440,
                reason: OpenReason::OtherOwner
            }
        );
        let mut notes = StartupNotes::without_config_file();
        access.note(path, &mut notes);
        let notes = notes.take();
        assert_one_warning(&notes, "0440");
        let notice = &notes[0].1;
        assert!(
            notice.starts_with(&format!(
                "{} holds secrets, but its mode 0440 ",
                path.display()
            )),
            "{notice}"
        );
        assert!(notice.contains("(another user owns it)"), "{notice}");
        assert_eq!(mode(&target), 0o440);
    }
}

/// The path may name another file by the time the mode is changed: only the file that was read
/// is.
#[test]
fn the_file_that_was_read_is_changed_not_the_path() {
    let dir = TestTempDir::new("generated-secrets-access-handle");
    let path = dir.join("config.toml");
    write(&path, WITH_SECRET, 0o644);
    let opened = read_config(&path).unwrap().unwrap().opened;
    let read = dir.join("read.toml");
    std::fs::rename(&path, &read).unwrap();
    write(&path, "", 0o644);
    let owner = opened.file.metadata().unwrap().uid();
    super::super::file_access::restrict(&opened, owner).unwrap();
    assert_eq!(mode(&read), 0o600);
    assert_eq!(mode(&path), 0o644);
}

/// A start that cannot change the mode of its own file goes on, with one warning. procfs refuses
/// every mode change, and the process's name, which it can set, holds the configuration.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_change_is_one_warning_and_the_start_goes_on() {
    let path = Path::new("/proc/self/comm");
    std::fs::write(path, "a.k='secret'").unwrap();
    let generate = fixed!("must-not-generate");
    let secret = GeneratedSecret {
        table: &["a"],
        key: "k",
        generate,
    };
    let mut notes = StartupNotes::without_config_file();
    let report = ensure_noting(path, &[secret], "", no_env, &mut notes).unwrap();
    assert_eq!(report.content, "a.k='secret'\n");
    let notes = notes.take();
    assert_one_warning(&notes, "0644");
    assert!(
        notes[0].1.contains("(changing its mode failed: "),
        "{notes:?}"
    );
}

/// The same with macOS's immutable flag.
#[cfg(target_os = "macos")]
#[test]
fn a_refused_change_is_one_warning_and_the_start_goes_on() {
    let dir = TestTempDir::new("generated-secrets-access-refused");
    let path = dir.join("config.toml");
    write(&path, "[auth]\nmfa_secret_key = \"secret\"\n", 0o644);
    let immutable = |flag: &str| {
        let status = std::process::Command::new("chflags")
            .arg(flag)
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
    };
    immutable("uchg");
    let notes = std::panic::catch_unwind(|| ensure(&path));
    immutable("nouchg");
    let notes = notes.unwrap();
    assert_one_warning(&notes, "0644");
    assert!(
        notes[0].1.contains("(changing its mode failed: "),
        "{notes:?}"
    );
}

/// Exactly one note, at WARN; never a value.
fn assert_one_warning(notes: &[(Level, String)], mode: &str) {
    assert_eq!(notes.len(), 1, "{notes:?}");
    let (level, text) = &notes[0];
    assert_eq!(*level, Level::Warn);
    assert!(text.contains(&format!("mode {mode}")), "{text}");
    assert!(text.contains("mode 0600 or 0400"), "{text}");
    assert!(!text.contains("secret'"), "{text}");
    assert!(!text.contains("secret\""), "{text}");
}

/// The mode is read again right before it is changed: an operator's `chmod` after the file was
/// read is never widened (0400 is not turned into 0600), only tightened further.
#[test]
fn a_mode_changed_after_reading_is_never_widened() {
    let dir = TestTempDir::new("generated-secrets-access-reread");
    let path = dir.join("config.toml");
    let restrict = super::super::file_access::restrict;
    for (changed_to, expected) in [
        (0o400, None),
        (
            0o444,
            Some(FileAccess::Tightened {
                before: 0o444,
                after: 0o400,
            }),
        ),
    ] {
        write(&path, WITH_SECRET, 0o644);
        let opened = read_config(&path).unwrap().unwrap().opened;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(changed_to)).unwrap();
        let owner = opened.file.metadata().unwrap().uid();
        assert_eq!(restrict(&opened, owner), expected);
        assert_eq!(mode(&path), 0o400);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// The file is changed, not a name: every hard link to it is private afterwards.
#[test]
fn a_hard_linked_file_is_tightened_under_every_name() {
    let dir = TestTempDir::new("generated-secrets-access-hardlink");
    let path = dir.join("config.toml");
    write(&path, WITH_SECRET, 0o644);
    let other = dir.join("other-name.toml");
    std::fs::hard_link(&path, &other).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().nlink(), 2);
    assert_eq!(ensure(&path), [tightened(&path, 0o644, 0o600)]);
    assert_eq!(mode(&other), 0o600);
}
