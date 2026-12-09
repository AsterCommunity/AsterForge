use async_trait::async_trait;

use aster_forge_utils::setting::{
    Bounded, Bounds, CountBounds, FiniteF32, NonNegative, Positive, SettingError, SettingProblem,
    Switch,
};

use super::{
    AsyncConfigStore, AsyncRuntimeConfig, RuntimeConfigChange, SyncRuntimeConfig, SystemConfigEntry,
};
use crate::{
    ConfigCoreError, Result,
    system::{
        CheckedValue, ConfigKey, ConfigRegistry, ConfigSource, ConfigValueType, ConfigVisibility,
    },
};

pub(super) fn config(key: &str, value: &str, requires_restart: bool) -> SystemConfigEntry {
    SystemConfigEntry {
        id: 1,
        key: key.to_string(),
        value: value.to_string(),
        value_type: ConfigValueType::String,
        requires_restart,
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

pub(super) struct StaticStore(pub(super) Vec<SystemConfigEntry>);

#[async_trait]
impl AsyncConfigStore for StaticStore {
    async fn load_all(&self) -> Result<Vec<SystemConfigEntry>> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn reload_replaces_snapshot_and_reports_changes() {
    const ENABLED: ConfigKey<Switch> = ConfigKey::new("enabled", || Switch::from(false));
    let runtime_config = AsyncRuntimeConfig::new();

    let changes = runtime_config
        .reload(&StaticStore(vec![config("enabled", "yes", false)]))
        .await
        .unwrap();

    assert_eq!(changes.len(), 1);
    assert_eq!(
        ENABLED
            .read(&runtime_config.snapshot().await)
            .map(bool::from)
            .ok(),
        Some(true)
    );

    let changes = runtime_config
        .reload(&StaticStore(vec![config("limit", "10", false)]))
        .await
        .unwrap();

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Removed("enabled".to_string()),
            RuntimeConfigChange::Upserted(config("limit", "10", false)),
        ]
    );
    assert_eq!(runtime_config.snapshot().await.get("limit"), Some("10"));
}

#[tokio::test]
async fn apply_ignores_hot_update_for_restart_required_existing_value() {
    let runtime_config = AsyncRuntimeConfig::new();
    runtime_config
        .apply(config("static_key", "old", false))
        .await;

    let change = runtime_config
        .apply(config("static_key", "new", true))
        .await;

    assert_eq!(change, None);
    assert_eq!(
        runtime_config.get("static_key").await.as_deref(),
        Some("old")
    );
}

#[tokio::test]
async fn reload_preserves_restart_required_existing_values() {
    let runtime_config = AsyncRuntimeConfig::new();
    // First load inserts restart-only keys normally: nothing to preserve yet.
    runtime_config
        .reload(&StaticStore(vec![
            config("static_key", "old", true),
            config("hot_key", "v1", false),
        ]))
        .await
        .unwrap();

    let changes = runtime_config
        .reload(&StaticStore(vec![
            // Restart-only and already present: kept until restart.
            config("static_key", "new", true),
            // Hot key updates as usual.
            config("hot_key", "v2", false),
            // Restart-only but new: inserted on first sight.
            config("fresh_static", "fresh", true),
        ]))
        .await
        .unwrap();

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Upserted(config("fresh_static", "fresh", true)),
            RuntimeConfigChange::Upserted(config("hot_key", "v2", false)),
        ]
    );
    assert_eq!(
        runtime_config.get("static_key").await.as_deref(),
        Some("old")
    );
    assert_eq!(runtime_config.get("hot_key").await.as_deref(), Some("v2"));
    assert_eq!(
        runtime_config.get("fresh_static").await.as_deref(),
        Some("fresh")
    );
}

#[test]
fn sync_runtime_config_supports_hot_reads_and_diffs() {
    let runtime_config = SyncRuntimeConfig::new();

    let changes = runtime_config.replace(vec![config("enabled", "yes", false)]);

    assert_eq!(changes.len(), 1);
    assert_eq!(runtime_config.get("enabled").as_deref(), Some("yes"));

    let changes = runtime_config.replace(vec![config("limit", "10", false)]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Removed("enabled".to_string()),
            RuntimeConfigChange::Upserted(config("limit", "10", false)),
        ]
    );
    assert_eq!(runtime_config.snapshot().get("limit"), Some("10"));
}

#[test]
fn sync_runtime_config_ignores_restart_required_hot_update() {
    let runtime_config = SyncRuntimeConfig::new();
    runtime_config.apply(config("static_key", "old", false));

    let change = runtime_config.apply(config("static_key", "new", true));

    assert_eq!(change, None);
    assert_eq!(runtime_config.get("static_key").as_deref(), Some("old"));
}

