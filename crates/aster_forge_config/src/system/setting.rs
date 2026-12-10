//! One typed declaration per runtime setting (#512): [`ConfigKey`].
//!
//! A setting's key, its type, its default, how a saved value is checked and how a stored value is
//! read all come from one declaration in a
//! [`define_config_group!`](crate::define_config_group) its registry lists, so the write check and
//! the read cannot disagree, no definition lacks its write check, and no key is read that its
//! registry does not declare with that type (#613):
//!
//! ```
//! use aster_forge_config::{
//!     define_config_group, define_config_registry,
//!     system::{ConfigReadError, SyncConfigSnapshot},
//! };
//! use aster_forge_utils::setting::{Bounded, Bounds, CountBounds, Switch};
//!
//! /// Days a deleted item stays in the trash: 1 to 3650.
//! enum RetentionDays {}
//! impl Bounds for RetentionDays {
//!     const MIN: u64 = 1;
//!     const MAX: u64 = 3650;
//!     const NAME: &'static str = "retention (days)";
//! }
//! impl CountBounds for RetentionDays {}
//!
//! define_config_registry! {
//!     pub static REGISTRY: ConfigRegistry<Product> = [STORAGE];
//! }
//! define_config_group! {
//!     pub const STORAGE: ConfigGroup<Product>;
//!     pub const TRASH_RETENTION_DAYS: Bounded<RetentionDays> =
//!         ("trash_retention_days", Bounded::new::<7>)
//!             .i18n("trash_retention_label", "trash_retention_desc")
//!             .in_category("storage")
//!             .described("Days before deleted items are purged");
//!     pub const SIGNUP_OPEN: Switch = ("signup_open", || Switch::from(false))
//!         .in_category("auth")
//!         .described("Whether visitors can sign up");
//! }
//!
//! // Inside a `DerivedConfig` build function:
//! fn trash_days(values: &SyncConfigSnapshot<Product>) -> Result<u32, ConfigReadError> {
//!     Ok(TRASH_RETENTION_DAYS.read(values)?.get())
//! }
//! # fn main() {
//! # assert_eq!(trash_days(&SyncConfigSnapshot::default()).unwrap(), 7);
//! # let lookup = REGISTRY.lookup(std::collections::HashMap::<String, String>::new());
//! # assert_eq!(REGISTRY.normalize_value(&lookup, "trash_retention_days", " 30 ").unwrap().as_str(), "30");
//! # assert!(REGISTRY.normalize_value(&lookup, "trash_retention_days", "-3").is_err());
//! # }
//! ```

use std::error::Error;
use std::fmt::{self, Display};
use std::marker::PhantomData;
use std::str::FromStr;

use aster_forge_crypto::{CryptoError, SecretEnvelope};
use aster_forge_utils::avatar::GravatarBaseUrl;
use aster_forge_utils::setting::{Bounded, Bounds, FiniteF32, Switch};
use aster_forge_utils::url::PublicSiteOrigins;
use aster_forge_validation::display::{DisplayText, PublicAssetUrl, TextBounds};
use aster_forge_validation::email::policy::EmailPolicyList;

use crate::{
    BoxedError, ConfigValueProblem,
    system::{
        ConfigDeclaration, ConfigDefinition, ConfigGroupMember, ConfigReadError, ConfigValueLookup,
        ConfigValueType,
    },
};

/// A type a runtime setting holds: parsed from its stored text (`FromStr`, whose error never
/// contains the input, in its `Display` or its `Debug`: the error is the source of
/// [`ConfigCoreError::InvalidTypedValue`](crate::ConfigCoreError::InvalidTypedValue), whose
/// `Debug` shows it) and stored as its `Display`, which `FromStr` reads back. The stored form
/// must fit `VALUE_TYPE` (`true`/`false` for a boolean, a JSON array of strings for a string
/// array); `testing::assert_setting_round_trips` (feature `test-support`) checks both.
/// `VALUE_TYPE` is the stored shape the registry and the admin API know it by.
///
/// Forge implements it for [`Bounded`] and [`FiniteF32`] (numbers), [`Switch`] and `bool`
/// (booleans; `bool` takes only `true` and `false`), `String` and [`MultilineText`] (stored as
/// given), [`StringList`], and Forge's own settings: [`GravatarBaseUrl`], [`PublicSiteOrigins`],
/// [`DisplayText`], [`PublicAssetUrl`] and [`EmailPolicyList`] here, [`SealedSecret`] for a
/// setting stored sealed, the mail settings in
/// `aster_forge_mail`. A closed set of values is an `aster_forge_macros::str_enum!` type plus one
/// `SettingValue` impl (`VALUE_TYPE` `StringEnum`). A setting with other rules of its own (an
/// origin list, a trimmed text) is a type of the product's with its own `FromStr`, `Display` and
/// `VALUE_TYPE`.
pub trait SettingValue: FromStr<Err: Error + Send + Sync + 'static> + Display + 'static {
    /// How the value is stored and shown.
    const VALUE_TYPE: ConfigValueType;

