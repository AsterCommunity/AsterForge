//! Configuration definition registry.
//!
//! Product crates register their keys here as static metadata. The registry is
//! then shared by default initialization, validation, admin APIs, frontend
//! settings pages, and code-generated documentation without every subsystem
//! inventing its own copy of the same definition list.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;

mod storage_value;

pub use storage_value::{CheckedValue, CustomValue, StorageValue};

use crate::system::setting::StoredSetting;
use crate::{
    ConfigCoreError, ConfigDefinitionProblem, Result,
    system::{
        ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility, SystemConfigEntry,
        validate_storage_value,
    },
};

/// An API value of a registered setting in its storage shape, for the request path: refused
/// for a setting stored sealed, whose value the product seals first.
fn request_storage(definition: &ConfigDefinition, value: &ConfigValue) -> Result<String> {
    if definition.is_sealed {
        return Err(ConfigCoreError::SealedSetting {
            key: definition.key.to_owned(),
        });
    }
    value
        .to_storage_for_type(definition.value_type)
        .map_err(|error| error.for_key(definition.key))
}

/// The stored values a typed read ([`ConfigKey::read`](crate::system::ConfigKey::read)) and a
/// cross-field check ([`ConfigDependencyValidator`]) read from: [`SyncRuntimeConfig`],
/// [`SyncConfigSnapshot`], and as test data `HashMap<String, String>`, `BTreeMap<String, String>`
/// or a closure `Fn(&str) -> Option<String>`.
///
/// Sealed: a setting has one read, [`ConfigKey::read`](crate::system::ConfigKey::read), which
/// parses the stored string into the setting's type. The storage string is not readable outside
/// this crate, and no other type can be a lookup:
///
/// ```compile_fail,E0061
/// use aster_forge_config::system::{ConfigValueLookup, SyncRuntimeConfig};
///
/// fn raw(lookup: &impl ConfigValueLookup) -> Option<String> {
///     lookup.stored_value("signup_open")
/// }
/// ```
///
/// ```compile_fail,E0046
/// struct ProductLookup;
///
/// impl aster_forge_config::system::ConfigValueLookup for ProductLookup {}
/// ```
///
/// [`SyncRuntimeConfig`]: crate::system::SyncRuntimeConfig
/// [`SyncConfigSnapshot`]: crate::system::SyncConfigSnapshot
pub trait ConfigValueLookup {
    /// The storage string for `key`. Only this crate can call it or implement it: it takes a
    /// [`Seal`], which only this crate can make.
    #[doc(hidden)]
    fn stored_value(&self, key: &str, seal: Seal) -> Option<String>;
}

/// What [`ConfigValueLookup::stored_value`] takes, so that only this crate calls it or
/// implements it: public in this private module, so it can appear in the public method, but it
/// cannot be named or made outside this crate.
#[derive(Clone, Copy, Debug)]
pub struct Seal(());

/// The storage string for `key` in `lookup`.
pub(crate) fn stored(lookup: &(impl ConfigValueLookup + ?Sized), key: &str) -> Option<String> {
    lookup.stored_value(key, Seal(()))
}

impl<S: BuildHasher> ConfigValueLookup for HashMap<String, String, S> {
    fn stored_value(&self, key: &str, _: Seal) -> Option<String> {
        self.get(key).cloned()
    }
}

impl ConfigValueLookup for BTreeMap<String, String> {
    fn stored_value(&self, key: &str, _: Seal) -> Option<String> {
        self.get(key).cloned()
    }
}

impl<F> ConfigValueLookup for F
where
    F: Fn(&str) -> Option<String>,
{
    fn stored_value(&self, key: &str, _: Seal) -> Option<String> {
        self(key)
    }
}

/// Product-owned cross-field validator.
pub type ConfigDependencyValidator =
    fn(lookup: &dyn ConfigValueLookup, key: &str, normalized_value: &str) -> Result<()>;

