//! The connection a bus publishes on, kept between publishes.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use tokio::time::Instant;

/// How long a connection is kept after it was opened.
///
/// After a failover or a DNS or virtual IP switch the kept connection may still lead to the old
/// primary, now a replica. A replica accepts `PUBLISH`, but the new primary's subscribers never
/// see the event and no error says so. A new connection resolves the endpoint again, so events are
/// lost that way for at most this long.
const MAX_AGE: Duration = Duration::from_secs(30);

/// Bound on one `PUBLISH` command's answer.
///
/// The values follow the Redis cache's limits (`aster_forge_cache`'s Redis connection policy:
/// 250 ms per command, 500 ms per connection): an event is a hint, so a publish that hangs on
/// a black-holed peer (a load balancer holding the TCP connection alive) must fail into the
/// existing forget-and-republish path instead of holding the caller forever. redis-rs's own
/// response timeout stays off, so a peer that goes silent still needs this bound.
pub(super) const OPERATION_TIMEOUT: Duration = Duration::from_millis(250);

/// Bound on opening a new connection.
pub(super) const CONNECTION_TIMEOUT: Duration = Duration::from_millis(500);

/// Runs `future` under `budget`, turning an exceeded budget into a Redis I/O error, which the
/// driver error's classification reports as an unavailable backend (R4: only the kind and the
/// bounded budget reach logs, never a peer's reply).
pub(super) async fn bounded<T>(
    budget: Duration,
    future: impl Future<Output = redis::RedisResult<T>>,
) -> redis::RedisResult<T> {
    // The only error `timeout` produces is `Elapsed`, which carries no information: the
    // error kind below already says the budget was exceeded.
    match tokio::time::timeout(budget, future).await {
        Ok(result) => result,
        Err(_) => Err(redis::RedisError::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("redis did not answer within {}ms", budget.as_millis()),
        ))),
    }
}

/// Publishes on one kept connection, shared by every clone.
///
/// Not a `redis::aio::ConnectionManager`: it returns the error of the command that finds the
/// connection dead, so the first event after an idle disconnect or a Redis restart would be lost,
/// and it keeps a connection whose peer silently went away through every response timeout.
#[derive(Clone)]
pub(super) struct Publisher {
    client: redis::Client,
    /// Never locked across an await: publishers that find no connection each open their own and
    /// the last one is kept, so an unreachable Redis fails them side by side, not in a queue.
    kept: Arc<Mutex<Kept>>,
}

#[derive(Default)]
struct Kept {
    connection: Option<(MultiplexedConnection, Instant)>,
    /// Counts the connections kept so far, so a failure drops only the connection it happened on.
    generation: u64,
}

/// A publish on the kept connection. Dropped before [`Self::succeeded`], because the publish
/// failed or its caller gave up waiting, it forgets the connection: a caller that always gives up
/// before the response timeout would otherwise keep a dead one.
struct KeptPublish<'a> {
    publisher: &'a Publisher,
    generation: u64,
    succeeded: bool,
}

impl KeptPublish<'_> {
    fn succeeded(mut self) {
        self.succeeded = true;
    }
}

impl Drop for KeptPublish<'_> {
    fn drop(&mut self) {
        if !self.succeeded {
            self.publisher.forget(self.generation);
        }
    }
}

impl Publisher {
    pub(super) fn new(client: redis::Client) -> Self {
        Self {
            client,
            kept: Arc::default(),
        }
    }

    /// Publishes on the kept connection, if it is younger than [`MAX_AGE`]. When that fails, for
    /// whatever reason — including the operation timeout — the connection is dropped and the
    /// payload is published once more on a new one, whose result is final. A connection is kept
    /// only after a publish on it succeeded.
    pub(super) async fn publish(&self, channel: &str, payload: &str) -> redis::RedisResult<()> {
        if let Some((connection, attempt)) = self.kept_connection() {
            if publish_on(connection, channel, payload).await.is_ok() {
                attempt.succeeded();
                return Ok(());
            }
            drop(attempt);
        }
        let opened_at = Instant::now();
        let connection = bounded(
            CONNECTION_TIMEOUT,
            self.client.get_multiplexed_async_connection(),
        )
        .await?;
        publish_on(connection.clone(), channel, payload).await?;
        self.keep(connection, opened_at);
        Ok(())
    }

    fn kept_connection(&self) -> Option<(MultiplexedConnection, KeptPublish<'_>)> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            kept.connection
                .take_if(|(_, opened_at)| opened_at.elapsed() >= MAX_AGE),
        );
        let (connection, _) = kept.connection.clone()?;
        let attempt = KeptPublish {
            publisher: self,
            generation: kept.generation,
            succeeded: false,
        };
        Some((connection, attempt))
    }

    fn keep(&self, connection: MultiplexedConnection, opened_at: Instant) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.connection = Some((connection, opened_at));
        kept.generation = kept.generation.wrapping_add(1);
    }

    fn forget(&self, generation: u64) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if kept.generation == generation {
            kept.connection = None;
        }
    }
}

async fn publish_on(
    mut connection: MultiplexedConnection,
    channel: &str,
    payload: &str,
) -> redis::RedisResult<()> {
    let _: usize = bounded(OPERATION_TIMEOUT, connection.publish(channel, payload)).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
