//! Shared runtime configuration primitives for Aster services.
//!
//! This crate owns product-neutral configuration mechanics: typed configuration
//! definitions, registry construction, storage value conversion, in-process
//! runtime snapshots, reload diffing, and cross-process reload notifications.
//! Product crates still own their config keys, localized labels, domain-specific
//! normalizers, and any derived runtime state that is built from configuration values.
//!
//! Features beyond the core:
//!
//! - `store`: the `aster_forge_system_config` table, owned by this crate (RFC 0001):
//!   `SystemConfigStore`, a `ForgeStore` built from a `ForgeReady`. Runtime-only consumers enable
//!   this alone.
//! - `migrations` (implies `store`): the domain's Forge migration set `migrations()` and the
//!   legacy-table import (`legacy`), for the component that runs the migrations.
//! - `generated-secrets`: `generated_secrets`: secrets generated on first start and written back
//!   to `config.toml`.
//! - `config-migrations`: `config_migrations`: declared migrations of renamed, reshaped and
//!   removed `config.toml` keys, applied at startup. Both rewrite the file through
//!   `config_file`'s write path.
//! - `test-support` (implies `store`; `[dev-dependencies]` only): `SystemConfigStore::delete_any`,
//!   which deletes a system row too, for tests simulating a lost row.
//!
//! Neither feature selects a database TLS backend: the product selects it once on
//! `aster_forge_db`.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

extern crate self as aster_forge_config;

/// Configuration validation contract, the one way a configuration value is validated.
///
/// A leaf section implements it by hand; a root (or a nested group of sections) derives it with
/// [`ValidateConfig`], which validates every field and then the struct's cross-section rules.
/// A Forge config type gets its implementation from the `aster_forge_config` feature named after
/// its crate: `aster_forge_db::DatabaseConfigInput` needs `db`.
/// `aster_forge_logging::LoggingConfig` has it in every build, as config logs through
/// `aster_forge_logging` anyway.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a validated configuration section",
    label = "this field's type does not implement `ValidatableConfig`",
    note = "a Forge config type is validated through the matching `aster_forge_config` feature: \
            `aster_forge_db::DatabaseConfigInput` needs `aster_forge_config/db`",
    note = "a product's own section implements `aster_forge_config::ValidatableConfig` itself, \
            returning `Ok(())` when it has no rules"
)]
pub trait ValidatableConfig {
    /// Validates invariants owned by this configuration value.
    ///
    /// # Errors
    /// Returns a configuration error when an invariant is violated.
    fn validate(&self) -> Result<()>;
}

/// Loads an already-deserialized configuration and validates it with
/// [`ValidatableConfig::validate`]: for a root that derives [`ValidateConfig`], every section in
/// declaration order, then the root's cross-section rules.
///
/// Applications use this entry point after choosing their deserializer instead of duplicating
/// the validation sequence. A configuration value that was not loaded (built in memory, changed
/// after loading, kept in an `Arc<T>`) is validated by calling `validate()` on it: the one way,
/// which runs the same sections and rules (#102).
///
/// # Errors
/// Returns [`ConfigCoreError::Load`] holding the loader's error (its text only through
/// [`ConfigCoreError::operator_detail`]), or a section/root validation error.
pub fn load_config<T, E, F>(loader: F) -> Result<T>
where
    T: ValidatableConfig,
    E: std::error::Error + Send + Sync + 'static,
    F: FnOnce() -> std::result::Result<T, E>,
{
    let config = loader().map_err(|error| ConfigCoreError::Load(LoaderError::new(error)))?;
    config.validate()?;
    Ok(config)
}