/// The registry entry of one setting, built from its [`ConfigKey`](crate::system::ConfigKey) with
/// [`ConfigKey::definition`](crate::system::ConfigKey::definition): its key, value type, default and write
/// check come from the key's type, so they cannot disagree with how the setting is read. The rest
/// is metadata, set with the builder methods; by default a setting is private, system-owned,
/// takes effect without a restart and is not sensitive.
///
/// ```
/// # use aster_forge_config::system::{ConfigKey, ConfigVisibility};
/// # use aster_forge_utils::setting::Switch;
/// const SIGNUP_OPEN: ConfigKey<Switch> = ConfigKey::new("signup_open", || Switch::from(false));
/// let definition = SIGNUP_OPEN
///     .definition()
///     .i18n("signup_open_label", "signup_open_desc")
///     .in_category("auth")
///     .described("Whether visitors can sign up")
///     .visible_to(ConfigVisibility::Public);
/// assert_eq!(definition.key(), "signup_open");
/// assert_eq!(definition.default_storage(), "false");
/// ```
#[derive(Clone, Copy)]
pub struct ConfigDefinition {
    key: &'static str,
    value_type: ConfigValueType,
    setting: &'static dyn StoredSetting,
    label_i18n_key: &'static str,
    description_i18n_key: &'static str,
    dependency_validator: Option<ConfigDependencyValidator>,
    requires_restart: bool,
    is_sensitive: bool,
    is_sealed: bool,
    visibility: ConfigVisibility,
    category: &'static str,
    description: &'static str,
}

impl ConfigDefinition {
    /// The definition of `setting`, stored under `key` as `value_type`, with the default
    /// metadata; a sealed setting (`SettingValue::SEALED`) is sensitive.
    pub(crate) const fn of(
        key: &'static str,
        value_type: ConfigValueType,
        sealed: bool,
        setting: &'static dyn StoredSetting,
    ) -> Self {
        Self {
            key,
            value_type,
            setting,
            label_i18n_key: "",
            description_i18n_key: "",
            dependency_validator: None,
            requires_restart: false,
            is_sensitive: sealed,
            is_sealed: sealed,
            visibility: ConfigVisibility::Private,
            category: "",
            description: "",
        }
    }

    /// The frontend i18n keys of the label and the description; [`Self::described`] is the
    /// backend's own description text.
    #[must_use]
    pub const fn i18n(
        mut self,
        label_i18n_key: &'static str,
        description_i18n_key: &'static str,
    ) -> Self {
        self.label_i18n_key = label_i18n_key;
        self.description_i18n_key = description_i18n_key;
        self
    }

    /// The product-defined category.
    #[must_use]
    pub const fn in_category(mut self, category: &'static str) -> Self {
        self.category = category;
        self
    }

    /// The backend-facing description stored with the row.
    #[must_use]
    pub const fn described(mut self, description: &'static str) -> Self {
        self.description = description;
        self
    }

    /// A change takes effect only after a restart.
    #[must_use]
    pub const fn restart_required(mut self) -> Self {
        self.requires_restart = true;
        self
    }

    /// The value is redacted in presentation and audit output.
    #[must_use]
    pub const fn sensitive(mut self) -> Self {
        self.is_sensitive = true;
        self
    }

    /// Who may read the value (private by default).
    #[must_use]
    pub const fn visible_to(mut self, visibility: ConfigVisibility) -> Self {
        self.visibility = visibility;
        self
    }

    /// A cross-field check, run on the normalized value with the other stored values.
    #[must_use]
    pub const fn validated_with(mut self, validate: ConfigDependencyValidator) -> Self {
        self.dependency_validator = Some(validate);
        self
    }

    /// The stored key.
    #[must_use]
    pub const fn key(&self) -> &'static str {
        self.key
    }

    /// The stored and API value kind, from the setting's type.
    #[must_use]
    pub const fn value_type(&self) -> ConfigValueType {
        self.value_type
    }

    /// The default, as it is stored.
    #[must_use]
    pub fn default_storage(&self) -> String {
        self.setting.default_storage()
    }

    /// The frontend i18n key of the label.
    #[must_use]
    pub const fn label_i18n_key(&self) -> &'static str {
        self.label_i18n_key
    }

    /// The frontend i18n key of the description.
    #[must_use]
    pub const fn description_i18n_key(&self) -> &'static str {
        self.description_i18n_key
    }

    /// Whether a change takes effect only after a restart.
    #[must_use]
    pub const fn requires_restart(&self) -> bool {
        self.requires_restart
    }

    /// Whether the value is redacted in presentation and audit output.
    #[must_use]
    pub const fn is_sensitive(&self) -> bool {
        self.is_sensitive
    }

    /// Whether the value is stored sealed (its setting type is
    /// [`SealedSecret`](crate::system::SealedSecret)): the request path refuses it, and the
    /// product writes it as an envelope through [`ConfigRegistry::normalize_value`].
    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        self.is_sealed
    }

    /// Who may read the value.
    #[must_use]
    pub const fn visibility(&self) -> ConfigVisibility {
        self.visibility
    }

    /// The product-defined category.
    #[must_use]
    pub const fn category(&self) -> &'static str {
        self.category
    }

    /// The backend-facing description.
    #[must_use]
    pub const fn description(&self) -> &'static str {
        self.description
    }
}