    /// Whether the value is stored sealed: its stored form is a secret envelope, never the
    /// secret (only [`SealedSecret`] says so). A sealed setting is sensitive, and the registry
    /// refuses it on the request path (`value_to_storage_for_key`): the product seals the value
    /// and checks the envelope with `normalize_value` (#522).
    const SEALED: bool = false;
}

impl<B: Bounds> SettingValue for Bounded<B> {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Number;
}

impl SettingValue for FiniteF32 {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Number;
}

impl SettingValue for Switch {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Boolean;
}

impl SettingValue for bool {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Boolean;
}

/// Stored exactly as given: no trimming. A text with rules (trimmed, lower-cased, bounded) is a
/// type of its own.
impl SettingValue for String {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

impl SettingValue for GravatarBaseUrl {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

impl SettingValue for PublicSiteOrigins {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringArray;
}

impl<B: TextBounds> SettingValue for DisplayText<B> {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

impl<B: TextBounds> SettingValue for PublicAssetUrl<B> {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

impl SettingValue for EmailPolicyList {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringArray;
}

/// A setting stored sealed (#522): not set (stored as the empty text) or a well-formed secret
/// envelope ([`SecretEnvelope`]), never the secret itself. Its check accepts nothing else, so a
/// write path that forgot to seal is refused instead of storing plaintext as a checked value.
/// The product checks the plaintext by its own rules, seals it (`SecretSealer::seal`) and passes
/// the envelope to `ConfigRegistry::normalize_value`; reading opens it with the product's key.
///
/// ```
/// use aster_forge_config::system::{SealedSecret, SettingValue};
///
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SIGNING_KEY: SealedSecret = ("signing_key", SealedSecret::default);
/// }
/// # fn main() {
/// let lookup = REGISTRY.lookup(std::collections::HashMap::<String, String>::new());
/// assert!(REGISTRY.normalize_value(&lookup, "signing_key", "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw").is_ok());
/// assert!(REGISTRY.normalize_value(&lookup, "signing_key", "-----BEGIN PRIVATE KEY-----").is_err());
/// assert!(REGISTRY.get("signing_key").is_some_and(|definition| definition.is_sensitive()));
/// assert!(SealedSecret::SEALED);
/// # }
/// ```
///
/// `Debug` hides the envelope.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SealedSecret(Option<SecretEnvelope>);

impl SealedSecret {
    /// The envelope, or `None` when nothing is set.
    #[must_use]
    pub const fn envelope(&self) -> Option<&SecretEnvelope> {
        self.0.as_ref()
    }
}

impl From<SecretEnvelope> for SealedSecret {
    fn from(envelope: SecretEnvelope) -> Self {
        Self(Some(envelope))
    }
}

/// The empty text is "not set"; anything else must be a well-formed envelope.
impl FromStr for SealedSecret {
    type Err = CryptoError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty() {
            return Ok(Self(None));
        }
        SecretEnvelope::parse(value).map(|envelope| Self(Some(envelope)))
    }
}

impl Display for SealedSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .as_ref()
            .map_or(Ok(()), |envelope| formatter.write_str(envelope.as_str()))
    }
}

impl fmt::Debug for SealedSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SealedSecret")
            .field("set", &self.0.is_some())
            .finish()
    }
}

impl SettingValue for SealedSecret {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
    const SEALED: bool = true;
}

/// A multi-line text, stored as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct MultilineText(pub String);

impl FromStr for MultilineText {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(value.to_owned()))
    }
}

impl Display for MultilineText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for MultilineText {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Multiline;
}

/// A list of strings, stored as a JSON array of strings. A refusal says what is wrong with the
/// JSON ([`ConfigValueProblem`]), never quoting it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct StringList(pub Vec<String>);

impl FromStr for StringList {
    type Err = ConfigValueProblem;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        crate::system::value::string_array(value).map(Self)
    }
}

impl Display for StringList {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json = serde_json::to_string(&self.0).map_err(|_| fmt::Error)?;
        formatter.write_str(&json)
    }
}

impl SettingValue for StringList {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringArray;
}

