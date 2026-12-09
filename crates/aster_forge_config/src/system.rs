//! The runtime system configuration, stored in the database: setting definitions and their
//! registry, value conversion, the record and its presentation, in-process runtime snapshots,
//! the `aster_forge_system_config` table (feature `store`) and its Forge migrations (feature
//! `migrations`), and cross-process reload notifications. Its items are reached here,
//! as `aster_forge_config::system::<item>`; the submodules only group the source.
//!
//! # Reload notifications
//!
//! A running service can apply a local configuration change immediately, but
//! other processes need a lightweight signal telling them to reload from their
//! authoritative store. [`ConfigNotification`] is that signal, with an in-memory notifier
//! ([`InMemoryConfigNotifier`]) for tests and single-process deployments and an optional Redis
//! pub/sub transport for multi-process deployments.
//!
//! Subscription loops are supervised: subscribe failures, transport stream
//! endings, and local broadcast lag all trigger a bounded backoff, a fresh
//! subscription, and one authoritative reconcile, so a Redis hiccup or a slow
//! reload handler cannot permanently kill cross-process synchronization. The
//! loop only exits when its shutdown token is cancelled.
//!
//! A notification can also be lost while the subscriber stays connected: the publisher died
//! after its commit, or every publish failed. Every subscription therefore
//! compares the stored rows with the process's cache after waits of at most
//! [`CONFIG_CHECK_INTERVAL`] and reloads the keys that differ.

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
    ConfigValueLookup, CustomValue, RegistryId, StorageValue,
};
pub use runtime::{
    AsyncConfigSnapshot, AsyncConfigStore, AsyncRuntimeConfig, ConfigReadError, DerivedConfig,
    Loaded, RuntimeConfigChange, RuntimeConfigRecord, SyncConfigSnapshot, SyncRuntimeConfig,
};
pub use setting::{ConfigKey, MultilineText, SealedSecret, SettingValue, StringList};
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
