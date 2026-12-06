//! Configuration definition registry.
//!
//! Product crates register their keys here as static metadata. The registry is
//! then shared by default initialization, validation, admin APIs, frontend
//! settings pages, and code-generated documentation without every subsystem
//! inventing its own copy of the same definition list.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;

use crate::{
    ConfigCoreError, ConfigDefinitionProblem, ConfigSource, ConfigValue, ConfigValueType,
    ConfigVisibility, Result, SystemConfigEntry, validate_storage_value,
};

fn empty_default_value() -> String {
    String::new()
}

/// Lookup used by configuration normalizers and dependency validators.
pub trait ConfigValueLookup {
    /// Returns the current storage string for `key`.
    fn get_config_value(&self, key: &str) -> Option<String>;

    /// Records that a reader (`read_positive_u64` and the other `read_*` helpers) refused the
    /// stored value of `key` and used its default, and says whether this is the first refusal of
    /// `key` since the values were loaded. The reader logs the first at WARN and the repeats at
    /// DEBUG, so an invalid value warns once per load instead of on every read.
    ///
    /// The runtime snapshots ([`SyncConfigSnapshot`](crate::SyncConfigSnapshot),
    /// [`AsyncConfigSnapshot`](crate::AsyncConfigSnapshot)) track it per load: every clone of a
    /// snapshot shares the record, and a reload, or an `apply` or `remove` of the key, starts it
    /// afresh. The default tracks nothing and returns `true`, so a lookup without loads (a map,
    /// a closure) warns on every refusal.
    fn first_refusal(&self, key: &str) -> bool {
        let _ = key;
        true
    }
}

