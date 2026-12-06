//! Retention for rotating file outputs: the one cleanup path.
//!
//! tracing-appender's own pruning matches any file that starts with the stem and ends with the
//! extension, so it would delete `aster.backup.log` next to `aster.log`. It is turned off; this
//! module deletes only files named exactly `<stem>.<date>.<ext>` (or `<name>.<date>` without an
//! extension) whose date parses in the rotation's format, in the output's own directory. The file
//! the appender has open is always kept, whatever its date, so a clock stepped back behind older
//! files never deletes it; of the others, the newest by date fill the rest of the count. It runs
//! once when the output opens and again on the first write after each rotation boundary.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_appender::rolling::RollingFileAppender;

use crate::config::file_names::RotatedName;

/// Keeps `keep` rotated files of `name` in `directory`: the open one, whose date key is one of
/// `open`, and the newest `keep - 1` others by date; deletes the rest. Every key in `open` is
/// kept, so when the open file can be one of two, both stay. Only regular files matching the
/// pattern are candidates; anything else, subdirectories included, is left alone.
pub(crate) fn prune(
    directory: &Path,
    name: &RotatedName,
    open: &[u64],
    keep: usize,
) -> io::Result<()> {
    let mut rotated: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        if let Some(key) = file_name.to_str().and_then(|text| name.date_key(text))
            && !open.contains(&key)
        {
            rotated.push((key, entry.path()));
        }
    }
    // The open file takes one place of the count whether or not it exists yet.
    let others = keep.saturating_sub(1);
    if rotated.len() <= others {
        return Ok(());
    }
    rotated.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(*key));
    for (_, path) in rotated.into_iter().skip(others) {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// The appender plus its retention: prunes on the first write at or after each rotation boundary.
///
/// The appender reads the clock itself when it opens and rotates its file, and does not say which
/// file it opened. So the clock is read here on both sides of the appender's own read: the file
/// it opened belongs to one of those two periods, and both are kept. A prune runs only when the
/// appender has certainly rotated (the clock read before its write is past the boundary) and the
/// file it rotated to exists; when it could not open that file it keeps writing the old one, so
/// nothing is pruned until the next boundary. A clock stepped back keeps both on the same file
/// until the clock passes the boundary again.
pub(crate) struct RetainedAppender {
    appender: RollingFileAppender,
    directory: PathBuf,
    name: RotatedName,
    keep: usize,
    next_prune: u64,
}

impl RetainedAppender {
    /// Builds the appender with `build`, which opens the current period's file, and prunes once.
    pub(crate) fn open(
        build: impl FnOnce() -> io::Result<RollingFileAppender>,
        directory: PathBuf,
        name: RotatedName,
        keep: usize,
    ) -> io::Result<Self> {
        let before = now_seconds();
        let appender = build()?;
        let open = [name.key_at(before), name.key_at(now_seconds())];
        prune(&directory, &name, &open, keep)?;
        let next_prune = next_boundary(before, name.period_seconds());
        Ok(Self {
            appender,
            directory,
            name,
            keep,
            next_prune,
        })
    }

    /// Prunes after a write that started at `before` (seconds since the epoch) when that is at or
    /// past the boundary, so the appender rotated during the write; `after` reads the clock once
    /// the write is done. A failure goes to stderr: the writer cannot log through the subscriber
    /// it serves.
    fn after_write(&mut self, before: u64, after: impl FnOnce() -> u64) {
        if before < self.next_prune {
            return;
        }
        self.next_prune = next_boundary(before, self.name.period_seconds());
        let open = [self.name.key_at(before), self.name.key_at(after())];
        let rotated = open
            .iter()
            .any(|key| self.directory.join(self.name.file_name(*key)).is_file());
        if !rotated {
            // The appender could not open the new file and still writes the old one.
            return;
        }
        if let Err(error) = prune(&self.directory, &self.name, &open, self.keep) {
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
        // Read before the appender reads it, so a boundary seen here is one the appender crossed.
        let before = now_seconds();
        let written = self.appender.write(bytes)?;
        self.after_write(before, now_seconds);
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
/// reads it, so the boundaries and the open files computed here bracket the appender's.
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
