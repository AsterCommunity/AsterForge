//! Error type shared by the configuration core.
//!
//! Product services map these errors into their own public API error codes at
//! the boundary. The core deliberately keeps variants small and transport
//! neutral so it can be reused by HTTP services, CLI tools, workers, and tests.

use aster_forge_utils::json::JsonCodecError;

use crate::{ValidatableConfig, system::ConfigReadError, system::ConfigValueType};

/// Result type returned by configuration-core operations.
pub type Result<T> = std::result::Result<T, ConfigCoreError>;

/// Another crate's or a product's own error, carried as the source of a [`ConfigCoreError`].
/// Products downcast it back to their type to map it (`source.downcast_ref::<AppError>()`).
pub type BoxedError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Error returned by configuration-core helpers.
///
/// `Display` is fixed text: it names config keys, setting names and the rule a value broke,
/// never the value itself. A wrapped cause (a section's or a product's own error) is the
/// `source()`.
#[derive(Debug, thiserror::Error)]
pub enum ConfigCoreError {
    /// A runtime config value broke one of Forge's value rules.
    #[error("config {key} {problem}")]
    InvalidValue {
        /// The config key.
        key: String,
        /// The rule the value broke.
        problem: ConfigValueProblem,
    },
    /// A value broke the storage rules of its declared type, checked where no key is known
    /// ([`validate_storage_value`](crate::system::validate_storage_value),
    /// [`ConfigValue::to_storage_for_type`](crate::system::ConfigValue::to_storage_for_type)). The
    /// registry reports the same refusal as [`Self::InvalidValue`] with the key.
    #[error("{value_type} config value {problem}")]
    InvalidStorageValue {
        /// The declared type.
        value_type: ConfigValueType,
        /// The rule the value broke.
        problem: ConfigValueProblem,
    },
    /// A runtime config value does not parse into its setting's type
    /// ([`ConfigKey`](crate::system::ConfigKey)): a rule the value broke, like [`Self::InvalidValue`], and
    /// classified the same way (a validation error, never a server error). The source is the
    /// type's parse error, such as `aster_forge_utils::setting::SettingError`, which names the
    /// rule and never the value.
    #[error("config {key} is not a valid value of its setting type")]
    InvalidTypedValue {
        /// The config key.
        key: String,
        /// The type's parse error.
        #[source]
        source: BoxedError,
    },
    /// A product's dependency validator refused a runtime config value. The source is the
    /// product's error.
    #[error("config {key} was rejected")]
    RejectedValue {
        /// The config key.
        key: String,
        /// The product's error.
        #[source]
        source: BoxedError,
    },
    /// The registry does not declare the requested key. The key is a field, not part of
    /// `Display`: it comes from the request.
    #[error("unknown config key")]
    UnknownKey {
        /// The requested key.
        key: String,
    },
    /// A setting stored sealed ([`SealedSecret`](crate::system::SealedSecret)) reached the
    /// request path (`value_to_storage_for_key`), which never
    /// writes one: the product checks the plaintext, seals it and passes the envelope to
    /// [`ConfigRegistry::normalize_value`](crate::system::ConfigRegistry::normalize_value). The
    /// key is a field, not part of `Display`: it comes from the request.
    #[error("a sealed config setting is written only as an envelope the product sealed")]
    SealedSetting {
        /// The sealed key.
        key: String,
    },
    /// A key the registry declares was given as a custom key
    /// ([`ConfigRegistry::storage_value`](crate::system::ConfigRegistry::storage_value)): a registered
    /// setting is written only through its write check. The key is a field, not part of
    /// `Display`: it comes from the request.
    #[error("a registered config key cannot be written as a custom key")]
    RegisteredKeyAsCustom {
        /// The registered key.
        key: String,
    },
    /// A registry definition is inconsistent.
    #[error("invalid config definition {key:?}: {problem}")]
    InvalidDefinition {
        /// The definition's key.
        key: &'static str,
        /// The rule the definition broke.
        problem: ConfigDefinitionProblem,
    },
    /// A static configuration setting broke one of Forge's rules.
    #[error("{field} {problem}")]
    InvalidSetting {
        /// The setting, such as `config_sync.endpoint`.
        field: &'static str,
        /// The rule the setting broke.
        problem: ConfigSettingProblem,
    },
    /// A static configuration section refused itself. The source is the section's own typed
    /// error (such as `aster_forge_db::DbError` or `aster_forge_logging::LoggingConfigError`).
    #[error("invalid {section} configuration")]
    InvalidSection {
        /// The section, such as `database`.
        section: &'static str,
        /// The section's error.
        #[source]
        source: BoxedError,
    },
    /// The product's loader could not read or deserialize the configuration
    /// ([`load_config`](crate::load_config)). There is no `source()`: a parse error can quote a
    /// config line, secrets included. The operator reads it at startup through
    /// [`ConfigCoreError::operator_detail`].
    #[error("loading the configuration failed")]
    Load(LoaderError),
    /// A product's store or reload callback failed. The source is the product's error.
    #[error("the config store operation failed")]
    Store(#[source] BoxedError),
    /// A reload notification could not be published or received. The source says which
    /// transport failed and why.
    #[error("config notification failed")]
    Notification(#[source] ConfigNotificationError),
    /// JSON serialization or deserialization failed (a config value, a reload message). The
    /// source shows only `serde_json`'s category and position: its own text can quote the input
    /// ([`JsonCodecError::serde_error`] returns it, never to be logged).
    #[error("config JSON operation failed")]
    Json(#[source] JsonCodecError),
    /// A reload notification payload is longer than the byte bound
    /// ([`MAX_RELOAD_MESSAGE_BYTES`](crate::system::MAX_RELOAD_MESSAGE_BYTES)): it is refused
    /// before parsing, so its keys and values are never decoded.
    #[error("config reload message is longer than {max_bytes} bytes")]
    ReloadMessageTooLarge {
        /// The most bytes a payload may carry.
        max_bytes: usize,
    },
    /// The product namespace leaves no room for its config reload topic:
    /// `<namespace>.config_reload` is longer than a reverse-DNS name may be. A product constant,
    /// not a setting: a product asserts `PRODUCT_NAMESPACE.join("config_reload")` in a test so
    /// this never reaches startup.
    #[error("the product namespace is too long for its config reload topic")]
    ReloadTopic(#[source] aster_forge_utils::reverse_dns::ReverseDnsError),
}

/// The product loader's error inside [`ConfigCoreError::Load`], held so that no `Display`,
/// `Debug` or `source()` of the error shows its text. `Debug` shows only the error's Rust type;
/// [`ConfigCoreError::operator_detail`] is the one way to read the text.
pub struct LoaderError {
    error_type: &'static str,
    raw: BoxedError,
}

impl LoaderError {
    pub(crate) fn new<E>(error: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        Self {
            error_type: std::any::type_name::<E>(),
            raw: Box::new(error),
        }
    }

    /// The Rust type of the loader's error, such as `toml::de::Error`.
    #[must_use]
    pub const fn error_type(&self) -> &'static str {
        self.error_type
    }
}

impl std::fmt::Debug for LoaderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoaderError")
            .field("error_type", &self.error_type)
            .finish_non_exhaustive()
    }
}

/// Opens the loader's error that [`ConfigCoreError::Load`] hides, for
/// [`ConfigCoreError::operator_detail`]; every other link stays as it renders.
fn reveal_loader_error<'e>(
    link: &'e (dyn std::error::Error + 'static),
) -> Option<&'e (dyn std::error::Error + 'static)> {
    match link.downcast_ref::<ConfigCoreError>() {
        Some(ConfigCoreError::Load(loader)) => Some(&*loader.raw),
        _ => None,
    }
}

