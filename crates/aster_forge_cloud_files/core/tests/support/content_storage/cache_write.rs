//! `ContentCacheWriteStore` over the in-memory content storage.

use super::*;

#[async_trait]
impl ContentCacheWriteStore for MemoryContentStorageStore {
    async fn begin_content_cache_write(
        &self,
        intent: ContentCacheWriteIntent,
    ) -> StoreResult<StoreWriteStatus> {
        let operation_id = intent.operation_id().clone();
        let cache_key = intent.cache_key().clone();
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        if let Some(existing) = state.cache_writes.get(&operation_id) {
            return if existing.intent() == &intent {
                Ok(StoreWriteStatus::AlreadyApplied)
            } else {
                Err(Self::store_error(
                    CloudFilesStoreErrorKind::Conflict,
                    "content cache write operation id already identifies another intent",
                ))
            };
        }
        let entry = Self::entry_mut(&mut state, &cache_key)?;
        if entry.total_size() != intent.expected_size() {
            return Err(Self::store_error(
                CloudFilesStoreErrorKind::Conflict,
                "content cache write size does not match the target entry",
            ));
        }
        entry.begin_cache_write().map_err(Self::transition_error)?;
        state
            .cache_writes
            .insert(operation_id, ContentCacheWriteRecord::persist(intent));
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentCacheWriteIntentPersistBeforeReturn)?;
        Ok(StoreWriteStatus::Applied)
    }

    async fn load_content_cache_write(
        &self,
        operation_id: &ContentCacheWriteOperationId,
    ) -> StoreResult<Option<ContentCacheWriteRecord>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        Ok(state.cache_writes.get(operation_id).cloned())
    }

    async fn recoverable_content_cache_writes_page(
        &self,
        scope: &CloudScope,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<RecoveryPage<ContentCacheWriteRecord>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let mut records = state
            .cache_writes
            .values()
            .filter(|record| {
                record.intent().cache_key().item_key().scope() == scope
                    && record.state() != ContentCacheWriteState::Completed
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

    async fn record_content_cache_write_physical_commit(
        &self,
        operation_id: &ContentCacheWriteOperationId,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.cache_writes.get_mut(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content cache write operation was not found",
            )
        })?;
        let transition = record
            .mark_physical_bytes_committed()
            .map_err(Self::transition_error)?;
        let status = Self::cache_write_transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentCacheWritePhysicalPersistBeforeReturn)?;
        }
        Ok(status)
    }

    async fn reconcile_content_cache_write_coverage(
        &self,
        operation_id: &ContentCacheWriteOperationId,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.cache_writes.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content cache write operation was not found",
            )
        })?;
        if matches!(
            record.state(),
            ContentCacheWriteState::CoverageCommitted | ContentCacheWriteState::Completed
        ) {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }
        let cache_key = record.intent().cache_key().clone();
        let mut next_record = record.clone();
        let mut next_entry = state.entries.get(&cache_key).cloned().ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content entry for cache write was not found",
            )
        })?;
        next_record
            .mark_coverage_committed()
            .map_err(Self::transition_error)?;
        match next_record.intent().extent() {
            ContentCacheWriteExtent::Whole if next_record.intent().expected_size() == 0 => {}
            ContentCacheWriteExtent::Whole => {
                let whole = ByteRange::new(0, next_record.intent().expected_size())
                    .map_err(Self::transition_error)?;
                next_entry
                    .record_provider_range(whole)
                    .map_err(Self::transition_error)?;
            }
            ContentCacheWriteExtent::Range(range) => {
                next_entry
                    .record_provider_range(range)
                    .map_err(Self::transition_error)?;
            }
        }
        state.entries.insert(cache_key, next_entry);
        state.cache_writes.insert(operation_id.clone(), next_record);
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentCacheWriteCoveragePersistBeforeReturn)?;
        Ok(StoreWriteStatus::Applied)
    }

    async fn complete_content_cache_write(
        &self,
        operation_id: &ContentCacheWriteOperationId,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.cache_writes.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content cache write operation was not found",
            )
        })?;
        if record.state() == ContentCacheWriteState::Completed {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }
        let cache_key = record.intent().cache_key().clone();
        let mut next_record = record.clone();
        let mut next_entry = state.entries.get(&cache_key).cloned().ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content entry for cache write was not found",
            )
        })?;
        next_record.complete().map_err(Self::transition_error)?;
        next_entry
            .complete_cache_write()
            .map_err(Self::transition_error)?;
        state.entries.insert(cache_key, next_entry);
        state.cache_writes.insert(operation_id.clone(), next_record);
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentCacheWriteCompletionPersistBeforeReturn)?;
        Ok(StoreWriteStatus::Applied)
    }
}
