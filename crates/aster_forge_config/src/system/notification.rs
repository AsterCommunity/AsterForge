//! Runtime configuration reload notifications.

mod check;
mod config;
mod message;
mod notifier;
mod runtime;
mod supervisor;

pub use check::{CONFIG_CHECK_INTERVAL, ConfigCheck};
pub use config::{
    CONFIG_SYNC_BACKEND_DISABLED, CONFIG_SYNC_BACKEND_REDIS, ConfigSyncConfig, ConfigSyncEndpoint,
    build_config_sync_runtime, build_config_sync_runtime_with_runtime_id,
};
pub use message::{
    ConfigChangeEvent, ConfigNotificationSource, ConfigReloadDecision, ConfigReloadMessage,
    ConfigReloadWorkerConfig, decode_config_reload_transport_payload,
    handle_config_reload_notification,
};
#[cfg(feature = "redis-pubsub")]
pub use notifier::RedisConfigChangeNotifier;
pub use notifier::{
    ConfigChangeNotifier, ConfigNotification, InMemoryConfigNotifier, SharedConfigChangeNotifier,
};
pub use runtime::ConfigSyncRuntime;
pub use supervisor::{
    ConfigReloadObservation, ConfigReloadObserver, ConfigReloadSubscription,
    ConfigSyncConnectionObservation, ConfigSyncConnectionObserver,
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
