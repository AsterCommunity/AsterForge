//! Cache groups on Redis (see `crate::group` for the scheme).
//!
//! Generation and entry keys live under reserved binary prefixes starting with `0xFF`, which no
//! UTF-8 byte-API key can produce. A lookup and a fill are one script each, one round trip, so a
//! group read costs the same whatever the group holds, and an invalidation is one `DEL`.
//!
//! When Redis is unavailable, lookups and fills use the local fallback's own groups, and every
//! one of those is voided when Redis recovers (`MemoryCache::clear_groups`), so no fallback entry
//! outlives the outage. A deterministic command error is not an outage: the lookup is an uncached
//! miss instead, so nothing is served from a fallback that Redis's answers never invalidate.
//! Deletes Redis did not confirm are kept and repeated (see `pending`).

use super::client::{GroupFillRequest, GroupLookupRequest};
use super::pending::{Recorded, Settled, Snapshot};
use super::{RedisCacheInner, RedisClient, RedisFailure, RedisOperation, trace_lookup};
use crate::backend::Lookup;
use crate::group::{FILL_WINDOW, FillGuard, RedisFill};
use crate::{CacheBackend, CacheEvent, CacheGroup, FillOutcome, GroupFill, GroupLookup};
use aster_forge_utils::numbers::duration_to_u64_millis_saturating;

/// Prefix of every generation key.
const GROUP_GENERATION_PREFIX: &[u8] = b"\xff\xfdaster-forge-group-generation\0";
/// Prefix of every entry key.
const GROUP_ENTRY_PREFIX: &[u8] = b"\xff\xfdaster-forge-group-entry\0";

pub(super) fn generation_key(level: &[u8]) -> Vec<u8> {
    [GROUP_GENERATION_PREFIX, level].concat()
}

pub(super) fn entry_key(group: &CacheGroup, leaf: &str) -> Vec<u8> {
    [GROUP_ENTRY_PREFIX, group.entry(leaf).as_slice()].concat()
}

fn random_version() -> [u8; 16] {
    rand::random::<u128>().to_le_bytes()
}

