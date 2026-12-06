use std::{collections::HashMap, sync::Mutex};

use aster_forge_cloud_files_core::{
    ByteRange, CloudFilesCoreError, CloudFilesStoreError, CloudFilesStoreErrorKind, CloudScope,
    ContentCacheKey, ContentCacheWriteExtent, ContentCacheWriteIntent,
    ContentCacheWriteOperationId, ContentCacheWriteRecord, ContentCacheWriteRecordTransition,
    ContentCacheWriteState, ContentCacheWriteStore, ContentEvictionBegin, ContentEvictionDecision,
    ContentEvictionIntent, ContentEvictionOperationId, ContentEvictionPhysicalEffect,
    ContentEvictionRecord, ContentEvictionRecordTransition, ContentEvictionState, ContentLeaseId,
    ContentLeaseKind, ContentStorageEntry, ContentStorageStore, ContentUploadIntent,
    ContentUploadRecord, ContentUploadRecordTransition, ContentUploadSession, ContentUploadState,
    ContentUploadStore, DirtyContentTransition, LocalContentGeneration, LocalContentSnapshot,
    MutationRemoteOutcome, OperationId, PlatformMaterializationState, RecoveryPage,
    SessionGeneration, StoreResult, StoreWriteStatus,
};
use async_trait::async_trait;

use super::failure_injection::{FailureInjector, FailurePoint};

#[derive(Debug, Default)]
struct ContentStorageState {
    entries: HashMap<ContentCacheKey, ContentStorageEntry>,
    cache_writes: HashMap<ContentCacheWriteOperationId, ContentCacheWriteRecord>,
    evictions: HashMap<ContentEvictionOperationId, ContentEvictionRecord>,
    uploads: HashMap<OperationId, ContentUploadRecord>,
    active_upload_generations: HashMap<CloudScope, SessionGeneration>,
    stall_next_upload_session: bool,
    stall_next_upload_remote_outcome: bool,
}

#[derive(Debug, Default)]
pub struct MemoryContentStorageStore {
    state: Mutex<ContentStorageState>,
    failures: FailureInjector,
}

impl MemoryContentStorageStore {
    const TEST_RECOVERY_PAGE_SIZE: usize = 64;

    pub fn failures(&self) -> &FailureInjector {
        &self.failures
    }

    pub fn activate_content_upload_generation(
        &self,
        scope: CloudScope,
        generation: SessionGeneration,
    ) -> StoreWriteStatus {
        let mut state = self
            .state
            .lock()
            .expect("memory content store mutex should not be poisoned");
        match state.active_upload_generations.get(&scope).copied() {
            Some(current) if current > generation => StoreWriteStatus::Fenced,
            Some(current) if current == generation => StoreWriteStatus::AlreadyApplied,
            _ => {
                state.active_upload_generations.insert(scope, generation);
                StoreWriteStatus::Applied
            }
        }
    }

    pub fn stall_next_content_upload_session(&self) {
        self.state
            .lock()
            .expect("memory content store mutex should not be poisoned")
            .stall_next_upload_session = true;
    }

    pub fn stall_next_content_upload_remote_outcome(&self) {
        self.state
            .lock()
            .expect("memory content store mutex should not be poisoned")
            .stall_next_upload_remote_outcome = true;
    }

