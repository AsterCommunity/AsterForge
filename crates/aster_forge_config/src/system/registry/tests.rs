#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

use super::{
    CheckedValue, ConfigDeclaration, ConfigDefinition, ConfigRegistry, ConfigSeedRecord,
    ConfigValueLookup, ConfigValueType, CustomValue, StorageValue,
};
use crate::{
    ConfigCoreError, ConfigValueProblem,
    system::{
        ConfigKey, ConfigSource, ConfigValue, ConfigVisibility, SettingValue, SystemConfigEntry,
    },
};

mod groups;

/// The registry marker of these tests' declarations.
struct Test;

/// A registry of one group, built without the macro's compile-time key checks (duplicate and
/// empty keys are the cases under test).
macro_rules! hand_built {
    ($declarations:expr $(,)?) => {
        ConfigRegistry::<Test>::__from_macro(const { &[$declarations] })
    };
}

/// The key check over groups of `declarations`, as a registry runs it at compile time.
fn check_keys(groups: &[&'static [ConfigDeclaration<Test>]]) {
    crate::__assert_unique_config_definition_keys(groups);
}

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

fn require_enabled(
    lookup: &dyn ConfigValueLookup<Test>,
    key: &str,
    _value: &str,
) -> crate::Result<()> {
    match super::stored(lookup, "enabled").as_deref() {
        Some("true") => Ok(()),
        _ => Err(ConfigCoreError::rejected_value(key, RequiresEnabled)),
    }
}

const PRIMARY_KEY: ConfigKey<Trimmed, Test> = ConfigKey::new("primary", default_value);
const ENABLED_KEY: ConfigKey<bool, Test> = ConfigKey::new("enabled", || true);
const DEPENDENT_KEY: ConfigKey<Trimmed, Test> = ConfigKey::new("dependent", default_value);

const PRIMARY: ConfigDeclaration<Test> = PRIMARY_KEY
    .declaration()
    .i18n("primary_label", "primary_desc")
    .in_category("general")
    .described("primary setting");

const ENABLED: ConfigDeclaration<Test> = ENABLED_KEY
    .declaration()
    .i18n("enabled_label", "enabled_desc")
    .in_category("general")
    .described("enabled flag");

const DEPENDENT: ConfigDeclaration<Test> = DEPENDENT_KEY
    .declaration()
    .i18n("dependent_label", "dependent_desc")
    .validated_with(require_enabled)
    .restart_required()
    .sensitive()
    .visible_to(ConfigVisibility::Authenticated)
    .in_category("general")
    .described("dependent setting");

/// A definition under `key` for the key checks, whatever setting it stands for.
const fn keyed(key: &'static str) -> ConfigDeclaration<Test> {
    ConfigDeclaration::of(ConfigDefinition::of(
        key,
        ConfigValueType::String,
        super::DefinitionSensitivity::Plain,
        &PRIMARY_KEY,
    ))
    .in_category("general")
}

const DUPLICATE: ConfigDeclaration<Test> = keyed("primary");
const EMPTY: ConfigDeclaration<Test> = keyed("");

#[test]
fn definition_takes_key_type_and_default_from_the_setting() {
    assert_eq!(PRIMARY.definition().key(), "primary");
    assert_eq!(PRIMARY.definition().value_type(), ConfigValueType::String);
    assert_eq!(PRIMARY.definition().default_storage(), "default");
    assert_eq!(ENABLED.definition().value_type(), ConfigValueType::Boolean);
    assert_eq!(ENABLED.definition().default_storage(), "true");

    // Unset metadata: a private, system-owned setting without labels.
    let bare = ENABLED_KEY.declaration();
    assert_eq!(bare.definition().label_i18n_key(), "");
    assert_eq!(bare.definition().description_i18n_key(), "");
    assert_eq!(bare.definition().category(), "");
    assert_eq!(bare.definition().description(), "");
    assert_eq!(bare.definition().visibility(), ConfigVisibility::Private);
    assert!(!bare.definition().requires_restart());
    assert!(!bare.definition().is_sensitive());

    assert_eq!(DEPENDENT.definition().label_i18n_key(), "dependent_label");
    assert_eq!(
        DEPENDENT.definition().description_i18n_key(),
        "dependent_desc"
    );
    assert_eq!(DEPENDENT.definition().category(), "general");
    assert_eq!(DEPENDENT.definition().description(), "dependent setting");
    assert_eq!(
        DEPENDENT.definition().visibility(),
        ConfigVisibility::Authenticated
    );
    assert!(DEPENDENT.definition().requires_restart());
    assert!(DEPENDENT.definition().is_sensitive());

    let debug = format!("{DEPENDENT:?}");
    assert!(debug.contains("\"dependent\""), "{debug}");
}

#[test]
fn registry_finds_definitions_by_key() {
    let registry = hand_built!(&[PRIMARY]);

    let definition = registry.require("primary").unwrap();

    assert_eq!(definition.key(), "primary");
    assert!(registry.contains_key("primary"));
    assert!(!registry.contains_key("missing"));
}

#[test]
fn static_key_validation_accepts_empty_and_single_definition_lists() {
    const _: () = crate::__assert_unique_config_definition_keys::<Test>(&[]);
    const _: () = crate::__assert_unique_config_definition_keys(&[&[PRIMARY]]);
    check_keys(&[]);
    check_keys(&[&[]]);
    check_keys(&[&[], &[]]);
    check_keys(&[&[PRIMARY]]);
    check_keys(&[&[], &[PRIMARY], &[]]);
}

#[test]
fn static_key_validation_distinguishes_lengths_bytes_and_unicode() {
    const DEFINITIONS: &[ConfigDeclaration<Test>] = &[
        keyed("a"),
        keyed("ab"),
        keyed("ac"),
        keyed("aB"),
        keyed("\u{e9}"),
        keyed("\u{ea}"),
    ];
    const _: () = crate::__assert_unique_config_definition_keys(&[DEFINITIONS]);
    check_keys(&[DEFINITIONS]);
    check_keys(&[&DEFINITIONS[..3], &[], &DEFINITIONS[3..]]);
}

#[test]
#[should_panic(expected = "duplicate config definition key")]
fn static_key_validation_rejects_adjacent_duplicates() {
    check_keys(&[&[PRIMARY, DUPLICATE]]);
}

#[test]
#[should_panic(expected = "duplicate config definition key")]
fn static_key_validation_rejects_non_adjacent_duplicates() {
    check_keys(&[&[ENABLED, PRIMARY, DEPENDENT, DUPLICATE]]);
}

/// Two groups of one registry share its keys: the last key of one group and the first of the
/// next are compared.
#[test]
#[should_panic(expected = "duplicate config definition key")]
fn static_key_validation_rejects_duplicates_across_adjacent_groups() {
    check_keys(&[&[ENABLED, PRIMARY], &[DUPLICATE, DEPENDENT]]);
}

/// A key is compared with every later group, not only the next one.
#[test]
#[should_panic(expected = "duplicate config definition key")]
fn static_key_validation_rejects_duplicates_across_distant_groups() {
    check_keys(&[&[PRIMARY, ENABLED], &[DEPENDENT], &[], &[DUPLICATE]]);
}

/// A key of a later group is compared with the groups after it, too.
#[test]
#[should_panic(expected = "duplicate config definition key")]
fn static_key_validation_rejects_duplicates_between_later_groups() {
    check_keys(&[&[ENABLED], &[PRIMARY], &[DEPENDENT, DUPLICATE]]);
}

#[test]
#[should_panic(expected = "config definition key cannot be empty")]
fn static_key_validation_rejects_empty_single_key() {
    check_keys(&[&[EMPTY]]);
}

#[test]
#[should_panic(expected = "config definition key cannot be empty")]
fn static_key_validation_rejects_empty_last_key() {
    check_keys(&[&[PRIMARY, ENABLED, EMPTY]]);
}

#[test]
#[should_panic(expected = "config definition key cannot be empty")]
fn static_key_validation_rejects_an_empty_key_in_a_later_group() {
    check_keys(&[&[PRIMARY], &[ENABLED, EMPTY]]);
}

/// The compile-time check refuses a key `str::trim` empties, as the runtime check did (#613): a
/// key of only whitespace, ASCII or not, used to compile and fail at startup. A key with a space
/// inside is not blank.
#[test]
fn static_key_validation_rejects_whitespace_only_keys() {
    for key in [" ", "\t\n", "\u{3000}", " \u{2003}\u{85} "] {
        let group: &'static [ConfigDeclaration<Test>] = Box::leak(Box::new([keyed(key)]));
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_keys(&[group])));
        assert!(result.is_err(), "{key:?}");
    }
    for key in ["a", " a", "a b", "\u{e9}", "\u{1f600}"] {
        check_keys(&[Box::leak(Box::new([keyed(key)]))]);
    }
}

