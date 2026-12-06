//! Retention deletes only this output's own rotated files, oldest first by their date.

use std::path::Path;

use super::{RotatedName, next_boundary, prune};
use crate::Rotation;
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

/// Only `<stem>.<date>.<ext>` with a real date in the rotation's format matches.
#[test]
fn only_exact_rotated_names_with_valid_dates_match() {
    let name = daily("aster.log");
    assert_eq!(name.date_key("aster.2026-12-06.log"), Some(2_026_120_600));
    assert_eq!(name.date_key("aster.2024-02-29.log"), Some(2_024_022_900));
    for other in [
        "aster.log",
        "aster.backup.log",
        "aster.log.bak",
        "aster.2026-13-45.log",
        "aster.2026-02-29.log",
        "aster.2100-02-29.log",
        "aster.2026-12-00.log",
        "aster.2026-12-6.log",
        "aster.26-12-06.log",
        "aster.2026-12-06-13.log",
        "aster.2026-12-06.log.gz",
        "aster.2026-12-06.txt",
        "asterisk.2026-12-06.log",
        "other.2026-12-06.log",
        "aster.+026-12-06.log",
    ] {
        assert_eq!(name.date_key(other), None, "{other}");
    }

    let hourly = RotatedName::new("aster.log", Rotation::Hourly).expect("hourly rotates");
    assert_eq!(
        hourly.date_key("aster.2026-12-06-23.log"),
        Some(2_026_120_623)
    );
    assert_eq!(hourly.date_key("aster.2026-12-06-24.log"), None);
    assert_eq!(hourly.date_key("aster.2026-12-06.log"), None);

    let bare = daily("aster");
    assert_eq!(bare.date_key("aster.2026-12-06"), Some(2_026_120_600));
    assert_eq!(bare.date_key("aster.2026-12-06.log"), None);

    assert_eq!(RotatedName::new("aster.log", Rotation::Never), None);
}

/// The oldest valid rotated files beyond the count go; neighbours that share the stem and
/// extension, invalid dates, subdirectories and files in other directories stay.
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

    prune(&logs, &daily("aster.log"), 2).expect("prune");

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
    prune(&logs, &daily("aster.log"), 2).expect("prune again");
    assert_eq!(names(&logs).len(), 7);
    prune(&logs, &daily("aster.log"), 1).expect("prune to one");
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

/// Opening prunes once; afterwards a write prunes only at or after the next boundary.
#[test]
fn the_appender_prunes_on_open_and_at_each_boundary() {
    let temp = TempDir::new("cleanup-appender");
    for day in ["2020-01-01", "2020-01-02", "2020-01-03"] {
        std::fs::write(temp.path().join(format!("aster.{day}.log")), "x").expect("rotated");
    }
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("aster")
        .filename_suffix("log")
        .build(temp.path())
        .expect("appender");
    let mut retained =
        super::RetainedAppender::open(appender, temp.path().to_path_buf(), daily("aster.log"), 2)
            .expect("open");
    // Today's file and the newest old one.
    assert_eq!(names(temp.path()).len(), 2, "{:?}", names(temp.path()));
    assert!(temp.path().join("aster.2020-01-03.log").exists());

    std::fs::write(temp.path().join("aster.2020-01-04.log"), "x").expect("rotated");
    let boundary = retained.next_prune;
    retained.after_write(boundary - 1);
    assert_eq!(names(temp.path()).len(), 3);
    retained.after_write(boundary);
    assert_eq!(names(temp.path()).len(), 2, "{:?}", names(temp.path()));
    assert!(!temp.path().join("aster.2020-01-03.log").exists());
    assert_eq!(retained.next_prune, boundary + 86_400);
}
