//! [`ConfigReadError`]: a stored runtime setting that does not parse into its type (#478, #512).

use std::error::Error;

/// A stored runtime setting that does not parse into its type.
///
/// `Display` names the key, never the stored text; the type's parse error is the `source()`,
/// which says which rule the value broke (`SettingError`: the setting and its range). Print the
/// whole chain to the operator: the key alone does not say what to fix.
#[derive(thiserror::Error)]
#[error("the stored value of {key} is invalid")]
pub struct ConfigReadError {
    key: &'static str,
    #[source]
    source: Box<dyn Error + Send + Sync>,
}

/// The key and the parse error's `Display`, never its `Debug`: a product type's `Debug` may hold
/// the input, its `Display` must not.
impl std::fmt::Debug for ConfigReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigReadError")
            .field("key", &self.key)
            .field("source", &format_args!("{}", self.source))
            .finish()
    }
}

impl ConfigReadError {
    /// A refusal of the value stored under `key`, with the type's parse error.
    pub(crate) fn new(key: &'static str, source: Box<dyn Error + Send + Sync>) -> Self {
        Self { key, source }
    }

    /// The refused key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }
}
