//! Retention deletes only this output's own rotated files, oldest first by their date.

use std::path::Path;

use tracing_appender::rolling::RollingFileAppender;

use super::{RetainedAppender, next_boundary, prune};
use crate::Rotation;
use crate::config::file_names::RotatedName;
use crate::output::fmt::tests::TempDir;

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

/// The open file stays; of the others, the oldest valid rotated files beyond the count go;
/// neighbours that share the stem and extension, invalid dates, subdirectories and files in other
/// directories stay.
#[test]
fn prune_keeps_the_newest_and_never_touches_neighbours() {
    let temp = TempDir::new("cleanup");
    let logs = temp.path().join("logs");
    let elsewhere = temp.path().join("elsewhere");
    std::fs::create_dir_all(&logs).expect("logs");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere");
    // Written newest first, so creation time disagrees with the dates.
    for day in ["05", "04", "03", "02", "01"] {
        std::fs::write(logs.join(format!("aster.2026-12-{day}.log")), "x").expect("rotated");
    }
    for neighbour in [
        "aster.backup.log",
        "aster.log.bak",
        "aster.2026-13-45.log",
        "aster.log",
    ] {
        std::fs::write(logs.join(neighbour), "keep").expect("neighbour");
    }
    std::fs::create_dir(logs.join("aster.2020-01-01.log")).expect("a directory");
    std::fs::write(elsewhere.join("aster.2020-01-01.log"), "x").expect("other directory");

    // The open file is 2026-12-05: it and the newest other one stay.
    let open = 2_026_120_500;
    prune(&logs, &daily("aster.log"), &[open], 2).expect("prune");

    assert_eq!(
        names(&logs),
        [
            "aster.2020-01-01.log",
            "aster.2026-12-04.log",
            "aster.2026-12-05.log",
            "aster.2026-13-45.log",
            "aster.backup.log",
            "aster.log",
            "aster.log.bak",
        ]
    );
    assert!(logs.join("aster.2020-01-01.log").is_dir());
    assert_eq!(names(&elsewhere), ["aster.2020-01-01.log"]);

    // At or under the count nothing changes.
    prune(&logs, &daily("aster.log"), &[open], 2).expect("prune again");
    assert_eq!(names(&logs).len(), 7);
    prune(&logs, &daily("aster.log"), &[open], 1).expect("prune to one");
    assert!(!logs.join("aster.2026-12-04.log").exists());
    assert!(logs.join("aster.2026-12-05.log").exists());
}

/// Boundaries are the next multiple of the period, so a write exactly at one prunes.
#[test]
fn boundaries_are_period_multiples() {
    assert_eq!(next_boundary(0, 86_400), 86_400);
    assert_eq!(next_boundary(86_399, 86_400), 86_400);
    assert_eq!(next_boundary(86_400, 86_400), 172_800);
    assert_eq!(next_boundary(7_199, 3_600), 7_200);
    assert_eq!(next_boundary(u64::MAX, 3_600), u64::MAX);
}

/// The key of the file open at a time is the UTC date (and hour) the appender names it by; its
/// file name reads back through `date_key`.
#[test]
fn the_open_key_is_the_utc_period() {
    let (daily, hourly) = (
        daily("aster.log"),
        RotatedName::new("aster.log", Rotation::Hourly).expect("hourly rotates"),
    );
    for (seconds, day_key, hour_key) in [
        (0, 1_970_010_100, 1_970_010_100),
        (86_399, 1_970_010_100, 1_970_010_123),
        (951_782_400, 2_000_022_900, 2_000_022_900),
        (951_868_799, 2_000_022_900, 2_000_022_923),
        (1_709_164_800, 2_024_022_900, 2_024_022_900),
        (4_107_542_399, 2_100_022_800, 2_100_022_823),
        (4_107_542_400, 2_100_030_100, 2_100_030_100),
        (253_402_300_799, 9_999_123_100, 9_999_123_123),
    ] {
        assert_eq!(daily.key_at(seconds), day_key, "{seconds}");
        assert_eq!(hourly.key_at(seconds), hour_key, "{seconds}");
    }
    assert_eq!(daily.file_name(2_026_120_600), "aster.2026-12-06.log");
    assert_eq!(hourly.file_name(2_026_120_609), "aster.2026-12-06-09.log");
    assert_eq!(
        RotatedName::new("aster", Rotation::Daily)
            .expect("daily rotates")
            .file_name(2_026_120_600),
        "aster.2026-12-06"
    );
    // Every day from 1970 to past 2400 reads back to its own key, one day after the other.
    let mut previous = 0;
    for day in 0..160_000_u64 {
        let key = daily.key_at(day * 86_400 + 43_200);
        assert!(key > previous, "{day}");
        assert_eq!(daily.date_key(&daily.file_name(key)), Some(key), "{day}");
        previous = key;
    }
}

