//! Name patterns, their overlaps and lexical path normalization.

use std::path::Path;

use super::{RotatedName, WrittenNames, may_be_same_directory, normalize_path};
use crate::Rotation;

fn daily(file_name: &str) -> RotatedName {
    RotatedName::new(file_name, Rotation::Daily).expect("daily rotates")
}

fn hourly(file_name: &str) -> RotatedName {
    RotatedName::new(file_name, Rotation::Hourly).expect("hourly rotates")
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

    let hourly = hourly("aster.log");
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

/// A pattern matches another output's files exactly when some file that output writes is one of
/// the pattern's rotated names.
#[test]
fn a_pattern_matches_another_outputs_files_only_when_names_can_coincide() {
    let pattern = daily("aster.log");
    let one = |name| WrittenNames::One(name);
    let rotated = |file_name, rotation| WrittenNames::new(file_name, rotation);

    // A fixed file named like a rotated one (a bare pattern too), and the same pattern.
    for victim in [
        one("aster.2020-01-01.log"),
        rotated("aster.2020-01-01.log", Rotation::Never),
        rotated("aster.log", Rotation::Daily),
    ] {
        assert!(pattern.matches_files_of(&victim), "{victim:?}");
    }
    assert!(daily("aster").matches_files_of(&one("aster.2020-01-01")));
    assert!(hourly("a.log").matches_files_of(&one("a.2020-01-01-23.log")));
    assert!(hourly("a.log").matches_files_of(&rotated("a.log", Rotation::Hourly)));

    // Different stems, extensions, piece counts or date formats never meet.
    for other in [
        one("aster.log"),
        one("aster.backup.log"),
        one("aster.2020-01-01.txt"),
        one("aster.2020-13-01.log"),
        one("aster.2020-01-01-05.log"),
        rotated("aster.log", Rotation::Hourly),
        rotated("aster.txt", Rotation::Daily),
        rotated("audit.log", Rotation::Daily),
        rotated("aster.backup.log", Rotation::Daily),
        rotated("aster", Rotation::Daily),
        rotated("aster.log", Rotation::Never),
    ] {
        assert!(!pattern.matches_files_of(&other), "{other:?}");
    }
}

/// `.` goes, `..` takes back the previous normal component, and nothing touches the filesystem.
#[test]
fn paths_normalize_lexically() {
    for (path, normal) in [
        ("a.log", "a.log"),
        ("./a.log", "a.log"),
        ("logs/./a.log", "logs/a.log"),
        ("logs//a.log", "logs/a.log"),
        ("logs/../a.log", "a.log"),
        ("logs/x/../../a.log", "a.log"),
        ("../a.log", "../a.log"),
        ("../../a.log", "../../a.log"),
        ("./../a.log", "../a.log"),
        ("logs/../../a.log", "../a.log"),
        ("/var/log/../a.log", "/var/a.log"),
        ("/../a.log", "/a.log"),
        ("/missing/dir/./a.log", "/missing/dir/a.log"),
        // The same cases as aster_forge_utils::paths::normalize_path, which this mirrors.
        ("/srv/app/data/../data/./.tmp", "/srv/app/data/.tmp"),
        ("./data/./.tmp", "data/.tmp"),
        ("../shared", "../shared"),
        (".", "."),
        ("logs/..", "."),
    ] {
        assert_eq!(normalize_path(Path::new(path)), Path::new(normal), "{path}");
    }
}

/// Directories are one when equal; absolute pairs and relative pairs with the same climb are
/// otherwise distinct; anything else depends on the working directory, so may be one.
#[test]
fn directories_may_be_one_unless_spelled_comparably() {
    for (left, right) in [
        ("logs", "logs"),
        ("", ""),
        ("/var/log", "/var/log"),
        ("logs", "/srv/app/logs"),
        ("", "/srv/app"),
        ("logs", "../app/logs"),
        ("../../a", "../b"),
    ] {
        assert!(
            may_be_same_directory(Path::new(left), Path::new(right)),
            "{left} {right}"
        );
        assert!(
            may_be_same_directory(Path::new(right), Path::new(left)),
            "{right} {left}"
        );
    }
    for (left, right) in [
        ("logs", "archive"),
        ("", "logs"),
        ("/var/log", "/srv"),
        ("../a", "../b"),
        ("../../a", "../../b"),
    ] {
        assert!(
            !may_be_same_directory(Path::new(left), Path::new(right)),
            "{left} {right}"
        );
    }
}
