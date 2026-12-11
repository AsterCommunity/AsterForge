//! Runtime-neutral driver that advances durable mutation records.

use super::{
    CloudMutationBackend, DesiredMutation, MutationIntent, MutationRecord, MutationRemoteOutcome,
    MutationState, OperationId, SessionGeneration,
};
use crate::{
    CloudBackendError, CloudFilesCoreError, CloudFilesStoreError, CloudItem, CloudItemKey,
    CloudItemKind, MutationJournalStore, Result, StoreWriteStatus,
};

/// Result returned by one mutation-runner invocation.
pub type MutationRunResult<T> = std::result::Result<T, MutationRunError>;

/// Product-neutral failure while driving one durable mutation record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MutationRunError {
    /// The product-owned remote mutation adapter failed.
    #[error(transparent)]
    Backend(#[from] CloudBackendError),
    /// The durable mutation journal failed.
    #[error(transparent)]
    Store(#[from] CloudFilesStoreError),
    /// A backend outcome or durable record violated the mutation contract.
    #[error(transparent)]
    Contract(#[from] CloudFilesCoreError),
    /// The requested operation has no durable mutation record.
    #[error("mutation record was not found")]
    RecordNotFound,
}

/// Stable outcome of one mutation-runner invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MutationRunOutcome {
    /// Remote outcome, product/platform reconciliation, and completion are durable.
    Completed,
    /// Remote application may have committed, but reconciliation still has no known outcome.
    RemoteOutcomePending,
    /// A newer active platform session fenced this executor before its next durable transition.
    Fenced,
}

/// Runtime-neutral driver for one durable product-neutral mutation.
///
/// The runner does not allocate identities, spawn tasks, sleep, select retry delays, call native
/// platform APIs, or own product transport. One invocation advances a durable record until it
/// completes, reaches an unknown remote outcome, is fenced, or returns the first backend, store,
/// or contract failure.
#[derive(Debug, Clone, Copy, Default)]
pub struct MutationRunner;

impl MutationRunner {
    /// Persists a caller-owned intent, then advances its durable record.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn submit(
        &self,
        intent: MutationIntent,
        execution_generation: SessionGeneration,
        store: &dyn MutationJournalStore,
        backend: &dyn CloudMutationBackend,
    ) -> MutationRunResult<MutationRunOutcome> {
        if intent.session_generation() != execution_generation {
            return Err(CloudFilesCoreError::invalid_mutation_intent(
                "submitted mutation generation must match the executor generation",
            )
            .into());
        }
        let operation_id = intent.operation_id().clone();
        if store.persist_mutation_intent(intent).await? == StoreWriteStatus::Fenced {
            return Ok(MutationRunOutcome::Fenced);
        }
        self.resume(&operation_id, execution_generation, store, backend)
            .await
    }

    /// Advances one already-persisted mutation using the active executor generation.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn resume(
        &self,
        operation_id: &OperationId,
        execution_generation: SessionGeneration,
        store: &dyn MutationJournalStore,
        backend: &dyn CloudMutationBackend,
    ) -> MutationRunResult<MutationRunOutcome> {
        loop {
            let record = store
                .load_mutation(operation_id)
                .await?
                .ok_or(MutationRunError::RecordNotFound)?;
            match record.state() {
                MutationState::IntentPersisted => {
                    let status = store
                        .begin_remote_apply(operation_id, execution_generation)
                        .await?;
                    if observe_transition(status, &record, operation_id, store, Stall::Refused)
                        .await?
                        .is_none()
                    {
                        return Ok(MutationRunOutcome::Fenced);
                    }
                }
                MutationState::RemoteApplying => {
                    let outcome = backend.apply_mutation(record.intent()).await?;
                    validate_remote_outcome(record.intent(), &outcome)?;
                    let pending = matches!(outcome, MutationRemoteOutcome::RemoteOutcomeUnknown);
                    let status = store
                        .record_remote_outcome(operation_id, execution_generation, outcome)
                        .await?;
                    let Some(current) =
                        observe_transition(status, &record, operation_id, store, Stall::Refused)
                            .await?
                    else {
                        return Ok(MutationRunOutcome::Fenced);
                    };
                    if pending && current.state() == MutationState::RemoteOutcomeUnknown {
                        return Ok(MutationRunOutcome::RemoteOutcomePending);
                    }
                }
                MutationState::RemoteOutcomeUnknown => {
                    let outcome = backend.reconcile_mutation(record.intent()).await?;
                    validate_remote_outcome(record.intent(), &outcome)?;
                    let pending = matches!(outcome, MutationRemoteOutcome::RemoteOutcomeUnknown);
                    let status = store
                        .record_remote_outcome(operation_id, execution_generation, outcome)
                        .await?;
                    let stall = if pending {
                        Stall::Expected
                    } else {
                        Stall::Refused
                    };
                    let Some(current) =
                        observe_transition(status, &record, operation_id, store, stall).await?
                    else {
                        return Ok(MutationRunOutcome::Fenced);
                    };
                    if pending && current.state() == MutationState::RemoteOutcomeUnknown {
                        return Ok(MutationRunOutcome::RemoteOutcomePending);
                    }
                }
                MutationState::RemoteOutcomeKnown => {
                    validate_recorded_outcome(&record)?;
                    let status = store
                        .mark_platform_reconciled(operation_id, execution_generation)
                        .await?;
                    if observe_transition(status, &record, operation_id, store, Stall::Refused)
                        .await?
                        .is_none()
                    {
                        return Ok(MutationRunOutcome::Fenced);
                    }
                }
                MutationState::PlatformReconciled => {
                    validate_recorded_outcome(&record)?;
                    let status = store
                        .complete_mutation(operation_id, execution_generation)
                        .await?;
                    if observe_transition(status, &record, operation_id, store, Stall::Refused)
                        .await?
                        .is_none()
                    {
                        return Ok(MutationRunOutcome::Fenced);
                    }
                }
                MutationState::Completed => {
                    validate_recorded_outcome(&record)?;
                    return Ok(MutationRunOutcome::Completed);
                }
            }
        }
    }
}