/// A runtime setting of the registry `R`: its key, its type `T` and its default, read with
/// [`Self::read`]. Declared only by [`define_config_group!`](crate::define_config_group), in a
/// group its registry lists, together with the registry's definition of it (#613), and `R` is
/// that registry's marker type: a key reads only the values of its own registry
/// ([`ConfigValueLookup<R>`]), so a key that another registry declares over the same stored key,
/// with another type, does not read this registry's cache:
///
/// ```compile_fail,E0277
/// use aster_forge_config::system::SyncRuntimeConfig;
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SECURITY: bool = ("smtp_security", || true);
/// }
/// aster_forge_config::define_config_registry! {
///     static SHADOW_REGISTRY: ConfigRegistry<Shadow> = [SHADOW_SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SHADOW_SETTINGS: ConfigGroup<Shadow>;
///     const SHADOW: String = ("smtp_security", String::new);
/// }
/// fn main() {
///     let _ = SECURITY;
///     let cache = SyncRuntimeConfig::<Product>::load_at_startup(Vec::new()).into_config();
///     let _ = SHADOW.read(&*cache);
/// }
/// ```
///
/// (its own registry's key reads it:)
///
/// ```
/// use aster_forge_config::system::SyncRuntimeConfig;
/// aster_forge_config::define_config_registry! {
///     static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SETTINGS: ConfigGroup<Product>;
///     const SECURITY: bool = ("smtp_security", || true);
/// }
/// aster_forge_config::define_config_registry! {
///     static SHADOW_REGISTRY: ConfigRegistry<Shadow> = [SHADOW_SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     const SHADOW_SETTINGS: ConfigGroup<Shadow>;
///     const SHADOW: String = ("smtp_security", String::new);
/// }
/// fn main() {
///     let _ = SHADOW;
///     let cache = SyncRuntimeConfig::<Product>::load_at_startup(Vec::new()).into_config();
///     let _ = SECURITY.read(&*cache);
/// }
/// ```
///
/// Nor can any code but a group's declaration make a key of it, wherever it sits: minting takes
/// the group's token, whose field is private to the module the group's macro generates, and the
/// registry's grant to that token ([`ConfigGroupMember`](crate::system::ConfigGroupMember)). Not
/// in the module that declares the group:
///
/// ```compile_fail,E0423
/// use aster_forge_config::system::ConfigKey;
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     pub const SETTINGS: ConfigGroup<Product>;
///     pub const SITE_NAME: String = ("site_name", String::new);
/// }
/// const SHADOW: ConfigKey<String, Product> =
///     ConfigKey::__declare(&SETTINGS::GroupToken(()), "site_name", String::new);
/// # fn main() {}
/// ```
///
/// (given a token, the same call compiles there:)
///
/// ```
/// use aster_forge_config::system::ConfigKey;
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     pub const SETTINGS: ConfigGroup<Product>;
///     pub const SITE_NAME: String = ("site_name", String::new);
/// }
/// const fn shadow(token: &SETTINGS::GroupToken) -> ConfigKey<String, Product> {
///     ConfigKey::__declare(token, "site_name", String::new)
/// }
/// # fn main() {}
/// ```
///
/// Not in a module inside it:
///
/// ```compile_fail,E0423
/// use aster_forge_config::system::ConfigKey;
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     pub const SETTINGS: ConfigGroup<Product>;
///     pub const SITE_NAME: String = ("site_name", String::new);
/// }
/// mod inner {
///     use super::ConfigKey;
///     pub const SHADOW: ConfigKey<String, super::Product> =
///         ConfigKey::__declare(&super::SETTINGS::GroupToken(()), "site_name", String::new);
/// }
/// # fn main() {}
/// ```
///
/// (given a token, the same call compiles there:)
///
/// ```
/// use aster_forge_config::system::ConfigKey;
/// aster_forge_config::define_config_registry! {
///     pub static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
/// }
/// aster_forge_config::define_config_group! {
///     pub const SETTINGS: ConfigGroup<Product>;
///     pub const SITE_NAME: String = ("site_name", String::new);
/// }
/// mod inner {
///     use super::ConfigKey;
///     pub const fn shadow(token: &super::SETTINGS::GroupToken) -> ConfigKey<String, super::Product> {
///         ConfigKey::__declare(token, "site_name", String::new)
///     }
/// }
/// # fn main() {}
/// ```
///
/// Nor in another crate (a doctest is one), or a sibling module:
///
/// ```compile_fail,E0423
/// use aster_forge_config::system::ConfigKey;
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
///     }
///     aster_forge_config::define_config_group! {
///         pub const SETTINGS: ConfigGroup<Product>;
///         pub const SITE_NAME: String = ("site_name", String::new);
///     }
/// }
/// mod sibling {
///     use super::{ConfigKey, product};
///     pub const SHADOW: ConfigKey<String, product::Product> =
///         ConfigKey::__declare(&product::SETTINGS::GroupToken(()), "site_name", String::new);
/// }
/// # fn main() {}
/// ```
///
/// (given a token, the same call compiles there: making the token is what fails above:)
///
/// ```
/// use aster_forge_config::system::ConfigKey;
/// mod product {
///     aster_forge_config::define_config_registry! {
///         pub static REGISTRY: ConfigRegistry<Product> = [SETTINGS];
///     }
///     aster_forge_config::define_config_group! {
///         pub const SETTINGS: ConfigGroup<Product>;
///         pub const SITE_NAME: String = ("site_name", String::new);
///     }
/// }
/// mod sibling {
///     use super::{ConfigKey, product};
///     pub const fn shadow(
///         token: &product::SETTINGS::GroupToken,
///     ) -> ConfigKey<String, product::Product> {
///         ConfigKey::__declare(token, "site_name", String::new)
///     }
/// }
/// # fn main() {}
/// ```
pub struct ConfigKey<T, R> {
    key: &'static str,
    default: fn() -> T,
    registry: PhantomData<fn() -> R>,
}

