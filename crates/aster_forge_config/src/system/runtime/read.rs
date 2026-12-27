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
    /// A refusal a [`DerivedConfig`](crate::system::DerivedConfig) build function raises for a
    /// combination of stored settings that is valid key by key but not together (a cross-key
    /// validation, such as a runtime policy's own `validate`). `key` names the setting an
    /// operator changes to resolve the refusal; the `source` carries the actionable rule, as a
    /// plain error whose `Display` names no stored value.
    pub fn refused(key: &'static str, source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            key,
            source: source.into(),
        }
    }

    /// The refused key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The type's parse error, for [`ConfigCoreError::InvalidTypedValue`](crate::ConfigCoreError).
    pub(crate) fn into_source(self) -> Box<dyn Error + Send + Sync> {
        self.source
    }
}
