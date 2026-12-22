//! The rotating file: names identical to tracing-appender's, rotation at boundaries, a failed open
//! that keeps the open file, a clock stepped back, and retention around the exact open file.

use std::num::NonZeroU64;
use std::path::Path;

use super::{RotatingFile, next_boundary, now_seconds, open_append};
use crate::Rotation;
use crate::output::fmt::file_names::RotatedName;
use crate::output::fmt::tests::TempDir;

/// 2020-02-01 10:01:00 UTC, the time tracing-appender's own naming tests use.
const T0: u64 = 1_580_551_260;
/// 2020-02-02 00:00:00 UTC, the daily boundary after `T0`.
const NEXT_DAY: u64 = 1_580_601_600;

fn daily(file_name: &str) -> RotatedName {
    RotatedName::new(file_name, Rotation::Daily).expect("daily rotates")
}

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn read(directory: &Path, name: &str) -> String {
    std::fs::read_to_string(directory.join(name)).expect("log file")
}

fn touch(directory: &Path, names: &[&str]) {
    for name in names {
        std::fs::write(directory.join(name), "old\n").expect("old file");
    }
}

/// The names tracing-appender 0.2.5 gives in its own tests (`test_path_concatenation` and
/// `test_join_date`), for prefix and suffix and prefix only.
#[test]
fn names_match_tracing_appenders_fixtures() {
    let hourly = |file_name| RotatedName::new(file_name, Rotation::Hourly).expect("hourly");
    for (name, seconds, expected) in [
        (daily("app.log"), T0, "app.2020-02-01.log"),
        (hourly("app.log"), T0, "app.2020-02-01-10.log"),
        (daily("app"), T0, "app.2020-02-01"),
        (hourly("app"), T0, "app.2020-02-01-10"),
        (
            daily("my_prefix.log"),
            1_739_786_460,
            "my_prefix.2025-02-17.log",
        ),
        (
            hourly("my_prefix.log"),
            1_739_786_460,
            "my_prefix.2025-02-17-10.log",
        ),
    ] {
        assert_eq!(name.file_name(name.key_at(seconds)), expected);
    }
    assert_eq!(T0 / 86_400 * 86_400 + 86_400, NEXT_DAY);
}

/// For every rotation, the file this output opens now has the name tracing-appender's rolling
/// appender creates now, given the prefix and suffix the configured name splits into (written
/// out here, independently of the output's own split).
#[test]
fn names_match_tracing_appenders_rolling_files() {
    use tracing_appender::rolling::{Builder, Rotation as Rolling};

    for (file_name, rotation, prefix, suffix) in [
        ("aster.log", Rotation::Daily, "aster", Some("log")),
        ("aster.log", Rotation::Hourly, "aster", Some("log")),
        ("aster", Rotation::Daily, "aster", None),
        ("aster", Rotation::Hourly, "aster", None),
        ("aster.log", Rotation::Never, "aster.log", None),
    ] {
        // Retried when an hour boundary passes between the two reads around the appender's.
        let (expected, created) = std::iter::repeat_with(|| {
            let temp = TempDir::new("rotating-names");
            let before = now_seconds();
            let builder = Builder::new()
                .rotation(match rotation {
                    Rotation::Never => Rolling::NEVER,
                    Rotation::Hourly => Rolling::HOURLY,
                    Rotation::Daily => Rolling::DAILY,
                })
                .filename_prefix(prefix);
            let builder = match suffix {
                Some(suffix) => builder.filename_suffix(suffix),
                None => builder,
            };
            drop(builder.build(temp.path()).expect("appender"));
            let after = now_seconds();
            let ours = |seconds| {
                RotatedName::new(file_name, rotation).map_or_else(
                    || file_name.to_owned(),
                    |name| name.file_name(name.key_at(seconds)),
                )
            };
            (ours(before) == ours(after)).then(|| (ours(before), names(temp.path())))
        })
        .take(3)
        .flatten()
        .next()
        .expect("no boundary in three tries");
        assert_eq!(created, [expected], "{file_name} {rotation:?}");
    }
}

/// Boundaries are the next multiple of the period, so a write exactly at one rotates.
#[test]
fn boundaries_are_period_multiples() {
    const HOUR: NonZeroU64 = NonZeroU64::new(3_600).unwrap();
    const DAY: NonZeroU64 = NonZeroU64::new(86_400).unwrap();
    assert_eq!(next_boundary(0, DAY), 86_400);
    assert_eq!(next_boundary(86_399, DAY), 86_400);
    assert_eq!(next_boundary(86_400, DAY), 172_800);
    assert_eq!(next_boundary(7_199, HOUR), 7_200);
    assert_eq!(next_boundary(u64::MAX, HOUR), u64::MAX);
    assert_eq!(next_boundary(T0, DAY), NEXT_DAY);
}

