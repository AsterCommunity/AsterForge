//! Stand-ins for values a hand-written `Debug` must never print: the SMTP password and mail
//! content (subjects, bodies, placeholder values), which can carry one-time codes and links.

use std::fmt;

/// Formats as `<redacted>` in place of the value it hides.
pub(crate) struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}