/// The constructors of the variants with a source take the typed error itself, never text: a
/// product passes its own error type, which it can downcast back when mapping.
impl ConfigCoreError {
    /// The full text of the error and its causes, for the operator at startup only (the
    /// console or the startup log). Never return it to a client or any user-facing surface: for
    /// [`Self::Load`] it includes the loader's message (the line, column and parse reason),
    /// which may quote config values, secrets included. See
    /// [`OperatorDetail`](aster_forge_utils::error::OperatorDetail).
    #[must_use]
    pub fn operator_detail(&self) -> aster_forge_utils::error::OperatorDetail<'_> {
        aster_forge_utils::error::OperatorDetail::new(self).revealing(reveal_loader_error)
    }

    /// The value of `key` broke `problem`.
    #[must_use]
    pub fn invalid_value_of(key: &str, problem: ConfigValueProblem) -> Self {
        Self::InvalidValue {
            key: key.to_owned(),
            problem,
        }
    }

    /// Names `key` in a storage-type refusal ([`Self::InvalidStorageValue`] becomes
    /// [`Self::InvalidValue`]); any other error is returned unchanged. A product's write check
    /// or value conversion that knows the key attaches it this way.
    #[must_use = "returns the error with its key attached"]
    pub fn for_key(self, key: &str) -> Self {
        match self {
            Self::InvalidStorageValue { problem, .. } => Self::invalid_value_of(key, problem),
            other @ (Self::InvalidValue { .. }
            | Self::InvalidTypedValue { .. }
            | Self::RejectedValue { .. }
            | Self::UnknownKey { .. }
            | Self::SealedSetting { .. }
            | Self::RegisteredKeyAsCustom { .. }
            | Self::InvalidDefinition { .. }
            | Self::InvalidSetting { .. }
            | Self::InvalidSection { .. }
            | Self::Load(_)
            | Self::Store(_)
            | Self::Notification(_)
            | Self::Json(_)
            | Self::ReloadMessageTooLarge { .. }
            | Self::ReloadTopic(_)) => other,
        }
    }

    /// A product's dependency validator refused the value of `key`.
    pub fn rejected_value(
        key: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::RejectedValue {
            key: key.into(),
            source: Box::new(source),
        }
    }

    /// A static configuration section refused itself with its own error.
    pub fn invalid_section(
        section: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::InvalidSection {
            section,
            source: Box::new(source),
        }
    }

    /// A product's store or reload callback failed with its own error.
    pub fn store(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Store(Box::new(source))
    }
}