    pub async fn collect_upload_backlog(
        &self,
        scope: &CloudScope,
    ) -> StoreResult<Vec<ContentUploadRecord>> {
        let mut records = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .recoverable_content_uploads_page(
                    scope,
                    after.as_deref(),
                    Self::TEST_RECOVERY_PAGE_SIZE,
                )
                .await?;
            let has_more = page.has_more();
            after = page
                .items()
                .last()
                .map(|record| record.intent().operation_id().as_str().to_owned());
            records.extend(page.into_items());
            if !has_more {
                return Ok(records);
            }
            if after.is_none() {
                return Err(Self::store_error(
                    CloudFilesStoreErrorKind::InvalidTransition,
                    "upload recovery page cannot continue without a cursor",
                ));
            }
        }
    }

    pub async fn collect_cache_write_backlog(
        &self,
        scope: &CloudScope,
    ) -> StoreResult<Vec<ContentCacheWriteRecord>> {
        let mut records = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .recoverable_content_cache_writes_page(
                    scope,
                    after.as_deref(),
                    Self::TEST_RECOVERY_PAGE_SIZE,
                )
                .await?;
            let has_more = page.has_more();
            after = page
                .items()
                .last()
                .map(|record| record.intent().operation_id().as_str().to_owned());
            records.extend(page.into_items());
            if !has_more {
                return Ok(records);
            }
            if after.is_none() {
                return Err(Self::store_error(
                    CloudFilesStoreErrorKind::InvalidTransition,
                    "cache-write recovery page cannot continue without a cursor",
                ));
            }
        }
    }

    pub async fn collect_eviction_backlog(
        &self,
        scope: &CloudScope,
    ) -> StoreResult<Vec<ContentEvictionRecord>> {
        let mut records = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .recoverable_content_evictions_page(
                    scope,
                    after.as_deref(),
                    Self::TEST_RECOVERY_PAGE_SIZE,
                )
                .await?;
            let has_more = page.has_more();
            after = page
                .items()
                .last()
                .map(|record| record.intent().operation_id().as_str().to_owned());
            records.extend(page.into_items());
            if !has_more {
                return Ok(records);
            }
            if after.is_none() {
                return Err(Self::store_error(
                    CloudFilesStoreErrorKind::InvalidTransition,
                    "eviction recovery page cannot continue without a cursor",
                ));
            }
        }
    }

    fn upload_execution_is_active(
        state: &ContentStorageState,
        scope: &CloudScope,
        generation: SessionGeneration,
    ) -> bool {
        state.active_upload_generations.get(scope).copied() == Some(generation)
    }

    fn store_error(kind: CloudFilesStoreErrorKind, context: &'static str) -> CloudFilesStoreError {
        CloudFilesStoreError::new(kind, context)
    }

    fn transition_error(_error: CloudFilesCoreError) -> CloudFilesStoreError {
        Self::store_error(
            CloudFilesStoreErrorKind::InvalidTransition,
            "the core model refused the transition",
        )
    }

    fn write_status(changed: bool) -> StoreWriteStatus {
        if changed {
            StoreWriteStatus::Applied
        } else {
            StoreWriteStatus::AlreadyApplied
        }
    }

    fn transition_status(transition: ContentEvictionRecordTransition) -> StoreWriteStatus {
        match transition {
            ContentEvictionRecordTransition::Applied => StoreWriteStatus::Applied,
            ContentEvictionRecordTransition::AlreadyApplied => StoreWriteStatus::AlreadyApplied,
        }
    }

    fn cache_write_transition_status(
        transition: ContentCacheWriteRecordTransition,
    ) -> StoreWriteStatus {
        match transition {
            ContentCacheWriteRecordTransition::Applied => StoreWriteStatus::Applied,
            ContentCacheWriteRecordTransition::AlreadyApplied => StoreWriteStatus::AlreadyApplied,
        }
    }

    fn dirty_transition_status(transition: DirtyContentTransition) -> StoreWriteStatus {
        match transition {
            DirtyContentTransition::Applied => StoreWriteStatus::Applied,
            DirtyContentTransition::AlreadyApplied => StoreWriteStatus::AlreadyApplied,
            DirtyContentTransition::Fenced => StoreWriteStatus::Fenced,
        }
    }

    fn upload_transition_status(transition: ContentUploadRecordTransition) -> StoreWriteStatus {
        match transition {
            ContentUploadRecordTransition::Applied => StoreWriteStatus::Applied,
            ContentUploadRecordTransition::AlreadyApplied => StoreWriteStatus::AlreadyApplied,
            ContentUploadRecordTransition::Fenced => StoreWriteStatus::Fenced,
        }
    }

    fn entry_mut<'a>(
        state: &'a mut ContentStorageState,
        key: &ContentCacheKey,
    ) -> StoreResult<&'a mut ContentStorageEntry> {
        state.entries.get_mut(key).ok_or_else(|| {
            Self::store_error(
                CloudFilesStoreErrorKind::NotFound,
                "content storage entry was not found",
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticPhysicalContent {
    provider_cache_present: bool,
    platform_materialized: bool,
    platform_invalidation_count: usize,
}

impl SyntheticPhysicalContent {
    pub const fn new(provider_cache_present: bool, platform_materialized: bool) -> Self {
        Self {
            provider_cache_present,
            platform_materialized,
            platform_invalidation_count: 0,
        }
    }

    pub const fn provider_cache_present(&self) -> bool {
        self.provider_cache_present
    }

    pub const fn platform_materialized(&self) -> bool {
        self.platform_materialized
    }

    pub const fn platform_invalidation_count(&self) -> usize {
        self.platform_invalidation_count
    }

    pub fn remove_provider_cache(&mut self) {
        self.provider_cache_present = false;
    }

    pub fn evict_platform_materialization(&mut self) {
        self.platform_materialized = false;
    }

    pub fn invalidate_platform_content(&mut self) {
        self.platform_invalidation_count = self.platform_invalidation_count.saturating_add(1);
    }
}

mod cache_write;
mod storage;
mod upload;
