//! Retention for rotating file outputs: the one cleanup path.
//!
//! tracing-appender's own pruning matches any file that starts with the stem and ends with the
//! extension, so it would delete `aster.backup.log` next to `aster.log`; it is not used. This
//! module deletes only files named exactly `<stem>.<date>.<ext>` (or `<name>.<date>` without an
//! extension) whose date parses in the rotation's format, in the output's own directory, and
//! never the file the output has open, whatever its date. Of the others, the newest by date fill
//! the rest of the count. [`RotatingFile`](super::rotating::RotatingFile) runs it when the output
//! opens, after each successful rotation, and after a failed rotation (where only periods older
//! than the open file are candidates).

use std::io;
use std::path::{Path, PathBuf};

use crate::output::fmt::file_names::RotatedName;

/// Keeps `keep` rotated files of `name` in `directory`: the open one, and the newest `keep - 1`
/// others by date; deletes the rest. With `older_than` set, only dates strictly before that key
/// are candidates, so a failed rotation never deletes its target period or any newer file. Only
/// regular files matching the pattern are candidates; anything else, subdirectories included,
/// is left alone.
pub(crate) fn prune(
    directory: &Path,
    name: &RotatedName,
    open: &str,
    older_than: Option<u64>,
    keep: usize,
) -> io::Result<()> {
    let mut rotated: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(text) = file_name.to_str() else {
            continue;
        };
        if text != open
            && let Some(key) = name.date_key(text)
            && older_than.is_none_or(|limit| key < limit)
        {
            rotated.push((key, entry.path()));
        }
    }
    // The open file takes one place of the count.
    let others = keep.saturating_sub(1);
    if rotated.len() <= others {
        return Ok(());
    }
    // Oldest first, so a failure part way leaves the newer files.
    rotated.sort_unstable_by_key(|(key, _)| *key);
    let surplus = rotated.len().saturating_sub(others);
    for (_, path) in rotated.into_iter().take(surplus) {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
