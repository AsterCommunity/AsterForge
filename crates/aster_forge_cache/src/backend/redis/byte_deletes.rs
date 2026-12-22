//! Byte-key deletes Redis did not confirm: replay them before byte-key operations, and keep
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
    /// Replays the byte-key deletes Redis never confirmed. Replaying a delete is harmless, so a
    /// `DEL` whose reply was lost is simply repeated. While keys stay kept, `get_bytes` and
    /// `take_bytes` never read Redis for them: this instance must not serve the value its own
    /// delete should have hidden. Keys recorded again since the flushed snapshot stay kept.
    pub(super) async fn flush_byte_deletes(&self) {
        // Snapshot once: an empty snapshot can arise when a concurrent flush settled the last
        // keys after `is_empty` would have checked, and `DEL` with no arguments is a Redis
        // command error that would be counted as one.
        let snapshot = self.byte_pending.snapshot();
        if snapshot.is_empty() {
            return;
        }
        let keys: Vec<&[u8]> = snapshot.keys().collect();
        if self
            .redis_operation(RedisOperation::DeleteMany, self.redis.delete_keys(&keys))
            .await
            .is_ok()
        {
            self.byte_pending.settle(&snapshot);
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
        let owned: Vec<Vec<u8>> = keys.iter().map(|key| (*key).to_vec()).collect();
        if let Recorded::Evicted(count) = self.byte_pending.record(&owned) {
            // One event per evicted key: the metrics mapping increments a counter per event,
            // and a single batch can push several keys past the bound.
            for _ in 0..count {
                self.metrics.record(crate::CacheEvent::ByteDeletesEvicted);
            }
            if self.byte_pending_evicted.failed() == aster_forge_logging::FailureRun::Started {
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
