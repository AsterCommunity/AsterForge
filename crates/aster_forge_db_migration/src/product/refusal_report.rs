//! The report a refusing migration helper writes into `DbErr::Migration` (#514): the error's
//! summary, then the refused items one per line, capped, then how many more. It reaches the
//! operator through the startup error's `operator_detail()` only, so it may name stored values;
//! the error's `Display` never does.

use std::fmt::{self, Write as _};

/// The most items a [`RefusalReport`] lists; the error itself holds them all.
pub const REFUSAL_REPORT_LINES: usize = 100;

/// A refusal report for the operator: built from the error's summary, then
/// [`list`](Self::list)ed. Every refused item is one line: a line break or other control
/// character an item writes (a stored value) is escaped, so no item can forge a line.
///
/// ```
/// use aster_forge_db_migration::{REFUSAL_REPORT_LINES, RefusalReport};
///
/// // A stored name with a line break: it stays on its line.
/// let refused = (1..=102).map(|id| format!("id {id} (a\nforged)"));
/// let report = RefusalReport::new("102 rows were refused")
///     .list("- ", refused)
///     .into_string();
/// assert_eq!(report.lines().count(), 1 + REFUSAL_REPORT_LINES + 1);
/// assert!(report.ends_with("\n- and 2 more"));
/// assert!(report.contains("\n- id 1 (a\\nforged)\n"), "{report}");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalReport(String);

impl RefusalReport {
    /// A report starting with `summary`: the error's `Display`, with what the caller adds (its
    /// causes, the operator's next step). The summary is the caller's own text, written as is.
    #[must_use]
    pub fn new(summary: impl Into<String>) -> Self {
        Self(summary.into())
    }

    /// Appends one line per item, `indent` then the item, at most [`REFUSAL_REPORT_LINES`] of
    /// them, then `indent` and how many more there are. Control characters an item writes are
    /// escaped.
    #[must_use]
    pub fn list<I>(mut self, indent: &str, items: I) -> Self
    where
        I: IntoIterator,
        I::Item: fmt::Display,
    {
        let mut items = items.into_iter();
        for item in items.by_ref().take(REFUSAL_REPORT_LINES) {
            self.0.push('\n');
            self.0.push_str(indent);
            #[expect(
                clippy::let_underscore_must_use,
                reason = "writing to a String cannot fail"
            )]
            let _ = write!(Escaped(&mut self.0), "{item}");
        }
        let more = items.count();
        if more > 0 {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "writing to a String cannot fail"
            )]
            let _ = write!(self.0, "\n{indent}and {more} more");
        }
        self
    }

    /// The report's text.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

/// A writer that escapes control characters, so an item stays on its line.
struct Escaped<'a>(&'a mut String);

impl fmt::Write for Escaped<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for character in text.chars() {
            if character.is_control() {
                self.0.extend(character.escape_default());
            } else {
                self.0.push(character);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
