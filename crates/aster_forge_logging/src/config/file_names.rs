//! The names a file output writes, shared by validation and the fmt output's retention.
//!
//! A rotating output writes `<stem>.<date>.<ext>` (`<name>.<date>` without an extension), split
//! as tracing-appender splits it; one that never rotates writes its file name. Validation uses
//! these patterns to refuse two outputs whose files a retention cleanup could confuse, and the
//! cleanup uses the same pattern to find its own rotated files.

use std::path::{Component, Path, PathBuf};

use crate::Rotation;

/// The names a rotating output writes, and how its dates are spelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RotatedName {
    stem: String,
    extension: Option<String>,
    hourly: bool,
}

impl RotatedName {
    /// The pattern for `file_name` under `rotation`, split as the appender splits it; `None` for
    /// `Rotation::Never`, which writes one file and keeps no history.
    pub(crate) fn new(file_name: &str, rotation: Rotation) -> Option<Self> {
        let hourly = match rotation {
            Rotation::Never => return None,
            Rotation::Hourly => true,
            Rotation::Daily => false,
        };
        let (stem, extension) = match file_name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
            _ => (file_name, None),
        };
        Some(Self {
            stem: stem.to_owned(),
            extension: extension.map(str::to_owned),
            hourly,
        })
    }

    /// The file's date as a sortable `YYYYMMDDHH`, when `name` is exactly one of this output's
    /// rotated files with a valid date.
    pub(crate) fn date_key(&self, name: &str) -> Option<u64> {
        let rest = name.strip_prefix(self.stem.as_str())?.strip_prefix('.')?;
        let date = match &self.extension {
            Some(extension) => rest.strip_suffix(extension.as_str())?.strip_suffix('.')?,
            None => rest,
        };
        date_key(date, self.hourly)
    }

    /// Whether this pattern matches a file `other` writes, so pruning by it could delete that
    /// output's files. A name is its dot-separated pieces (dates contain no dot, extensions
    /// neither), so two patterns meet exactly when they have as many pieces and each pair agrees:
    /// equal text, a text that is a date in the other's format, or dates in the same format.
    pub(crate) fn matches_files_of(&self, other: &WrittenNames) -> bool {
        match other {
            WrittenNames::One(name) => self.date_key(name).is_some(),
            WrittenNames::Rotated(other) => {
                let (mine, theirs) = (self.pieces(), other.pieces());
                mine.clone().count() == theirs.clone().count()
                    && mine.zip(theirs).all(|pair| match pair {
                        (Piece::Text(left), Piece::Text(right)) => left == right,
                        (Piece::Text(text), Piece::Date { hourly })
                        | (Piece::Date { hourly }, Piece::Text(text)) => {
                            date_key(text, hourly).is_some()
                        }
                        (Piece::Date { hourly: left }, Piece::Date { hourly: right }) => {
                            left == right
                        }
                    })
            }
        }
    }

    fn pieces(&self) -> impl Iterator<Item = Piece<'_>> + Clone {
        self.stem
            .split('.')
            .map(Piece::Text)
            .chain(std::iter::once(Piece::Date {
                hourly: self.hourly,
            }))
            .chain(self.extension.as_deref().map(Piece::Text))
    }
}

/// What the fmt output's rotating file needs to name and rotate its files.
#[cfg(feature = "fmt")]
impl RotatedName {
    /// The prefix tracing-appender's rolling appender would be given; the naming tests compare
    /// with it.
    #[cfg(test)]
    pub(crate) fn stem(&self) -> &str {
        &self.stem
    }

    /// The suffix tracing-appender's rolling appender would be given.
    #[cfg(test)]
    pub(crate) fn extension(&self) -> Option<&str> {
        self.extension.as_deref()
    }

    /// The name of the file whose date key is `key`, byte for byte as tracing-appender 0.2.5's
    /// rolling appender names it.
    pub(crate) fn file_name(&self, key: u64) -> String {
        let (year, month, day, hour) = (
            key / 1_000_000,
            key / 10_000 % 100,
            key / 100 % 100,
            key % 100,
        );
        let date = if self.hourly {
            format!("{year:04}-{month:02}-{day:02}-{hour:02}")
        } else {
            format!("{year:04}-{month:02}-{day:02}")
        };
        match &self.extension {
            Some(extension) => format!("{}.{date}.{extension}", self.stem),
            None => format!("{}.{date}", self.stem),
        }
    }

