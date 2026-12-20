use std::sync::Arc;
use std::time::{Duration, Instant};

use aster_forge_logging::{EscapedChain, FailureEdge, Instrument as _};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Connection lifecycle state emitted by a reconnecting event subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventConnectionState {
    /// A first subscription became ready.
    Connected,
    /// An established subscription stopped or could not be opened.
    Disconnected,
    /// The subscriber is waiting before another connection attempt.
    Reconnecting,
    /// A subscription recovered after a previous disconnect.
    Recovered,
}

impl EventConnectionState {
    /// Returns the stable low-cardinality label for this state.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Reconnecting => "reconnecting",
            Self::Recovered => "recovered",
        }
    }
}

/// Connection lifecycle observation emitted by a subscription supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventConnectionObservation {
    /// Current connection state.
    pub state: EventConnectionState,
    /// One-based reconnect attempt number, or zero for the first connection.
    pub reconnect_attempt: u32,
    /// Backoff selected for the next reconnect attempt.
    pub backoff: Duration,
}

/// Receives subscriber lifecycle observations.
pub trait EventConnectionObserver: Send + Sync {
    /// Records one connection transition.
    fn observe_event_connection(&self, observation: EventConnectionObservation);
}

impl<F> EventConnectionObserver for F
where
    F: Fn(EventConnectionObservation) + Send + Sync,
{
    fn observe_event_connection(&self, observation: EventConnectionObservation) {
        // A panicking observer takes this task down with it; the subscription itself is
        // healthy, so one observer's bug must not end the event bus (#903).
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self(observation))).is_err() {
            aster_forge_logging::warn!(
                stage = "event_bus",
                reason = "observer_panicked",
                "event connection observer panicked; the subscription continues"
            );
        }
    }
}

/// Reconnect policy for a transient event subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventReconnectPolicy {
    /// Initial reconnect delay.
    pub initial_delay: Duration,
    /// Maximum reconnect delay.
    pub max_delay: Duration,
    /// Stable connection duration after which the attempt counter resets.
    pub stable_reset_after: Duration,
    /// Minimum jitter percentage applied to the selected delay.
    pub jitter_min_percent: u16,
    /// Maximum jitter percentage applied to the selected delay.
    pub jitter_max_percent: u16,
}

impl Default for EventReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(30),
            stable_reset_after: Duration::from_secs(30),
            jitter_min_percent: 80,
            jitter_max_percent: 120,
        }
    }
}

impl EventReconnectPolicy {
    /// Calculates the bounded jittered delay for a one-based reconnect attempt.
    #[must_use]
    pub fn reconnect_delay(self, reconnect_attempt: u32) -> Duration {
        let raw = aster_forge_utils::backoff::exponential_delay(
            self.initial_delay,
            reconnect_attempt.saturating_sub(1),
        );
        let capped = aster_forge_utils::backoff::cap_delay(raw, self.max_delay);
        let jittered = aster_forge_utils::backoff::randomized_jitter(
            capped,
            self.jitter_min_percent,
            self.jitter_max_percent,
        );
        aster_forge_utils::backoff::cap_delay(jittered, self.max_delay)
    }
}

/// One update emitted by a reconnecting subscription supervisor.
#[derive(Debug)]
pub enum EventSubscriptionUpdate<T> {
    /// The transport connection changed state.
    Connection(EventConnectionObservation),
    /// The transport delivered one product-owned item.
    Item(T),
}

/// A transport-specific source that can open and receive from one subscription.
///
/// The shared supervisor owns retries and lifecycle observations. Implementations own only one
/// connection attempt and one-item receive semantics.
#[async_trait]
pub trait EventSubscriptionSource: Send + Sync {
    /// Item emitted by the transport.
    type Item: Send;
    /// One active transport subscription.
    type Subscription: Send;
    /// Transport error returned by subscribe or receive.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Opens one subscription attempt.
    async fn subscribe(&self) -> Result<Self::Subscription, Self::Error>;

    /// Receives one item from an active subscription.
    async fn receive(
        &self,
        subscription: &mut Self::Subscription,
    ) -> Result<Self::Item, Self::Error>;
}

/// Supervises one transient subscription until shutdown or receiver closure.
///
/// Consumers handle updates sequentially. `Connected`/`Recovered` is therefore observed before
/// the first item from that subscription, so products can reconcile authoritative state first.
///
/// `subscription` is a static `snake_case` name for the subscription (`"config_reload"`): the
/// supervisor runs in an INFO span `event_subscription` with it, so its lines say which
/// subscription they are about. It logs an outage once: the first failed subscribe or receive
/// after a working subscription at WARN, later ones at DEBUG, and the subscription that ends the
/// outage at INFO. The transport error is logged with its chain escaped
/// ([`EscapedChain`]): a source's error text is not Forge's.
pub async fn supervise_event_subscription<S>(
    subscription: &'static str,
    source: Arc<S>,
    reconnect_policy: EventReconnectPolicy,
    shutdown: CancellationToken,
    updates: mpsc::Sender<EventSubscriptionUpdate<S::Item>>,
) where
    S: EventSubscriptionSource + ?Sized,
{
    let span = aster_forge_logging::span!(INFO, "event_subscription", subscription);
    supervise(source, reconnect_policy, shutdown, updates)
        .instrument(span)
        .await;
}

