//! The runtime system configuration, stored in the database: setting definitions and their
//! registry, value conversion, the record and its presentation, in-process runtime snapshots,
//! the `aster_forge_system_config` table (feature `store`) and its Forge migrations (feature
//! `migrations`), and cross-process reload notifications. Its items are reached here,
//! as `aster_forge_config::system::<item>`; the submodules only group the source.

#[cfg(feature = "migrations")]
mod migrations;
mod notification;
mod record;
mod registry;
mod runtime;
mod setting;
#[cfg(feature = "store")]
mod store;
mod value;

#[cfg(feature = "migrations")]
pub use migrations::{legacy, migrations};
#[cfg(feature = "redis-pubsub")]
pub use notification::RedisConfigChangeNotifier;
pub use notification::{
    CONFIG_CHECK_INTERVAL, CONFIG_SYNC_BACKEND_DISABLED, CONFIG_SYNC_BACKEND_REDIS,
    ConfigChangeEvent, ConfigChangeNotifier, ConfigCheck, ConfigNotification,
    ConfigNotificationSource, ConfigReloadDecision, ConfigReloadMessage, ConfigReloadObservation,
    ConfigReloadObserver, ConfigReloadSubscription, ConfigReloadWorkerConfig, ConfigSyncConfig,
    ConfigSyncConnectionObservation, ConfigSyncConnectionObserver, ConfigSyncEndpoint,
    ConfigSyncRuntime, InMemoryConfigNotifier, SharedConfigChangeNotifier,
    build_config_sync_runtime, build_config_sync_runtime_with_runtime_id,
    decode_config_reload_transport_payload, handle_config_reload_notification,
};
pub use record::{PresentedSystemConfig, SystemConfigEntry};
pub use registry::{
    CheckedValue, ConfigDefinition, ConfigDependencyValidator, ConfigRegistry, ConfigSeedRecord,
    ConfigValueLookup, CustomValue, StorageValue,
};
pub use runtime::{
    AsyncConfigSnapshot, AsyncConfigStore, AsyncRuntimeConfig, ConfigReadError, DerivedConfig,
    Loaded, RuntimeConfigChange, RuntimeConfigRecord, SyncConfigSnapshot, SyncRuntimeConfig,
};
pub use setting::{ConfigKey, MultilineText, SettingValue, StringList};
#[cfg(feature = "store")]
pub use store::{
    ConfigAudience, ConfigSensitivity, DOMAIN, SYSTEM_CONFIG_PAGE_MAX_LIMIT, SeedReport, Seeded,
    SystemConfigPageRequest, SystemConfigStore, SystemConfigStoreConfig, SystemConfigStoreError,
    SystemConfigUpsert,
};
pub use value::{
    ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility, config_value_audit_string,
    parse_single_string_enum_selection, parse_string_enum_set_selection, present_config_value,
    validate_storage_value,
};
