use aster_forge_logging::FailureEdge;
use aster_forge_utils::reverse_dns::ReverseDns;
use async_trait::async_trait;
use futures::{FutureExt, StreamExt};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod publisher;

use publisher::Publisher;

use crate::{
    EventConnectionObserver, EventReconnectPolicy, EventSubscriptionSource,
    EventSubscriptionUpdate, supervise_event_subscription,
};

/// Redis event transport errors. `Display` is fixed text; a Redis failure is a
/// [`RedisDriverError`](aster_forge_redis::RedisDriverError) source that prints only its kind
/// and code, and whose [`is_unavailable`](aster_forge_redis::RedisDriverError::is_unavailable)
/// says whether Redis was unreachable.
#[derive(Debug, thiserror::Error)]
pub enum RedisEventBusError {
    /// The Redis client could not be created from the configured endpoint: an invalid URL or
    /// credentials, or a TLS endpoint without a Redis TLS backend
    /// ([`aster_forge_redis::RedisClientError::Tls`]).
    #[error("the Redis event endpoint could not be opened")]
    Open(#[source] aster_forge_redis::RedisClientError),
    /// Publishing failed: no connection, or Redis refused `PUBLISH`.
    #[error("publishing the event payload failed")]
    Publish(#[source] aster_forge_redis::RedisDriverError),
    /// Opening a subscription failed: no Pub/Sub connection, or Redis refused `SUBSCRIBE`.
    #[error("subscribing to the event topic failed")]
    Subscribe(#[source] aster_forge_redis::RedisDriverError),
    /// The endpoint selects a negative database number (`redis://host/-1`, `?db=-1`): Redis
    /// refuses it on every connection, so the bus refuses it at construction.
    #[error("the Redis event endpoint selects a negative database")]
    NegativeDatabase,
    /// An active subscription ended unexpectedly.
    #[error("event subscription stream ended")]
    StreamEnded,
}

/// Redis-backed transient event publisher and reconnecting subscriber.
///
/// A bus is named by a reverse-DNS topic under the product's namespace
/// (`com.astercosm.drive.config_reload`, from [`ReverseDns::join`]) and publishes on a Redis
/// channel derived from it and the logical database of the endpoint ([`Self::channel`]). Redis
/// Pub/Sub is not scoped by the database index (a `PUBLISH` reaches every subscriber of the
/// channel on the server, whatever database it selected), while keys are; deriving the channel
/// from the database keeps two deployments that share a Redis server on different databases
/// apart for events as they are for the cache. The endpoint URL is the one isolation setting.
/// Redis Cluster is not supported: Forge does not enable redis-rs's cluster client.
#[derive(Clone)]
pub struct RedisEventBus {
    client: redis::Client,
    publisher: Publisher,
    topic: ReverseDns,
    channel: String,
    reconnect_policy: EventReconnectPolicy,
}

/// The Redis channel of `topic` on logical database `database`: the topic's segments joined by
/// `:`, then `:db<database>` (`com.astercosm.drive.config_reload` on database 2 is
/// `com:astercosm:drive:config_reload:db2`). Injective: a reverse-DNS name never contains `:`,
/// so the last `:` field is always the database and the rest is the topic.
fn redis_channel(topic: &ReverseDns, database: u64) -> String {
    format!("{}:db{database}", topic.as_str().replace('.', ":"))
}

/// One active Redis Pub/Sub subscription.
pub struct RedisEventSubscription {
    pubsub: redis::aio::PubSub,
    /// Payloads that are not UTF-8 text: the first of a run warns, the repeats are DEBUG.
    undecodable: FailureEdge,
}

impl RedisEventBus {
    /// Opens a bus for `topic` at `endpoint` (a complete Redis URL, or a base URL plus raw
    /// credentials; `username = None` with a password is the password-only form of Redis without
    /// ACL users), the configuration key `field` (e.g. `"config_sync.endpoint"`). The URL's
    /// database scopes the channel. No connection is opened.
    ///
    /// # Errors
    ///
    /// [`RedisEventBusError::Open`] when the endpoint is blank (naming `field`), the base URL and
    /// credentials do not combine, or the Redis client rejects the URL, and
    /// [`RedisEventBusError::NegativeDatabase`] when it selects a negative database.
    pub fn open(
        endpoint: &aster_forge_utils::url::CredentialedUrl,
        field: &'static str,
        topic: ReverseDns,
    ) -> Result<Self, RedisEventBusError> {
        let client =
            aster_forge_redis::client(endpoint, field).map_err(RedisEventBusError::Open)?;
        Self::from_client(client, topic)
    }

    /// Creates a bus for `topic` from an existing Redis client; the client's database scopes the
    /// channel.
    ///
    /// # Errors
    ///
    /// [`RedisEventBusError::Open`] when the client's address requires TLS and this build has no
    /// Redis TLS backend ([`aster_forge_redis::validate_client_tls`]), and
    /// [`RedisEventBusError::NegativeDatabase`] when the client selects a negative database.
    #[expect(
        clippy::map_err_ignore,
        reason = "the conversion error says only that the number is negative, which `NegativeDatabase` states"
    )]
    pub fn from_client(
        client: redis::Client,
        topic: ReverseDns,
    ) -> Result<Self, RedisEventBusError> {
        aster_forge_redis::validate_client_tls(&client).map_err(RedisEventBusError::Open)?;
        let database = u64::try_from(client.get_connection_info().redis_settings().db())
            .map_err(|_| RedisEventBusError::NegativeDatabase)?;
        let channel = redis_channel(&topic, database);
        Ok(Self {
            publisher: Publisher::new(client.clone()),
            client,
            topic,
            channel,
            reconnect_policy: EventReconnectPolicy::default(),
        })
    }

    /// Overrides the reconnect policy.
    #[must_use]
    pub fn with_reconnect_policy(mut self, policy: EventReconnectPolicy) -> Self {
        self.reconnect_policy = policy;
        self
    }

    /// The bus's topic.
    #[must_use]
    pub const fn topic(&self) -> &ReverseDns {
        &self.topic
    }

    /// The Redis channel the bus publishes and subscribes on: the topic's segments joined by `:`,
    /// then `:db<N>` for the endpoint's database (`com.astercosm.drive.config_reload` on database
    /// 2 is `com:astercosm:drive:config_reload:db2`). Distinct topics or databases give distinct
    /// channels: a reverse-DNS name never contains `:`, so the last field is always the database.
    #[must_use]
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// Publishes one opaque payload. Payload interpretation belongs to the product layer.
    ///
    /// Publishes share one connection, replaced 30 seconds after it was opened. Opening a
    /// connection and one `PUBLISH` answer are bounded (500 ms and 250 ms, the cache's Redis
    /// limits: an event is a hint and a black-holed peer must not hold the caller). When a
    /// publish on the kept connection fails (Redis closed it while idle, restarted, or stopped
    /// answering), the payload is
    /// published once more on a new connection. If Redis had already delivered the first attempt,
    /// subscribers get the event twice, and the second delivery may come after a newer event. So a
    /// subscriber must tolerate a duplicate and must not let an event's payload overwrite newer
    /// state: it reads the current state instead.
    ///
    /// An event is still a hint: nothing stores it for a subscriber that is not connected, and for
    /// up to those 30 seconds after a failover that leaves the old primary reachable as a replica,
    /// `publish` may return `Ok` for an event that only the replica's subscribers get.
    ///
    /// # Errors
    ///
    /// Returns an error when a new Redis connection cannot be opened or the publish command fails
    /// on it.
    pub async fn publish(&self, payload: impl Into<String>) -> Result<(), RedisEventBusError> {
        self.publisher
            .publish(&self.channel, &payload.into())
            .await
            .map_err(|error| RedisEventBusError::Publish(error.into()))
    }

    /// Opens one Redis subscription attempt. Establishing the connection and the topic
    /// subscription are bounded like a publish; waiting for payloads afterwards is not — that
    /// is the subscription's purpose, and the supervisor's reconnect policy owns the
    /// disconnect-and-retry around it.
    ///
    /// # Errors
    ///
    /// Returns an error when the Pub/Sub connection cannot be opened in time or the topic
    /// subscription command fails or times out.
    pub async fn subscribe(&self) -> Result<RedisEventSubscription, RedisEventBusError> {
        let mut pubsub = publisher::bounded(
            publisher::CONNECTION_TIMEOUT,
            self.client.get_async_pubsub(),
        )
        .await
        .map_err(|error| RedisEventBusError::Subscribe(error.into()))?;
        publisher::bounded(
            publisher::OPERATION_TIMEOUT,
            pubsub.subscribe(&self.channel),
        )
        .await
        .map_err(|error| RedisEventBusError::Subscribe(error.into()))?;
        Ok(RedisEventSubscription {
            pubsub,
            undecodable: FailureEdge::new(),
        })
    }

    /// Runs a reconnecting subscription until shutdown is cancelled.
    ///
    /// `subscription` is a static `snake_case` name for it, the `subscription` field of its
    /// `event_subscription` log span ([`supervise_event_subscription`]). Malformed Redis
    /// payloads are logged and skipped. The callback is responsible for decoding the product
    /// payload and deciding whether an event belongs to the current runtime.
    ///
    /// A panic in `on_payload` does not end the subscription: the handler runs under panic
    /// isolation (the same rule as the connection observer, #903), the first panic of a failure
    /// run logs a fixed WARN, repeats log DEBUG, and the first delivery that completes after a
    /// panic logs the recovery at INFO. Later payloads keep being delivered. The panic payload
    /// is product text and is never logged by Forge; the process panic hook still reports the
    /// panic to stderr unless the product configured it (`aster_forge_panic`).
    pub async fn run_subscription<F, Fut>(
        &self,
        subscription: &'static str,
        shutdown: CancellationToken,
        observer: Option<&dyn EventConnectionObserver>,
        mut on_payload: F,
    ) where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = ()>,
    {
        let (updates_tx, mut updates_rx) = mpsc::channel(1);
        let supervisor = supervise_event_subscription(
            subscription,
            Arc::new(self.clone()),
            self.reconnect_policy,
            shutdown.clone(),
            updates_tx,
        );
        tokio::pin!(supervisor);
        let handler_panics = FailureEdge::new();

        loop {
            let update = tokio::select! {
                () = shutdown.cancelled() => return,
                () = &mut supervisor => return,
                update = updates_rx.recv() => update,
            };
            match update {
                Some(EventSubscriptionUpdate::Connection(observation)) => {
                    if let Some(observer) = observer {
                        observer.observe_event_connection(observation);
                    }
                }
                Some(EventSubscriptionUpdate::Item(payload)) => {
                    dispatch_payload(&mut on_payload, payload, &handler_panics).await;
                }
                None => return,
            }
        }
    }
}

/// Runs `on_payload` under panic isolation: a panicking product handler must not end the
/// subscription. The closure call itself and the returned future both run inside the boundary,
/// so a panic raised while building the future is caught too. The panic payload is not logged.
async fn dispatch_payload<F, Fut>(on_payload: &mut F, payload: String, panics: &FailureEdge)
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = ()>,
{
    match AssertUnwindSafe(async { on_payload(payload).await })
        .catch_unwind()
        .await
    {
        Ok(()) => {
            if panics.recovered() == aster_forge_logging::Recovery::RunEnded {
                aster_forge_logging::info!("event payload handler completed again after a panic");
            }
        }
        Err(_) => {
            if panics.failed() == aster_forge_logging::FailureRun::Started {
                aster_forge_logging::warn!(
                    stage = "event_bus",
                    reason = "payload_handler_panicked",
                    "event payload handler panicked; the subscription continues"
                );
            } else {
                aster_forge_logging::debug!(
                    stage = "event_bus",
                    reason = "payload_handler_panicked",
                    "event payload handler panicked again"
                );
            }
        }
    }
}

impl RedisEventSubscription {
    /// Receives one raw payload. A payload that is not UTF-8 text is logged and skipped: the
    /// first of a run at WARN, the repeats at DEBUG, and the next decoded payload ends the run at
    /// INFO. The log names the failure's kind, never redis-rs's error, whose text quotes the
    /// payload.
    ///
    /// # Errors
    ///
    /// Returns [`RedisEventBusError::StreamEnded`] when the active Pub/Sub stream terminates.
    pub async fn receive(&mut self) -> Result<String, RedisEventBusError> {
        loop {
            let mut stream = self.pubsub.on_message();
            let Some(message) = stream.next().await else {
                return Err(RedisEventBusError::StreamEnded);
            };
            if let Ok(payload) = message.get_payload::<String>() {
                if self.undecodable.recovered() == aster_forge_logging::Recovery::RunEnded {
                    aster_forge_logging::info!("Redis event payloads decode again");
                }
                return Ok(payload);
            }
            // `get_payload::<String>` fails only on a payload that is not UTF-8 text.
            if self.undecodable.failed() == aster_forge_logging::FailureRun::Started {
                aster_forge_logging::warn!(
                    error_kind = "payload_not_utf8",
                    "skipped an undecodable Redis event payload"
                );
            } else {
                aster_forge_logging::debug!(
                    error_kind = "payload_not_utf8",
                    "skipped an undecodable Redis event payload"
                );
            }
        }
    }
}

#[async_trait]
impl EventSubscriptionSource for RedisEventBus {
    type Item = String;
    type Subscription = RedisEventSubscription;
    type Error = RedisEventBusError;

    async fn subscribe(&self) -> Result<Self::Subscription, Self::Error> {
        RedisEventBus::subscribe(self).await
    }

    async fn receive(
        &self,
        subscription: &mut Self::Subscription,
    ) -> Result<Self::Item, Self::Error> {
        subscription.receive().await
    }
}

#[cfg(test)]
mod tests;
