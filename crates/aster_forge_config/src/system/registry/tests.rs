use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    CheckedValue, ConfigDefinition, ConfigRegistry, ConfigSeedRecord, ConfigValueLookup,
    ConfigValueType, CustomValue, StorageValue,
};
use crate::{
    ConfigCoreError, ConfigDefinitionProblem, ConfigValueProblem,
    system::{
        ConfigKey, ConfigSource, ConfigValue, ConfigVisibility, SettingValue, SystemConfigEntry,
    },
};

/// A product's own refusal, carried as the source of [`ConfigCoreError::RejectedValue`].
#[derive(Debug, thiserror::Error)]
#[error("feature requires enabled=true")]
struct RequiresEnabled;

/// A product's own setting type: text stored trimmed.
#[derive(Debug)]
struct Trimmed(String);

impl FromStr for Trimmed {
    type Err = Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(value.trim().to_owned()))
    }
}

impl fmt::Display for Trimmed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for Trimmed {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

fn default_value() -> Trimmed {
    Trimmed("default".to_owned())
}

fn require_enabled(lookup: &dyn ConfigValueLookup, key: &str, _value: &str) -> crate::Result<()> {
    match lookup.get_config_value("enabled").as_deref() {
        Some("true") => Ok(()),
        _ => Err(ConfigCoreError::rejected_value(key, RequiresEnabled)),
    }
}

const PRIMARY_KEY: ConfigKey<Trimmed> = ConfigKey::new("primary", default_value);
const ENABLED_KEY: ConfigKey<bool> = ConfigKey::new("enabled", || true);
const DEPENDENT_KEY: ConfigKey<Trimmed> = ConfigKey::new("dependent", default_value);

const PRIMARY: ConfigDefinition = PRIMARY_KEY
    .definition()
    .i18n("primary_label", "primary_desc")
    .in_category("general")
    .described("primary setting");

const ENABLED: ConfigDefinition = ENABLED_KEY
    .definition()
    .i18n("enabled_label", "enabled_desc")
    .in_category("general")
    .described("enabled flag");

const DEPENDENT: ConfigDefinition = DEPENDENT_KEY
    .definition()
    .i18n("dependent_label", "dependent_desc")
    .validated_with(require_enabled)
    .restart_required()
    .sensitive()
    .visible_to(ConfigVisibility::Authenticated)
    .in_category("general")
    .described("dependent setting");

/// A definition under `key` for the key checks, whatever setting it stands for.
const fn keyed(key: &'static str) -> ConfigDefinition {
    ConfigDefinition::of(key, ConfigValueType::String, false, &PRIMARY_KEY).in_category("general")
}

const DUPLICATE: ConfigDefinition = keyed("primary");

static DEFAULT_CALLS: AtomicUsize = AtomicUsize::new(0);

fn counting_default() -> Trimmed {
    DEFAULT_CALLS.fetch_add(1, Ordering::Relaxed);
    Trimmed("counted".to_owned())
}

#[test]
fn definition_takes_key_type_and_default_from_the_setting() {
    assert_eq!(PRIMARY.key(), "primary");
    assert_eq!(PRIMARY.value_type(), ConfigValueType::String);
    assert_eq!(PRIMARY.default_storage(), "default");
    assert_eq!(ENABLED.value_type(), ConfigValueType::Boolean);
    assert_eq!(ENABLED.default_storage(), "true");

    // Unset metadata: a private, system-owned setting without labels.
    let bare = ENABLED_KEY.definition();
    assert_eq!(bare.label_i18n_key(), "");
    assert_eq!(bare.description_i18n_key(), "");
    assert_eq!(bare.category(), "");
    assert_eq!(bare.description(), "");
    assert_eq!(bare.visibility(), ConfigVisibility::Private);
    assert!(!bare.requires_restart());
    assert!(!bare.is_sensitive());

    assert_eq!(DEPENDENT.label_i18n_key(), "dependent_label");
    assert_eq!(DEPENDENT.description_i18n_key(), "dependent_desc");
    assert_eq!(DEPENDENT.category(), "general");
    assert_eq!(DEPENDENT.description(), "dependent setting");
    assert_eq!(DEPENDENT.visibility(), ConfigVisibility::Authenticated);
    assert!(DEPENDENT.requires_restart());
    assert!(DEPENDENT.is_sensitive());

    let debug = format!("{DEPENDENT:?}");
    assert!(debug.contains("\"dependent\""), "{debug}");
}

#[test]
fn registry_finds_definitions_by_key() {
    let registry = ConfigRegistry::__from_macro("registry", &[PRIMARY]);

    let definition = registry.require("primary").unwrap();

    assert_eq!(definition.key(), "primary");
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
        keyed("a"),
        keyed("ab"),
        keyed("ac"),
        keyed("aB"),
        keyed("\u{e9}"),
        keyed("\u{ea}"),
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
    crate::__assert_unique_config_definition_keys(&[keyed("")]);
}

#[test]
#[should_panic(expected = "config definition key cannot be empty")]
fn static_key_validation_rejects_empty_last_key() {
    crate::__assert_unique_config_definition_keys(&[PRIMARY, ENABLED, keyed("")]);
}

#[test]
fn registry_rejects_duplicate_keys_and_unknown_categories() {
    let duplicate_registry =
        ConfigRegistry::__from_macro("duplicate_registry", &[PRIMARY, DUPLICATE]);
    assert!(matches!(
        duplicate_registry.validate_unique_keys(),
        Err(ConfigCoreError::InvalidDefinition {
            key: "primary",
            problem: ConfigDefinitionProblem::DuplicateKey
        })
    ));

    let category_registry = ConfigRegistry::__from_macro("category_registry", &[PRIMARY]);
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
    const COUNTING: ConfigKey<Trimmed> = ConfigKey::new("primary", counting_default);
    const DUPLICATE_WITH_COUNTING_DEFAULT: ConfigDefinition = COUNTING.definition();
    const EMPTY: ConfigDefinition = keyed("");
    const WHITESPACE_ONLY: ConfigDefinition = keyed("   ");
    const TABBED: ConfigDefinition = keyed("\t\n");

    DEFAULT_CALLS.store(0, Ordering::Relaxed);
    let duplicate_registry =
        ConfigRegistry::__from_macro("duplicate_registry", &[PRIMARY, DUPLICATE]);
    assert!(duplicate_registry.default_seed_records().is_err());

    let duplicate_with_counting_default = ConfigRegistry::__from_macro(
        "duplicate_with_counting_default",
        &[PRIMARY, DUPLICATE_WITH_COUNTING_DEFAULT],
    );
    assert!(
        duplicate_with_counting_default
            .default_seed_records()
            .is_err()
    );
    assert_eq!(DEFAULT_CALLS.load(Ordering::Relaxed), 0);

    let empty_registry = ConfigRegistry::__from_macro("empty_registry", &[EMPTY]);
    assert!(empty_registry.default_seed_records().is_err());

    let whitespace_registry =
        ConfigRegistry::__from_macro("whitespace_registry", &[WHITESPACE_ONLY]);
    assert!(whitespace_registry.default_seed_records().is_err());

    let tabbed_registry = ConfigRegistry::__from_macro("tabbed_registry", &[TABBED]);
    assert!(tabbed_registry.default_seed_records().is_err());
}

#[test]
fn registry_normalizes_and_validates_known_values() {
    let registry = ConfigRegistry::__from_macro("registry", &[ENABLED, DEPENDENT]);
    let lookup = HashMap::from([("enabled".to_string(), "true".to_string())]);

    assert_eq!(
        registry
            .normalize_value(&lookup, "dependent", "  demo  ")
            .unwrap()
            .as_str(),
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
    let registry = ConfigRegistry::__from_macro("registry", &[ENABLED, DEPENDENT]);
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
    let registry = ConfigRegistry::__from_macro("registry", &[PRIMARY]);

    assert_eq!(
        registry
            .value_to_normalized_storage(&HashMap::new(), "primary", &ConfigValue::from("  x  "))
            .unwrap()
            .as_str(),
        "x"
    );
}

#[test]
fn registry_converts_registered_and_custom_values_for_storage() {
    let registry = ConfigRegistry::__from_macro("registry", &[PRIMARY]);

    assert_eq!(
        registry
            .value_to_storage_for_key(&HashMap::new(), "primary", &ConfigValue::from("  x  "))
            .unwrap(),
        StorageValue::Registered(CheckedValue::new(
            registry.id(),
            0,
            "primary",
            "x".to_owned()
        ))
    );
    assert_eq!(
        registry
            .value_to_storage_for_key(
                &HashMap::new(),
                "custom.banner",
                &ConfigValue::from("  x  ")
            )
            .unwrap(),
        StorageValue::Custom(CustomValue::new(
            "custom.banner".to_owned(),
            "  x  ".to_owned()
        ))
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
fn registry_refuses_a_registered_key_as_custom() {
    let registry = ConfigRegistry::__from_macro("registry", &[PRIMARY]);

    let error = registry.custom_value("primary", "x").unwrap_err();
    assert!(matches!(
        &error,
        ConfigCoreError::RegisteredKeyAsCustom { key } if key == "primary"
    ));
    assert_eq!(
        error.to_string(),
        "a registered config key cannot be written as a custom key"
    );

    assert_eq!(
        registry.custom_value("custom.banner", "  x  ").unwrap(),
        CustomValue::new("custom.banner".to_owned(), "  x  ".to_owned())
    );
}

#[test]
fn registry_applies_definition_metadata_to_system_rows() {
    let registry = ConfigRegistry::__from_macro("registry", &[DEPENDENT]);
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
    let registry = ConfigRegistry::__from_macro("registry", &[ENABLED, DEPENDENT]);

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

/// A setting stored sealed takes only an envelope through the check, is sensitive, and the
/// request path refuses it whatever the value: plaintext never reaches the store as checked.
#[test]
fn a_sealed_setting_takes_only_an_envelope_and_never_comes_from_a_request() {
    use crate::system::SealedSecret;

    const SIGNING_KEY: ConfigKey<SealedSecret> =
        ConfigKey::new("signing_key", SealedSecret::default);
    crate::define_config_registry! {
        static SEALED = [SIGNING_KEY.definition()];
    }
    const ENVELOPE: &str = "v1:AAECAwQFBgcICQoL:c2VhbGVk";
    let lookup = HashMap::<String, String>::new();
    let definition = SEALED.require("signing_key").unwrap();
    assert!(definition.is_sealed() && definition.is_sensitive());

    assert_eq!(
        SEALED
            .normalize_value(&lookup, "signing_key", ENVELOPE)
            .unwrap()
            .as_str(),
        ENVELOPE
    );
    assert_eq!(
        SEALED
            .normalize_value(&lookup, "signing_key", "")
            .unwrap()
            .as_str(),
        "",
        "not set"
    );
    for plaintext in [
        "-----BEGIN PRIVATE KEY-----",
        "hunter2",
        " v1:AAECAwQFBgcICQoL:c2VhbGVk",
    ] {
        let error = SEALED
            .normalize_value(&lookup, "signing_key", plaintext)
            .unwrap_err();
        assert!(
            matches!(&error, ConfigCoreError::InvalidTypedValue { key, .. } if key == "signing_key"),
            "{error:?}"
        );
        assert!(
            !format!("{error} {error:?}").contains(plaintext.trim()),
            "{error:?}"
        );
    }

    for value in [ENVELOPE, "hunter2"] {
        let refusals = [
            SEALED
                .value_to_storage_for_key(&lookup, "signing_key", &ConfigValue::from(value))
                .map(|_| ())
                .unwrap_err(),
            SEALED
                .value_to_normalized_storage(&lookup, "signing_key", &ConfigValue::from(value))
                .map(|_| ())
                .unwrap_err(),
        ];
        for error in refusals {
            assert!(
                matches!(&error, ConfigCoreError::SealedSetting { key } if key == "signing_key"),
                "{error:?}"
            );
            assert_eq!(
                error.to_string(),
                "a sealed config setting is written only as an envelope the product sealed"
            );
        }
    }
}
