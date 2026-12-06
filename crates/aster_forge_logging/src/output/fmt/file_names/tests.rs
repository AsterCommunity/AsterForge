//! Name patterns: only this output's exact rotated names with valid dates match.

use super::RotatedName;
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
