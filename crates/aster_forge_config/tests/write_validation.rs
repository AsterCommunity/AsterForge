//! Public registry write contracts and short-circuit boundaries.
#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::cell::RefCell;
use std::fmt;
use std::str::FromStr;

use aster_forge_config::{
    ConfigCoreError, Result,
    system::{
        ConfigValue, ConfigValueLookup, ConfigValueType, SettingValue, StorageValue,
        validate_storage_value,
    },
};
use aster_forge_utils::setting::{Bounded, Bounds, DurationBounds, SettingError, Switch};

/// The test setting's range: 1 to 60 seconds.
enum TtlBounds {}
impl Bounds for TtlBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 60;
    const NAME: &'static str = "ttl (seconds)";
}
impl DurationBounds for TtlBounds {}

thread_local! {
    /// The stages a write went through, in order: `parsed` when the setting's type parsed the
    /// value, and every key a lookup was asked for.
    static STAGES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn record(stage: &str) {
    STAGES.with(|stages| stages.borrow_mut().push(stage.to_owned()));
}

fn take_stages() -> Vec<String> {
    STAGES.with(|stages| std::mem::take(&mut *stages.borrow_mut()))
}

/// A product's setting type over the bounded TTL, with one faulty value: `13` parses, but is
/// stored as text that is not a number, to exercise the output structure check.
enum Ttl {
    Valid(Bounded<TtlBounds>),
    Faulty,
}

impl FromStr for Ttl {
    type Err = SettingError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        record("parsed");
        if value == "13" {
            return Ok(Self::Faulty);
        }
        value.parse().map(Self::Valid)
    }
}

impl fmt::Display for Ttl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Valid(ttl) => fmt::Display::fmt(ttl, formatter),
            Self::Faulty => formatter.write_str("not-a-number"),
        }
    }
}

impl SettingValue for Ttl {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Number;
}

/// The dependency validator's own refusal.
#[derive(Debug, thiserror::Error)]
#[error("requires enabled=true")]
struct RequiresEnabled;

fn validate_dependency(
    lookup: &dyn ConfigValueLookup<Registry>,
    key: &str,
    value: &str,
) -> Result<()> {
    let _ = DEPENDENCY_CALLED.read(lookup);
    assert!(matches!(value, "1" | "5" | "60"));
    if !matches!(ENABLED.read(lookup), Ok(true)) {
        return Err(ConfigCoreError::rejected_value(key, RequiresEnabled));
    }
    Ok(())
}

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Registry> = [Settings];
}
aster_forge_config::define_config_group! {
    group Settings: ConfigGroup<Registry>;
    const TTL_SETTING: Ttl = ("ttl", || Ttl::Valid(Bounded::secs::<5>()))
        .validated_with(validate_dependency);
    /// Read by the validator only to record that it ran.
    const DEPENDENCY_CALLED: String = ("dependency_called", String::new);
    /// The switch the dependency needs.
    const ENABLED: bool = ("enabled", || false);
}

/// A lookup that records every key it is asked for and has `enabled` stored as `enabled`.
fn recording_lookup(enabled: Switch) -> impl Fn(&str) -> Option<String> {
    move |key: &str| {
        record(key);
        (key == "enabled" && enabled.get()).then(|| "true".to_string())
    }
}

#[test]
fn structure_validation_does_not_enforce_domain_rules() {
    for value in ["0", "61", "13", "1.5", "-1"] {
        validate_storage_value(ConfigValueType::Number, value).unwrap();
    }
    for value in ["", "text", "NaN", "inf", "-inf", "1e999"] {
        assert!(validate_storage_value(ConfigValueType::Number, value).is_err());
    }
    assert!(take_stages().is_empty(), "structure checks parse nothing");
}

#[derive(Clone, Copy, Debug)]
enum EntryPoint {
    LogicalString,
    StorageString,
    RegisteredOrCustomApiValue,
}

fn normalize(
    entry: EntryPoint,
    lookup: &dyn ConfigValueLookup<Registry>,
    value: &str,
) -> Result<String> {
    match entry {
        EntryPoint::LogicalString => REGISTRY
            .normalize_value(lookup, "ttl", value)
            .map(|value| value.as_str().to_owned()),
        EntryPoint::StorageString => REGISTRY.storage_value(lookup, "ttl", value).map(|value| {
            assert!(matches!(value, StorageValue::Registered(_)), "{value:?}");
            value.as_str().to_owned()
        }),
        EntryPoint::RegisteredOrCustomApiValue => REGISTRY
            .value_to_storage_for_key(lookup, "ttl", &ConfigValue::from(value))
            .map(|value| {
                assert!(matches!(value, StorageValue::Registered(_)), "{value:?}");
                value.as_str().to_owned()
            }),
    }
}