/// A stored setting its typed key refused ([`ConfigReadError`]) is an
/// [`ConfigCoreError::InvalidTypedValue`] for that key, with the type's parse error as the
/// source: a write check or validator that reads a sibling setting uses `?` and keeps the key.
impl From<ConfigReadError> for ConfigCoreError {
    fn from(error: ConfigReadError) -> Self {
        let key = error.key().to_owned();
        Self::InvalidTypedValue {
            key,
            source: error.into_source(),
        }
    }
}

/// Why a runtime config value was refused. The value itself is never included: config values
/// such as email allowlists are personal data, and error text reaches logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigValueProblem {
    /// Not `true` or `false`.
    #[error("must be 'true' or 'false'")]
    NotBoolean,
    /// Not a finite number.
    #[error("must be a finite number")]
    NotFiniteNumber,
    /// Not valid JSON where a JSON array of strings is required.
    #[error(
        "must be a JSON array of strings, but is not valid JSON (line {line}, column {column})"
    )]
    InvalidJson {
        /// The line of the syntax error, from 1.
        line: usize,
        /// The column of the syntax error, from 1.
        column: usize,
    },
    /// Valid JSON, but not an array of strings.
    #[error("must be a JSON array of strings, but is a JSON {found}")]
    NotStringArray {
        /// The JSON type found, such as `object`.
        found: &'static str,
    },
    /// A JSON array with an item that is not a string.
    #[error("must be a JSON array of strings, but has a JSON {found} at index {index}")]
    NonStringItem {
        /// The item's position, from 0.
        index: usize,
        /// The item's JSON type.
        found: &'static str,
    },
    /// A single-select value that is not one of the allowed values.
    #[error("must be one of: {allowed}")]
    NotAllowed {
        /// The allowed values, as the product lists them.
        allowed: &'static str,
    },
    /// An enum-set item that is not one of the allowed values.
    #[error("has an unknown {item} at index {index}")]
    UnknownItem {
        /// What one item is, such as `audit action`.
        item: &'static str,
        /// The item's position, from 0.
        index: usize,
    },
    /// An enum-set item listed twice.
    #[error("has a duplicate {item} at index {index}")]
    DuplicateItem {
        /// What one item is, such as `audit action`.
        item: &'static str,
        /// The position of the repeat, from 0.
        index: usize,
    },
    /// A JSON array given for a key whose type is not an array.
    #[error("must not be an array")]
    ArrayNotSupported,
    /// Longer than a config row stores: a registry default over `SYSTEM_CONFIG_VALUE_MAX_BYTES`
    /// (feature `store`), reported as the store's `InvalidRegistry` (a written value over it is
    /// the store's `ValueTooLarge`).
    #[error("must be at most {max_bytes} bytes")]
    TooLarge {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
}