/// A rotation opens the next period's file and keeps exactly `keep` files: the open one and the
/// newest others, never the open one.
#[test]
fn rotation_keeps_exactly_keep_files_around_the_open_one() {
    let temp = TempDir::new("rotating-keep");
    touch(
        temp.path(),
        &[
            "aster.2020-01-29.log",
            "aster.2020-01-30.log",
            "aster.2020-01-31.log",
            "aster.backup.log",
        ],
    );
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(2), T0)
            .expect("open");
    assert_eq!(
        names(temp.path()),
        [
            "aster.2020-01-31.log",
            "aster.2020-02-01.log",
            "aster.backup.log"
        ]
    );
    file.write_at(T0, b"one\n").expect("write");
    file.write_at(NEXT_DAY - 1, b"two\n").expect("write");
    assert_eq!(file.open, "aster.2020-02-01.log");

    file.write_at(NEXT_DAY, b"three\n").expect("write");
    assert_eq!(file.open, "aster.2020-02-02.log");
    assert_eq!(file.next_rotation, NEXT_DAY + 86_400);
    assert_eq!(
        names(temp.path()),
        [
            "aster.2020-02-01.log",
            "aster.2020-02-02.log",
            "aster.backup.log"
        ]
    );
    assert_eq!(read(temp.path(), "aster.2020-02-01.log"), "one\ntwo\n");
    assert_eq!(read(temp.path(), "aster.2020-02-02.log"), "three\n");

    // Hourly names carry the hour; a jump over several periods opens the current one.
    let temp = TempDir::new("rotating-hourly");
    let hourly = RotatedName::new("aster", Rotation::Hourly).expect("hourly");
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), hourly, Some(1), T0).expect("open");
    file.write_at(T0 + 5 * 3_600, b"later\n").expect("write");
    assert_eq!(names(temp.path()), ["aster.2020-02-01-15"]);
    assert_eq!(read(temp.path(), "aster.2020-02-01-15"), "later\n");
}

/// When the next period's file exists but cannot be opened, writes go on to the open file, which
/// retention never deletes; retention still prunes older files and keeps the failed period's
/// file. Each later write retries, and once the file opens the rotation and retention resume.
/// Unix only: the failure is a read-only file, which Windows does not refuse in the same way;
/// the logic is platform independent.
#[cfg(unix)]
#[test]
#[expect(
    clippy::print_stderr,
    reason = "a skipped case says why on the test's stderr"
)]
fn an_unopenable_next_file_keeps_writing_the_open_one_until_it_opens() {
    use std::os::unix::fs::PermissionsExt as _;

    for keep in [1, 2] {
        let temp = TempDir::new("rotating-unopenable");
        touch(temp.path(), &["aster.2020-01-31.log"]);
        let mut file = RotatingFile::open_at(
            temp.path().to_path_buf(),
            daily("aster.log"),
            Some(keep),
            T0,
        )
        .expect("open");
        file.write_at(T0, b"one\n").expect("write");
        let (today, next) = ("aster.2020-02-01.log", "aster.2020-02-02.log");
        std::fs::write(temp.path().join(next), "").expect("next file");
        let read_only = std::fs::Permissions::from_mode(0o444);
        std::fs::set_permissions(temp.path().join(next), read_only).expect("read-only");
        if std::fs::OpenOptions::new()
            .append(true)
            .open(temp.path().join(next))
            .is_ok()
        {
            eprintln!("skipped: this user (root) opens read-only files for writing");
            return;
        }
        let before = names(temp.path());

        file.write_at(NEXT_DAY, b"two\n").expect("write");
        file.write_at(NEXT_DAY + 60, b"three\n").expect("write");
        assert_eq!(file.open, today);
        assert_eq!(
            file.failed,
            Some(2_020_020_200),
            "reported once for this period"
        );
        assert_eq!(
            names(temp.path()),
            before,
            "retention runs when rotation fails, protecting the open file and the failed period"
        );
        assert_eq!(read(temp.path(), today), "one\ntwo\nthree\n");
        assert_eq!(read(temp.path(), next), "");

        let writable = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(temp.path().join(next), writable).expect("writable");
        file.write_at(NEXT_DAY + 120, b"four\n").expect("write");
        assert_eq!(file.open, next);
        assert_eq!(file.failed, None);
        assert_eq!(read(temp.path(), next), "four\n");
        if keep == 1 {
            assert_eq!(names(temp.path()), [next]);
        } else {
            assert_eq!(names(temp.path()), [today, next]);
            assert_eq!(read(temp.path(), today), "one\ntwo\nthree\n");
        }
    }
}