impl<R> RedisCacheInner<R>
where
    R: RedisClient,
{
    /// Deletes what earlier group deletes left behind. `Ok` once nothing is kept.
    async fn settle_pending(&self) -> Result<(), RedisFailure> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.delete_group_keys(Vec::new()).await
    }

    /// One `DEL` of `keys` (each with the root generation key that covers it) and of everything
    /// kept; on failure `keys` are kept too.
    async fn delete_group_keys(&self, keys: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), RedisFailure> {
        let kept: Snapshot = self.pending.snapshot();
        let mut all: Vec<&[u8]> = keys.iter().map(|(key, _)| key.as_slice()).collect();
        all.extend(kept.keys());
        if all.is_empty() {
            return Ok(());
        }
        match self
            .redis_operation(RedisOperation::GroupDelete, self.redis.delete_keys(&all))
            .await
        {
            Ok(()) => {
                if self.pending.settle(&kept) == Settled::Empty
                    && self.pending_collapse.recovered() == aster_forge_logging::Recovery::RunEnded
                {
                    aster_forge_logging::info!(
                        operation = RedisOperation::GroupDelete.as_str(),
                        "redis cache group deletes caught up"
                    );
                }
                Ok(())
            }
            Err(failure) => {
                if !keys.is_empty() && self.pending.record(keys) == Recorded::CollapsedToRoots {
                    self.metrics.record(CacheEvent::GroupDeletesCollapsed);
                    if self.pending_collapse.failed() == aster_forge_logging::FailureRun::Started {
                        aster_forge_logging::warn!(
                            operation = RedisOperation::GroupDelete.as_str(),
                            "redis cache group deletes kept past their bound; invalidating \
                             their root groups instead"
                        );
                    } else {
                        aster_forge_logging::debug!(
                            operation = RedisOperation::GroupDelete.as_str(),
                            "redis cache group deletes collapsed again"
                        );
                    }
                }
                Err(failure)
            }
        }
    }

    pub(super) async fn lookup_in_group(&self, group: &CacheGroup, leaf: &str) -> GroupLookup {
        let levels: Vec<Vec<u8>> = group.levels().map(generation_key).collect();
        let entry = entry_key(group, leaf);
        let fresh_generation = random_version();
        let marker_version = random_version();
        // Read before Redis is tried: if Redis recovers between its failure and the fallback
        // lookup, the recovery's clear advances the epoch and voids this lookup's fill.
        let fallback_epoch = self.local.group_epoch();
        let reply = match self.settle_pending().await {
            Ok(()) => {
                self.redis_operation(
                    RedisOperation::GroupLookup,
                    self.redis.group_lookup(GroupLookupRequest {
                        levels: &levels,
                        entry: &entry,
                        fresh_generation: &fresh_generation,
                        marker_version: &marker_version,
                        window_ms: duration_to_u64_millis_saturating(FILL_WINDOW),
                    }),
                )
                .await
            }
            Err(failure) => Err(failure),
        };
        match reply {
            Ok(reply) => {
                let mut parts = reply.into_iter();
                let Some(version) = parts.next() else {
                    return GroupLookup::uncached();
                };
                let value = parts.next();
                trace_lookup(RedisOperation::GroupLookup, Lookup::of(value.as_ref()));
                GroupLookup {
                    value,
                    fill: GroupFill(FillGuard::Redis(RedisFill {
                        group: group.clone(),
                        leaf: Box::from(leaf),
                        version,
                    })),
                }
            }
            Err(RedisFailure::Unavailable) => {
                self.local
                    .fallback_group_lookup(group, leaf, fallback_epoch)
                    .await
            }
            Err(RedisFailure::Command) => GroupLookup::uncached(),
        }
    }

    pub(super) async fn fill_in_group(
        &self,
        fill: GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> FillOutcome {
        let fill = match fill.0 {
            FillGuard::Redis(fill) => fill,
            // Issued by the local fallback during an outage: it lands there, unless Redis has
            // recovered since and voided it.
            other @ FillGuard::Memory(_) => {
                return self
                    .local
                    .fill_in_group(GroupFill(other), value, ttl_secs)
                    .await;
            }
            FillGuard::Detached => return FillOutcome::NotStored,
        };
        if self.settle_pending().await.is_err() {
            return FillOutcome::NotStored;
        }
        let ttl_secs = ttl_secs.unwrap_or(self.default_ttl);
        let levels: Vec<Vec<u8>> = fill.group.levels().map(generation_key).collect();
        let entry = entry_key(&fill.group, &fill.leaf);
        let new_version = random_version();
        let stored = self
            .redis_operation(
                RedisOperation::GroupFill,
                self.redis.group_fill(GroupFillRequest {
                    levels: &levels,
                    entry: &entry,
                    version: &fill.version,
                    new_version: &new_version,
                    value: &value,
                    ttl_ms: ttl_secs.saturating_mul(1000),
                }),
            )
            .await
            .unwrap_or(false);
        if stored {
            FillOutcome::Stored
        } else {
            FillOutcome::NotStored
        }
    }

    pub(super) async fn delete_in_group(&self, group: &CacheGroup, leaves: &[&str]) {
        self.local.delete_in_group(group, leaves).await;
        let root = generation_key(group.root_level());
        let keys = leaves
            .iter()
            .map(|leaf| (entry_key(group, leaf), root.clone()))
            .collect();
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a failure is kept and repeated; nothing more to do here"
        )]
        let _ = self.delete_group_keys(keys).await;
    }

    pub(super) async fn invalidate_group(&self, group: &CacheGroup) {
        self.local.invalidate_group(group).await;
        let keys = vec![(
            generation_key(group.own_level()),
            generation_key(group.root_level()),
        )];
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a failure is kept and repeated; nothing more to do here"
        )]
        let _ = self.delete_group_keys(keys).await;
    }
}