/// Implements [`ValidatableConfig`] for a root (or nested) configuration struct: its `validate()`
/// validates every field, in declaration order, then runs the struct's cross-section rules, the
/// function named by `#[validate_config(cross_section = path::to::rules)]`
/// (`fn(&Self) -> aster_forge_config::Result<()>`). Without the attribute there are no
/// cross-section rules. A field that is itself a derived struct validates its own fields the same
/// way; a leaf section implements [`ValidatableConfig`] by hand.
///
/// ```
/// use aster_forge_config::{ConfigCoreError, ValidatableConfig, ValidateConfig};
///
/// #[derive(ValidateConfig)]
/// #[validate_config(cross_section = Config::cross_section)]
/// struct Config {
///     logging: aster_forge_logging::LoggingConfig,
/// }
///
/// impl Config {
///     /// Rules between sections; they run after every section passed.
///     fn cross_section(&self) -> aster_forge_config::Result<()> {
///         Ok(())
///     }
/// }
///
/// // A configuration built in memory (a test, a CLI override) gets the same checks as a loaded
/// // one, through the one entry point.
/// let config = Config {
///     logging: aster_forge_logging::LoggingConfig::default(),
/// };
/// config.validate()?;
/// # Ok::<(), ConfigCoreError>(())
/// ```
///
/// The derive is the struct's only `validate()`: a hand-written implementation next to it does
/// not compile, so a root cannot validate its own sections a second time or skip them.
///
/// ```compile_fail,E0119
/// #[derive(aster_forge_config::ValidateConfig)]
/// struct Root {
///     logging: aster_forge_logging::LoggingConfig,
/// }
///
/// impl aster_forge_config::ValidatableConfig for Root {
///     fn validate(&self) -> aster_forge_config::Result<()> {
///         Ok(())
///     }
/// }
/// ```
///
/// Every field must implement the contract:
///
/// ```compile_fail,E0277
/// struct UnvalidatedSection;
/// #[derive(aster_forge_config::ValidateConfig)]
/// struct Root { section: UnvalidatedSection }
/// ```
#[cfg_attr(
    not(feature = "db"),
    doc = "Without the `db` feature, `aster_forge_db::DatabaseConfigInput` is not a section \\
           either; the error's note names the feature. With `db` the same root compiles (the \\
           paired doctest under that feature), so the feature is the only difference:",
    doc = "",
    doc = "```compile_fail,E0277",
    doc = "#[derive(aster_forge_config::ValidateConfig)]",
    doc = "struct Root { database: aster_forge_db::DatabaseConfigInput }",
    doc = "```"
)]
#[cfg_attr(
    feature = "db",
    doc = "With the `db` feature, `aster_forge_db::DatabaseConfigInput` is a section (without it \\
           the same root does not compile; the paired `compile_fail` doctest):",
    doc = "",
    doc = "```",
    doc = "#[derive(aster_forge_config::ValidateConfig)]",
    doc = "struct Root { database: aster_forge_db::DatabaseConfigInput }",
    doc = "```"
)]
///
/// `aster_forge_logging::LoggingConfig` is a section in every build:
///
/// ```
/// #[derive(aster_forge_config::ValidateConfig)]
/// struct Root { logging: aster_forge_logging::LoggingConfig }
/// ```
pub use aster_forge_config_macros::ValidateConfig;

#[cfg(any(feature = "generated-secrets", feature = "config-migrations"))]
pub mod config_file;
#[cfg(feature = "config-migrations")]
pub mod config_migrations;
#[cfg(feature = "db")]
mod database;
pub mod environment;
mod error;
#[cfg(feature = "generated-secrets")]
pub mod generated_secrets;
mod logging;
#[cfg(feature = "migrations")]
mod migrations;
mod notification;
mod registry;
mod runtime;
#[cfg(feature = "store")]
mod store;
mod system_config;
mod value;

pub use error::{
    BoxedError, ConfigCoreError, ConfigDefinitionProblem, ConfigNotificationError,
    ConfigSettingProblem, ConfigValueProblem, LoaderError, Result,
};
#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
#[cfg(feature = "redis-pubsub")]
pub use notification::RedisConfigChangeNotifier;
pub use notification::{
    CONFIG_CHECK_INTERVAL, CONFIG_SYNC_BACKEND_DISABLED, CONFIG_SYNC_BACKEND_REDIS,
    ConfigChangeEvent, ConfigChangeNotifier, ConfigCheck, ConfigNotification,
    ConfigNotificationSource, ConfigReloadDecision, ConfigReloadMessage, ConfigReloadObservation,
    ConfigReloadObserver, ConfigReloadWorkerConfig, ConfigSyncConfig,
    ConfigSyncConnectionObservation, ConfigSyncConnectionObserver, ConfigSyncEndpoint,
    ConfigSyncRuntime, InMemoryConfigNotifier, SharedConfigChangeNotifier,
    build_config_sync_runtime, build_config_sync_runtime_with_runtime_id,
    decode_config_reload_transport_payload, handle_config_reload_notification,
    run_config_reload_supervisor, run_config_reload_supervisor_with_observers,
    run_config_reload_worker, run_config_reload_worker_with_observer,
};
pub use registry::{
    ConfigDefinition, ConfigDependencyValidator, ConfigNormalizer, ConfigRegistry,
    ConfigSeedRecord, ConfigValueLookup,
};
pub use runtime::{
    AsyncConfigSnapshot, AsyncConfigStore, AsyncRuntimeConfig, DerivedConfig, RuntimeConfigChange,
    RuntimeConfigRecord, SyncConfigSnapshot, SyncRuntimeConfig, normalize_bool_config_value,
    normalize_bounded_u8_config_value, normalize_bounded_u64_config_value,
    normalize_finite_f32_config_value, normalize_non_negative_u64_config_value,
    normalize_positive_u32_config_value, normalize_positive_u64_config_value,
    normalize_strict_bool_config_value, parse_bool_like_value, parse_bounded_u8, parse_bounded_u64,
    parse_finite_f32, parse_non_negative_u64, parse_positive_i32, parse_positive_u32,
    parse_positive_u64, parse_strict_bool_value, read_bool, read_bounded_u8, read_bounded_u64,
    read_finite_f32, read_non_negative_u64, read_positive_i32, read_positive_u32,
    read_positive_u64, read_positive_usize,
};
#[cfg(feature = "store")]
pub use store::{
    ConfigAudience, ConfigSensitivity, DOMAIN, SYSTEM_CONFIG_PAGE_MAX_LIMIT, SeedReport, Seeded,
    SystemConfigPageRequest, SystemConfigStore, SystemConfigStoreConfig, SystemConfigStoreError,
    SystemConfigUpsert,
};
pub use system_config::{PresentedSystemConfig, SystemConfigEntry};
pub use value::{
    ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility, config_value_audit_string,
    normalize_string_enum_set_selection, parse_single_string_enum_selection,
    parse_string_array_config_value, parse_string_enum_set_selection, present_config_value,
    validate_storage_value,
};