/// A clock stepped back keeps the open file: no earlier file is opened or created, nothing is
/// pruned, and the next rotation waits for the clock to pass the boundary again.
#[test]
fn a_clock_stepped_back_keeps_the_open_file() {
    let temp = TempDir::new("rotating-step-back");
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(1), T0)
            .expect("open");
    file.write_at(NEXT_DAY, b"one\n").expect("write");
    assert_eq!(file.open, "aster.2020-02-02.log");

    file.write_at(T0 - 5 * 86_400, b"two\n").expect("write");
    file.write_at(NEXT_DAY + 86_399, b"three\n").expect("write");
    assert_eq!(file.open, "aster.2020-02-02.log");
    assert_eq!(names(temp.path()), ["aster.2020-02-02.log"]);
    assert_eq!(
        read(temp.path(), "aster.2020-02-02.log"),
        "one\ntwo\nthree\n"
    );

    file.write_at(NEXT_DAY + 86_400, b"four\n").expect("write");
    assert_eq!(names(temp.path()), ["aster.2020-02-03.log"]);
}

/// Files dated after the clock (left by a clock that ran ahead) do not push out the open file:
/// with retention 1 they go and the open file stays.
#[test]
fn opening_behind_later_dated_files_keeps_the_open_one() {
    let temp = TempDir::new("rotating-ahead");
    touch(
        temp.path(),
        &["aster.2099-01-01.log", "aster.2099-01-02.log"],
    );
    let file = RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(1), T0)
        .expect("open");
    assert_eq!(file.open, "aster.2020-02-01.log");
    assert_eq!(names(temp.path()), ["aster.2020-02-01.log"]);
}

/// Retention "all" deletes nothing, on open or on rotation.
#[test]
fn retention_all_deletes_nothing() {
    let temp = TempDir::new("rotating-all");
    touch(
        temp.path(),
        &["aster.2020-01-30.log", "aster.2020-01-31.log"],
    );
    let mut file = RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), None, T0)
        .expect("open");
    file.write_at(NEXT_DAY, b"one\n").expect("write");
    assert_eq!(names(temp.path()).len(), 4, "{:?}", names(temp.path()));
}

/// Opening creates a missing directory; a path that cannot be a file is an error that prunes
/// nothing.
#[test]
fn opening_creates_the_directory_and_reports_failure() {
    let temp = TempDir::new("rotating-open");
    let nested = temp.path().join("a").join("b");
    open_append(&nested.join("x.log")).expect("created with its directory");
    assert_eq!(names(&nested), ["x.log"]);

    touch(temp.path(), &["aster.2020-01-31.log"]);
    std::fs::create_dir(temp.path().join("aster.2020-02-01.log")).expect("a directory");
    RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(1), T0)
        .expect_err("a directory is not a log file");
    assert!(temp.path().join("aster.2020-01-31.log").exists());
}

/// A failure is reported once for each newer period that fails, not again for an older one after
/// the clock steps back; the open file keeps every write meanwhile.
#[cfg(unix)]
#[test]
#[expect(
    clippy::print_stderr,
    reason = "a skipped case says why on the test's stderr"
)]
fn a_failure_is_reported_once_per_newer_period() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("rotating-report");
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(1), T0)
            .expect("open");
    for next in ["aster.2020-02-02.log", "aster.2020-02-03.log"] {
        std::fs::write(temp.path().join(next), "").expect("next file");
        let read_only = std::fs::Permissions::from_mode(0o444);
        std::fs::set_permissions(temp.path().join(next), read_only).expect("read-only");
    }
    if std::fs::OpenOptions::new()
        .append(true)
        .open(temp.path().join("aster.2020-02-02.log"))
        .is_ok()
    {
        eprintln!("skipped: this user (root) opens read-only files for writing");
        return;
    }
    file.write_at(NEXT_DAY, b"one\n").expect("write");
    assert_eq!(file.failed, Some(2_020_020_200));
    file.write_at(NEXT_DAY + 86_400, b"two\n").expect("write");
    assert_eq!(file.failed, Some(2_020_020_300));
    file.write_at(NEXT_DAY + 60, b"three\n").expect("write");
    assert_eq!(
        file.failed,
        Some(2_020_020_300),
        "the older period is not reported again"
    );
    assert_eq!(file.open, "aster.2020-02-01.log");
    assert_eq!(
        read(temp.path(), "aster.2020-02-01.log"),
        "one\ntwo\nthree\n"
    );
}

