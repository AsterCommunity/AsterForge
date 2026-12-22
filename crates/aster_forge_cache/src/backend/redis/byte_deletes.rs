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
        if self.byte_pending.is_empty() {
            return;
        }
        let snapshot = self.byte_pending.snapshot();
        let keys: Vec<&[u8]> = snapshot.keys().collect();
        if self
            .redis_operation(RedisOperation::DeleteMany, self.redis.delete_keys(&keys))
            .await
            .is_ok()
        {
            self.byte_pending.settle(&snapshot);
        }
    }

    /// Keeps `keys` as deletes Redis did not confirm, and makes an eviction past the bound
    /// visible: the evicted key's staleness window falls back to its Redis TTL when it has one
    /// (keys without a TTL can stay readable until an explicit delete succeeds), counted instead
    /// of silent. The WARN is edge-triggered, once per failure run.
    pub(super) fn record_byte_deletes(&self, keys: &[&[u8]]) {
        if keys.is_empty() {
            return;
        }
        let owned: Vec<Vec<u8>> = keys.iter().map(|key| (*key).to_vec()).collect();
        if self.byte_pending.record(&owned) == Recorded::EvictedOldest {
            self.metrics.record(crate::CacheEvent::ByteDeletesEvicted);
            if self.byte_pending_evicted.failed() == aster_forge_logging::FailureRun::Started {
                aster_forge_logging::warn!(
                    operation = RedisOperation::Delete.as_str(),
                    "redis cache byte deletes kept past their bound; the oldest was evicted and \
                     its staleness window is the key's redis ttl (until an explicit delete \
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