/// Why a registry definition is inconsistent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigDefinitionProblem {
    /// The category is not among the allowed ones.
    #[error("category {category:?} is not allowed")]
    UnknownCategory {
        /// The definition's category.
        category: &'static str,
    },
}

/// Why a static configuration setting was refused. The setting's value is never included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigSettingProblem {
    /// Empty or only whitespace.
    #[error("must not be empty")]
    Empty,
    /// Zero where a positive value is needed.
    #[error("must not be zero")]
    Zero,
    /// A value this build does not support, such as an unknown backend name.
    #[error("is not supported")]
    Unsupported,
    /// Missing although the selected backend needs it.
    #[error("is required when the backend is {backend}")]
    RequiredForBackend {
        /// The selected backend.
        backend: &'static str,
    },
    /// Set, but this build lacks the Cargo feature it needs.
    #[error("requires the {feature} feature")]
    FeatureNotCompiled {
        /// The feature to enable.
        feature: &'static str,
    },
    /// Set, but another setting it depends on is off.
    #[error("requires {setting}")]
    Requires {
        /// The setting it depends on.
        setting: &'static str,
    },
    /// Not a non-empty single line of at most `max_bytes` bytes.
    #[error("must be non-empty, at most {max_bytes} bytes, and contain no control characters")]
    InvalidText {
        /// The most bytes allowed.
        max_bytes: usize,
    },
    /// Malformed in a way the setting's documentation describes.
    #[error("is invalid")]
    Invalid,
}

/// Why a reload notification could not be published or received. Neither variant's text shows a
/// URL, a credential or Redis's reply.
#[derive(Debug, thiserror::Error)]
pub enum ConfigNotificationError {
    /// The in-memory notifier's channel closed: the notifier that owned the sender is gone, so
    /// no further notification can arrive on it.
    #[error("the notification channel is closed")]
    ChannelClosed,
    /// The subscriber fell behind: the channel dropped `skipped` notifications before this
    /// receive. The periodic reconcile covers what was missed.
    #[error("the notification channel is lagged by {skipped} messages")]
    ChannelLagged {
        /// The number of notifications the channel dropped before this receive.
        skipped: u64,
    },
    /// The Redis Pub/Sub transport failed. A Redis driver failure inside it says whether Redis
    /// was unreachable
    /// ([`RedisDriverError::is_unavailable`](aster_forge_redis::RedisDriverError::is_unavailable)).
    #[cfg(feature = "redis-pubsub")]
    #[error(transparent)]
    Redis(aster_forge_events::RedisEventBusError),
}

impl From<ConfigNotificationError> for ConfigCoreError {
    fn from(error: ConfigNotificationError) -> Self {
        Self::Notification(error)
    }
}

