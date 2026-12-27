use aster_forge_utils::setting::{
    Bounded, Bounds, CountBounds, FiniteF32, NonNegative, Positive, SettingError, SettingProblem,
    Switch,
};
use std::error::Error;

use super::{
    CheckedCache, ConfigReadError, RuntimeConfigChange, SyncConfigSnapshot, SyncRuntimeConfig,
    SystemConfigEntry,
};
use crate::{
    ConfigCoreError,
    system::{CheckedValue, ConfigKey, ConfigSource, ConfigValueType, ConfigVisibility},
};

/// A row whose change waits for a restart.
pub(super) fn restart_config(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        requires_restart: true,
        ..hot_config(key, value)
    }
}

/// A row that takes effect without a restart.
pub(super) fn hot_config(key: &str, value: &str) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: key.to_string(),
        value: value.to_string(),
        value_type: ConfigValueType::String,
        requires_restart: false,
        is_sensitive: false,
        source: ConfigSource::System,
        visibility: ConfigVisibility::Private,
        category: "general".to_string(),
        description: "test config".to_string(),
        namespace: String::new(),
        updated_at: chrono::DateTime::UNIX_EPOCH,
        updated_by: None,
    }
}

/// A replace reports the keys it changed, and the cache is a lookup for typed reads.
#[test]
fn sync_runtime_config_supports_hot_reads_and_diffs() {
    const ENABLED: ConfigKey<Switch, WriteRegistry> =
        ConfigKey::new("enabled", || Switch::from(false));
    let runtime_config = SyncRuntimeConfig::<WriteRegistry>::new();

    let changes = runtime_config.replace(vec![hot_config("enabled", "yes")]);

    assert_eq!(changes.len(), 1);
    assert_eq!(
        ENABLED.read(&runtime_config).map(bool::from).ok(),
        Some(true)
    );
    assert_eq!(
        ENABLED
            .read(&runtime_config.snapshot())
            .map(bool::from)
            .ok(),
        Some(true)
    );

    let changes = runtime_config.replace(vec![hot_config("limit", "10")]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Removed("enabled".to_string()),
            RuntimeConfigChange::Upserted(hot_config("limit", "10")),
        ]
    );
    assert_eq!(runtime_config.snapshot().get("limit"), Some("10"));
}

/// The product keeps its runtime cache behind an `Arc`: `ConfigKey::read` accepts that lookup
/// directly, and `ConfigCheck.cache` accepts `&Arc<SyncRuntimeConfig<R>>` as a `&dyn CheckedCache`
/// without `.as_ref()` or `&*` (#975).
#[test]
fn arc_runtime_config_is_a_lookup_and_a_checked_cache() {
    const ENABLED: ConfigKey<Switch, WriteRegistry> =
        ConfigKey::new("enabled", || Switch::from(false));
    let config = std::sync::Arc::new(SyncRuntimeConfig::<WriteRegistry>::new());
    config.apply(hot_config("enabled", "yes"));

    assert_eq!(ENABLED.read(&config).map(bool::from).ok(), Some(true));
    assert_eq!(ENABLED.read(&*config).map(bool::from).ok(), Some(true));

    let cache: &dyn CheckedCache = &config;
    assert_eq!(
        cache.changed_keys(vec![
            hot_config("enabled", "yes"),
            hot_config("limit", "10"),
        ]),
        vec!["limit".to_string()]
    );
}

#[test]
fn sync_runtime_config_ignores_restart_required_hot_update() {
    let runtime_config = SyncRuntimeConfig::<WriteRegistry>::new();
    runtime_config.apply(hot_config("static_key", "old"));

    let change = runtime_config.apply(restart_config("static_key", "new"));

    assert_eq!(change, None);
    assert_eq!(runtime_config.snapshot().get("static_key"), Some("old"));
}

#[test]
fn sync_replace_preserves_restart_required_existing_values() {
    let runtime_config = SyncRuntimeConfig::<WriteRegistry>::new();
    // First load inserts restart-only keys normally: nothing to preserve yet.
    runtime_config.replace(vec![
        restart_config("static_key", "old"),
        hot_config("flagged_key", "old"),
        hot_config("hot_key", "v1"),
    ]);

    let changes = runtime_config.replace(vec![
        // Restart-only and already present: kept until restart.
        restart_config("static_key", "new"),
        // The incoming row's flag decides, so this row is also kept;
        // the restart-required flag update itself is deferred.
        restart_config("flagged_key", "new"),
        // Hot key updates as usual.
        hot_config("hot_key", "v2"),
        // Restart-only but new: inserted on first sight.
        restart_config("fresh_static", "fresh"),
    ]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Upserted(restart_config("fresh_static", "fresh")),
            RuntimeConfigChange::Upserted(hot_config("hot_key", "v2")),
        ]
    );
    assert_eq!(runtime_config.snapshot().get("static_key"), Some("old"));
    assert_eq!(runtime_config.snapshot().get("hot_key"), Some("v2"));
    assert_eq!(runtime_config.snapshot().get("fresh_static"), Some("fresh"));
    // The whole record is preserved, including its flags.
    assert_eq!(
        runtime_config.snapshot().values.get("flagged_key").cloned(),
        Some(hot_config("flagged_key", "old"))
    );
}

