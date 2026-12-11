//! `ContentStorageStore` over the in-memory content storage.

use super::*;

#[async_trait]
impl ContentStorageStore for MemoryContentStorageStore {
    async fn create_content_entry(
        &self,
        entry: ContentStorageEntry,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        if let Some(existing) = state.entries.get(entry.key()) {
            return if existing == &entry {
                Ok(StoreWriteStatus::AlreadyApplied)
            } else {
                Err(Self::store_error(
                    CloudFilesStoreErrorKind::Conflict,
                    "content cache key already identifies a different entry",
                ))
            };
        }
        state.entries.insert(entry.key().clone(), entry);
        Ok(StoreWriteStatus::Applied)
    }

    async fn load_content_entry(
        &self,
        key: &ContentCacheKey,
    ) -> StoreResult<Option<ContentStorageEntry>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        Ok(state.entries.get(key).cloned())
    }

    async fn record_provider_cached_range(
        &self,
        key: &ContentCacheKey,
        range: ByteRange,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let status = Self::entry_mut(&mut state, key)?
            .record_provider_range(range)
            .map_err(Self::transition_error)?;
        Ok(status)
    }

    async fn observe_platform_materialization(
        &self,
        key: &ContentCacheKey,
        materialization: PlatformMaterializationState,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let status = Self::entry_mut(&mut state, key)?
            .observe_platform_materialization(materialization)
            .map_err(Self::transition_error)?;
        Ok(status)
    }

    async fn set_content_pinned(
        &self,
        key: &ContentCacheKey,
        pin: ContentPin,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let status = Self::entry_mut(&mut state, key)?
            .set_pinned(pin)
            .map_err(Self::transition_error)?;
        Ok(status)
    }

    async fn mark_content_dirty(
        &self,
        key: &ContentCacheKey,
        snapshot: LocalContentSnapshot,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let transition = Self::entry_mut(&mut state, key)?
            .mark_dirty(snapshot)
            .map_err(Self::transition_error)?;
        Ok(Self::dirty_transition_status(transition))
    }

    async fn clear_content_dirty(
        &self,
        key: &ContentCacheKey,
        generation: LocalContentGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let transition = Self::entry_mut(&mut state, key)?
            .clear_dirty(generation)
            .map_err(Self::transition_error)?;
        Ok(Self::dirty_transition_status(transition))
    }

    async fn acquire_content_lease(
        &self,
        key: &ContentCacheKey,
        lease_id: ContentLeaseId,
        kind: ContentLeaseKind,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let status = Self::entry_mut(&mut state, key)?
            .acquire_lease(lease_id, kind)
            .map_err(Self::transition_error)?;
        Ok(status)
    }

    async fn release_content_lease(
        &self,
        key: &ContentCacheKey,
        lease_id: &ContentLeaseId,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let status = Self::entry_mut(&mut state, key)?
            .release_lease(lease_id)
            .map_err(Self::transition_error)?;
        Ok(status)
    }

    async fn begin_content_eviction(
        &self,
        intent: ContentEvictionIntent,
    ) -> StoreResult<ContentEvictionBegin> {
        let operation_id = intent.operation_id().clone();
        let cache_key = intent.cache_key().clone();
        let target = intent.target();
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");

        if let Some(existing) = state.evictions.get(&operation_id) {
            return if existing.intent() == &intent {
                Ok(ContentEvictionBegin::AlreadyPersisted {
                    plan: existing.plan(),
                })
            } else {
                Err(Self::store_error(
                    CloudFilesStoreErrorKind::Conflict,
                    "content eviction operation id already identifies another intent",
                ))
            };
        }

        let decision = Self::entry_mut(&mut state, &cache_key)?
            .reserve_eviction(target)
            .map_err(Self::transition_error)?;
        let plan = match decision {
            ContentEvictionDecision::Blocked { blockers } => {
                return Ok(ContentEvictionBegin::Blocked { blockers });
            }
            ContentEvictionDecision::Reserved { plan } => plan,
        };
        state
            .evictions
            .insert(operation_id, ContentEvictionRecord::persist(intent, plan));
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentEvictionIntentPersistBeforeReturn)?;
        Ok(ContentEvictionBegin::Persisted { plan })
    }

    async fn load_content_eviction(
        &self,
        operation_id: &ContentEvictionOperationId,
    ) -> StoreResult<Option<ContentEvictionRecord>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        Ok(state.evictions.get(operation_id).cloned())
    }

    async fn recoverable_content_evictions_page(
        &self,
        scope: &CloudScope,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<RecoveryPage<ContentEvictionRecord>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let mut records = state
            .evictions
            .values()
            .filter(|record| {
                record.intent().cache_key().item_key().scope() == scope
                    && record.state() != ContentEvictionState::Completed
            })
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            left.intent()
                .operation_id()
                .as_str()
                .cmp(right.intent().operation_id().as_str())
        });
        if let Some(after) = after_operation_id {
            records.retain(|record| record.intent().operation_id().as_str() > after);
        }
        let continuation = if records.len() > limit {
            PageContinuation::More
        } else {
            PageContinuation::Last
        };
        records.truncate(limit);
        Ok(RecoveryPage::new(records, continuation))
    }

    async fn record_content_eviction_effect(
        &self,
        operation_id: &ContentEvictionOperationId,
        effect: ContentEvictionPhysicalEffect,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.evictions.get_mut(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content eviction operation was not found",
            )
        })?;
        let transition = record
            .record_physical_effect(effect)
            .map_err(Self::transition_error)?;
        let status = Self::transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentEvictionEffectPersistBeforeReturn)?;
        }
        Ok(status)
    }

    async fn reconcile_content_eviction_metadata(
        &self,
        operation_id: &ContentEvictionOperationId,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.evictions.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content eviction operation was not found",
            )
        })?;
        if record.state() == ContentEvictionState::MetadataReconciled
            || record.state() == ContentEvictionState::Completed
        {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }

        let cache_key = record.intent().cache_key().clone();
        let mut next_record = record.clone();
        let mut next_entry = state.entries.get(&cache_key).cloned().ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content storage entry for eviction was not found",
            )
        })?;
        next_entry
            .reconcile_eviction(next_record.plan())
            .map_err(Self::transition_error)?;
        let transition = next_record
            .mark_metadata_reconciled()
            .map_err(Self::transition_error)?;
        state.entries.insert(cache_key, next_entry);
        state.evictions.insert(operation_id.clone(), next_record);
        let status = Self::transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentEvictionMetadataPersistBeforeReturn)?;
        }
        Ok(status)
    }

    async fn complete_content_eviction(
        &self,
        operation_id: &ContentEvictionOperationId,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.evictions.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content eviction operation was not found",
            )
        })?;
        if record.state() == ContentEvictionState::Completed {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }

        let cache_key = record.intent().cache_key().clone();
        let mut next_record = record.clone();
        let mut next_entry = state.entries.get(&cache_key).cloned().ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content storage entry for eviction was not found",
            )
        })?;
        let transition = next_record.complete().map_err(Self::transition_error)?;
        next_entry
            .complete_eviction()
            .map_err(Self::transition_error)?;
        state.entries.insert(cache_key, next_entry);
        state.evictions.insert(operation_id.clone(), next_record);
        let status = Self::transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentEvictionCompletionPersistBeforeReturn)?;
        }
        Ok(status)
    }
}