fn validate_recorded_outcome(record: &MutationRecord) -> Result<()> {
    let outcome = record.remote_outcome().ok_or_else(|| {
        CloudFilesCoreError::invalid_mutation_transition(
            "known, reconciled, or completed mutation omitted its remote outcome",
        )
    })?;
    if matches!(outcome, MutationRemoteOutcome::RemoteOutcomeUnknown) {
        return Err(CloudFilesCoreError::invalid_mutation_transition(
            "known, reconciled, or completed mutation retained an unknown remote outcome",
        ));
    }
    validate_remote_outcome(record.intent(), outcome)
}

fn validate_remote_outcome(intent: &MutationIntent, outcome: &MutationRemoteOutcome) -> Result<()> {
    let item = match outcome {
        MutationRemoteOutcome::Committed { item }
        | MutationRemoteOutcome::AlreadyCommitted { item } => item.as_ref(),
        MutationRemoteOutcome::PreconditionFailed { .. }
        | MutationRemoteOutcome::RemoteOutcomeUnknown => return Ok(()),
    };

    match intent.desired() {
        DesiredMutation::Create {
            scope,
            parent_id,
            name,
            kind,
        } => {
            let item = item.ok_or_else(|| {
                CloudFilesCoreError::invalid_mutation_transition(
                    "committed create outcome requires current item metadata",
                )
            })?;
            if item.key().scope() != scope {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed create outcome belongs to another scope",
                ));
            }
            if item.parent_id() != Some(parent_id) {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed create outcome has another parent",
                ));
            }
            if item.name() != name {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed create outcome has another name",
                ));
            }
            if item.kind() != *kind {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed create outcome has another item kind",
                ));
            }
        }
        DesiredMutation::ModifyContent { key } => {
            let item = required_existing_item(
                item,
                key,
                "committed content mutation outcome requires current item metadata",
                "committed content mutation outcome belongs to another item",
            )?;
            if item.kind() != CloudItemKind::File {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed content mutation outcome must describe a file",
                ));
            }
        }
        DesiredMutation::ModifyMetadata {
            key,
            parent_id,
            name,
        } => {
            let item = required_existing_item(
                item,
                key,
                "committed metadata mutation outcome requires current item metadata",
                "committed metadata mutation outcome belongs to another item",
            )?;
            if parent_id
                .as_ref()
                .is_some_and(|parent_id| item.parent_id() != Some(parent_id))
            {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed metadata mutation outcome did not apply the requested parent",
                ));
            }
            if name
                .as_ref()
                .is_some_and(|name| item.name() != name.as_str())
            {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed metadata mutation outcome did not apply the requested name",
                ));
            }
        }
        DesiredMutation::Delete { key } => {
            if let Some(item) = item
                && item.key() != key
            {
                return Err(CloudFilesCoreError::invalid_mutation_transition(
                    "committed delete outcome belongs to another item",
                ));
            }
        }
    }
    Ok(())
}