impl<S: BuildHasher> ConfigValueLookup for HashMap<String, String, S> {
    fn get_config_value(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl ConfigValueLookup for BTreeMap<String, String> {
    fn get_config_value(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl<F> ConfigValueLookup for F
where
    F: Fn(&str) -> Option<String>,
{
    fn get_config_value(&self, key: &str) -> Option<String> {
        self(key)
    }
}

/// Product-owned value normalizer.
pub type ConfigNormalizer =
    fn(lookup: &dyn ConfigValueLookup, key: &str, value: &str) -> Result<String>;

/// Product-owned cross-field validator.
pub type ConfigDependencyValidator =
    fn(lookup: &dyn ConfigValueLookup, key: &str, normalized_value: &str) -> Result<()>;

/// Product-owned metadata for one configuration key.
#[derive(Debug, Clone, Copy)]
pub struct ConfigDefinition {
    /// Stable storage key.
    pub key: &'static str,
    /// Frontend i18n key for the display label.
    pub label_i18n_key: &'static str,
    /// Frontend i18n key for the description.
    pub description_i18n_key: &'static str,
    /// Storage and API value kind.
    pub value_type: ConfigValueType,
    /// Function returning the default storage value.
    pub default_fn: fn() -> String,
    /// Optional product-owned value normalizer.
    pub normalize_fn: Option<ConfigNormalizer>,
    /// Optional product-owned cross-field validator.
    pub dependency_validator_fn: Option<ConfigDependencyValidator>,
    /// Whether changes require process restart before they can take effect.
    pub requires_restart: bool,
    /// Whether values should be redacted in presentation and audit output.
    pub is_sensitive: bool,
    /// Default consumer visibility for this system-defined value.
    pub visibility: ConfigVisibility,
    /// Product-defined category key.
    pub category: &'static str,
    /// Backend-facing description used when initializing storage rows.
    pub description: &'static str,
}

impl ConfigDefinition {
    /// Returns a baseline private system definition for struct update syntax.
    ///
    /// Product registries usually repeat the same neutral metadata for most
    /// entries: system-owned source, private visibility, no normalizer, and no
    /// dependency validator. This helper keeps static definition lists compact
    /// while still requiring each product to spell out the storage key, type,
    /// default, category, and descriptions that define its public contract.
    #[must_use]
    pub const fn private_system() -> Self {
        Self {
            key: "",
            label_i18n_key: "",
            description_i18n_key: "",
            value_type: ConfigValueType::String,
            default_fn: empty_default_value,
            normalize_fn: None,
            dependency_validator_fn: None,
            requires_restart: false,
            is_sensitive: false,
            visibility: ConfigVisibility::Private,
            category: "",
            description: "",
        }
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

/// Static registry of product configuration definitions.
#[derive(Debug)]
pub struct ConfigRegistry {
    definitions: &'static [ConfigDefinition],
}

impl ConfigRegistry {
    /// Creates a registry from a static definition slice.
    #[must_use]
    pub const fn new(definitions: &'static [ConfigDefinition]) -> Self {
        Self { definitions }
    }

    /// Returns all registered definitions.
    #[must_use]
    pub const fn definitions(&self) -> &'static [ConfigDefinition] {
        self.definitions
    }

    /// Returns the definition for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&'static ConfigDefinition> {
        self.definitions
            .iter()
            .find(|definition| definition.key == key)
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
        self.get(key).ok_or_else(|| ConfigCoreError::UnknownKey {
            key: key.to_owned(),
        })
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
    /// This does not run the product normalizer or dependency validator. A structurally valid
    /// value can still violate product rules. Use [`Self::normalize_value`] or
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
    /// Runs, in order: key lookup, input structure validation, the optional product normalizer,
    /// normalized output structure validation, and the optional dependency validator. The
    /// dependency validator receives the normalized value and the caller-supplied lookup.
    ///
    /// The input must use the definition's logical storage shape, for example a JSON string
    /// array for `string_array`. For encrypted secrets, validate plaintext here before the
    /// product encodes its storage envelope; do not normalize ciphertext as plaintext.
    /// This method has no persistence, snapshot, audit, or notification side effects.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the key is unknown, either structure check fails, or
    /// the product normalizer or dependency validator rejects the value. Later stages do not run
    /// after a failure.
    pub fn normalize_value(
        &self,
        lookup: &dyn ConfigValueLookup,
        key: &str,
        value: &str,
    ) -> Result<String> {
        let definition = self.require(key)?;
        validate_storage_value(definition.value_type, value).map_err(|error| error.for_key(key))?;

        let normalized = match definition.normalize_fn {
            Some(normalize) => normalize(lookup, key, value)?,
            None => value.to_string(),
        };
        validate_storage_value(definition.value_type, &normalized)
            .map_err(|error| error.for_key(key))?;

        if let Some(validate) = definition.dependency_validator_fn {
            validate(lookup, key, &normalized)?;
        }

        Ok(normalized)
    }

    /// Converts an API-facing value into normalized storage for a known key.
    ///
    /// Converts according to the registered type, then runs [`Self::normalize_value`]. Secret
    /// encoding, persistence, audit, snapshot updates, and notification remain caller-owned.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when the key is unknown, conversion or structure validation
    /// fails, or the normalizer or dependency validator rejects the value.
    pub fn value_to_normalized_storage(
        &self,
        lookup: &dyn ConfigValueLookup,
        key: &str,
        value: &ConfigValue,
    ) -> Result<String> {
        let definition = self.require(key)?;
        let storage = value
            .to_storage_for_type(definition.value_type)
            .map_err(|error| error.for_key(key))?;
        self.normalize_value(lookup, key, &storage)
    }

    /// Converts an API-facing value into storage for either a registered key or a custom key.
    ///
    /// Registered keys use their declared [`ConfigValueType`] and run through the full registry
    /// normalization pipeline. Custom keys are treated as scalar strings by default, leaving their
    /// validation, visibility, permissions, and persistence policy to the product crate.
    /// For registered keys the order is type conversion, input structure validation, normalizer,
    /// output structure validation, then dependency validation. Secret encoding must follow this
    /// pipeline; this method does not persist values or update runtime state.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError`] when conversion or structure validation fails, or a registered
    /// key's normalizer or dependency validator rejects the value. Unknown keys use the custom
    /// scalar-string path rather than returning an unknown-key error.
    pub fn value_to_storage_for_key(
        &self,
        lookup: &dyn ConfigValueLookup,
        key: &str,
        value: &ConfigValue,
    ) -> Result<String> {
        match self.get(key) {
            Some(definition) => {
                let storage = value
                    .to_storage_for_type(definition.value_type)
                    .map_err(|error| error.for_key(key))?;
                self.normalize_value(lookup, key, &storage)
            }
            None => value
                .to_storage_for_type(ConfigValueType::String)
                .map_err(|error| error.for_key(key)),
        }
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
    /// Defaults are normalized in registry order. If a normalizer or
    /// dependency validator consults another config key, that dependency should
    /// appear earlier in the registry.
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
            let raw = (definition.default_fn)();
            let normalized = self.normalize_value(&lookup, definition.key, &raw)?;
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
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        ConfigDefinition, ConfigRegistry, ConfigSeedRecord, ConfigValueLookup, ConfigValueType,
    };
    use crate::{
        ConfigCoreError, ConfigDefinitionProblem, ConfigSource, ConfigValue, ConfigValueProblem,
        ConfigVisibility, SystemConfigEntry,
    };

    /// A product's own refusal, carried as the source of [`ConfigCoreError::RejectedValue`].
    #[derive(Debug, thiserror::Error)]
    #[error("feature requires enabled=true")]
    struct RequiresEnabled;

    fn default_value() -> String {
        "default".to_string()
    }

    fn default_toggle() -> String {
        "true".to_string()
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "This test normalizer must match the fallible ConfigNormalizer function-pointer contract."
    )]
    fn trim_value(
        _lookup: &dyn ConfigValueLookup,
        _key: &str,
        value: &str,
    ) -> crate::Result<String> {
        Ok(value.trim().to_string())
    }

    fn require_enabled(
        lookup: &dyn ConfigValueLookup,
        key: &str,
        _value: &str,
    ) -> crate::Result<()> {
        match lookup.get_config_value("enabled").as_deref() {
            Some("true") => Ok(()),
            _ => Err(ConfigCoreError::rejected_value(key, RequiresEnabled)),
        }
    }

    const PRIMARY: ConfigDefinition = ConfigDefinition {
        key: "primary",
        label_i18n_key: "primary_label",
        description_i18n_key: "primary_desc",
        value_type: ConfigValueType::String,
        default_fn: default_value,
        normalize_fn: Some(trim_value),
        dependency_validator_fn: None,
        requires_restart: false,
        is_sensitive: false,
        visibility: ConfigVisibility::Private,
        category: "general",
        description: "primary setting",
    };

    const ENABLED: ConfigDefinition = ConfigDefinition {
        key: "enabled",
        label_i18n_key: "enabled_label",
        description_i18n_key: "enabled_desc",
        value_type: ConfigValueType::Boolean,
        default_fn: default_toggle,
        normalize_fn: None,
        dependency_validator_fn: None,
        requires_restart: false,
        is_sensitive: false,
        visibility: ConfigVisibility::Private,
        category: "general",
        description: "enabled flag",
    };

    const DEPENDENT: ConfigDefinition = ConfigDefinition {
        key: "dependent",
        label_i18n_key: "dependent_label",
        description_i18n_key: "dependent_desc",
        value_type: ConfigValueType::String,
        default_fn: default_value,
        normalize_fn: Some(trim_value),
        dependency_validator_fn: Some(require_enabled),
        requires_restart: true,
        is_sensitive: true,
        visibility: ConfigVisibility::Authenticated,
        category: "general",
        description: "dependent setting",
    };

    const DUPLICATE: ConfigDefinition = ConfigDefinition {
        key: "primary",
        ..PRIMARY
    };

    static DEFAULT_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn counting_default() -> String {
        DEFAULT_CALLS.fetch_add(1, Ordering::Relaxed);
        "counted".to_string()
    }

    #[test]
    fn registry_finds_definitions_by_key() {
        let registry = ConfigRegistry::new(&[PRIMARY]);

        let definition = registry.require("primary").unwrap();

        assert_eq!(definition.key, "primary");
        assert!(registry.contains_key("primary"));
        assert!(!registry.contains_key("missing"));
    }

    #[test]
    fn static_key_validation_accepts_empty_and_single_definition_lists() {
        const _: () = crate::__assert_unique_config_definition_keys(&[]);
        const _: () = crate::__assert_unique_config_definition_keys(&[PRIMARY]);
        crate::__assert_unique_config_definition_keys(&[]);
        crate::__assert_unique_config_definition_keys(&[PRIMARY]);
    }

    #[test]
    fn static_key_validation_distinguishes_lengths_bytes_and_unicode() {
        const DEFINITIONS: &[ConfigDefinition] = &[
            ConfigDefinition {
                key: "a",
                ..PRIMARY
            },
            ConfigDefinition {
                key: "ab",
                ..PRIMARY
            },
            ConfigDefinition {
                key: "ac",
                ..PRIMARY
            },
            ConfigDefinition {
                key: "aB",
                ..PRIMARY
            },
            ConfigDefinition {
                key: "\u{e9}",
                ..PRIMARY
            },
            ConfigDefinition {
                key: "\u{ea}",
                ..PRIMARY
            },
        ];
        const _: () = crate::__assert_unique_config_definition_keys(DEFINITIONS);
        crate::__assert_unique_config_definition_keys(DEFINITIONS);
    }

    #[test]
    #[should_panic(expected = "duplicate config definition key")]
    fn static_key_validation_rejects_adjacent_duplicates() {
        crate::__assert_unique_config_definition_keys(&[PRIMARY, DUPLICATE]);
    }

    #[test]
    #[should_panic(expected = "duplicate config definition key")]
    fn static_key_validation_rejects_non_adjacent_duplicates() {
        crate::__assert_unique_config_definition_keys(&[ENABLED, PRIMARY, DEPENDENT, DUPLICATE]);
    }

    #[test]
    #[should_panic(expected = "config definition key cannot be empty")]
    fn static_key_validation_rejects_empty_single_key() {
        crate::__assert_unique_config_definition_keys(&[ConfigDefinition { key: "", ..PRIMARY }]);
    }

    #[test]
    #[should_panic(expected = "config definition key cannot be empty")]
    fn static_key_validation_rejects_empty_last_key() {
        crate::__assert_unique_config_definition_keys(&[
            PRIMARY,
            ENABLED,
            ConfigDefinition { key: "", ..PRIMARY },
        ]);
    }

    #[test]
    fn registry_rejects_duplicate_keys_and_unknown_categories() {
        let duplicate_registry = ConfigRegistry::new(&[PRIMARY, DUPLICATE]);
        assert!(matches!(
            duplicate_registry.validate_unique_keys(),
            Err(ConfigCoreError::InvalidDefinition {
                key: "primary",
                problem: ConfigDefinitionProblem::DuplicateKey
            })
        ));

        let category_registry = ConfigRegistry::new(&[PRIMARY]);
        assert!(category_registry.validate_categories(&["general"]).is_ok());
        let error = category_registry
            .validate_categories(&["other"])
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid config definition \"primary\": category \"general\" is not allowed"
        );
    }

    #[test]
    fn default_seed_records_rejects_invalid_keys_before_generating_rows() {
        const DUPLICATE_WITH_COUNTING_DEFAULT: ConfigDefinition = ConfigDefinition {
            key: "primary",
            default_fn: counting_default,
            ..PRIMARY
        };
        const EMPTY: ConfigDefinition = ConfigDefinition { key: "", ..PRIMARY };
        const WHITESPACE_ONLY: ConfigDefinition = ConfigDefinition {
            key: "   ",
            ..PRIMARY
        };
        const TABBED: ConfigDefinition = ConfigDefinition {
            key: "\t\n",
            ..PRIMARY
        };

        DEFAULT_CALLS.store(0, Ordering::Relaxed);
        let duplicate_registry = ConfigRegistry::new(&[PRIMARY, DUPLICATE]);
        assert!(duplicate_registry.default_seed_records().is_err());

        let duplicate_with_counting_default =
            ConfigRegistry::new(&[PRIMARY, DUPLICATE_WITH_COUNTING_DEFAULT]);
        assert!(
            duplicate_with_counting_default
                .default_seed_records()
                .is_err()
        );
        assert_eq!(DEFAULT_CALLS.load(Ordering::Relaxed), 0);

        let empty_registry = ConfigRegistry::new(&[EMPTY]);
        assert!(empty_registry.default_seed_records().is_err());

        let whitespace_registry = ConfigRegistry::new(&[WHITESPACE_ONLY]);
        assert!(whitespace_registry.default_seed_records().is_err());

        let tabbed_registry = ConfigRegistry::new(&[TABBED]);
        assert!(tabbed_registry.default_seed_records().is_err());
    }

    #[test]
    fn registry_normalizes_and_validates_known_values() {
        let registry = ConfigRegistry::new(&[ENABLED, DEPENDENT]);
        let lookup = HashMap::from([("enabled".to_string(), "true".to_string())]);

        assert_eq!(
            registry
                .normalize_value(&lookup, "dependent", "  demo  ")
                .unwrap(),
            "demo"
        );
        let error = registry
            .normalize_value(&lookup, "enabled", "yes")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "config enabled must be 'true' or 'false'"
        );
        assert!(matches!(
            error,
            ConfigCoreError::InvalidValue {
                problem: ConfigValueProblem::NotBoolean,
                ..
            }
        ));
        assert!(matches!(
            registry.normalize_value(&lookup, "missing", "x"),
            Err(ConfigCoreError::UnknownKey { key }) if key == "missing"
        ));
    }

    #[test]
    fn registry_dependency_validation_uses_lookup() {
        let registry = ConfigRegistry::new(&[ENABLED, DEPENDENT]);
        let failing_lookup = HashMap::from([("enabled".to_string(), "false".to_string())]);

        let error = registry
            .normalize_value(&failing_lookup, "dependent", "value")
            .unwrap_err();
        let ConfigCoreError::RejectedValue { key, source } = &error else {
            panic!("unexpected {error:?}");
        };
        assert_eq!(key, "dependent");
        assert!(source.downcast_ref::<RequiresEnabled>().is_some());
        assert_eq!(error.to_string(), "config dependent was rejected");
    }

    #[test]
    fn function_lookup_can_back_runtime_readers() {
        let lookup = |key: &str| (key == "enabled").then_some("true".to_string());

        assert_eq!(lookup.get_config_value("enabled"), Some("true".to_string()));
        assert_eq!(lookup.get_config_value("missing"), None);
    }

    #[test]
    fn registry_converts_api_values_into_normalized_storage() {
        let registry = ConfigRegistry::new(&[PRIMARY]);

        assert_eq!(
            registry
                .value_to_normalized_storage(
                    &HashMap::new(),
                    "primary",
                    &ConfigValue::from("  x  ")
                )
                .unwrap(),
            "x"
        );
    }

    #[test]
    fn registry_converts_registered_and_custom_values_for_storage() {
        let registry = ConfigRegistry::new(&[PRIMARY]);

        assert_eq!(
            registry
                .value_to_storage_for_key(&HashMap::new(), "primary", &ConfigValue::from("  x  "))
                .unwrap(),
            "x"
        );
        assert_eq!(
            registry
                .value_to_storage_for_key(
                    &HashMap::new(),
                    "custom.banner",
                    &ConfigValue::from("  x  ")
                )
                .unwrap(),
            "  x  "
        );
        assert!(matches!(
            registry.value_to_storage_for_key(
                &HashMap::new(),
                "custom.list",
                &ConfigValue::StringArray(vec!["x".to_string()])
            ),
            Err(ConfigCoreError::InvalidValue {
                key,
                problem: ConfigValueProblem::ArrayNotSupported
            }) if key == "custom.list"
        ));
    }

    #[test]
    fn registry_applies_definition_metadata_to_system_rows() {
        let registry = ConfigRegistry::new(&[DEPENDENT]);
        let row = SystemConfigEntry {
            id: 7,
            key: "dependent".to_string(),
            value: "value".to_string(),
            value_type: ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            category: String::new(),
            description: String::new(),
            namespace: String::new(),
            updated_at: chrono::DateTime::UNIX_EPOCH,
            updated_by: None,
        };

        let applied = registry.apply_definition(row);
        assert_eq!(applied.value_type, ConfigValueType::String);
        assert!(applied.requires_restart);
        assert!(applied.is_sensitive);
        assert_eq!(applied.visibility, ConfigVisibility::Authenticated);
        assert_eq!(applied.category, "general");
        assert_eq!(applied.description, "dependent setting");
    }

    #[test]
    fn registry_builds_normalized_default_seed_records() {
        let registry = ConfigRegistry::new(&[ENABLED, DEPENDENT]);

        assert_eq!(
            registry.default_seed_records().unwrap(),
            vec![
                ConfigSeedRecord {
                    key: "enabled".to_string(),
                    value: "true".to_string(),
                    value_type: ConfigValueType::Boolean,
                    requires_restart: false,
                    is_sensitive: false,
                    source: ConfigSource::System,
                    visibility: ConfigVisibility::Private,
                    category: "general".to_string(),
                    description: "enabled flag".to_string(),
                },
                ConfigSeedRecord {
                    key: "dependent".to_string(),
                    value: "default".to_string(),
                    value_type: ConfigValueType::String,
                    requires_restart: true,
                    is_sensitive: true,
                    source: ConfigSource::System,
                    visibility: ConfigVisibility::Authenticated,
                    category: "general".to_string(),
                    description: "dependent setting".to_string(),
                },
            ]
        );
    }
}
