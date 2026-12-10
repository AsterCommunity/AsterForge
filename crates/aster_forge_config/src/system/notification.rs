//! Runtime configuration reload notifications.

mod check;
mod config;
mod message;
mod notifier;
mod runtime;
mod supervisor;

pub use check::{CONFIG_CHECK_INTERVAL, ConfigCheck};
pub use config::{
    ConfigSyncBackend, ConfigSyncConfig, ConfigSyncEndpoint, UnknownConfigSyncBackend,
    build_config_sync_runtime,
};
pub use message::{ConfigReloadDecision, ConfigReloadMessage};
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
use crate::Result;
#[cfg(test)]
use supervisor::{ConfigReloadReconnectPolicy, config_reload_reconnect_delay};

#[cfg(test)]
mod check_tests;
#[cfg(test)]
mod error_tests;
#[cfg(test)]
mod retry_tests;
#[cfg(test)]
mod tests;