fn required_existing_item<'a>(
    item: Option<&'a CloudItem>,
    key: &CloudItemKey,
    missing_reason: &'static str,
    mismatch_reason: &'static str,
) -> Result<&'a CloudItem> {
    let item =
        item.ok_or_else(|| CloudFilesCoreError::invalid_mutation_transition(missing_reason))?;
    if item.key() != key {
        return Err(CloudFilesCoreError::invalid_mutation_transition(
            mismatch_reason,
        ));
    }
    Ok(item)
}

/// What an unchanged record still awaiting its remote outcome means when the store reports the
/// write already applied: expected after a reconcile that again found the outcome unknown, a broken
/// transition otherwise.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stall {
    Expected,
    Refused,
}

async fn observe_transition(
    status: StoreWriteStatus,
    previous: &MutationRecord,
    operation_id: &OperationId,
    store: &dyn MutationJournalStore,
    stall: Stall,
) -> MutationRunResult<Option<MutationRecord>> {
    let current = store
        .load_mutation(operation_id)
        .await?
        .ok_or(MutationRunError::RecordNotFound)?;
    if &current != previous {
        return Ok(Some(current));
    }
    if status == StoreWriteStatus::Fenced {
        return Ok(None);
    }
    if stall == Stall::Expected
        && status == StoreWriteStatus::AlreadyApplied
        && current.state() == MutationState::RemoteOutcomeUnknown
    {
        return Ok(Some(current));
    }
    Err(CloudFilesCoreError::invalid_mutation_transition(
        "mutation store reported a transition without durable progress",
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CloudItemId, CloudNamespaceId, CloudRootId, CloudScope, MutationOrigin,
        MutationPreconditions, RemoteIdempotencyKey,
    };

    fn intent() -> MutationIntent {
        let scope = CloudScope::new(
            CloudNamespaceId::new("namespace").expect("namespace fixture should be valid"),
            CloudRootId::new("root").expect("root fixture should be valid"),
        );
        let key = CloudItemKey::new(
            scope,
            CloudItemId::new("item").expect("item fixture should be valid"),
        );
        MutationIntent::new(
            OperationId::new("operation").expect("operation fixture should be valid"),
            RemoteIdempotencyKey::new("idempotency").expect("idempotency fixture should be valid"),
            MutationOrigin::PlatformCommand,
            SessionGeneration::new(1).expect("generation fixture should be valid"),
            DesiredMutation::delete(key),
            MutationPreconditions::default(),
        )
    }

    #[test]
    fn corrupted_known_record_requires_a_non_unknown_remote_outcome() {
        let mut record = MutationRecord::persist(intent()).expect("intent should persist");
        record.state = MutationState::RemoteOutcomeKnown;
        assert_eq!(
            validate_recorded_outcome(&record),
            Err(CloudFilesCoreError::InvalidMutationTransition {
                reason: "known, reconciled, or completed mutation omitted its remote outcome",
            })
        );

        record.remote_outcome = Some(MutationRemoteOutcome::RemoteOutcomeUnknown);
        assert_eq!(
            validate_recorded_outcome(&record),
            Err(CloudFilesCoreError::InvalidMutationTransition {
                reason: "known, reconciled, or completed mutation retained an unknown remote outcome",
            })
        );
    }
}