impl ConfigNotificationError {
    /// Whether the failure is a transport outage: currently a Redis driver failure in a publish
    /// or subscribe that reports Redis unreachable (`aster_forge_redis::RedisDriverError::
    /// is_unavailable`). A closed or lagged in-memory channel, a refused endpoint (`Open`), a
    /// negative database selection and an ended stream are not unavailable Redis. Products map
    /// `true` to a retryable 503 and the rest to an internal error without downcasting the source
    /// (#998).
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::ChannelClosed | Self::ChannelLagged { .. } => false,
            #[cfg(feature = "redis-pubsub")]
            Self::Redis(error) => match error {
                aster_forge_events::RedisEventBusError::Publish(driver)
                | aster_forge_events::RedisEventBusError::Subscribe(driver) => {
                    driver.is_unavailable()
                }
                aster_forge_events::RedisEventBusError::Open(_)
                | aster_forge_events::RedisEventBusError::NegativeDatabase
                | aster_forge_events::RedisEventBusError::StreamEnded => false,
            },
        }
    }
}

impl<T: ValidatableConfig> ValidatableConfig for Option<T> {
    fn validate(&self) -> Result<()> {
        if let Some(value) = self {
            value.validate()
        } else {
            Ok(())
        }
    }
}

impl<T: ValidatableConfig> ValidatableConfig for Vec<T> {
    fn validate(&self) -> Result<()> {
        for value in self {
            value.validate()?;
        }
        Ok(())
    }
}

macro_rules! impl_noop_validation {
    ($($type:ty),+ $(,)?) => {
        $(
            impl ValidatableConfig for $type {
                fn validate(&self) -> Result<()> {
                    Ok(())
                }
            }
        )+
    };
}

impl_noop_validation!(
    String, bool, u8, u16, u32, u64, usize, i8, i16, i32, i64, isize, f32, f64
);

#[cfg(test)]
mod tests {
    use super::{ConfigCoreError, ConfigReadError, ConfigValueProblem, ConfigValueType};

    #[derive(Debug, thiserror::Error)]
    #[error("must be positive")]
    struct NotPositive;

    /// The keyed constructors are public so a product's write check or value conversion keeps
    /// the key it knows, and a stored setting that fails to parse converts to
    /// `InvalidTypedValue` with that key and the type's parse error as the source.
    #[test]
    fn public_keyed_constructors_and_read_error_conversion_keep_the_key() {
        let invalid =
            ConfigCoreError::invalid_value_of("limits.burst", ConfigValueProblem::NotFiniteNumber);
        assert!(matches!(
            &invalid,
            ConfigCoreError::InvalidValue { key, problem: ConfigValueProblem::NotFiniteNumber }
                if key == "limits.burst"
        ));
        assert_eq!(
            invalid.to_string(),
            "config limits.burst must be a finite number"
        );

        let storage = ConfigCoreError::InvalidStorageValue {
            value_type: ConfigValueType::String,
            problem: ConfigValueProblem::ArrayNotSupported,
        };
        let keyed = storage.for_key("limits.burst");
        assert!(matches!(
            &keyed,
            ConfigCoreError::InvalidValue { key, problem: ConfigValueProblem::ArrayNotSupported }
                if key == "limits.burst"
        ));
        assert_eq!(
            keyed.to_string(),
            "config limits.burst must not be an array"
        );

        let rejected = ConfigCoreError::rejected_value("limits.burst", NotPositive);
        let unchanged = rejected.for_key("other.key");
        assert!(matches!(
            &unchanged,
            ConfigCoreError::RejectedValue { key, .. } if key == "limits.burst"
        ));

        let parsed = ConfigReadError::refused("limits.burst", NotPositive);
        let converted: ConfigCoreError = parsed.into();
        assert!(matches!(
            &converted,
            ConfigCoreError::InvalidTypedValue { key, .. } if key == "limits.burst"
        ));
        assert_eq!(
            converted.to_string(),
            "config limits.burst is not a valid value of its setting type"
        );
        let source = std::error::Error::source(&converted).expect("the parse error is the source");
        assert_eq!(source.to_string(), "must be positive");
    }
}
