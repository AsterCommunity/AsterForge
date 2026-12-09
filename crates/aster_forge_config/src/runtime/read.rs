//! Typed runtime settings (#478): a stored value is parsed into its type, or refused with an
//! error that names the key and never the stored text.
//!
//! The types are those of `aster_forge_utils::setting` (`Bounded<B>` for a number in a range,
//! `Switch`, `FiniteF32`), Forge's own settings built on them (`aster_forge_auth::TokenLifetime`,
//! ...), `bool` for a strict `true`/`false`, `String`, or any product type that implements
//! `FromStr` with an error whose `Display` never contains the input.

use std::error::Error;
use std::fmt::Display;
use std::str::FromStr;

use crate::{ConfigCoreError, ConfigValueLookup, Result};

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
    /// The refused key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }
}

/// The setting `key` of `lookup` as a `T`: `default` when no value is stored, and a
/// [`ConfigReadError`] naming `key` when the stored value does not parse. It logs nothing.
///
/// Read settings in a [`DerivedConfig`](crate::DerivedConfig) build function, which refuses
/// startup on an invalid stored value and keeps the last good value on a reload:
///
/// ```
/// use aster_forge_config::{ConfigReadError, SyncConfigSnapshot, read_parsed};
/// use aster_forge_utils::setting::{Bounded, Positive, Switch};
///
/// struct Limits {
///     page_size: Bounded<Positive>,
///     public_listing: Switch,
/// }
///
/// fn limits(values: &SyncConfigSnapshot) -> Result<Limits, ConfigReadError> {
///     Ok(Limits {
///         page_size: read_parsed(values, "page_size", Bounded::new::<50>())?,
///         public_listing: read_parsed(values, "public_listing", Switch::from(false))?,
///     })
/// }
/// # let limits = limits(&SyncConfigSnapshot::default()).unwrap();
/// # assert_eq!((limits.page_size.get::<u64>(), limits.public_listing.get()), (50, false));
/// ```
///
/// # Errors
///
/// Returns a [`ConfigReadError`] when the stored value does not parse.
pub fn read_parsed<T, L>(
    lookup: &L,
    key: &'static str,
    default: T,
) -> std::result::Result<T, ConfigReadError>
where
    T: FromStr,
    T::Err: Error + Send + Sync + 'static,
    L: ConfigValueLookup + ?Sized,
{
    match lookup.get_config_value(key) {
        None => Ok(default),
        Some(stored) => stored.parse().map_err(|source| ConfigReadError {
            key,
            source: Box::new(source),
        }),
    }
}

/// The write-path normalizer of a typed setting: `value` parsed as a `T` and stored in `T`'s
/// form (`Display`), such as `30` for a number given ` 30 `. It has the shape of a
/// [`ConfigNormalizer`](crate::ConfigNormalizer), so a definition takes it as it is:
/// `normalize_fn: Some(normalize_parsed::<Bounded<Positive>>)`.
///
/// The registry checks a value against the definition's declared type before the normalizer
/// runs. A [`Switch`](aster_forge_utils::setting::Switch) setting reads `yes`, `on` and `1` only
/// if its definition is string-typed: a boolean-typed definition accepts exactly `true` and
/// `false`, stored without surrounding whitespace, which both `bool` and `Switch` read.
///
/// # Errors
///
/// Returns [`ConfigCoreError::RejectedValue`] naming `key`, with the parse error as its source,
/// when `value` does not parse.
pub fn normalize_parsed<T>(
    _lookup: &dyn ConfigValueLookup,
    key: &str,
    value: &str,
) -> Result<String>
where
    T: FromStr + Display,
    T::Err: Error + Send + Sync + 'static,
{
    value
        .parse::<T>()
        .map(|parsed| parsed.to_string())
        .map_err(|source| ConfigCoreError::rejected_value(key, source))
}
