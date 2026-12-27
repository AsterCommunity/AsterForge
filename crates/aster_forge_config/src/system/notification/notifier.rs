use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::broadcast;

use crate::{ConfigCoreError, ConfigNotificationError, Result};

use super::message::ConfigReloadMessage;

/// Subscription returned by config notifiers. Only this crate reads it
/// ([`ConfigSyncRuntime::reload_subscription`](crate::system::ConfigSyncRuntime::reload_subscription),
/// with its check and reconcile, #455): a product cannot run a reload loop of its own (#613).
/// Tests read what was published with `InMemoryConfigNotifier::published` (feature
/// `test-support-notification`).
pub struct ConfigNotification {
    receiver: ConfigNotificationReceiver,
}

enum ConfigNotificationReceiver {
    InMemory(broadcast::Receiver<ConfigReloadMessage>),
    #[cfg(feature = "redis-pubsub")]
    Redis {
        subscription: aster_forge_events::RedisEventSubscription,
        // Independent of the transport's UTF-8 edge and of other subscriptions.
        decode: aster_forge_logging::FailureEdge,
    },
}

impl ConfigNotification {
    pub(super) fn new(receiver: broadcast::Receiver<ConfigReloadMessage>) -> Self {
        Self {
            receiver: ConfigNotificationReceiver::InMemory(receiver),
        }
    }

    #[cfg(feature = "redis-pubsub")]
    fn from_redis(subscription: aster_forge_events::RedisEventSubscription) -> Self {
        Self {
            receiver: ConfigNotificationReceiver::Redis {
                subscription,
                decode: aster_forge_logging::FailureEdge::new(),
            },
        }
    }

    /// Waits for the next notification.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigCoreError::Notification`](crate::ConfigCoreError::Notification) when the notifier subscription cannot receive the next event.
    pub(crate) async fn recv(&mut self) -> Result<ConfigReloadMessage> {
        match &mut self.receiver {
            ConfigNotificationReceiver::InMemory(receiver) => {
                receiver.recv().await.map_err(|error| {
                    ConfigCoreError::from(match error {
                        broadcast::error::RecvError::Closed => {
                            ConfigNotificationError::ChannelClosed
                        }
                        broadcast::error::RecvError::Lagged(skipped) => {
                            ConfigNotificationError::ChannelLagged { skipped }
                        }
                    })
                })
            }
            #[cfg(feature = "redis-pubsub")]
            ConfigNotificationReceiver::Redis {
                subscription,
                decode,
            } => loop {
                let payload = subscription
                    .receive()
                    .await
                    .map_err(ConfigNotificationError::Redis)?;
                match ConfigReloadMessage::decode(&payload) {
                    Ok(message) => {
                        if decode.recovered() == aster_forge_logging::Recovery::RunEnded {
                            aster_forge_logging::info!("Redis config reload messages decode again");
                        }
                        return Ok(message);
                    }
                    Err(error) if decode.failed() == aster_forge_logging::FailureRun::Started => {
                        aster_forge_logging::warn!(
                            error = &error as &dyn std::error::Error,
                            "failed to parse Redis config reload message"
                        );
                    }
                    Err(error) => {
                        aster_forge_logging::debug!(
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
    pub(super) sender: broadcast::Sender<ConfigReloadMessage>,
}

impl InMemoryConfigNotifier {
    /// Creates a notifier with the given broadcast channel capacity.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }
}

/// What was published through an [`InMemoryConfigNotifier`] since [`InMemoryConfigNotifier::published`]
/// was called, for tests (feature `test-support-notification`).
#[cfg(any(test, feature = "test-support-notification"))]
pub struct PublishedReloads {
    receiver: broadcast::Receiver<ConfigReloadMessage>,
}

#[cfg(any(test, feature = "test-support-notification"))]
impl InMemoryConfigNotifier {
    /// The messages published from now on, in order: what a test checks a write published,
    /// without a subscription of its own (#613).
    #[must_use]
    pub fn published(&self) -> PublishedReloads {
        PublishedReloads {
            receiver: self.sender.subscribe(),
        }
    }
}

#[cfg(any(test, feature = "test-support-notification"))]
impl PublishedReloads {
    /// The next published message, waiting for it; `None` once the notifier is gone.
    pub async fn next(&mut self) -> Option<ConfigReloadMessage> {
        loop {
            match self.receiver.recv().await {
                Ok(message) => return Some(message),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// The next message already published, without waiting.
    pub fn try_next(&mut self) -> Option<ConfigReloadMessage> {
        loop {
            match self.receiver.try_recv() {
                Ok(message) => return Some(message),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return None,
            }
        }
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
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only when nobody subscribes, which is no error (above)"
        )]
        let _ = self.sender.send(message);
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

        /// Opens a Redis notifier at `endpoint`, the configuration key `field`
        /// ([`aster_forge_events::RedisEventBus::open`]).
        ///
        /// # Errors
        ///
        /// Returns [`ConfigCoreError::Notification`](crate::ConfigCoreError::Notification) when the
        /// endpoint is blank, its credentials do not combine, or it selects a negative database.
        pub fn open(
            endpoint: &aster_forge_utils::url::CredentialedUrl,
            field: &'static str,
            topic: ReverseDns,
        ) -> Result<Self> {
            let bus = aster_forge_events::RedisEventBus::open(endpoint, field, topic)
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
