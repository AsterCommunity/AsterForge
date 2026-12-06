//! A product error's chain as an escaped log field.

use std::error::Error;
use std::fmt;

/// Logs a product's error with its whole chain, each link escaped as a string literal
/// (`"top": "cause"`). Forge does not control a product's error text, so a `\n` or an ANSI escape
/// in it would otherwise forge log records in text output; Forge's own errors, whose `Display` is
/// fixed text (#307 R1), are logged as `&dyn Error` (R6). Formatting runs only when the event is
/// enabled.
pub(super) struct EscapedChain<'a>(pub(super) &'a (dyn Error + 'static));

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
