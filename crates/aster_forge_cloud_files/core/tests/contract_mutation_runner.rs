//! Mutation runner generation, idempotency, and metadata revision boundary contracts.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::map_err_ignore,
    reason = "test code: a panic fails the test"
)]

mod support;

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use aster_forge_cloud_files_core::{
    BackendResult, CloudBackendError, CloudBackendErrorKind, CloudContentMetadata,
    CloudFilesCoreError, CloudItem, CloudItemId, CloudItemKey, CloudItemKind, CloudMutationBackend,
    CloudNamespaceId, CloudRootId, CloudScope, ContentRevision, DesiredMutation,
    LocalContentGeneration, LocalContentReference, LocalContentSnapshot, MetadataRevision,
    MutationIntent, MutationJournalStore, MutationOrigin, MutationPreconditions,
    MutationRemoteOutcome, MutationRunError, MutationRunOutcome, MutationRunner, MutationState,
    OperationId, RemoteIdempotencyKey, SessionGeneration,
};
use async_trait::async_trait;
use futures::channel::oneshot;

use support::{SyntheticBackend, failure_injection::FailurePoint, store::MemoryCloudFilesStore};

fn generation(value: u64) -> SessionGeneration {
    SessionGeneration::new(value).expect("session generation fixture should be valid")
}

fn operation(value: &str) -> OperationId {
    OperationId::new(value).expect("operation fixture should be valid")
}

fn idempotency(value: &str) -> RemoteIdempotencyKey {
    RemoteIdempotencyKey::new(value).expect("idempotency fixture should be valid")
}

fn metadata_revision(value: &str) -> MetadataRevision {
    MetadataRevision::from_slice(value.as_bytes())
        .expect("metadata revision fixture should be valid")
}

fn content_metadata(value: &str, size: u64) -> CloudContentMetadata {
    CloudContentMetadata::new(
        ContentRevision::from_slice(value.as_bytes())
            .expect("content revision fixture should be valid"),
        None,
        size,
    )
}

fn create_intent(fixture: &SyntheticBackend, operation_value: &str) -> MutationIntent {
    MutationIntent::new(
        operation(operation_value),
        idempotency(&format!("{operation_value}-idempotency")),
        MutationOrigin::PlatformCommand,
        generation(1),
        DesiredMutation::create(
            fixture.scope().clone(),
            fixture.root_key().item_id().clone(),
            "created.txt",
            CloudItemKind::File,
        )
        .expect("create mutation fixture should be valid"),
        MutationPreconditions::default(),
    )
}

fn created_file(fixture: &SyntheticBackend, item_id: &str) -> CloudItem {
    CloudItem::file(
        CloudItemKey::new(
            fixture.scope().clone(),
            CloudItemId::new(item_id).expect("item id fixture should be valid"),
        ),
        fixture.root_key().item_id().clone(),
        "created.txt",
        metadata_revision("created-m1"),
        content_metadata("created-c1", 0),
    )
    .expect("created file fixture should be valid")
}

fn delete_intent(fixture: &SyntheticBackend, operation_value: &str) -> MutationIntent {
    MutationIntent::new(
        operation(operation_value),
        idempotency(&format!("{operation_value}-idempotency")),
        MutationOrigin::PlatformCommand,
        generation(1),
        DesiredMutation::delete(fixture.deleted_file().key().clone()),
        MutationPreconditions::default(),
    )
}

fn content_intent(fixture: &SyntheticBackend, operation_value: &str) -> MutationIntent {
    let key = fixture.moved_file().key().clone();
    MutationIntent::new(
        operation(operation_value),
        idempotency(&format!("{operation_value}-idempotency")),
        MutationOrigin::PlatformObserved,
        generation(1),
        DesiredMutation::modify_content(key.clone()),
        MutationPreconditions::default(),
    )
    .with_local_content(LocalContentSnapshot::new(
        key,
        LocalContentGeneration::new(1).expect("local generation fixture should be valid"),
        LocalContentReference::new(format!("{operation_value}-snapshot"))
            .expect("local snapshot reference should be valid"),
        17,
        None,
    ))
}

fn metadata_intent(fixture: &SyntheticBackend, operation_value: &str) -> MutationIntent {
    MutationIntent::new(
        operation(operation_value),
        idempotency(&format!("{operation_value}-idempotency")),
        MutationOrigin::PlatformPreflight,
        generation(1),
        DesiredMutation::modify_metadata(
            fixture.moved_file_before().key().clone(),
            fixture.moved_file().parent_id().cloned(),
            Some(fixture.moved_file().name().to_owned()),
        )
        .expect("metadata mutation fixture should be valid"),
        MutationPreconditions::default(),
    )
}

async fn activate(store: &MemoryCloudFilesStore, fixture: &SyntheticBackend, value: u64) {
    store
        .activate_session(fixture.scope(), generation(value))
        .await
        .expect("session activation should succeed");
}

#[derive(Debug, Clone)]
enum BackendStep {
    Outcome(Box<MutationRemoteOutcome>),
    Error(CloudBackendErrorKind),
}

impl BackendStep {
    fn outcome(outcome: MutationRemoteOutcome) -> Self {
        Self::Outcome(Box::new(outcome))
    }

