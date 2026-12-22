//! The names a rotating file output writes: `<stem>.<date>.<ext>` (`<name>.<date>` without an
//! extension), split as tracing-appender split it, byte-identical to its rolling appender's names.
//! [`RotatingFile`](super::rotating::RotatingFile) names its files with them and the cleanup
//! recognises its own rotated files by them.

use std::num::NonZeroU64;

use crate::Rotation;

/// A `NonZeroU64` from a nonzero literal; an invalid literal fails const evaluation at compile
/// time.
#[expect(
    clippy::panic,
    reason = "an invalid literal must fail const evaluation; the callers pass nonzero constants"
)]
const fn non_zero_seconds(value: u64) -> NonZeroU64 {
    match NonZeroU64::new(value) {
        Some(seconds) => seconds,
        None => panic!("a rotation period must be nonzero"),
    }
}

/// The names a rotating output writes, and how its dates are spelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RotatedName {
    stem: String,
    extension: Option<String>,
    precision: DatePrecision,
}

/// How precisely a rotated file's date is spelled: `YYYY-MM-DD`, or `YYYY-MM-DD-HH` when hourly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatePrecision {
    Day,
    Hour,
}

impl RotatedName {
    /// The pattern for `file_name` under `rotation`, split as the appender splits it; `None` for
    /// `Rotation::Never`, which writes one file and keeps no history.
    pub(crate) fn new(file_name: &str, rotation: Rotation) -> Option<Self> {
        let precision = match rotation {
            Rotation::Never => return None,
            Rotation::Hourly => DatePrecision::Hour,
            Rotation::Daily => DatePrecision::Day,
        };
        let (stem, extension) = match file_name.rsplit_once('.') {
            Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
            _ => (file_name, None),
        };
        Some(Self {
            stem: stem.to_owned(),
            extension: extension.map(str::to_owned),
            precision,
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
        date_key(date, self.precision)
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
        let date = match self.precision {
            DatePrecision::Hour => format!("{year:04}-{month:02}-{day:02}-{hour:02}"),
            DatePrecision::Day => format!("{year:04}-{month:02}-{day:02}"),
        };
        match &self.extension {
            Some(extension) => format!("{}.{date}.{extension}", self.stem),
            None => format!("{}.{date}", self.stem),
        }
    }

    /// The seconds in one rotation period (UTC).
    pub(crate) const fn period_seconds(&self) -> NonZeroU64 {
        const HOUR: NonZeroU64 = non_zero_seconds(3_600);
        const DAY: NonZeroU64 = non_zero_seconds(86_400);
        match self.precision {
            DatePrecision::Hour => HOUR,
            DatePrecision::Day => DAY,
        }
    }

    /// The date key of the file open at `seconds` since the epoch (UTC): the same
    /// value [`date_key`](Self::date_key) reads back from that file's name.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "Hinnant's `civil_from_days` over `seconds / 86_400 < 2^48` days: every \
                  difference is non-negative by the algorithm, and the largest value, the key, \
                  stays below 2^60"
    )]
    pub(crate) fn key_at(&self, seconds: u64) -> u64 {
        let days = seconds / 86_400;
        let hour = match self.precision {
            DatePrecision::Hour => (seconds % 86_400) / 3_600,
            DatePrecision::Day => 0,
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

/// `text` as a sortable `YYYYMMDDHH` when it is a valid date spelled to `precision`.
#[expect(
    clippy::arithmetic_side_effects,
    reason = "the parts are at most four and two digits, so the key stays below 10^10"
)]
fn date_key(text: &str, precision: DatePrecision) -> Option<u64> {
    let mut parts = text.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    let hour = match precision {
        DatePrecision::Hour => number(parts.next()?, 2)?,
        DatePrecision::Day => 0,
    };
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

#[cfg(test)]
mod tests;