#[expect(
    clippy::too_many_lines,
    reason = "The supervisor keeps one explicit subscription and reconnect state machine in a single loop."
)]
async fn supervise<S>(
    source: Arc<S>,
    reconnect_policy: EventReconnectPolicy,
    shutdown: CancellationToken,
    updates: mpsc::Sender<EventSubscriptionUpdate<S::Item>>,
) where
    S: EventSubscriptionSource + ?Sized,
{
    let mut reconnect_attempt = 0_u32;
    let outage = FailureEdge::new();

    loop {
        let subscription = tokio::select! {
            () = shutdown.cancelled() => return,
            result = source.subscribe() => result,
        };
        let mut subscription = match subscription {
            Ok(subscription) => subscription,
            Err(error) => {
                reconnect_attempt = reconnect_attempt.saturating_add(1);
                let delay = reconnect_policy.reconnect_delay(reconnect_attempt);
                if !send_connection_update(
                    &updates,
                    &shutdown,
                    EventConnectionState::Disconnected,
                    reconnect_attempt,
                    Duration::ZERO,
                )
                .await
                    || !send_connection_update(
                        &updates,
                        &shutdown,
                        EventConnectionState::Reconnecting,
                        reconnect_attempt,
                        delay,
                    )
                    .await
                {
                    return;
                }
                report_failure(&outage, "subscribe", reconnect_attempt, delay, &error);
                if sleep_or_shutdown(&shutdown, delay).await {
                    return;
                }
                continue;
            }
        };

        let connected_state = if reconnect_attempt == 0 {
            EventConnectionState::Connected
        } else {
            EventConnectionState::Recovered
        };
        if outage.recovered() == aster_forge_logging::Recovery::RunEnded {
            aster_forge_logging::info!(reconnect_attempt, "event subscription recovered");
        }
        if !send_connection_update(
            &updates,
            &shutdown,
            connected_state,
            reconnect_attempt,
            Duration::ZERO,
        )
        .await
        {
            return;
        }

        let connected_at = Instant::now();
        loop {
            let item = tokio::select! {
                () = shutdown.cancelled() => return,
                result = source.receive(&mut subscription) => result,
            };
            match item {
                Ok(item) => {
                    reconnect_attempt = 0;
                    if !send_update(&updates, &shutdown, EventSubscriptionUpdate::Item(item)).await
                    {
                        return;
                    }
                }
                Err(error) => {
                    if connected_at.elapsed() >= reconnect_policy.stable_reset_after {
                        reconnect_attempt = 0;
                    }
                    reconnect_attempt = reconnect_attempt.saturating_add(1);
                    let delay = reconnect_policy.reconnect_delay(reconnect_attempt);
                    if !send_connection_update(
                        &updates,
                        &shutdown,
                        EventConnectionState::Disconnected,
                        reconnect_attempt,
                        Duration::ZERO,
                    )
                    .await
                        || !send_connection_update(
                            &updates,
                            &shutdown,
                            EventConnectionState::Reconnecting,
                            reconnect_attempt,
                            delay,
                        )
                        .await
                    {
                        return;
                    }
                    report_failure(&outage, "receive", reconnect_attempt, delay, &error);
                    if sleep_or_shutdown(&shutdown, delay).await {
                        return;
                    }
                    break;
                }
            }
        }
    }
}

/// One failed subscribe or receive (`operation`): WARN when it starts an outage, DEBUG while it
/// lasts.
fn report_failure(
    outage: &FailureEdge,
    operation: &'static str,
    reconnect_attempt: u32,
    delay: Duration,
    error: &(dyn std::error::Error + 'static),
) {
    let backoff_ms = duration_to_u64_millis_saturating(delay);
    let chain = EscapedChain::new(error);
    if outage.failed() == aster_forge_logging::FailureRun::Started {
        aster_forge_logging::warn!(
            operation,
            reconnect_attempt,
            backoff_ms,
            error = ?chain,
            "event subscription failed; reconnecting with backoff"
        );
    } else {
        aster_forge_logging::debug!(
            operation,
            reconnect_attempt,
            backoff_ms,
            error = ?chain,
            "event subscription failed again; reconnecting with backoff"
        );
    }
}

async fn send_connection_update<T>(
    updates: &mpsc::Sender<EventSubscriptionUpdate<T>>,
    shutdown: &CancellationToken,
    state: EventConnectionState,
    reconnect_attempt: u32,
    backoff: Duration,
) -> bool {
    send_update(
        updates,
        shutdown,
        EventSubscriptionUpdate::Connection(EventConnectionObservation {
            state,
            reconnect_attempt,
            backoff,
        }),
    )
    .await
}

async fn send_update<T>(
    updates: &mpsc::Sender<EventSubscriptionUpdate<T>>,
    shutdown: &CancellationToken,
    update: EventSubscriptionUpdate<T>,
) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => false,
        result = updates.send(update) => result.is_ok(),
    }
}

async fn sleep_or_shutdown(shutdown: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => true,
        () = tokio::time::sleep(delay) => false,
    }
}

#[cfg(test)]
mod tests;