/// The open file is never pruned, even when it is older than every other file, as after a clock
/// stepped back: retention keeps it and fills the rest of the count with the newest others.
#[test]
fn prune_never_deletes_the_open_file() {
    let temp = TempDir::new("cleanup-open");
    for day in ["2020-01-01", "2020-01-03", "2020-01-05"] {
        std::fs::write(temp.path().join(format!("aster.{day}.log")), "x").expect("rotated");
    }
    let open = 2_020_010_100;

    prune(temp.path(), &daily("aster.log"), &[open], 2).expect("prune to two");
    assert_eq!(
        names(temp.path()),
        ["aster.2020-01-01.log", "aster.2020-01-05.log"]
    );
    prune(temp.path(), &daily("aster.log"), &[open], 1).expect("prune to one");
    assert_eq!(names(temp.path()), ["aster.2020-01-01.log"]);

    // When the open file can be one of two (a boundary between two clock reads), both stay.
    for day in ["2020-01-02", "2020-01-03"] {
        std::fs::write(temp.path().join(format!("aster.{day}.log")), "x").expect("rotated");
    }
    prune(
        temp.path(),
        &daily("aster.log"),
        &[2_020_010_200, 2_020_010_300],
        1,
    )
    .expect("prune with two candidates");
    assert_eq!(
        names(temp.path()),
        ["aster.2020-01-02.log", "aster.2020-01-03.log"]
    );

    // An open file that does not exist yet still takes its place in the count.
    prune(temp.path(), &daily("aster.log"), &[2_020_010_400], 1).expect("prune before creation");
    assert_eq!(names(temp.path()), Vec::<String>::new());
}

fn daily_appender(directory: &Path) -> std::io::Result<RollingFileAppender> {
    tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("aster")
        .filename_suffix("log")
        .build(directory)
        .map_err(std::io::Error::other)
}

/// The one dated file in `directory` not in `known`: the one the appender opened.
fn opened(directory: &Path, known: &[&str]) -> u64 {
    let mut opened = names(directory)
        .into_iter()
        .filter(|name| !known.contains(&name.as_str()));
    let name = opened.next().expect("the appender opened a file");
    assert_eq!(opened.next(), None);
    daily("aster.log").date_key(&name).expect("a dated name")
}

/// Files dated after the clock (left by a clock that ran ahead) do not push out the file the
/// appender opens: with retention 1 they go and the open file stays.
#[test]
fn the_appender_keeps_its_open_file_behind_later_dated_files() {
    let temp = TempDir::new("cleanup-step-back");
    for day in ["2099-01-01", "2099-01-02"] {
        std::fs::write(temp.path().join(format!("aster.{day}.log")), "x").expect("rotated");
    }
    RetainedAppender::open(
        || daily_appender(temp.path()),
        temp.path().to_path_buf(),
        daily("aster.log"),
        1,
    )
    .expect("open");
    let today = opened(temp.path(), &[]);
    assert!(today < 2_099_010_100);
}

/// A build failure is returned and prunes nothing.
#[test]
fn a_failed_build_prunes_nothing() {
    let temp = TempDir::new("cleanup-build-failure");
    for day in ["2020-01-01", "2020-01-02"] {
        std::fs::write(temp.path().join(format!("aster.{day}.log")), "x").expect("rotated");
    }
    let error = RetainedAppender::open(
        || Err(std::io::Error::other("refused")),
        temp.path().to_path_buf(),
        daily("aster.log"),
        1,
    )
    .err()
    .expect("the build error");
    assert_eq!(error.to_string(), "refused");
    assert_eq!(names(temp.path()).len(), 2);
}

/// Opening prunes once; afterwards a write prunes only when the clock read before it is at or
/// past the boundary and the file the appender rotated to exists. When the appender could not
/// open that file it keeps writing the old one, so nothing is pruned.
#[test]
fn the_appender_prunes_on_open_and_after_each_confirmed_rotation() {
    let temp = TempDir::new("cleanup-appender");
    for day in ["2020-01-01", "2020-01-02", "2020-01-03"] {
        std::fs::write(temp.path().join(format!("aster.{day}.log")), "x").expect("rotated");
    }
    let mut retained = RetainedAppender::open(
        || daily_appender(temp.path()),
        temp.path().to_path_buf(),
        daily("aster.log"),
        2,
    )
    .expect("open");
    // The file the appender opened and the newest old one.
    let today = opened(temp.path(), &["aster.2020-01-03.log"]);
    let today_file = daily("aster.log").file_name(today);

    std::fs::write(temp.path().join("aster.2020-01-04.log"), "x").expect("rotated");
    let boundary = retained.next_prune;
    retained.after_write(boundary - 1, || unreachable!("no rotation, no second read"));
    assert_eq!(names(temp.path()).len(), 3);

    // The appender rotated, but the next file is not there: it could not open it.
    retained.after_write(boundary, || boundary);
    assert_eq!(names(temp.path()).len(), 3, "{:?}", names(temp.path()));
    assert_eq!(retained.next_prune, boundary + 86_400);

    // At the following boundary the appender opens the next period's file; stand it in.
    let next = boundary + 86_400;
    let next_file = daily("aster.log").file_name(daily("aster.log").key_at(next));
    std::fs::write(temp.path().join(&next_file), "x").expect("next file");
    retained.after_write(next, || next);
    assert_eq!(names(temp.path()), [today_file, next_file]);
    assert_eq!(retained.next_prune, next + 86_400);
}

/// When a boundary passes between the clock reads around a rotation, the files of both periods
/// stay: either can be the one the appender opened.
#[test]
fn a_boundary_between_the_clock_reads_keeps_both_candidates() {
    let temp = TempDir::new("cleanup-bracket");
    let mut retained = RetainedAppender::open(
        || daily_appender(temp.path()),
        temp.path().to_path_buf(),
        daily("aster.log"),
        1,
    )
    .expect("open");
    let today = opened(temp.path(), &[]);
    let boundary = retained.next_prune;
    let name = daily("aster.log");
    let (first, second) = (
        name.file_name(name.key_at(boundary)),
        name.file_name(name.key_at(boundary + 86_400)),
    );
    for file in [&first, &second] {
        std::fs::write(temp.path().join(file), "x").expect("candidate");
    }
    retained.after_write(boundary, || boundary + 86_400);
    assert!(!names(temp.path()).contains(&name.file_name(today)));
    assert_eq!(names(temp.path()), [first, second]);
}