    fn execute(self) -> BackendResult<MutationRemoteOutcome> {
        match self {
            Self::Outcome(outcome) => Ok(*outcome),
            Self::Error(kind) => Err(CloudBackendError::retryable(kind)),
        }
    }
}

#[derive(Debug, Default)]
struct ScriptedBackendState {
    apply: VecDeque<BackendStep>,
    reconcile: VecDeque<BackendStep>,
    apply_fallback: Option<BackendStep>,
    reconcile_fallback: Option<BackendStep>,
    apply_calls: usize,
    reconcile_calls: usize,
}

#[derive(Debug, Default)]
struct ScriptedMutationBackend {
    state: Mutex<ScriptedBackendState>,
}

impl ScriptedMutationBackend {
    fn new(
        apply: impl IntoIterator<Item = BackendStep>,
        reconcile: impl IntoIterator<Item = BackendStep>,
    ) -> Self {
        Self {
            state: Mutex::new(ScriptedBackendState {
                apply: apply.into_iter().collect(),
                reconcile: reconcile.into_iter().collect(),
                ..ScriptedBackendState::default()
            }),
        }
    }

    fn fixed_apply(outcome: MutationRemoteOutcome) -> Self {
        let backend = Self::default();
        backend
            .state
            .lock()
            .expect("scripted backend mutex should not be poisoned")
            .apply_fallback = Some(BackendStep::outcome(outcome));
        backend
    }

    fn calls(&self) -> (usize, usize) {
        let state = self
            .state
            .lock()
            .expect("scripted backend mutex should not be poisoned");
        (state.apply_calls, state.reconcile_calls)
    }

    fn next_step(
        queue: &mut VecDeque<BackendStep>,
        fallback: Option<&BackendStep>,
    ) -> BackendResult<MutationRemoteOutcome> {
        queue
            .pop_front()
            .or_else(|| fallback.cloned())
            .unwrap_or(BackendStep::Error(CloudBackendErrorKind::Internal))
            .execute()
    }
}

#[async_trait]
impl CloudMutationBackend for ScriptedMutationBackend {
    async fn apply_mutation(
        &self,
        _intent: &MutationIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        let mut state = self
            .state
            .lock()
            .expect("scripted backend mutex should not be poisoned");
        state.apply_calls += 1;
        let fallback = state.apply_fallback.clone();
        Self::next_step(&mut state.apply, fallback.as_ref())
    }

    async fn reconcile_mutation(
        &self,
        _intent: &MutationIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        let mut state = self
            .state
            .lock()
            .expect("scripted backend mutex should not be poisoned");
        state.reconcile_calls += 1;
        let fallback = state.reconcile_fallback.clone();
        Self::next_step(&mut state.reconcile, fallback.as_ref())
    }
}

#[derive(Debug)]
struct ConcurrentMutationBackend {
    calls: AtomicUsize,
    release_first: Mutex<Option<oneshot::Sender<()>>>,
    item: CloudItem,
}

impl ConcurrentMutationBackend {
    fn new(item: CloudItem) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            release_first: Mutex::new(None),
            item,
        }
    }
}

#[async_trait]
impl CloudMutationBackend for ConcurrentMutationBackend {
    async fn apply_mutation(
        &self,
        _intent: &MutationIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            let (release, wait) = oneshot::channel();
            *self
                .release_first
                .lock()
                .expect("concurrent backend mutex should not be poisoned") = Some(release);
            wait.await
                .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::Internal))?;
        } else {
            self.release_first
                .lock()
                .expect("concurrent backend mutex should not be poisoned")
                .take()
                .ok_or_else(|| CloudBackendError::new(CloudBackendErrorKind::Internal))?
                .send(())
                .map_err(|()| CloudBackendError::new(CloudBackendErrorKind::Internal))?;
        }
        if call == 0 {
            Ok(MutationRemoteOutcome::Committed {
                item: Some(self.item.clone()),
            })
        } else {
            Ok(MutationRemoteOutcome::AlreadyCommitted {
                item: Some(self.item.clone()),
            })
        }
    }

    async fn reconcile_mutation(
        &self,
        _intent: &MutationIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        Err(CloudBackendError::new(CloudBackendErrorKind::Internal))
    }
}

#[derive(Debug)]
struct GenerationTakeoverBackend<'a> {
    store: &'a MemoryCloudFilesStore,
    scope: CloudScope,
    calls: AtomicUsize,
}

#[async_trait]
impl CloudMutationBackend for GenerationTakeoverBackend<'_> {
    async fn apply_mutation(
        &self,
        _intent: &MutationIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            self.store
                .activate_session(&self.scope, generation(2))
                .await
                .map_err(|_| CloudBackendError::new(CloudBackendErrorKind::Internal))?;
            Ok(MutationRemoteOutcome::Committed { item: None })
        } else {
            Ok(MutationRemoteOutcome::AlreadyCommitted { item: None })
        }
    }

    async fn reconcile_mutation(
        &self,
        _intent: &MutationIntent,
    ) -> BackendResult<MutationRemoteOutcome> {
        Err(CloudBackendError::new(CloudBackendErrorKind::Internal))
    }
}

#[path = "contract_mutation_runner/fencing.rs"]
mod fencing;
#[path = "contract_mutation_runner/lifecycle.rs"]
mod lifecycle;
#[path = "contract_mutation_runner/outcomes.rs"]
mod outcomes;
