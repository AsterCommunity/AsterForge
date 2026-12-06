//! Stand-ins for values a hand-written `Debug` must never print: the SMTP password and mail
//! content (subjects, bodies, placeholder values), which can carry one-time codes and links.

use std::fmt;

/// Formats as `<redacted>` in place of the value it hides.
pub(crate) struct Redacted;

impl Redacted {
    /// `Some(<redacted>)` when the hidden value is set, `None` otherwise: whether a secret is
    /// configured is useful to see, the secret is not.
    pub(crate) const fn presence(is_set: bool) -> Option<Self> {
        if is_set { Some(Self) } else { None }
    }
}

impl fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}