/// Builds a static [`ConfigRegistry`] from a list of [`ConfigDefinition`] items.
///
/// Product crates normally wrap this macro in their own module that names
/// product-specific keys and default functions. Keeping registration declarative
/// makes it easier for services to hand the same registry to default
/// initialization, validation, `OpenAPI` presentation, and admin UI metadata.
/// Duplicate and empty keys in the static list are rejected at compile time.
///
/// ```
/// use aster_forge_config::ConfigDefinition;
///
/// const FIRST: ConfigDefinition = ConfigDefinition {
///     key: "first",
///     ..ConfigDefinition::private_system()
/// };
/// const SECOND: ConfigDefinition = ConfigDefinition { key: "second", ..FIRST };
/// aster_forge_config::define_config_registry! {
///     static REGISTRY = [FIRST, SECOND];
/// }
/// aster_forge_config::define_config_registry! {
///     static EMPTY_REGISTRY = [];
/// }
/// assert!(REGISTRY.contains_key("second"));
/// assert!(EMPTY_REGISTRY.validate_unique_keys().is_ok());
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_config::ConfigDefinition;
///
/// const DEFINITION: ConfigDefinition = ConfigDefinition {
///     key: "duplicate",
///     ..ConfigDefinition::private_system()
/// };
/// aster_forge_config::define_config_registry! {
///     static REGISTRY = [DEFINITION, DEFINITION];
/// }
/// ```
///
/// ```compile_fail,E0080
/// use aster_forge_config::ConfigDefinition;
///
/// const DEFINITION: ConfigDefinition = ConfigDefinition {
///     key: "",
///     ..ConfigDefinition::private_system()
/// };
/// aster_forge_config::define_config_registry! {
///     static REGISTRY = [DEFINITION];
/// }
/// ```
#[macro_export]
macro_rules! define_config_registry {
    ($vis:vis static $name:ident = [$($definition:expr),* $(,)?];) => {
        const _: () = $crate::__assert_unique_config_definition_keys(&[
            $($definition),*
        ]);
        $vis static $name: $crate::ConfigRegistry = $crate::ConfigRegistry::new(&[
            $($definition),*
        ]);
    };
}

/// Compile-time validation used by [`define_config_registry!`].
///
/// This is public only because exported macros expand in the caller's crate.
/// Applications should use [`ConfigRegistry::validate_unique_keys`] when they
/// construct a registry dynamically.
#[doc(hidden)]
pub const fn __assert_unique_config_definition_keys(definitions: &[ConfigDefinition]) {
    let mut index = 0;
    while index < definitions.len() {
        let key = definitions[index].key;
        assert!(!key.is_empty(), "config definition key cannot be empty");

        let mut other = index + 1;
        while other < definitions.len() {
            assert!(
                !const_str_eq(key, definitions[other].key),
                "duplicate config definition key"
            );
            other += 1;
        }
        index += 1;
    }
}

const fn const_str_eq(left: &str, right: &str) -> bool {
    let left_bytes = left.as_bytes();
    let right_bytes = right.as_bytes();
    if left_bytes.len() != right_bytes.len() {
        return false;
    }

    let mut index = 0;
    while index < left_bytes.len() {
        if left_bytes[index] != right_bytes[index] {
            return false;
        }
        index += 1;
    }
    true
}