impl<T: SettingValue, R> ConfigKey<T, R> {
    /// The setting stored under `key`, with the value `default` returns when none is stored.
    #[must_use]
    pub(crate) const fn new(key: &'static str, default: fn() -> T) -> Self {
        Self {
            key,
            default,
            registry: PhantomData,
        }
    }

    /// The key [`define_config_group!`](crate::define_config_group) declares; only the macro
    /// calls it (an exported macro expands in the product's crate, so this cannot be
    /// crate-private). It takes the group's token, which only the group macro's output can make,
    /// and reads the grant of the registry of `R` to that token, which only the registry's
    /// declaration can make ([`ConfigGroupMember`](crate::system::ConfigGroupMember)).
    #[doc(hidden)]
    #[must_use]
    pub const fn __declare<G: ConfigGroupMember<R>>(
        _token: &G,
        key: &'static str,
        default: fn() -> T,
    ) -> Self {
        crate::system::GroupGrant::confirm(G::GRANT);
        Self::new(key, default)
    }

    /// The stored key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The default value.
    #[must_use]
    pub fn default_value(&self) -> T {
        (self.default)()
    }

    /// The setting's value in `lookup`: the default when nothing is stored, and a
    /// [`ConfigReadError`] naming the key when the stored value does not parse. It logs nothing.
    /// Read settings in a [`DerivedConfig`](crate::system::DerivedConfig) build function, which refuses
    /// startup on such a value and keeps the last good value while running.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigReadError`] when the stored value does not parse.
    pub fn read<L>(&self, lookup: &L) -> Result<T, ConfigReadError>
    where
        L: ConfigValueLookup<R> + ?Sized,
    {
        match super::registry::stored(lookup, self.key) {
            None => Ok(self.default_value()),
            Some(stored) => stored
                .parse()
                .map_err(|source| ConfigReadError::new(self.key, Box::new(source))),
        }
    }

    /// The setting's declaration, which [`define_config_group!`](crate::define_config_group)
    /// builds: its key, value type, default and write check come from this key, the rest is
    /// private system metadata set with the declaration's builder methods
    /// ([`ConfigDeclaration::i18n`], [`ConfigDeclaration::in_category`], ...).
    #[doc(hidden)]
    #[must_use]
    pub const fn declaration(&'static self) -> ConfigDeclaration<R> {
        ConfigDeclaration::of(ConfigDefinition::of(
            self.key,
            T::VALUE_TYPE,
            T::SEALED,
            self,
        ))
    }
}

impl<T, R> fmt::Debug for ConfigKey<T, R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigKey")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// What the registry needs of a setting, whatever its type: its default and its write check.
/// Implemented only by [`ConfigKey`].
pub(crate) trait StoredSetting: Sync {
    /// The default, as it is stored.
    fn default_storage(&self) -> String;

    /// `value` parsed as the setting's type and stored as its `Display`.
    fn normalize(&self, value: &str) -> Result<String, BoxedError>;
}

impl<T: SettingValue, R> StoredSetting for ConfigKey<T, R> {
    fn default_storage(&self) -> String {
        self.default_value().to_string()
    }

    fn normalize(&self, value: &str) -> Result<String, BoxedError> {
        value
            .parse::<T>()
            .map(|parsed| parsed.to_string())
            .map_err(|error| Box::new(error) as BoxedError)
    }
}

#[cfg(test)]
mod tests;