/// A product's bounded setting, for the tests.
enum Supersampling {}
impl Bounds for Supersampling {
    const MIN: u64 = 1;
    const MAX: u64 = 4;
    const NAME: &'static str = "supersampling";
}
impl CountBounds for Supersampling {}

const POSITIVE: ConfigKey<Bounded<Positive>, WriteRegistry> =
    ConfigKey::new("positive", Bounded::new::<1>);
const MISSING: ConfigKey<Bounded<Positive>, WriteRegistry> =
    ConfigKey::new("missing", Bounded::new::<1>);
const ZERO: ConfigKey<Bounded<NonNegative>, WriteRegistry> =
    ConfigKey::new("zero", Bounded::new::<9>);
const ZERO_POSITIVE: ConfigKey<Bounded<Positive>, WriteRegistry> =
    ConfigKey::new("zero", Bounded::new::<1>);
const SWITCH_STRICT: ConfigKey<bool, WriteRegistry> = ConfigKey::new("switch", || false);
const FINITE: ConfigKey<FiniteF32, WriteRegistry> =
    ConfigKey::new("finite", || FiniteF32::try_from(1.0).unwrap());
const POSITIVE_TEXT: ConfigKey<String, WriteRegistry> = ConfigKey::new("positive", String::new);
const BOUNDED: ConfigKey<Bounded<Supersampling>, WriteRegistry> =
    ConfigKey::new("bounded", Bounded::new::<2>);
const TOO_LARGE: ConfigKey<Bounded<Supersampling>, WriteRegistry> =
    ConfigKey::new("too_large", Bounded::new::<2>);

/// A stored value is parsed into its type; a missing key is the default; an invalid value is an
/// error naming the key, with the type's rule as its source and never the stored text.
#[test]
fn config_key_read_returns_the_value_the_default_or_a_refusal_naming_the_key() {
    let lookup = WRITE_REGISTRY.lookup(std::collections::HashMap::from([
        ("positive".to_owned(), " 5 ".to_owned()),
        ("zero".to_owned(), "0".to_owned()),
        ("switch".to_owned(), "on".to_owned()),
        ("strict".to_owned(), "true".to_owned()),
        ("finite".to_owned(), "2.5".to_owned()),
        ("bounded".to_owned(), "secret-text".to_owned()),
        ("too_large".to_owned(), "9".to_owned()),
    ]));
    assert_eq!(POSITIVE.read(&lookup).map(u64::from).ok(), Some(5));
    assert_eq!(MISSING.read(&lookup).map(u64::from).ok(), Some(1));
    assert_eq!(ZERO.read(&lookup).map(u64::from).ok(), Some(0));
    assert_eq!(SWITCH.read(&lookup).map(bool::from).ok(), Some(true));
    assert_eq!(STRICT.read(&lookup).ok(), Some(true));
    assert_eq!(FINITE.read(&lookup).map(FiniteF32::get).ok(), Some(2.5));
    assert_eq!(POSITIVE_TEXT.read(&lookup).ok().as_deref(), Some(" 5 "));

    let refused = ZERO_POSITIVE.read(&lookup).unwrap_err();
    assert_eq!(refused.key(), "zero");
    assert_eq!(refused.to_string(), "the stored value of zero is invalid");
    let rule = std::error::Error::source(&refused)
        .and_then(|source| source.downcast_ref::<SettingError>())
        .expect("the setting's refusal");
    assert!(rule.is_for::<Bounded<Positive>>());
    assert_eq!(
        rule.problem(),
        SettingProblem::OutOfRange {
            min: 1,
            max: u64::MAX
        }
    );

    for setting in [BOUNDED, TOO_LARGE] {
        let refused = setting.read(&lookup).unwrap_err();
        let chain = format!(
            "{refused}: {}; {refused:?}",
            std::error::Error::source(&refused).unwrap()
        );
        assert!(!chain.contains("secret"), "{chain}");
        assert!(chain.contains("supersampling"), "{chain}");
    }
    assert!(SWITCH_STRICT.read(&lookup).is_err(), "bool is strict");
}

