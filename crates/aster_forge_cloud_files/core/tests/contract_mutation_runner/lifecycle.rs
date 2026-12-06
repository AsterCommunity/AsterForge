//! Submitting, resuming and reconciling mutations, and recovery after lost returns.

use super::*;

#[tokio::test]
async fn submit_drives_a_durable_create_through_product_reconciliation() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = create_intent(&fixture, "create-complete");
    let operation_id = intent.operation_id().clone();
    let item = created_file(&fixture, "created-item");
    let backend = ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed {
        item: Some(item.clone()),
    });

    assert_eq!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await
            .expect("create runner should complete"),
        MutationRunOutcome::Completed
    );
    let record = store
        .load_mutation(&operation_id)
        .await
        .expect("mutation load should succeed")
        .expect("mutation should be durable");
    assert_eq!(record.state(), MutationState::Completed);
    assert_eq!(
        record.remote_outcome(),
        Some(&MutationRemoteOutcome::Committed { item: Some(item) })
    );
    assert_eq!(backend.calls(), (1, 0));
}

#[tokio::test]
async fn resume_advances_an_existing_intent_without_reinserting_it() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "resume-existing");
    let operation_id = intent.operation_id().clone();
    store
        .persist_mutation_intent(intent)
        .await
        .expect("intent should persist");
    let backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed { item: None });

    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("existing mutation should complete"),
        MutationRunOutcome::Completed
    );
    assert_eq!(backend.calls(), (1, 0));
}

#[tokio::test]
async fn known_remote_outcomes_all_reach_completion() {
    let fixture = SyntheticBackend::full();
    for (suffix, outcome) in [
        (
            "committed",
            MutationRemoteOutcome::Committed {
                item: Some(created_file(&fixture, "known-committed")),
            },
        ),
        (
            "already",
            MutationRemoteOutcome::AlreadyCommitted {
                item: Some(created_file(&fixture, "known-already")),
            },
        ),
        (
            "precondition",
            MutationRemoteOutcome::PreconditionFailed {
                metadata_revision: Some(metadata_revision("current-metadata")),
                content_revision: None,
            },
        ),
    ] {
        let store = MemoryCloudFilesStore::default();
        activate(&store, &fixture, 1).await;
        let backend = ScriptedMutationBackend::fixed_apply(outcome.clone());
        assert_eq!(
            MutationRunner
                .submit(
                    create_intent(&fixture, &format!("known-{suffix}")),
                    generation(1),
                    &store,
                    &backend,
                )
                .await
                .expect("known outcome should complete"),
            MutationRunOutcome::Completed
        );
    }
}

#[tokio::test]
async fn unknown_outcome_waits_for_status_reconciliation_without_busy_looping() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = create_intent(&fixture, "unknown-create");
    let operation_id = intent.operation_id().clone();
    let backend = ScriptedMutationBackend::new(
        [BackendStep::outcome(
            MutationRemoteOutcome::RemoteOutcomeUnknown,
        )],
        [
            BackendStep::outcome(MutationRemoteOutcome::RemoteOutcomeUnknown),
            BackendStep::outcome(MutationRemoteOutcome::AlreadyCommitted {
                item: Some(created_file(&fixture, "unknown-created-item")),
            }),
        ],
    );

    assert_eq!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await
            .expect("unknown application should remain pending"),
        MutationRunOutcome::RemoteOutcomePending
    );
    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("still-unknown reconciliation should remain pending"),
        MutationRunOutcome::RemoteOutcomePending
    );
    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("known reconciliation should complete"),
        MutationRunOutcome::Completed
    );
    assert_eq!(backend.calls(), (1, 2));
}