/// A dated file that is a symbolic link is refused, at open and at rotation: it could point at
/// another dated file, which retention would delete while it is open.
#[cfg(unix)]
#[test]
fn a_symlinked_dated_file_is_refused() {
    let temp = TempDir::new("rotating-symlink");
    touch(temp.path(), &["aster.2020-01-31.log"]);
    std::os::unix::fs::symlink(
        temp.path().join("aster.2020-01-31.log"),
        temp.path().join("aster.2020-02-01.log"),
    )
    .expect("symlink");
    let error = RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(1), T0)
        .expect_err("a symlink is refused");
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert!(temp.path().join("aster.2020-01-31.log").exists());

    // At rotation the open file is kept and nothing is pruned.
    std::fs::remove_file(temp.path().join("aster.2020-02-01.log")).expect("unlink");
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(2), T0)
            .expect("open");
    std::os::unix::fs::symlink(
        temp.path().join("aster.2020-01-31.log"),
        temp.path().join("aster.2020-02-02.log"),
    )
    .expect("symlink");
    file.write_at(NEXT_DAY, b"one\n").expect("write");
    assert_eq!(file.open, "aster.2020-02-01.log");
    assert_eq!(file.failed, Some(2_020_020_200));
    assert_eq!(
        names(temp.path()),
        [
            "aster.2020-01-31.log",
            "aster.2020-02-01.log",
            "aster.2020-02-02.log"
        ]
    );
    assert_eq!(read(temp.path(), "aster.2020-01-31.log"), "old\n");
}

/// A failed rotation still runs retention: a full disk is a common reason the next period cannot
/// be opened, and freeing old files is how it recovers. Old files beyond the count go while the
/// open file and the period that failed to open stay.
#[test]
fn a_failed_rotation_still_prunes_old_files() {
    let temp = TempDir::new("rotating-prune-failed");
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(2), T0)
            .expect("open");
    touch(
        temp.path(),
        &[
            "aster.2020-01-29.log",
            "aster.2020-01-30.log",
            "aster.2020-01-31.log",
        ],
    );
    // A directory at the next period's name cannot be opened as a log file.
    std::fs::create_dir(temp.path().join("aster.2020-02-02.log")).expect("unopenable period");
    file.write_at(NEXT_DAY, b"one\n")
        .expect("writing keeps the open file");
    assert_eq!(file.open, "aster.2020-02-01.log");
    assert_eq!(file.failed, Some(2_020_020_200));
    assert_eq!(
        names(temp.path()),
        [
            "aster.2020-01-31.log",
            "aster.2020-02-01.log",
            "aster.2020-02-02.log"
        ]
    );
    assert_eq!(read(temp.path(), "aster.2020-01-31.log"), "old\n");
    assert_eq!(read(temp.path(), "aster.2020-02-01.log"), "one\n");
}

/// Retention on a failed rotation runs once per cooldown interval, not on every failed write;
/// the open still retries on each write.
#[test]
fn a_failed_rotation_prunes_once_during_the_cooldown() {
    use std::time::{Duration, Instant};

    let temp = TempDir::new("rotating-prune-cooldown");
    let mut file =
        RotatingFile::open_at(temp.path().to_path_buf(), daily("aster.log"), Some(1), T0)
            .expect("open");
    touch(
        temp.path(),
        &[
            "aster.2020-01-29.log",
            "aster.2020-01-30.log",
            "aster.2020-01-31.log",
        ],
    );
    std::fs::create_dir(temp.path().join("aster.2020-02-02.log")).expect("unopenable period");
    file.write_at(NEXT_DAY, b"one\n")
        .expect("writing keeps the open file");
    assert!(
        !names(temp.path()).contains(&"aster.2020-01-31.log".to_string()),
        "the first failed rotation runs retention"
    );

    // A file that a new scan would prune arrives inside the cooldown and stays.
    touch(temp.path(), &["aster.2020-01-31.log"]);
    file.write_at(NEXT_DAY + 1, b"two\n")
        .expect("writing keeps the open file");
    assert!(
        names(temp.path()).contains(&"aster.2020-01-31.log".to_string()),
        "no directory rescan inside the cooldown"
    );

    // Once the cooldown has passed, the next failed rotation scans again.
    file.failed_prune_at =
        Instant::now().checked_sub(super::FAILED_PRUNE_COOLDOWN + Duration::from_secs(1));
    file.write_at(NEXT_DAY + 2, b"three\n")
        .expect("writing keeps the open file");
    assert!(
        !names(temp.path()).contains(&"aster.2020-01-31.log".to_string()),
        "the cooldown allows the next scan"
    );
}
