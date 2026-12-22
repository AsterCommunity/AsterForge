//! The rotating file a dated file output writes: this crate opens each period's file itself, so
//! it always knows exactly which file is open, and retention never touches it.
//!
//! Names are byte-identical to tracing-appender 0.2.5's rolling appender (`<stem>.<date>.<ext>`,
//! `<name>.<date>` without an extension, UTC dates), so files it wrote before are recognised and
//! pruned. Its rolling appender is not used: it reads the clock and picks the file itself, and
//! when it cannot open the next file it keeps writing the old one without saying so, which left
//! retention guessing which file was in use.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::cleanup::prune;
use super::sink::report;
use crate::output::fmt::file_names::RotatedName;

/// How long a failed rotation waits before scanning retention again; the open is retried on every
/// write, but a directory scan per log line while the next period stays unopenable is waste.
const FAILED_PRUNE_COOLDOWN: Duration = Duration::from_secs(60);

/// Opens `path` for appending, creating it, and its directory when missing, as the appender did.
pub(crate) fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    options.open(path).or_else(|first| match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() && !parent.exists() => {
            std::fs::create_dir_all(parent)?;
            options.open(path)
        }
        _ => Err(first),
    })
}

/// Opens a dated file for appending. A symbolic link is refused: it could point at another dated
/// file of this output, which retention, matching by name, would then delete while it is open.
fn open_dated(path: &Path) -> io::Result<File> {
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a dated log file must not be a symbolic link; retention cannot tell it from the file \
             it points to",
        ));
    }
    open_append(path)
}

/// A dated output's file, rotated at each period boundary (UTC), with optional retention.
///
/// The open file changes only when a write at or past the boundary opens the next period's file.
/// When that open fails the output keeps writing the file it has, reports the failure on stderr
/// once for each newer period that fails (not again for an older one after the clock steps
/// back), and tries again on every later write: the writes run on the non-blocking
/// worker thread, so a failing `open` costs no request thread anything, and the rotation recovers
/// with the first write after the cause is fixed instead of a whole period later. Retention runs
/// when the output opens, after a successful rotation, and after the first failed rotation of a
/// cooldown interval (later failed writes retry the open without rescanning the directory): a
/// full disk is a common cause of the failed open, so freeing old files cannot wait for the next
/// period. Only
/// periods older than the open file are candidates then, so the open file, the failed period and
/// newer files stay. A clock stepped back keeps the open file until the clock passes the boundary
/// again: the period never goes backwards.
#[derive(Debug)]
pub(crate) struct RotatingFile {
    directory: PathBuf,
    name: RotatedName,
    /// Files kept, the open one included; `None` keeps every file.
    keep: Option<usize>,
    file: File,
    /// The open file's name in `directory`.
    open: String,
    /// The boundary at or after which a write opens the next period's file.
    next_rotation: u64,
    /// The newest date key whose open failed and was reported, until an open succeeds.
    failed: Option<u64>,
    /// When retention last ran on a failed rotation, for the cooldown between failed scans.
    failed_prune_at: Option<Instant>,
}

impl RotatingFile {
    /// Opens the current period's file in `directory` and applies retention once.
    pub(crate) fn open(
        directory: PathBuf,
        name: RotatedName,
        keep: Option<usize>,
    ) -> io::Result<Self> {
        Self::open_at(directory, name, keep, now_seconds())
    }

    fn open_at(
        directory: PathBuf,
        name: RotatedName,
        keep: Option<usize>,
        now: u64,
    ) -> io::Result<Self> {
        let open = name.file_name(name.key_at(now));
        let file = open_dated(&directory.join(&open))?;
        let rotating = Self {
            next_rotation: next_boundary(now, name.period_seconds()),
            directory,
            name,
            keep,
            file,
            open,
            failed: None,
            failed_prune_at: None,
        };
        rotating.prune()?;
        Ok(rotating)
    }

    /// Writes `bytes` at `now` (seconds since the epoch), opening the next period's file first
    /// when `now` reached the boundary.
    fn write_at(&mut self, now: u64, bytes: &[u8]) -> io::Result<usize> {
        if now >= self.next_rotation {
            self.rotate(now);
        }
        self.file.write(bytes)
    }

    fn rotate(&mut self, now: u64) {
        let key = self.name.key_at(now);
        let next = self.name.file_name(key);
        match open_dated(&self.directory.join(&next)) {
            Ok(file) => {
                // Writes to a `File` are unbuffered; the old one has nothing left to flush.
                self.file = file;
                self.open = next;
                self.next_rotation = next_boundary(now, self.name.period_seconds());
                self.failed = None;
                self.failed_prune_at = None;
                if let Err(error) = self.prune() {
                    self.report_prune_failure(&error);
                }
            }
            Err(error) => {
                if self.failed.is_none_or(|reported| key > reported) {
                    self.failed = Some(key);
                    report(format_args!(
                        "opening log file `{}` failed, still writing `{}`: {error}",
                        self.directory.join(&next).display(),
                        self.open
                    ));
                }
                if self
                    .failed_prune_at
                    .is_none_or(|at| at.elapsed() >= FAILED_PRUNE_COOLDOWN)
                {
                    self.failed_prune_at = Some(Instant::now());
                    if let Err(error) = self.prune_failed_period() {
                        self.report_prune_failure(&error);
                    }
                }
            }
        }
    }

    fn report_prune_failure(&self, error: &io::Error) {
        report(format_args!(
            "removing old log files in `{}` failed: {error}",
            self.directory.display()
        ));
    }

    fn prune(&self) -> io::Result<()> {
        match self.keep {
            Some(keep) => prune(&self.directory, &self.name, &self.open, None, keep),
            None => Ok(()),
        }
    }

    /// Runs retention after a failed rotation, considering only periods older than the open one:
    /// the failed period and every newer file stay untouched, while old files are still freed
    /// when the disk is full or permissions block the new file.
    fn prune_failed_period(&self) -> io::Result<()> {
        let Some(open_key) = self.name.date_key(&self.open) else {
            return Ok(());
        };
        match self.keep {
            Some(keep) => prune(
                &self.directory,
                &self.name,
                &self.open,
                Some(open_key),
                keep,
            ),
            None => Ok(()),
        }
    }
}

impl Write for RotatingFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_at(now_seconds(), bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// The first multiple of `period` after `now`.
fn next_boundary(now: u64, period: NonZeroU64) -> u64 {
    (now / period)
        .saturating_add(1)
        .saturating_mul(period.get())
}

/// Seconds since the epoch: the one clock read of the file outputs, once per write.
#[expect(
    clippy::disallowed_methods,
    reason = "the rotation clock: file names carry the UTC date of the system clock, as \
              tracing-appender's rolling named them; this dependency-light L0 crate sits below \
              aster_forge_utils and has no Clock to inject"
)]
pub(crate) fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests;