/// A build function's cross-key refusal names the key, carries the given source and quotes no
/// stored value in its `Display` or `Debug`.
#[test]
fn a_build_functions_refused_names_the_key_and_hides_the_value() {
    #[derive(Debug, thiserror::Error)]
    #[error("credentials with every origin is refused")]
    struct Combining;

    let refused = ConfigReadError::refused("cors_allow_credentials", Combining);
    assert_eq!(refused.key(), "cors_allow_credentials");
    assert_eq!(
        refused.to_string(),
        "the stored value of cors_allow_credentials is invalid"
    );
    let chain = format!(
        "{refused}: {}; {refused:?}",
        Error::source(&refused).unwrap()
    );
    assert!(chain.contains("credentials with every origin"), "{chain}");
    assert!(!chain.contains("stored-input"), "{chain}");

    let boxed: Box<dyn Error + Send + Sync> = Box::new(Combining);
    let refused = ConfigReadError::refused("cors_allow_credentials", boxed);
    assert_eq!(refused.key(), "cors_allow_credentials");
}

crate::define_config_registry! {
    static WRITE_REGISTRY: ConfigRegistry<WriteRegistry> = [WriteSettings];
}
crate::define_config_group! {
    group WriteSettings: ConfigGroup<WriteRegistry>;
    const SWITCH: Switch = ("switch", || Switch::from(false));
    const STRICT: bool = ("strict", || false);
    const INTERVAL: Bounded<Positive> = ("interval", Bounded::new::<1>);
    const SUPERSAMPLING: Bounded<Supersampling> = ("supersampling", Bounded::new::<2>);
    const SCALE: FiniteF32 = ("scale", || FiniteF32::try_from(1.0).unwrap());
}

/// The write path parses the value and stores it in its type's form; a refusal names the key and
/// the rule, never the value.
#[test]
fn the_write_check_stores_the_canonical_form_and_refuses_with_the_key() {
    let lookup = WRITE_REGISTRY.lookup(std::collections::HashMap::<String, String>::new());
    let normalize = |key: &str, value: &str| {
        WRITE_REGISTRY
            .normalize_value(&lookup, key, value)
            .map(CheckedValue::into_stored)
    };
    for (value, stored) in [(" true ", "true"), ("false", "false")] {
        assert_eq!(normalize("switch", value).unwrap(), stored);
    }
    assert_eq!(normalize("interval", " 60 ").unwrap(), "60");
    assert_eq!(normalize("supersampling", "4").unwrap(), "4");
    assert_eq!(normalize("scale", " 11.5 ").unwrap(), "11.5");
    assert_eq!(normalize("strict", "true").unwrap(), "true");

    for (key, value, rule) in [
        (
            "supersampling",
            "2.5",
            "supersampling must be a whole number",
        ),
        (
            "supersampling",
            "5",
            "supersampling must be between 1 and 4",
        ),
        // Finite as a number, infinite as an `f32`.
        ("scale", "1e39", "number must be a finite number"),
    ] {
        let error = normalize(key, value).unwrap_err();
        assert!(
            matches!(&error, ConfigCoreError::InvalidTypedValue { key: refused, .. } if refused == key),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("config {key} is not a valid value of its setting type")
        );
        assert_eq!(std::error::Error::source(&error).unwrap().to_string(), rule);
        assert!(!format!("{error:?}").contains("secret"), "{error:?}");
    }
}

/// `Debug` never prints a sensitive row's value; the snapshot and runtime cache print through
/// that `Debug` and stay redacted too.
#[test]
fn system_config_entry_debug_redacts_sensitive_values() {
    let sensitive = SystemConfigEntry {
        key: "smtp_password".to_string(),
        value: "hunter2".to_string(),
        is_sensitive: true,
        ..hot_config("unused", "unused")
    };
    let entry = format!("{sensitive:?}");
    assert!(!entry.contains("hunter2"), "{entry}");
    assert!(entry.contains("<redacted>"), "{entry}");
    assert!(entry.contains("smtp_password"), "{entry}");

    let public = hot_config("site_name", "Aster");
    let entry = format!("{public:?}");
    assert!(entry.contains("Aster"), "{entry}");

    let snapshot =
        SyncConfigSnapshot::<WriteRegistry>::from_configs(vec![sensitive.clone(), public]);
    let rendered = format!("{snapshot:?}");
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(rendered.contains("<redacted>"), "{rendered}");
    assert!(rendered.contains("Aster"), "{rendered}");

    let runtime = SyncRuntimeConfig::<WriteRegistry>::new();
    let changes = runtime.replace(vec![sensitive]);
    let rendered = format!("{runtime:?}");
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(rendered.contains("<redacted>"), "{rendered}");
    let change = format!("{:?}", changes.first().expect("one change"));
    assert!(!change.contains("hunter2"), "{change}");
    assert!(change.contains("<redacted>"), "{change}");
}

mod logging;