#[test]
fn sync_replace_preserves_restart_required_existing_values() {
    let runtime_config = SyncRuntimeConfig::new();
    // First load inserts restart-only keys normally: nothing to preserve yet.
    runtime_config.replace(vec![
        config("static_key", "old", true),
        config("flagged_key", "old", false),
        config("hot_key", "v1", false),
    ]);

    let changes = runtime_config.replace(vec![
        // Restart-only and already present: kept until restart.
        config("static_key", "new", true),
        // The incoming row's flag decides, so this row is also kept;
        // the restart-required flag update itself is deferred.
        config("flagged_key", "new", true),
        // Hot key updates as usual.
        config("hot_key", "v2", false),
        // Restart-only but new: inserted on first sight.
        config("fresh_static", "fresh", true),
    ]);

    assert_eq!(
        changes,
        vec![
            RuntimeConfigChange::Upserted(config("fresh_static", "fresh", true)),
            RuntimeConfigChange::Upserted(config("hot_key", "v2", false)),
        ]
    );
    assert_eq!(runtime_config.get("static_key").as_deref(), Some("old"));
    assert_eq!(runtime_config.get("hot_key").as_deref(), Some("v2"));
    assert_eq!(runtime_config.get("fresh_static").as_deref(), Some("fresh"));
    // The whole record is preserved, including its flags.
    assert_eq!(
        runtime_config.get_model("flagged_key"),
        Some(config("flagged_key", "old", false))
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

const POSITIVE: ConfigKey<Bounded<Positive>> = ConfigKey::new("positive", Bounded::new::<1>);
const MISSING: ConfigKey<Bounded<Positive>> = ConfigKey::new("missing", Bounded::new::<1>);
const ZERO: ConfigKey<Bounded<NonNegative>> = ConfigKey::new("zero", Bounded::new::<9>);
const ZERO_POSITIVE: ConfigKey<Bounded<Positive>> = ConfigKey::new("zero", Bounded::new::<1>);
const SWITCH: ConfigKey<Switch> = ConfigKey::new("switch", || Switch::from(false));
const SWITCH_STRICT: ConfigKey<bool> = ConfigKey::new("switch", || false);
const STRICT: ConfigKey<bool> = ConfigKey::new("strict", || false);
const FINITE: ConfigKey<FiniteF32> = ConfigKey::new("finite", || FiniteF32::try_from(1.0).unwrap());
const POSITIVE_TEXT: ConfigKey<String> = ConfigKey::new("positive", String::new);
const BOUNDED: ConfigKey<Bounded<Supersampling>> = ConfigKey::new("bounded", Bounded::new::<2>);
const TOO_LARGE: ConfigKey<Bounded<Supersampling>> = ConfigKey::new("too_large", Bounded::new::<2>);

/// A stored value is parsed into its type; a missing key is the default; an invalid value is an
/// error naming the key, with the type's rule as its source and never the stored text.
#[test]
fn config_key_read_returns_the_value_the_default_or_a_refusal_naming_the_key() {
    let lookup = std::collections::HashMap::from([
        ("positive".to_owned(), " 5 ".to_owned()),
        ("zero".to_owned(), "0".to_owned()),
        ("switch".to_owned(), "on".to_owned()),
        ("strict".to_owned(), "true".to_owned()),
        ("finite".to_owned(), "2.5".to_owned()),
        ("bounded".to_owned(), "secret-text".to_owned()),
        ("too_large".to_owned(), "9".to_owned()),
    ]);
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

const INTERVAL: ConfigKey<Bounded<Positive>> = ConfigKey::new("interval", Bounded::new::<1>);
const SUPERSAMPLING: ConfigKey<Bounded<Supersampling>> =
    ConfigKey::new("supersampling", Bounded::new::<2>);
const SCALE: ConfigKey<FiniteF32> = ConfigKey::new("scale", || FiniteF32::try_from(1.0).unwrap());

crate::define_config_registry! {
    static WRITE_REGISTRY = [
    SWITCH.definition(),
    STRICT.definition(),
    INTERVAL.definition(),
    SUPERSAMPLING.definition(),
    SCALE.definition(),
];
}

/// The write path parses the value and stores it in its type's form; a refusal names the key and
/// the rule, never the value.
#[test]
fn the_write_check_stores_the_canonical_form_and_refuses_with_the_key() {
    let lookup = std::collections::HashMap::<String, String>::new();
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

mod logging;