#[test]
fn registry_rejects_unknown_categories() {
    let category_registry = hand_built!(&[PRIMARY]);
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
fn registry_normalizes_and_validates_known_values() {
    let registry = hand_built!(&[ENABLED, DEPENDENT]);
    let lookup = registry.lookup(HashMap::from([("enabled".to_string(), "true".to_string())]));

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
    let registry = hand_built!(&[ENABLED, DEPENDENT]);
    let failing_lookup = registry.lookup(HashMap::from([(
        "enabled".to_string(),
        "false".to_string(),
    )]));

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
    let registry = hand_built!(&[ENABLED]);
    let lookup = registry.lookup(|key: &str| (key == "enabled").then_some("true".to_string()));

    assert_eq!(super::stored(&lookup, "enabled"), Some("true".to_string()));
    assert_eq!(super::stored(&lookup, "missing"), None);
}

#[test]
fn registry_converts_api_values_into_normalized_storage() {
    let registry = hand_built!(&[PRIMARY]);

    assert_eq!(
        registry
            .value_to_storage_for_key(
                &registry.lookup(HashMap::<String, String>::new()),
                "primary",
                &ConfigValue::from("  x  ")
            )
            .unwrap()
            .as_str(),
        "x"
    );
}

#[test]
fn registry_converts_registered_and_custom_values_for_storage() {
    let registry = hand_built!(&[PRIMARY]);

    assert_eq!(
        registry
            .value_to_storage_for_key(
                &registry.lookup(HashMap::<String, String>::new()),
                "primary",
                &ConfigValue::from("  x  ")
            )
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
                &registry.lookup(HashMap::<String, String>::new()),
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
            &registry.lookup(HashMap::<String, String>::new()),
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
    let registry = hand_built!(&[PRIMARY]);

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
    let registry = hand_built!(&[DEPENDENT]);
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
    let registry = hand_built!(&[ENABLED, DEPENDENT]);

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

crate::define_config_registry! {
    static SEALED: ConfigRegistry<Sealed> = [SealedSettings];
}
crate::define_config_group! {
    group SealedSettings: ConfigGroup<Sealed>;
    const SIGNING_KEY: crate::system::SealedSecret =
        ("signing_key", crate::system::SealedSecret::default);
    // Declared sensitive too: sealed is the stronger form, and `.sensitive()` keeps it.
    const ALSO_SENSITIVE: crate::system::SealedSecret =
        ("also_sensitive", crate::system::SealedSecret::default).sensitive();
}

/// A setting stored sealed takes only an envelope through the check, is sensitive, and the
/// request path refuses it whatever the value: plaintext never reaches the store as checked.
#[test]
fn a_sealed_setting_takes_only_an_envelope_and_never_comes_from_a_request() {
    const ENVELOPE: &str = "v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw";
    let lookup = SEALED.lookup(HashMap::<String, String>::new());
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
        " v1:AAECAwQFBgcICQoL:c2VhbGVkLCAxNiBieXRlcw",
        // A ciphertext shorter than the GCM tag: never written by the sealer.
        "v1:AAECAwQFBgcICQoL:c2VhbGVk",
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
        let refusals = [SEALED
            .value_to_storage_for_key(&lookup, "signing_key", &ConfigValue::from(value))
            .map(|_| ())
            .unwrap_err()];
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

/// `.sensitive()` on a sealed declaration keeps it sealed: it is still sensitive, and the
/// request path still refuses it as sealed rather than taking a plaintext.
#[test]
fn sensitive_does_not_unseal_a_sealed_setting() {
    let lookup = SEALED.lookup(HashMap::<String, String>::new());
    let definition = SEALED.require("also_sensitive").unwrap();
    assert!(definition.is_sealed(), "still sealed");
    assert!(definition.is_sensitive());
    let error = SEALED
        .value_to_storage_for_key(&lookup, "also_sensitive", &ConfigValue::from("hunter2"))
        .unwrap_err();
    assert!(
        matches!(&error, ConfigCoreError::SealedSetting { key } if key == "also_sensitive"),
        "{error:?}"
    );
}
