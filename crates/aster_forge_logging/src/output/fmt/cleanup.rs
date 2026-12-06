//! Retention for rotating file outputs: the one cleanup path.
//!
//! tracing-appender's own pruning matches any file that starts with the stem and ends with the
//! extension, so it would delete `aster.backup.log` next to `aster.log`. It is turned off; this
//! module deletes only files named exactly `<stem>.<date>.<ext>` (or `<name>.<date>` without an
//! extension) whose date parses in the rotation's format, in the output's own directory, keeping
//! the newest by that date. It runs once when the output opens and again on the first write after
//! each rotation boundary.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_appender::rolling::RollingFileAppender;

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

    /// The stem the appender is given as its prefix.
    pub(crate) fn stem(&self) -> &str {
        &self.stem
    }

    /// The extension the appender is given as its suffix.
    pub(crate) fn extension(&self) -> Option<&str> {
        self.extension.as_deref()
    }

    /// The seconds in one rotation period (UTC, as the appender rotates).
    fn period_seconds(&self) -> u64 {
        if self.hourly { 3_600 } else { 86_400 }
    }

    /// The file's date as a sortable `YYYYMMDDHH`, when `name` is exactly one of this output's
    /// rotated files with a valid date.
    pub(crate) fn date_key(&self, name: &str) -> Option<u64> {
        let rest = name.strip_prefix(self.stem.as_str())?.strip_prefix('.')?;
        let date = match &self.extension {
            Some(extension) => rest.strip_suffix(extension.as_str())?.strip_suffix('.')?,
            None => rest,
        };
        let mut parts = date.split('-');
        let year = number(parts.next()?, 4)?;
        let month = number(parts.next()?, 2)?;
        let day = number(parts.next()?, 2)?;
        let hour = if self.hourly {
            number(parts.next()?, 2)?
        } else {
            0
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

/// Deletes all but the newest `keep` rotated files of `name` in `directory`. Only regular files
/// matching the pattern are candidates; anything else, subdirectories included, is left alone.
pub(crate) fn prune(directory: &Path, name: &RotatedName, keep: usize) -> io::Result<()> {
    let mut rotated: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        if let Some(key) = file_name.to_str().and_then(|text| name.date_key(text)) {
            rotated.push((key, entry.path()));
        }
    }
    if rotated.len() <= keep {
        return Ok(());
    }
    rotated.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(*key));
    for (_, path) in rotated.into_iter().skip(keep) {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// The appender plus its retention: prunes on the first write at or after each rotation boundary.
pub(crate) struct RetainedAppender {
    appender: RollingFileAppender,
    directory: PathBuf,
    name: RotatedName,
    keep: usize,
    next_prune: u64,
}

impl RetainedAppender {
    /// Wraps an appender that has just opened today's file, pruning once now.
    pub(crate) fn open(
        appender: RollingFileAppender,
        directory: PathBuf,
        name: RotatedName,
        keep: usize,
    ) -> io::Result<Self> {
        prune(&directory, &name, keep)?;
        let next_prune = next_boundary(now_seconds(), name.period_seconds());
        Ok(Self {
            appender,
            directory,
            name,
            keep,
            next_prune,
        })
    }

    /// Prunes when `now` (seconds since the epoch) reached the next boundary. A failure goes to
    /// stderr: the writer cannot log through the subscriber it serves.
    fn after_write(&mut self, now: u64) {
        if now < self.next_prune {
            return;
        }
        self.next_prune = next_boundary(now, self.name.period_seconds());
        if let Err(error) = prune(&self.directory, &self.name, self.keep) {
            let _ = writeln!(
                io::stderr(),
                "aster_forge_logging: removing old log files in `{}` failed: {error}",
                self.directory.display()
            );
        }
    }
}

impl Write for RetainedAppender {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // The appender rotates inside this write, so the new file exists before pruning.
        let written = self.appender.write(bytes)?;
        self.after_write(now_seconds());
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.appender.flush()
    }
}

/// The first multiple of `period` after `now`.
fn next_boundary(now: u64, period: u64) -> u64 {
    (now / period).saturating_add(1).saturating_mul(period)
}

/// Seconds since the epoch, read from the system clock exactly as tracing-appender's rolling
/// reads it, so the boundaries and the open file computed here match the appender's.
#[expect(
    clippy::disallowed_methods,
    reason = "the rotation clock: tracing-appender rotates on the system clock and this must \
              agree with it to the second; this dependency-light L0 crate sits below \
              aster_forge_utils and has no Clock to inject"
)]
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests;
