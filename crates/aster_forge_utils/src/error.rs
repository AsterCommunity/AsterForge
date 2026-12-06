//! The operator-only view of a startup error (#305, #307).

use std::error::Error;

/// Returns the hidden inner error of one link of a chain, when the link keeps one away from its
/// `Display`, `Debug` and `source()` (a driver error behind a redacting newtype, a loader's
/// parse error).
pub type RevealHidden = for<'e> fn(&'e (dyn Error + 'static)) -> Option<&'e (dyn Error + 'static)>;

/// The full diagnostic of an error that stops a service at startup, for the operator: the error,
/// every cause, and the text each link hides from its own `Display`, `Debug` and `source()`
/// (the failed SQL statement's message, a legacy import's refusal, a configuration parse error).
/// It renders through `Display`; a startup error type returns it from an `operator_detail()`
/// method, which keeps every use visible in review and greppable.
///
/// **For the operator at startup only (stderr or the startup log). Never return it to a client,
/// an HTTP response, an API body or any user-facing surface: it may quote SQL, values and
/// secrets.** Its `Debug` shows only the error's own (redacted) `Debug`.
///
/// `Display` writes each link of the chain, separated by `: `. For a link [`Self::revealing`]
/// opens, it writes the hidden error after the link; the chain then continues with the link's
/// `source()`, or with the hidden error's own sources when the link has none.
pub struct OperatorDetail<'a> {
    error: &'a (dyn Error + 'static),
    reveal: Option<RevealHidden>,
}

impl<'a> OperatorDetail<'a> {
    /// The detail of `error`: its chain, with nothing hidden revealed until
    /// [`Self::revealing`].
    #[must_use]
    pub const fn new(error: &'a (dyn Error + 'static)) -> Self {
        Self {
            error,
            reveal: None,
        }
    }

    /// Writes, for every link `reveal` opens, the error that link hides.
    #[must_use]
    pub const fn revealing(mut self, reveal: RevealHidden) -> Self {
        self.reveal = Some(reveal);
        self
    }
}

impl std::fmt::Display for OperatorDetail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.error)?;
        let mut link = self.error;
        loop {
            let hidden = self.reveal.and_then(|reveal| reveal(link));
            if let Some(hidden) = hidden {
                write!(formatter, ": {hidden}")?;
            }
            let Some(next) = link.source().or_else(|| hidden.and_then(Error::source)) else {
                return Ok(());
            };
            write!(formatter, ": {next}")?;
            link = next;
        }
    }
}

impl std::fmt::Debug for OperatorDetail<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("OperatorDetail")
            .field(&self.error)
            .finish()
    }
}

#[cfg(test)]
mod tests;
