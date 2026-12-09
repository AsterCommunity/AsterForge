//! Product-neutral contracts for native cloud-files integrations.
//!
//! This crate defines the operating-system-independent value model shared by Windows Cloud Files,
//! Apple File Provider, and Linux FUSE adapters. Product crates provide authentication, remote API
//! DTO mapping, permissions, root/account policy, and user-visible conflict behavior.
//!
//! The current Phase 1 surface includes scoped identities, opaque revisions and cursors,
//! capability negotiation, read-only backend ports, durable checkpoint/mutation store contracts,
//! runtime-neutral hydration work sharing with waiter-scoped cancellation, and revision-bound
//! content-storage ownership with guarded eviction, recoverable provider-cache writes, immutable
//! local generations, resumable upload recovery, a runtime-neutral upload runner, and a generic
//! durable mutation runner with remote-outcome reconciliation. Native platform validation has
//! started in the sibling platform crates while these product-neutral contracts remain
//! platform-independent.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

pub mod backend;
pub mod backend_error;
pub mod cache_write;
pub mod capabilities;
pub mod change;
pub mod content_storage;
pub mod cursor;
pub mod error;
pub mod hydration;
pub mod identity;
pub mod item;
pub mod local_content;
pub mod mutation;
pub mod read_ahead;
pub mod revision;
pub mod store;
pub mod upload;

pub use backend::{
    ByteRange, CloudContentBackend, CloudFilesBackend, CloudMetadataBackend, ContentReadRange,
    ContentReadRequest, ContentReadResponse,
};
pub use backend_error::{BackendResult, CloudBackendError, CloudBackendErrorKind, RetryAdvice};
pub use cache_write::{
    ContentCacheWriteExtent, ContentCacheWriteIntent, ContentCacheWriteOperationId,
    ContentCacheWriteRecord, ContentCacheWriteRecordTransition, ContentCacheWriteState,
};
pub use capabilities::{
    Alignment, AnchoredChangeCapabilities, CancellationLevel, ChangeCapabilities,
    CloudFilesCapabilities, CloudFilesLimits, ContentStorageModes, EnumerationCapabilities,
    EvictionCapabilities, HydrationCapabilities, IdentityCapabilities, MaterializationCapabilities,
    MutationCapabilities, NamingCapabilities, RangeHydrationCapabilities, RevisionCapabilities,
};
pub use change::{ChangeBatch, ChangePage, ChangeResetReason, CloudChange};
pub use content_storage::{
    ContentCacheKey, ContentEvictionBegin, ContentEvictionBlocker, ContentEvictionDecision,
    ContentEvictionIntent, ContentEvictionOperationId, ContentEvictionPhysicalEffect,
    ContentEvictionPlan, ContentEvictionRecord, ContentEvictionRecordTransition,
    ContentEvictionState, ContentEvictionTarget, ContentLeaseCounts, ContentLeaseId,
    ContentLeaseKind, ContentRangeSet, ContentStorageEntry, ContentStorageMode,
    DirtyContentTransition, PlatformMaterializationState,
};
pub use cursor::{ChangeCursor, DirectoryCookie, PageCursor};
pub use error::{CloudFilesCoreError, Result};
pub use hydration::{
    HydrationCancellationHandle, HydrationCancellationOutcome, HydrationCoordinator,
    HydrationError, HydrationLimits, HydrationRequest, HydrationResult, HydrationWaiter,
};
pub use identity::{CloudItemId, CloudItemKey, CloudNamespaceId, CloudRootId, CloudScope};
pub use item::{CloudContentMetadata, CloudItem, CloudItemKind, CloudItemPage};
pub use local_content::{LocalContentGeneration, LocalContentReference, LocalContentSnapshot};
pub use mutation::{
    CloudMutationBackend, DesiredMutation, MutationIntent, MutationOrigin, MutationPreconditions,
    MutationRecord, MutationRecordTransition, MutationRemoteOutcome, MutationRetryMetadata,
    MutationRunError, MutationRunOutcome, MutationRunResult, MutationRunner, MutationState,
    OperationId, PlatformRequestCorrelation, RemoteIdempotencyKey, RemoteReconciliationKey,
    SessionGeneration, SessionState,
};
pub use read_ahead::{
    ContentReadError, ContentReadResult, ContentReader, MAX_READ_AHEAD_CHUNK_BYTES,
    MAX_READ_AHEAD_CHUNKS, ReadAhead, ReadAheadPolicy, ReadAheadSpawner,
};
pub use revision::{ContentDigest, ContentDigestAlgorithm, ContentRevision, MetadataRevision};
pub use store::{
    ChangeBatchId, ChangeCheckpointStore, ChangeCursorCheckpoint, CloudFilesStoreError,
    CloudFilesStoreErrorKind, ContentCacheWriteStore, ContentStorageStore, ContentUploadStore,
    MutationJournalStore, PersistedChangeBatch, PersistedChangeBatchState, RecoveryPage,
    StoreResult, StoreWriteStatus,
};
pub use upload::{
    CloudContentUploadBackend, ContentUploadChunk, ContentUploadChunkAck, ContentUploadIntent,
    ContentUploadRecord, ContentUploadRecordTransition, ContentUploadRunError,
    ContentUploadRunOutcome, ContentUploadRunResult, ContentUploadRunner, ContentUploadSession,
    ContentUploadSessionId, ContentUploadState, LocalContentSnapshotReader,
};