    /// The seconds in one rotation period (UTC).
    pub(crate) fn period_seconds(&self) -> u64 {
        if self.hourly { 3_600 } else { 86_400 }
    }

    /// The date key of the file open at `seconds` since the epoch (UTC): the same
    /// value [`date_key`](Self::date_key) reads back from that file's name.
    pub(crate) fn key_at(&self, seconds: u64) -> u64 {
        let days = seconds / 86_400;
        let hour = if self.hourly {
            (seconds % 86_400) / 3_600
        } else {
            0
        };
        // Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
        // `civil_from_days`), shifted so every intermediate value is unsigned.
        let shifted = days + 719_468;
        let era = shifted / 146_097;
        let day_of_era = shifted % 146_097;
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let march_month = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * march_month + 2) / 5 + 1;
        let month = if march_month < 10 {
            march_month + 3
        } else {
            march_month - 9
        };
        let year = year_of_era + era * 400 + u64::from(month <= 2);
        ((year * 100 + month) * 100 + day) * 100 + hour
    }
}

/// The files one file output writes in its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WrittenNames<'name> {
    /// `rotation = "never"`: exactly this file name.
    One(&'name str),
    /// A rotating output's dated names.
    Rotated(RotatedName),
}

impl<'name> WrittenNames<'name> {
    pub(crate) fn new(file_name: &'name str, rotation: Rotation) -> Self {
        RotatedName::new(file_name, rotation).map_or(Self::One(file_name), Self::Rotated)
    }
}

/// One dot-separated piece of a name pattern.
#[derive(Debug, Clone, Copy)]
enum Piece<'name> {
    Text(&'name str),
    Date { hourly: bool },
}

/// `text` as a sortable `YYYYMMDDHH` when it is a valid date in the rotation's format:
/// `YYYY-MM-DD`, or `YYYY-MM-DD-HH` when hourly.
fn date_key(text: &str, hourly: bool) -> Option<u64> {
    let mut parts = text.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    let hour = if hourly { number(parts.next()?, 2)? } else { 0 };
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
    {
        return None;
    }
    Some(((year * 100 + month) * 100 + day) * 100 + hour)
}

/// Exactly `digits` ASCII digits.
fn number(text: &str, digits: usize) -> Option<u64> {
    (text.len() == digits && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn days_in_month(year: u64, month: u64) -> u64 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Whether two lexically normal directories may be one directory. Equal ones are. Two absolute
/// ones, or two relative ones climbing the same number of leading `..`, are one only when equal.
/// Otherwise (an absolute and a relative one, relative ones climbing differently, or a Windows
/// path with only a drive or only a root) the working directory decides, which validation does
/// not read, so they may be.
pub(crate) fn may_be_same_directory(left: &Path, right: &Path) -> bool {
    left == right
        || match (Anchor::of(left), Anchor::of(right)) {
            (Anchor::Absolute, Anchor::Absolute) => false,
            (Anchor::Relative { climbs: left }, Anchor::Relative { climbs: right }) => {
                left != right
            }
            _ => true,
        }
}

/// Where a lexically normal path starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anchor {
    /// At a root, independent of the working directory.
    Absolute,
    /// At the working directory, after climbing `climbs` leading `..`.
    Relative { climbs: usize },
    /// A Windows path with a drive but no root, or a root but no drive.
    Partial,
}

impl Anchor {
    fn of(path: &Path) -> Self {
        if path.is_absolute() {
            Self::Absolute
        } else if path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_)))
        {
            Self::Partial
        } else {
            Self::Relative {
                climbs: path
                    .components()
                    .take_while(|component| *component == Component::ParentDir)
                    .count(),
            }
        }
    }
}

// Mirrors aster_forge_utils::paths::normalize_path; not reused because utils depends on logging.
/// `path` normalized lexically, never touching the filesystem or resolving symlinks: `.` is
/// dropped; `..` removes the previous normal component, is dropped right after a root or prefix,
/// and is kept when it would cross an unknown relative root; roots and prefixes are retained; an
/// empty result is `.`. Only the duplicate and overlap checks of file outputs use it.
pub(super) fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    normalized.push(component);
                }
            },
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                normalized.push(component);
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests;