impl std::fmt::Debug for ConfigDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigDefinition")
            .field("key", &self.key)
            .field("value_type", &self.value_type)
            .field("requires_restart", &self.requires_restart)
            .field("is_sensitive", &self.is_sensitive)
            .field("is_sealed", &self.is_sealed)
            .field("visibility", &self.visibility)
            .field("category", &self.category)
            .finish_non_exhaustive()
    }
}

/// Seed row produced from a registry definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSeedRecord {
    /// Stable storage key.
    pub key: String,
    /// Normalized storage string.
    pub value: String,
    /// Storage and API value kind.
    pub value_type: ConfigValueType,
    /// Whether changes require restart before they can take effect.
    pub requires_restart: bool,
    /// Whether values should be redacted in presentation and audit output.
    pub is_sensitive: bool,
    /// Source of this seeded value.
    pub source: ConfigSource,
    /// Default consumer visibility.
    pub visibility: ConfigVisibility,
    /// Product-defined category.
    pub category: String,
    /// Backend-facing description.
    pub description: String,
}

/// Which registry made a [`CheckedValue`] (#522): the [`TypeId`](core::any::TypeId) of a
/// private marker type that each [`define_config_registry!`](crate::define_config_registry)
/// invocation declares inside its registry's initializer. No code outside that initializer can
/// name the marker, so no other registry can carry the id, even one built over the same
/// definitions; and there is no way to make one from text or to read one out. Compared by value,
/// never by address.
///
/// ```compile_fail,E0423
/// // No constructor: an id cannot be made, so it cannot be copied from another registry.
/// let id = aster_forge_config::system::RegistryId(core::any::TypeId::of::<()>());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegistryId(core::any::TypeId);

/// Static registry of product configuration definitions. Built only by
/// [`define_config_registry!`](crate::define_config_registry), which checks the keys at compile
/// time and gives the registry its [`RegistryId`].
#[derive(Debug)]
pub struct ConfigRegistry {
    id: RegistryId,
    definitions: &'static [ConfigDefinition],
}