#[test]
fn every_full_validation_entry_obeys_stage_order_and_short_circuits() {
    for entry in [
        EntryPoint::LogicalString,
        EntryPoint::StorageString,
        EntryPoint::RegisteredOrCustomApiValue,
    ] {
        for (input, enabled, expected_stages, expected_value) in [
            ("text", Switch::from(true), vec![], None),
            ("NaN", Switch::from(true), vec![], None),
            ("61", Switch::from(true), vec!["parsed"], None),
            ("13", Switch::from(true), vec!["parsed"], None),
            (
                "005",
                Switch::from(false),
                vec!["parsed", "dependency_called", "enabled"],
                None,
            ),
            (
                "005",
                Switch::from(true),
                vec!["parsed", "dependency_called", "enabled"],
                Some("5"),
            ),
        ] {
            let result = normalize(entry, &REGISTRY.lookup(recording_lookup(enabled)), input);
            match expected_value {
                Some(expected) => assert_eq!(result.unwrap(), expected, "{entry:?}: {input}"),
                None => assert!(result.is_err(), "{entry:?}: {input}"),
            }
            assert_eq!(take_stages(), expected_stages, "{entry:?}: {input}");
        }
    }
}

/// A value the setting's type refuses is [`ConfigCoreError::InvalidTypedValue`] with the type's
/// error; output the type stores in the wrong shape is a structural refusal.
#[test]
fn setting_and_output_refusals_are_classified() {
    let lookup = REGISTRY.lookup(recording_lookup(Switch::from(true)));
    let error = REGISTRY.normalize_value(&lookup, "ttl", "61").unwrap_err();
    let ConfigCoreError::InvalidTypedValue { key, source } = &error else {
        panic!("unexpected {error:?}");
    };
    assert_eq!(key, "ttl");
    assert!(
        source
            .downcast_ref::<SettingError>()
            .is_some_and(SettingError::is_for::<Bounded<TtlBounds>>)
    );
    assert!(matches!(
        REGISTRY.normalize_value(&lookup, "ttl", "13"),
        Err(ConfigCoreError::InvalidValue { key, .. }) if key == "ttl"
    ));
}

#[test]
fn the_setting_type_enforces_closed_integer_bounds() {
    let lookup = REGISTRY.lookup(|key: &str| (key == "enabled").then(|| "true".to_string()));
    for (input, expected) in [("1", "1"), ("60", "60"), (" 005 ", "5")] {
        assert_eq!(
            REGISTRY
                .normalize_value(&lookup, "ttl", input)
                .unwrap()
                .as_str(),
            expected
        );
    }
    for input in [
        "0",
        "61",
        "-1",
        "1.5",
        "1e1",
        "18446744073709551616",
        "",
        "NaN",
        "inf",
        "-inf",
    ] {
        assert!(
            REGISTRY.normalize_value(&lookup, "ttl", input).is_err(),
            "{input}"
        );
    }
}

#[test]
fn missing_dependency_is_rejected() {
    let lookup = REGISTRY.lookup(|_: &str| None);
    let error = REGISTRY.normalize_value(&lookup, "ttl", "5").unwrap_err();
    assert!(
        matches!(&error, ConfigCoreError::RejectedValue { key, source }
            if key == "ttl" && source.downcast_ref::<RequiresEnabled>().is_some()),
        "{error:?}"
    );
}

#[test]
fn unknown_key_and_wrong_api_shape_do_not_invoke_callbacks() {
    let lookup = REGISTRY.lookup(|_: &str| -> Option<String> { panic!("callbacks must not run") });
    assert!(matches!(
        REGISTRY.normalize_value(&lookup, "unknown", "5"),
        Err(ConfigCoreError::UnknownKey { key }) if key == "unknown"
    ));
    // A key the registry does not declare is a custom key's value, checked by nothing.
    assert!(matches!(
        REGISTRY.storage_value(&lookup, "unknown", "5"),
        Ok(StorageValue::Custom(_))
    ));
    let array = ConfigValue::StringArray(vec!["5".to_string()]);
    assert!(
        REGISTRY
            .value_to_storage_for_key(&lookup, "ttl", &array)
            .is_err()
    );
    assert!(take_stages().is_empty(), "nothing was parsed");
}

#[test]
fn custom_scalar_path_preserves_values_and_leaves_domain_rules_to_product() {
    let lookup = REGISTRY
        .lookup(|_: &str| -> Option<String> { panic!("custom keys have no registry callbacks") });
    for input in [
        "",
        "  custom value  ",
        "NaN",
        "[not JSON]",
        "secret:v1:opaque",
    ] {
        let value = REGISTRY
            .value_to_storage_for_key(&lookup, "custom.key", &ConfigValue::from(input))
            .unwrap();
        assert!(matches!(value, StorageValue::Custom(_)), "{value:?}");
        assert_eq!((value.key(), value.as_str()), ("custom.key", input));
    }
    assert!(
        REGISTRY
            .value_to_storage_for_key(&lookup, "custom.key", &ConfigValue::StringArray(vec![]))
            .is_err()
    );
}

