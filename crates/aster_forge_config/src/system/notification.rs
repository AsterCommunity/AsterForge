//! Runtime configuration reload notifications.

mod check;
mod config;
mod message;
mod notifier;
mod runtime;
mod supervisor;

pub use check::{CONFIG_CHECK_INTERVAL, ConfigCheck};
pub use config::{
    ConfigSyncBackend, ConfigSyncConfig, UnknownConfigSyncBackend, build_config_sync_runtime,
};
pub use message::{ConfigReloadDecision, ConfigReloadMessage, MAX_RELOAD_MESSAGE_BYTES};
#[cfg(feature = "test-support-notification")]
pub use notifier::PublishedReloads;
#[cfg(feature = "redis-pubsub")]
pub use notifier::RedisConfigChangeNotifier;
pub use notifier::{
    ConfigChangeNotifier, ConfigNotification, InMemoryConfigNotifier, SharedConfigChangeNotifier,
};
pub use runtime::ConfigSyncRuntime;
pub use supervisor::{
    ConfigReloadObservation, ConfigReloadObserver, ConfigReloadSource, ConfigReloadStatus,
    ConfigReloadSubscription,
};

#[cfg(test)]
mod check_tests;
#[cfg(test)]
mod error_tests;
#[cfg(test)]
mod retry_tests;
#[cfg(test)]
mod tests;