impl ConfigRegistry {
    /// The registry [`define_config_registry!`](crate::define_config_registry) builds, its id
    /// the `TypeId` of `Marker`, a type private to the macro's expansion. Public only because
    /// exported macros expand in the caller's crate; call the macro. A registry built here by
    /// hand gets the id of a type its caller can name, never that of a macro-built registry.
    #[doc(hidden)]
    #[must_use]
    pub const fn __from_macro<Marker: 'static>(definitions: &'static [ConfigDefinition]) -> Self {
        Self {
            id: RegistryId(core::any::TypeId::of::<Marker>()),
            definitions,
        }
    }

    /// This registry's id, which every [`CheckedValue`] it makes carries.
    #[must_use]
    pub const fn id(&self) -> RegistryId {
        self.id
    }

    /// Returns all registered definitions.
    #[must_use]
    pub const fn definitions(&self) -> &'static [ConfigDefinition] {
        self.definitions
    }

    /// Returns the definition for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&'static ConfigDefinition> {
        self.position(key).map(|(_, definition)| definition)
    }

    /// Returns whether `key` is registered.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Returns the definition for `key` or an unknown-key error.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the requested configuration key is not registered.
    pub fn require(&self, key: &str) -> Result<&'static ConfigDefinition> {
        self.position(key)
            .map(|(_, definition)| definition)
            .ok_or_else(|| ConfigCoreError::UnknownKey {
                key: key.to_owned(),
            })
    }

    /// The index and the definition of `key`.
    fn position(&self, key: &str) -> Option<(usize, &'static ConfigDefinition)> {
        self.definitions
            .iter()
            .enumerate()
            .find(|(_, definition)| definition.key == key)
    }

    /// Validates that keys are non-empty and unique.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when registry keys are empty or duplicated.
    pub fn validate_unique_keys(&self) -> Result<()> {
        let mut seen = BTreeSet::new();
        for definition in self.definitions {
            let problem = if definition.key.trim().is_empty() {
                ConfigDefinitionProblem::EmptyKey
            } else if seen.insert(definition.key) {
                continue;
            } else {
                ConfigDefinitionProblem::DuplicateKey
            };
            return Err(ConfigCoreError::InvalidDefinition {
                key: definition.key,
                problem,
            });
        }
        Ok(())
    }

    /// Validates that all categories belong to `allowed_categories`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when a definition category violates registry constraints.
    pub fn validate_categories(&self, allowed_categories: &[&str]) -> Result<()> {
        for definition in self.definitions {
            if !allowed_categories.contains(&definition.category) {
                return Err(ConfigCoreError::InvalidDefinition {
                    key: definition.key,
                    problem: ConfigDefinitionProblem::UnknownCategory {
                        category: definition.category,
                    },
                });
            }
        }
        Ok(())
    }

    /// Validates only the structural storage shape for a known key.
    ///
    /// This does not parse the value as the setting's type or run the dependency validator. A
    /// structurally valid value can still violate the setting's rules. Use [`Self::normalize_value`] or
    /// [`Self::value_to_storage_for_key`] for the full validation pipeline before persistence.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the key is unknown or the storage shape is invalid.
    pub fn validate_value_structure(&self, key: &str, value: &str) -> Result<()> {
        let definition = self.require(key)?;
        validate_storage_value(definition.value_type, value).map_err(|error| error.for_key(key))
    }

    /// Validates and normalizes a logical value for a known key.
    ///
    /// Runs, in order: key lookup, input structure validation, parsing as the setting's type and
    /// storing its `Display`, output structure validation, and the optional dependency
    /// validator. The dependency validator receives the normalized value and the caller-supplied
    /// lookup.
    ///
    /// The input must use the definition's logical storage shape, for example a JSON string
    /// array for `string_array`. The result is the [`CheckedValue`] the store writes: the only
    /// way to write a registered setting (#522). A setting stored sealed
    /// ([`SealedSecret`](crate::system::SealedSecret)) is checked in its sealed form and takes
    /// only an envelope: the product checks the plaintext by its own rules, seals it, and passes
    /// the envelope here.
    ///
    /// Check against a lookup read in the transaction that writes the value: the dependency
    /// validators read it now, and a `CheckedValue` kept and written later carries a decision
    /// made on older rows. A request uses the runtime snapshot; startup seeding and repair pass a
    /// lookup over the stored rows: `SyncConfigSnapshot::from_configs` of
    /// `SystemConfigStore::list_all_in` in the same transaction.
    /// This method has no persistence, snapshot, audit, or notification side effects.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the key is unknown, either structure check fails, the
    /// value does not parse into the setting's type ([`ConfigCoreError::InvalidTypedValue`]), or the
    /// dependency validator rejects it. Later stages do not run after a failure.
    pub fn normalize_value(
        &self,
        lookup: &dyn ConfigValueLookup,
        key: &str,
        value: &str,
    ) -> Result<CheckedValue> {
        let (index, definition) =
            self.position(key)
                .ok_or_else(|| ConfigCoreError::UnknownKey {
                    key: key.to_owned(),
                })?;
        validate_storage_value(definition.value_type, value).map_err(|error| error.for_key(key))?;
        // A boolean is stored as exactly `true` or `false`, which every boolean setting type
        // (`bool`, `Switch`) reads as it is; the structure check accepts surrounding whitespace.
        let value = if definition.value_type == ConfigValueType::Boolean {
            value.trim()
        } else {
            value
        };

        let normalized = definition.setting.normalize(value).map_err(|source| {
            ConfigCoreError::InvalidTypedValue {
                key: key.to_owned(),
                source,
            }
        })?;
        validate_storage_value(definition.value_type, &normalized)
            .map_err(|error| error.for_key(key))?;

        if let Some(validate) = definition.dependency_validator {
            validate(lookup, key, &normalized)?;
        }

        Ok(CheckedValue::new(
            self.id,
            index,
            definition.key,
            normalized,
        ))
    }

    /// Converts an API-facing value into normalized storage for a known key.
    ///
    /// Converts according to the registered type, then runs [`Self::normalize_value`]. A setting
    /// stored sealed is refused ([`ConfigCoreError::SealedSetting`]): the product seals it and
    /// calls [`Self::normalize_value`]. Persistence, audit, snapshot updates, and notification
    /// remain caller-owned.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the key is unknown or sealed, conversion or structure
    /// validation fails, or the setting's type or the dependency validator rejects the value.
    pub fn value_to_normalized_storage(
        &self,
        lookup: &dyn ConfigValueLookup,
        key: &str,
        value: &ConfigValue,
    ) -> Result<CheckedValue> {
        let storage = request_storage(self.require(key)?, value)?;
        self.normalize_value(lookup, key, &storage)
    }

    /// Converts an API-facing value into what the store writes, for either a registered key or a
    /// custom key: the one entry for a write whose key comes from a request.
    ///
    /// Registered keys use their declared [`ConfigValueType`] and run through the full registry
    /// normalization pipeline ([`StorageValue::Registered`]). Custom keys are scalar strings
    /// ([`StorageValue::Custom`], as [`Self::custom_value`] makes), leaving their validation,
    /// visibility, permissions, and persistence policy to the product crate.
    /// For registered keys the order is type conversion, input structure validation, parsing as
    /// the setting's type, output structure validation, then dependency validation. A setting
    /// stored sealed is refused ([`ConfigCoreError::SealedSetting`]), whatever the value: a
    /// request never writes one, the product checks the plaintext, seals it and passes the
    /// envelope to [`Self::normalize_value`]. This method does not persist values or update
    /// runtime state.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError::SealedSetting`] for a sealed setting, and [`ConfigCoreError`]
    /// when conversion or structure validation fails, or a registered key's setting type or
    /// dependency validator rejects the value. Unknown keys use the custom scalar-string path
    /// rather than returning an unknown-key error.
    pub fn value_to_storage_for_key(
        &self,
        lookup: &dyn ConfigValueLookup,
        key: &str,
        value: &ConfigValue,
    ) -> Result<StorageValue> {
        if let Some(definition) = self.get(key) {
            let storage = request_storage(definition, value)?;
            return self
                .normalize_value(lookup, key, &storage)
                .map(StorageValue::Registered);
        }
        let storage = value
            .to_storage_for_type(ConfigValueType::String)
            .map_err(|error| error.for_key(key))?;
        self.custom_value(key, &storage).map(StorageValue::Custom)
    }

    /// The value of a custom key, already in storage form (an import of stored rows): a scalar
    /// string the store may write. A key this registry declares is refused: a registered setting
    /// is written only through its check ([`Self::normalize_value`]).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError::RegisteredKeyAsCustom`] for a registered key.
    pub fn custom_value(&self, key: &str, value: &str) -> Result<CustomValue> {
        if self.contains_key(key) {
            return Err(ConfigCoreError::RegisteredKeyAsCustom {
                key: key.to_owned(),
            });
        }
        Ok(CustomValue::new(key.to_owned(), value.to_owned()))
    }

    /// Applies definition metadata to a system-owned stored row.
    #[must_use]
    pub fn apply_definition(&self, mut config: SystemConfigEntry) -> SystemConfigEntry {
        if config.source != ConfigSource::System {
            return config;
        }

        let Some(definition) = self.get(&config.key) else {
            return config;
        };

        config.value_type = definition.value_type;
        config.requires_restart = definition.requires_restart;
        config.is_sensitive = definition.is_sensitive;
        config.visibility = definition.visibility;
        config.category = definition.category.to_string();
        config.description = definition.description.to_string();
        config
    }

    /// Builds default seed rows from the registry.
    ///
    /// Defaults are normalized in registry order. If a dependency validator
    /// consults another config key, that dependency should appear earlier in the
    /// registry.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when a default fails structure validation, normalization,
    /// or dependency validation.
    pub fn default_seed_records(&self) -> Result<Vec<ConfigSeedRecord>> {
        self.validate_unique_keys()?;

        let mut lookup = BTreeMap::<String, String>::new();
        let mut rows = Vec::with_capacity(self.definitions.len());

        for definition in self.definitions {
            let raw = definition.default_storage();
            let normalized = self
                .normalize_value(&lookup, definition.key, &raw)?
                .into_stored();
            lookup.insert(definition.key.to_string(), normalized.clone());
            rows.push(ConfigSeedRecord {
                key: definition.key.to_string(),
                value: normalized,
                value_type: definition.value_type,
                requires_restart: definition.requires_restart,
                is_sensitive: definition.is_sensitive,
                source: ConfigSource::System,
                visibility: definition.visibility,
                category: definition.category.to_string(),
                description: definition.description.to_string(),
            });
        }

        Ok(rows)
    }
}

#[cfg(test)]
mod tests;