aster_forge_config::define_config_registry! {
    static WITHOUT_VALIDATOR: ConfigRegistry<WithoutValidator> = [WithoutValidatorSettings];
}
aster_forge_config::define_config_group! {
    group WithoutValidatorSettings: ConfigGroup<WithoutValidator>;
    const UNVALIDATED_TTL: Ttl = ("ttl", || Ttl::Valid(Bounded::secs::<5>()));
}

/// Without a dependency validator, the setting's own write check still runs: no definition can
/// store a value its type refuses.
#[test]
fn a_definition_without_a_dependency_validator_still_checks_its_type() {
    let lookup = WITHOUT_VALIDATOR.lookup(recording_lookup(Switch::from(false)));
    assert_eq!(
        WITHOUT_VALIDATOR
            .normalize_value(&lookup, "ttl", "005")
            .unwrap()
            .as_str(),
        "5"
    );
    assert_eq!(take_stages(), ["parsed"]);
    assert!(matches!(
        WITHOUT_VALIDATOR.normalize_value(&lookup, "ttl", " 61 "),
        Err(ConfigCoreError::InvalidTypedValue { .. })
    ));
}

#[test]
fn array_and_boolean_structure_boundaries_match_registered_types() {
    for value in ["[]", r#"["", "https://example.com"]"#] {
        validate_storage_value(ConfigValueType::StringArray, value).unwrap();
    }
    for value in ["", "null", "{}", "[1]", "[true]", "[null]", "[\"x\",]"] {
        assert!(
            validate_storage_value(ConfigValueType::StringArray, value).is_err(),
            "{value}"
        );
    }
    for value in ["true", "false"] {
        validate_storage_value(ConfigValueType::Boolean, value).unwrap();
    }
    for value in ["", "yes", "1", "null"] {
        assert!(
            validate_storage_value(ConfigValueType::Boolean, value).is_err(),
            "{value}"
        );
    }
}

aster_forge_config::define_config_registry! {
    static BOOLEANS: ConfigRegistry<Booleans> = [BooleansSettings];
}
aster_forge_config::define_config_group! {
    group BooleansSettings: ConfigGroup<Booleans>;
    const SWITCH: Switch = ("boolean", || Switch::from(false));
    const STRICT: bool = ("strict", || false);
}

// The same keys read with the other boolean type, as a product that changed a setting's type
// would: each type takes the stored form.
aster_forge_config::define_config_registry! {
    static RETYPED: ConfigRegistry<Retyped> = [RetypedSettings];
}
aster_forge_config::define_config_group! {
    group RetypedSettings: ConfigGroup<Retyped>;
    const SWITCH_AS_BOOL: bool = ("boolean", || false);
    const STRICT_AS_SWITCH: Switch = ("strict", || Switch::from(false));
}

/// A boolean saved with surrounding whitespace is stored as `true` or `false`, so the strict
/// reader takes what the write path accepted: a saved value never refuses the next start.
#[test]
fn a_saved_boolean_is_stored_in_the_form_every_reader_takes() {
    let nothing = |_: &str| -> Option<String> { None };
    for (key, input, stored, on) in [
        ("boolean", " true", "true", true),
        ("boolean", "false \n", "false", false),
        // The input is trimmed before the setting's type parses it.
        ("strict", " true ", "true", true),
    ] {
        // Each type's write check stores the same form.
        let saved = BOOLEANS
            .normalize_value(&BOOLEANS.lookup(nothing), key, input)
            .unwrap()
            .as_str()
            .to_owned();
        let saved_retyped = RETYPED
            .normalize_value(&RETYPED.lookup(nothing), key, input)
            .unwrap()
            .as_str()
            .to_owned();
        assert_eq!(
            (saved.as_str(), saved_retyped.as_str()),
            (stored, stored),
            "{key}"
        );
        // And each type reads it back.
        let rows = std::collections::HashMap::from([(key.to_owned(), saved)]);
        let (in_booleans, in_retyped) = (BOOLEANS.lookup(rows.clone()), RETYPED.lookup(rows));
        let (as_bool, as_switch) = if key == "boolean" {
            (
                SWITCH_AS_BOOL.read(&in_retyped).ok(),
                SWITCH.read(&in_booleans).map(bool::from).ok(),
            )
        } else {
            (
                STRICT.read(&in_booleans).ok(),
                STRICT_AS_SWITCH.read(&in_retyped).map(bool::from).ok(),
            )
        };
        assert_eq!((as_bool, as_switch), (Some(on), Some(on)), "{key}");
    }
}
