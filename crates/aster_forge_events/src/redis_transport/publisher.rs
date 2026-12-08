//! The connection a bus publishes on, kept between publishes.

use std::sync::{Arc, Mutex, PoisonError};

use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;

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
    connection: Option<MultiplexedConnection>,
    /// Counts the connections kept so far, so a failure drops only the connection it happened on.
    generation: u64,
}

impl Publisher {
    pub(super) fn new(client: redis::Client) -> Self {
        Self {
            client,
            kept: Arc::default(),
        }
    }

    /// Publishes on the kept connection. When that fails, for whatever reason, the connection is
    /// dropped and the payload is published once more on a new one, whose result is final. A
    /// connection is kept only after a publish on it succeeded.
    pub(super) async fn publish(&self, channel: &str, payload: &str) -> redis::RedisResult<()> {
        if let Some((connection, generation)) = self.kept_connection() {
            if publish_on(connection, channel, payload).await.is_ok() {
                return Ok(());
            }
            self.forget(generation);
        }
        let connection = self.client.get_multiplexed_async_connection().await?;
        publish_on(connection.clone(), channel, payload).await?;
        self.keep(connection);
        Ok(())
    }

    fn kept_connection(&self) -> Option<(MultiplexedConnection, u64)> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.connection
            .clone()
            .map(|connection| (connection, kept.generation))
    }

    fn keep(&self, connection: MultiplexedConnection) {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.connection = Some(connection);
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
    let _: usize = connection.publish(channel, payload).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
