//! Generation fencing, takeovers and concurrent runners.

use super::*;

#[tokio::test]
async fn newer_generation_fences_the_old_runner_and_resumes_the_same_intent() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "generation-takeover");
    let operation_id = intent.operation_id().clone();
    store
        .persist_mutation_intent(intent)
        .await
        .expect("old intent should persist");
    activate(&store, &fixture, 2).await;
    let backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed { item: None });

    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("old runner should be fenced"),
        MutationRunOutcome::Fenced
    );
    assert_eq!(backend.calls(), (0, 0));
    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(2), &store, &backend)
            .await
            .expect("new runner should resume the old intent"),
        MutationRunOutcome::Completed
    );
}

#[tokio::test]
async fn submit_reports_fenced_when_the_intent_generation_is_no_longer_active() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 2).await;
    let backend = ScriptedMutationBackend::default();

    assert_eq!(
        MutationRunner
            .submit(
                delete_intent(&fixture, "stale-submit"),
                generation(1),
                &store,
                &backend,
            )
            .await
            .expect("stale submit should be classified"),
        MutationRunOutcome::Fenced
    );
    assert_eq!(backend.calls(), (0, 0));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the contract compares fencing at each durable mutation recovery transition"
)]
async fn newer_generation_fences_unknown_known_and_platform_reconciled_transitions() {
    let fixture = SyntheticBackend::full();

    let unknown_store = MemoryCloudFilesStore::default();
    activate(&unknown_store, &fixture, 1).await;
    let unknown_intent = delete_intent(&fixture, "fence-unknown");
    let unknown_operation = unknown_intent.operation_id().clone();
    unknown_store
        .persist_mutation_intent(unknown_intent)
        .await
        .expect("unknown intent should persist");
    unknown_store
        .begin_remote_apply(&unknown_operation, generation(1))
        .await
        .expect("remote apply should begin");
    unknown_store
        .record_remote_outcome(
            &unknown_operation,
            generation(1),
            MutationRemoteOutcome::RemoteOutcomeUnknown,
        )
        .await
        .expect("unknown outcome should persist");
    activate(&unknown_store, &fixture, 2).await;
    let unknown_backend = ScriptedMutationBackend::new(
        [],
        [BackendStep::outcome(
            MutationRemoteOutcome::AlreadyCommitted { item: None },
        )],
    );
    assert_eq!(
        MutationRunner
            .resume(
                &unknown_operation,
                generation(1),
                &unknown_store,
                &unknown_backend,
            )
            .await
            .expect("unknown transition should be fenced"),
        MutationRunOutcome::Fenced
    );

    let known_store = MemoryCloudFilesStore::default();
    activate(&known_store, &fixture, 1).await;
    let known_intent = delete_intent(&fixture, "fence-known");
    let known_operation = known_intent.operation_id().clone();
    known_store
        .persist_mutation_intent(known_intent)
        .await
        .expect("known intent should persist");
    known_store
        .begin_remote_apply(&known_operation, generation(1))
        .await
        .expect("remote apply should begin");
    known_store
        .record_remote_outcome(
            &known_operation,
            generation(1),
            MutationRemoteOutcome::Committed { item: None },
        )
        .await
        .expect("known outcome should persist");
    activate(&known_store, &fixture, 2).await;
    assert_eq!(
        MutationRunner
            .resume(
                &known_operation,
                generation(1),
                &known_store,
                &ScriptedMutationBackend::default(),
            )
            .await
            .expect("known transition should be fenced"),
        MutationRunOutcome::Fenced
    );

    let reconciled_store = MemoryCloudFilesStore::default();
    activate(&reconciled_store, &fixture, 1).await;
    let reconciled_intent = delete_intent(&fixture, "fence-reconciled");
    let reconciled_operation = reconciled_intent.operation_id().clone();
    reconciled_store
        .persist_mutation_intent(reconciled_intent)
        .await
        .expect("reconciled intent should persist");
    reconciled_store
        .begin_remote_apply(&reconciled_operation, generation(1))
        .await
        .expect("remote apply should begin");
    reconciled_store
        .record_remote_outcome(
            &reconciled_operation,
            generation(1),
            MutationRemoteOutcome::Committed { item: None },
        )
        .await
        .expect("known outcome should persist");
    reconciled_store
        .mark_platform_reconciled(&reconciled_operation, generation(1))
        .await
        .expect("platform state should reconcile");
    activate(&reconciled_store, &fixture, 2).await;
    assert_eq!(
        MutationRunner
            .resume(
                &reconciled_operation,
                generation(1),
                &reconciled_store,
                &ScriptedMutationBackend::default(),
            )
            .await
            .expect("completion transition should be fenced"),
        MutationRunOutcome::Fenced
    );
}

#[tokio::test]
async fn generation_takeover_after_remote_apply_fences_the_late_outcome_write() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "late-outcome-fence");
    let operation_id = intent.operation_id().clone();
    let backend = GenerationTakeoverBackend {
        store: &store,
        scope: fixture.scope().clone(),
        calls: AtomicUsize::new(0),
    };

    assert_eq!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await
            .expect("old executor outcome should be classified"),
        MutationRunOutcome::Fenced
    );
    assert_eq!(
        store
            .load_mutation(&operation_id)
            .await
            .expect("mutation load should succeed")
            .expect("mutation should exist")
            .state(),
        MutationState::RemoteApplying
    );
    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(2), &store, &backend)
            .await
            .expect("new executor should idempotently resolve the remote effect"),
        MutationRunOutcome::Completed
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn two_concurrent_runners_converge_on_one_completed_record() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = create_intent(&fixture, "concurrent-runners");
    let operation_id = intent.operation_id().clone();
    store
        .persist_mutation_intent(intent)
        .await
        .expect("intent should persist");
    let backend = ConcurrentMutationBackend::new(created_file(&fixture, "concurrent-created"));

    let (first, second) = tokio::join!(
        MutationRunner.resume(&operation_id, generation(1), &store, &backend),
        MutationRunner.resume(&operation_id, generation(1), &store, &backend),
    );
    assert_eq!(
        first.expect("first runner should converge"),
        MutationRunOutcome::Completed
    );
    assert_eq!(
        second.expect("second runner should converge"),
        MutationRunOutcome::Completed
    );
    assert_eq!(
        store
            .load_mutation(&operation_id)
            .await
            .expect("mutation load should succeed")
            .expect("mutation should exist")
            .state(),
        MutationState::Completed
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn submit_rejects_an_executor_generation_that_does_not_match_the_intent() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let backend = ScriptedMutationBackend::default();
    assert!(matches!(
        MutationRunner
            .submit(
                delete_intent(&fixture, "generation-mismatch"),
                generation(2),
                &store,
                &backend,
            )
            .await,
        Err(MutationRunError::Contract(
            CloudFilesCoreError::InvalidMutationIntent { .. }
        ))
    ));
    assert_eq!(backend.calls(), (0, 0));
}

#[tokio::test]
async fn missing_record_is_reported_without_touching_the_backend() {
    let store = MemoryCloudFilesStore::default();
    let backend = ScriptedMutationBackend::default();
    assert_eq!(
        MutationRunner
            .resume(
                &operation("missing-mutation"),
                generation(1),
                &store,
                &backend
            )
            .await,
        Err(MutationRunError::RecordNotFound)
    );
    assert_eq!(backend.calls(), (0, 0));
}
