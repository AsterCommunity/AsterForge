use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::broadcast;

use crate::{ConfigNotificationError, Result};

#[cfg(feature = "redis-pubsub")]
use super::message::decode_config_reload_transport_payload;
use super::message::{ConfigChangeEvent, ConfigReloadMessage};

/// Subscription returned by config notifiers.
pub struct ConfigNotification {
    receiver: ConfigNotificationReceiver,
}

enum ConfigNotificationReceiver {
    InMemory(broadcast::Receiver<ConfigChangeEvent>),
    #[cfg(feature = "redis-pubsub")]
    Redis(aster_forge_events::RedisEventSubscription),
}

impl ConfigNotification {
    pub(super) fn new(receiver: broadcast::Receiver<ConfigChangeEvent>) -> Self {
        Self {
            receiver: ConfigNotificationReceiver::InMemory(receiver),
        }
    }

    #[cfg(feature = "redis-pubsub")]
    fn from_redis(subscription: aster_forge_events::RedisEventSubscription) -> Self {
        Self {
            receiver: ConfigNotificationReceiver::Redis(subscription),
        }
    }

    /// Waits for the next notification.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError::Notification`](crate::ConfigCoreError::Notification) when the notifier subscription cannot receive the next event.
    pub async fn recv(&mut self) -> Result<ConfigChangeEvent> {
        match &mut self.receiver {
            ConfigNotificationReceiver::InMemory(receiver) => receiver
                .recv()
                .await
                .map_err(|error| ConfigNotificationError::Channel(error).into()),
            #[cfg(feature = "redis-pubsub")]
            ConfigNotificationReceiver::Redis(subscription) => loop {
                let payload = subscription
                    .receive()
                    .await
                    .map_err(ConfigNotificationError::Redis)?;
                match decode_config_reload_transport_payload(&payload) {
                    Ok(event) => return Ok(event),
                    Err(error) => {
                        aster_forge_logging::warn!(
                            error = &error as &dyn std::error::Error,
                            "failed to parse Redis config reload message"
                        );
                    }
                }
            },
        }
    }
}

/// Transport used to publish and subscribe to reload notifications.
#[async_trait]
pub trait ConfigChangeNotifier: Send + Sync {
    /// Publishes a reload notification.
    async fn publish_reload(&self, message: ConfigReloadMessage) -> Result<()>;

    /// Subscribes to future reload notifications.
    async fn subscribe(&self) -> Result<ConfigNotification>;
}

/// Shared notifier object used by runtime services.
pub type SharedConfigChangeNotifier = Arc<dyn ConfigChangeNotifier>;

/// In-memory notifier for single-process deployments and tests.
#[derive(Debug, Clone)]
pub struct InMemoryConfigNotifier {
    pub(super) sender: broadcast::Sender<ConfigChangeEvent>,
}

impl InMemoryConfigNotifier {
    /// Creates a notifier with the given broadcast channel capacity.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }
}

impl Default for InMemoryConfigNotifier {
    fn default() -> Self {
        Self::new(128)
    }
}

#[async_trait]
impl ConfigChangeNotifier for InMemoryConfigNotifier {
    async fn publish_reload(&self, message: ConfigReloadMessage) -> Result<()> {
        // broadcast::Sender::send fails only when no receivers exist. A reload
        // notification nobody is listening to is not an error: the change itself
        // already succeeded, and single-process deployments may legitimately run
        // without a subscription worker.
        let _ = self.sender.send(ConfigChangeEvent::Reload(message));
        Ok(())
    }

    async fn subscribe(&self) -> Result<ConfigNotification> {
        Ok(ConfigNotification::new(self.sender.subscribe()))
    }
}

#[cfg(feature = "redis-pubsub")]
mod redis_transport {
    use aster_forge_utils::reverse_dns::ReverseDns;

    use super::{ConfigChangeNotifier, ConfigNotification, ConfigReloadMessage};
    use crate::{ConfigNotificationError, Result};

    /// Redis pub/sub publisher for configuration reload messages.
    #[derive(Clone)]
    pub struct RedisConfigChangeNotifier {
        bus: aster_forge_events::RedisEventBus,
    }

    impl RedisConfigChangeNotifier {
        /// Creates a Redis notifier for `topic`; the client's database scopes the channel
        /// (`aster_forge_events::RedisEventBus::channel`).
        ///
        /// # Errors
        ///
        /// Returns [`ConfigCoreError::Notification`](crate::ConfigCoreError::Notification) when
        /// the client selects a negative database.
        pub fn new(client: redis::Client, topic: ReverseDns) -> Result<Self> {
            let bus = aster_forge_events::RedisEventBus::from_client(client, topic)
                .map_err(ConfigNotificationError::Redis)?;
            Ok(Self { bus })
        }

        /// Creates a Redis notifier from a Redis connection URL.
        ///
        /// # Errors
        ///
        /// Returns [`ConfigCoreError::Notification`](crate::ConfigCoreError::Notification) when the Redis endpoint or credentials are invalid, or it selects a negative database.
        pub fn from_url(url: &str, topic: ReverseDns) -> Result<Self> {
            let bus = aster_forge_events::RedisEventBus::from_url(url, topic)
                .map_err(ConfigNotificationError::Redis)?;
            Ok(Self { bus })
        }

        /// Creates a Redis notifier from a base URL and raw credentials.
        ///
        /// # Errors
        ///
        /// Returns [`ConfigCoreError::Notification`](crate::ConfigCoreError::Notification) when the Redis endpoint or credentials are invalid, or it selects a negative database.
        pub fn from_credentials(
            base_url: &str,
            username: Option<&str>,
            password: Option<&str>,
            topic: ReverseDns,
        ) -> Result<Self> {
            let bus = aster_forge_events::RedisEventBus::from_credentials(
                base_url, username, password, topic,
            )
            .map_err(ConfigNotificationError::Redis)?;
            Ok(Self { bus })
        }
    }

    #[async_trait::async_trait]
    impl ConfigChangeNotifier for RedisConfigChangeNotifier {
        async fn publish_reload(&self, message: ConfigReloadMessage) -> Result<()> {
            let payload = message.encode()?;
            self.bus
                .publish(payload)
                .await
                .map_err(|error| ConfigNotificationError::Redis(error).into())
        }

        async fn subscribe(&self) -> Result<ConfigNotification> {
            let subscription = self
                .bus
                .subscribe()
                .await
                .map_err(ConfigNotificationError::Redis)?;
            Ok(ConfigNotification::from_redis(subscription))
        }
    }
}

#[cfg(feature = "redis-pubsub")]
pub use redis_transport::RedisConfigChangeNotifier;
