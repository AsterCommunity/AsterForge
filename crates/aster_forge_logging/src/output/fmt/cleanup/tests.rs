//! Retention deletes only this output's own rotated files, oldest first by their date.

use std::path::Path;

use super::prune;
use crate::Rotation;
use crate::output::fmt::file_names::RotatedName;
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
    let open = "aster.2026-12-05.log";
    prune(&logs, &daily("aster.log"), open, None, 2).expect("prune");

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
    prune(&logs, &daily("aster.log"), open, None, 2).expect("prune again");
    assert_eq!(names(&logs).len(), 7);
    prune(&logs, &daily("aster.log"), open, None, 1).expect("prune to one");
    assert!(!logs.join("aster.2026-12-04.log").exists());
    assert!(logs.join("aster.2026-12-05.log").exists());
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
    let open = "aster.2020-01-01.log";

    prune(temp.path(), &daily("aster.log"), open, None, 2).expect("prune to two");
    assert_eq!(
        names(temp.path()),
        ["aster.2020-01-01.log", "aster.2020-01-05.log"]
    );
    prune(temp.path(), &daily("aster.log"), open, None, 1).expect("prune to one");
    assert_eq!(names(temp.path()), ["aster.2020-01-01.log"]);
}
