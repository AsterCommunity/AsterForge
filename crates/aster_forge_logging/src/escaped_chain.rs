//! An error Forge does not control the text of, as a field that cannot forge log lines.

use std::error::Error;
use std::fmt;

/// An error and its source chain, each link escaped as a string literal: `"top": "cause"`.
///
/// An error field is normally `error = &e as &dyn std::error::Error` (#307 R6): the outputs write
/// its `Display` and its source chain as they are. That is right for Forge's own errors, whose
/// `Display` is fixed text (#307 R1). It is wrong for an error whose text Forge does not control,
/// where a `\n` or an ANSI escape sequence in the text would end the record and start a forged
/// one in text output, or recolour the operator's terminal. Log such an error as
/// `error = ?EscapedChain::new(&e)`:
///
/// ```
/// use aster_forge_logging::{EscapedChain, debug};
///
/// # let error = std::io::Error::other("product says\nERROR forged record");
/// debug!(error = ?EscapedChain::new(&error), "product callback failed");
/// ```
///
/// Use it for:
///
/// - **product errors**: the `E` of a callback or trait a product implements (an outbox
///   `deliver` or `mark_sent`, a config store or reload callback, an event subscription source);
/// - **third-party and provider text**: an error of a dependency or a remote service that Forge
///   logs without wrapping it in an error type of its own.
///
/// Escaping keeps the text from forging lines; it does not make the text safe to read. Text
/// Forge does not control may still hold personal data or a secret: log such an error at DEBUG
/// at most, and where its text can echo a request or a reply (a driver error quoting the
/// command, an SMTP reply quoting an address), log a classification (`error_kind`) instead of
/// the error.
///
/// Every link appears, outermost first, joined by `": "`. Formatting runs only when the event is
/// enabled.
#[derive(Clone, Copy)]
pub struct EscapedChain<'a>(&'a (dyn Error + 'static));

impl<'a> EscapedChain<'a> {
    /// The chain of `error`.
    #[must_use]
    pub const fn new(error: &'a (dyn Error + 'static)) -> Self {
        Self(error)
    }
}

impl fmt::Debug for EscapedChain<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut link = Some(self.0);
        let mut separator = "";
        while let Some(error) = link {
            write!(formatter, "{separator}{:?}", error.to_string())?;
            separator = ": ";
            link = error.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
