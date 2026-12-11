//! `ContentUploadStore` over the in-memory content storage.

use super::*;

#[async_trait]
impl ContentUploadStore for MemoryContentStorageStore {
    async fn persist_content_upload_intent(
        &self,
        intent: ContentUploadIntent,
        execution_generation: SessionGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let operation_id = intent.operation_id().clone();
        let cache_key = intent.base_cache_key().clone();
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        if intent.session_generation() != execution_generation
            || !Self::upload_execution_is_active(
                &state,
                intent.base_cache_key().item_key().scope(),
                execution_generation,
            )
        {
            return Ok(StoreWriteStatus::Fenced);
        }
        if let Some(existing) = state.uploads.get(&operation_id) {
            return if existing.intent() == &intent {
                Ok(StoreWriteStatus::AlreadyApplied)
            } else {
                Err(Self::store_error(
                    CloudFilesStoreErrorKind::Conflict,
                    "content upload operation id already identifies another intent",
                ))
            };
        }
        if state.uploads.values().any(|record| {
            record.intent().remote_idempotency_key() == intent.remote_idempotency_key()
                || record.intent().upload_lease_id() == intent.upload_lease_id()
        }) {
            return Err(Self::store_error(
                CloudFilesStoreErrorKind::Conflict,
                "content upload idempotency or lease identity is already in use",
            ));
        }
        let entry = Self::entry_mut(&mut state, &cache_key)?;
        let Some(dirty) = entry.dirty_snapshot() else {
            return Err(Self::store_error(
                CloudFilesStoreErrorKind::InvalidTransition,
                "content upload requires an active dirty snapshot",
            ));
        };
        if dirty.generation() > intent.snapshot().generation() {
            return Ok(StoreWriteStatus::Fenced);
        }
        if dirty != intent.snapshot() {
            return Err(Self::store_error(
                CloudFilesStoreErrorKind::Conflict,
                "content upload snapshot does not match active dirty state",
            ));
        }
        entry
            .acquire_lease(intent.upload_lease_id().clone(), ContentLeaseKind::Upload)
            .map_err(Self::transition_error)?;
        state
            .uploads
            .insert(operation_id, ContentUploadRecord::persist(intent));
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentUploadIntentPersistBeforeReturn)?;
        Ok(StoreWriteStatus::Applied)
    }

    async fn load_content_upload(
        &self,
        operation_id: &OperationId,
    ) -> StoreResult<Option<ContentUploadRecord>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        Ok(state.uploads.get(operation_id).cloned())
    }

    async fn recoverable_content_uploads_page(
        &self,
        scope: &CloudScope,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<RecoveryPage<ContentUploadRecord>> {
        let state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let mut records = state
            .uploads
            .values()
            .filter(|record| {
                record.intent().base_cache_key().item_key().scope() == scope
                    && record.state() != ContentUploadState::Completed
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

    async fn record_content_upload_session(
        &self,
        operation_id: &OperationId,
        session: ContentUploadSession,
        execution_generation: SessionGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.uploads.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content upload operation was not found",
            )
        })?;
        if !Self::upload_execution_is_active(
            &state,
            record.intent().base_cache_key().item_key().scope(),
            execution_generation,
        ) {
            return Ok(StoreWriteStatus::Fenced);
        }
        if std::mem::take(&mut state.stall_next_upload_session) {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }
        let record = state
            .uploads
            .get_mut(operation_id)
            .expect("upload record existence was checked above");
        let transition = record
            .record_session(session)
            .map_err(Self::transition_error)?;
        let status = Self::upload_transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentUploadCheckpointPersistBeforeReturn)?;
        }
        Ok(status)
    }

    async fn begin_content_upload_remote_commit(
        &self,
        operation_id: &OperationId,
        execution_generation: SessionGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.uploads.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content upload operation was not found",
            )
        })?;
        if !Self::upload_execution_is_active(
            &state,
            record.intent().base_cache_key().item_key().scope(),
            execution_generation,
        ) {
            return Ok(StoreWriteStatus::Fenced);
        }
        let record = state
            .uploads
            .get_mut(operation_id)
            .expect("upload record existence was checked above");
        let transition = record
            .begin_remote_commit()
            .map_err(Self::transition_error)?;
        let status = Self::upload_transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentUploadRemoteCommitPersistBeforeReturn)?;
        }
        Ok(status)
    }

    async fn record_content_upload_remote_outcome(
        &self,
        operation_id: &OperationId,
        outcome: MutationRemoteOutcome,
        execution_generation: SessionGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.uploads.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content upload operation was not found",
            )
        })?;
        if !Self::upload_execution_is_active(
            &state,
            record.intent().base_cache_key().item_key().scope(),
            execution_generation,
        ) {
            return Ok(StoreWriteStatus::Fenced);
        }
        if std::mem::take(&mut state.stall_next_upload_remote_outcome) {
            return Ok(StoreWriteStatus::Applied);
        }
        let record = state
            .uploads
            .get_mut(operation_id)
            .expect("upload record existence was checked above");
        let transition = record
            .record_remote_outcome(outcome)
            .map_err(Self::transition_error)?;
        let status = Self::upload_transition_status(transition);
        drop(state);
        if status == StoreWriteStatus::Applied {
            self.failures
                .trip(FailurePoint::AfterContentUploadOutcomePersistBeforeReturn)?;
        }
        Ok(status)
    }

    async fn reconcile_content_upload_metadata(
        &self,
        operation_id: &OperationId,
        execution_generation: SessionGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.uploads.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content upload operation was not found",
            )
        })?;
        if !Self::upload_execution_is_active(
            &state,
            record.intent().base_cache_key().item_key().scope(),
            execution_generation,
        ) {
            return Ok(StoreWriteStatus::Fenced);
        }
        if matches!(
            record.state(),
            ContentUploadState::MetadataReconciled | ContentUploadState::Completed
        ) {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }
        let cache_key = record.intent().base_cache_key().clone();
        let mut next_record = record.clone();
        let mut next_entry = state.entries.get(&cache_key).cloned().ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content entry for upload was not found",
            )
        })?;
        next_record
            .mark_metadata_reconciled()
            .map_err(Self::transition_error)?;
        let status = match next_record.remote_outcome() {
            Some(
                MutationRemoteOutcome::Committed { .. }
                | MutationRemoteOutcome::AlreadyCommitted { .. },
            ) => Self::dirty_transition_status(
                next_entry
                    .clear_dirty(next_record.intent().snapshot().generation())
                    .map_err(Self::transition_error)?,
            ),
            Some(MutationRemoteOutcome::PreconditionFailed { .. }) => StoreWriteStatus::Applied,
            Some(MutationRemoteOutcome::RemoteOutcomeUnknown) | None => {
                return Err(Self::store_error(
                    CloudFilesStoreErrorKind::InvalidTransition,
                    "content upload metadata requires a known remote outcome",
                ));
            }
        };
        state.entries.insert(cache_key, next_entry);
        state.uploads.insert(operation_id.clone(), next_record);
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentUploadMetadataPersistBeforeReturn)?;
        Ok(status)
    }

    async fn complete_content_upload(
        &self,
        operation_id: &OperationId,
        execution_generation: SessionGeneration,
    ) -> StoreResult<StoreWriteStatus> {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        let record = state.uploads.get(operation_id).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content upload operation was not found",
            )
        })?;
        if !Self::upload_execution_is_active(
            &state,
            record.intent().base_cache_key().item_key().scope(),
            execution_generation,
        ) {
            return Ok(StoreWriteStatus::Fenced);
        }
        if record.state() == ContentUploadState::Completed {
            return Ok(StoreWriteStatus::AlreadyApplied);
        }
        let cache_key = record.intent().base_cache_key().clone();
        let lease_id = record.intent().upload_lease_id().clone();
        let mut next_record = record.clone();
        let mut next_entry = state.entries.get(&cache_key).cloned().ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content entry for upload was not found",
            )
        })?;
        next_record.complete().map_err(Self::transition_error)?;
        next_entry
            .release_lease(&lease_id)
            .map_err(Self::transition_error)?;
        state.entries.insert(cache_key, next_entry);
        state.uploads.insert(operation_id.clone(), next_record);
        drop(state);
        self.failures
            .trip(FailurePoint::AfterContentUploadCompletionPersistBeforeReturn)?;
        Ok(StoreWriteStatus::Applied)
    }
}