#[tokio::test]
async fn backend_failures_leave_the_last_durable_retry_point() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "apply-failure");
    let operation_id = intent.operation_id().clone();
    let backend = ScriptedMutationBackend::new(
        [BackendStep::Error(
            CloudBackendErrorKind::TemporarilyUnavailable,
        )],
        [],
    );
    assert!(matches!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await,
        Err(MutationRunError::Backend(_))
    ));
    assert_eq!(
        store
            .load_mutation(&operation_id)
            .await
            .expect("mutation load should succeed")
            .expect("mutation should exist")
            .state(),
        MutationState::RemoteApplying
    );

    let reconcile_store = MemoryCloudFilesStore::default();
    activate(&reconcile_store, &fixture, 1).await;
    let reconcile_intent = delete_intent(&fixture, "reconcile-failure");
    let reconcile_operation = reconcile_intent.operation_id().clone();
    let reconcile_backend = ScriptedMutationBackend::new(
        [BackendStep::outcome(
            MutationRemoteOutcome::RemoteOutcomeUnknown,
        )],
        [BackendStep::Error(
            CloudBackendErrorKind::TemporarilyUnavailable,
        )],
    );
    assert_eq!(
        MutationRunner
            .submit(
                reconcile_intent,
                generation(1),
                &reconcile_store,
                &reconcile_backend,
            )
            .await
            .expect("unknown apply should become pending"),
        MutationRunOutcome::RemoteOutcomePending
    );
    assert!(matches!(
        MutationRunner
            .resume(
                &reconcile_operation,
                generation(1),
                &reconcile_store,
                &reconcile_backend,
            )
            .await,
        Err(MutationRunError::Backend(_))
    ));
    assert_eq!(
        reconcile_store
            .load_mutation(&reconcile_operation)
            .await
            .expect("mutation load should succeed")
            .expect("mutation should exist")
            .state(),
        MutationState::RemoteOutcomeUnknown
    );
}

#[tokio::test]
async fn retry_after_a_lost_remote_return_uses_the_same_durable_intent() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "lost-remote-return");
    let operation_id = intent.operation_id().clone();
    let backend = ScriptedMutationBackend::new(
        [
            BackendStep::Error(CloudBackendErrorKind::TemporarilyUnavailable),
            BackendStep::outcome(MutationRemoteOutcome::AlreadyCommitted { item: None }),
        ],
        [],
    );

    assert!(matches!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await,
        Err(MutationRunError::Backend(_))
    ));
    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("idempotent replay should complete"),
        MutationRunOutcome::Completed
    );
    assert_eq!(backend.calls(), (2, 0));
}

#[tokio::test]
async fn every_store_transition_recovers_after_a_lost_persist_return() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "lost-store-returns");
    let operation_id = intent.operation_id().clone();
    let backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed { item: None });

    store
        .failures()
        .arm(FailurePoint::AfterMutationIntentPersistBeforeReturn);
    assert!(matches!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await,
        Err(MutationRunError::Store(_))
    ));
    assert_eq!(
        store
            .load_mutation(&operation_id)
            .await
            .expect("mutation load should succeed")
            .expect("intent should be durable")
            .state(),
        MutationState::IntentPersisted
    );

    for (failure, expected_state) in [
        (
            FailurePoint::AfterRemoteApplyPersistBeforeReturn,
            MutationState::RemoteApplying,
        ),
        (
            FailurePoint::AfterRemoteOutcomePersistBeforeReturn,
            MutationState::RemoteOutcomeKnown,
        ),
        (
            FailurePoint::AfterPlatformReconciledPersistBeforeReturn,
            MutationState::PlatformReconciled,
        ),
        (
            FailurePoint::AfterMutationCompletionPersistBeforeReturn,
            MutationState::Completed,
        ),
    ] {
        store.failures().arm(failure);
        assert!(matches!(
            MutationRunner
                .resume(&operation_id, generation(1), &store, &backend)
                .await,
            Err(MutationRunError::Store(_))
        ));
        assert_eq!(
            store
                .load_mutation(&operation_id)
                .await
                .expect("mutation load should succeed")
                .expect("mutation should remain durable")
                .state(),
            expected_state
        );
    }

    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("completed replay should succeed"),
        MutationRunOutcome::Completed
    );
    assert_eq!(backend.calls(), (1, 0));
}

#[tokio::test]
async fn stalled_store_transition_is_a_contract_failure() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    store.stall_next_remote_apply();
    let intent = delete_intent(&fixture, "stalled-transition");
    let operation_id = intent.operation_id().clone();
    let backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed { item: None });

    assert!(matches!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await,
        Err(MutationRunError::Contract(
            CloudFilesCoreError::InvalidMutationTransition { .. }
        ))
    ));
    assert_eq!(
        store
            .load_mutation(&operation_id)
            .await
            .expect("mutation load should succeed")
            .expect("mutation should exist")
            .state(),
        MutationState::IntentPersisted
    );
    assert_eq!(backend.calls(), (0, 0));
}
