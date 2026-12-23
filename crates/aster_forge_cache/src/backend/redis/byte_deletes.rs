//! Byte-key deletes Redis did not confirm: replay on reads, takes, claims and deletes; keep
//! this instance's view of a kept key local until a replay lands.
//!
//! [`super::byte_pending::BytePendingDeletes`] holds the keys; the methods here are the
//! byte-key counterpart of the group path's `settle_pending`/`delete_group_keys` (`groups.rs`).

use super::byte_pending::Recorded;
use super::{RedisCacheInner, RedisClient, RedisOperation};

impl<R> RedisCacheInner<R>
where
    R: RedisClient,
{
    /// The snapshot fences its batch against concurrent writes through settlement. Reads of
    /// a still-pending key use the local shadow rather than waiting behind another replay.
    pub(super) async fn flush_byte_deletes(&self) {
        let Some(snapshot) = self.byte_pending.snapshot() else {
            return;
        };
        let keys: Vec<&[u8]> = snapshot.keys().collect();
        if self
            .redis_operation(RedisOperation::DeleteMany, self.redis.delete_keys(&keys))
            .await
            .is_ok()
        {
            snapshot.settle();
        }
    }

    /// Keeps `keys` as deletes Redis did not confirm, and makes evictions past the bound visible:
    /// each evicted key's staleness window falls back to its Redis TTL when it has one (keys
    /// without a TTL can stay readable until an explicit delete succeeds), counted per evicted
    /// key instead of silent. The WARN is edge-triggered, once per failure run.
    pub(super) fn record_byte_deletes(&self, keys: &[&[u8]]) {
        if keys.is_empty() {
            return;
        }
        if let Recorded::Evicted(count, run) = self.byte_pending.record(keys) {
            // One event per evicted key: the metrics mapping increments a counter per event,
            // and a single batch can push several keys past the bound.
            for _ in 0..count {
                self.metrics.record(crate::CacheEvent::ByteDeletesEvicted);
            }
            if run == aster_forge_logging::FailureRun::Started {
                aster_forge_logging::warn!(
                    operation = RedisOperation::Delete.as_str(),
                    "redis cache byte deletes kept past their bound; the oldest were evicted and \
                     their staleness window is the key's redis ttl (until an explicit delete \
                     succeeds when it has none)"
                );
            } else {
                aster_forge_logging::debug!(
                    operation = RedisOperation::Delete.as_str(),
                    "redis cache byte deletes evicted again"
                );
            }
        }
    }
}
