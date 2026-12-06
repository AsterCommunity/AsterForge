//! Validation of remote outcomes against the requested mutation.

use super::*;

async fn assert_contract_outcome(
    fixture: &SyntheticBackend,
    intent: MutationIntent,
    outcome: MutationRemoteOutcome,
) {
    let operation_id = intent.operation_id().as_str().to_owned();
    let store = MemoryCloudFilesStore::default();
    activate(&store, fixture, 1).await;
    let backend = ScriptedMutationBackend::fixed_apply(outcome);
    let result = MutationRunner
        .submit(intent, generation(1), &store, &backend)
        .await;
    assert!(
        matches!(
            result,
            Err(MutationRunError::Contract(
                CloudFilesCoreError::InvalidMutationTransition { .. }
            ))
        ),
        "{operation_id} returned {result:?}"
    );
}

#[tokio::test]
async fn create_outcome_must_match_scope_parent_name_and_kind() {
    let fixture = SyntheticBackend::full();
    assert_contract_outcome(
        &fixture,
        create_intent(&fixture, "create-missing-item"),
        MutationRemoteOutcome::Committed { item: None },
    )
    .await;

    let foreign_scope = CloudScope::new(
        CloudNamespaceId::new("foreign-provider").expect("namespace should be valid"),
        CloudRootId::new("foreign-root").expect("root should be valid"),
    );
    let wrong_scope = CloudItem::file(
        CloudItemKey::new(
            foreign_scope,
            CloudItemId::new("foreign-create").expect("item id should be valid"),
        ),
        fixture.root_key().item_id().clone(),
        "created.txt",
        metadata_revision("wrong-scope-m1"),
        content_metadata("wrong-scope-c1", 0),
    )
    .expect("foreign item fixture should be valid");
    assert_contract_outcome(
        &fixture,
        create_intent(&fixture, "create-wrong-scope"),
        MutationRemoteOutcome::Committed {
            item: Some(wrong_scope),
        },
    )
    .await;

    let wrong_parent = CloudItem::file(
        CloudItemKey::new(
            fixture.scope().clone(),
            CloudItemId::new("wrong-parent-create").expect("item id should be valid"),
        ),
        fixture
            .moved_file()
            .parent_id()
            .expect("moved file should have a parent")
            .clone(),
        "created.txt",
        metadata_revision("wrong-parent-m1"),
        content_metadata("wrong-parent-c1", 0),
    )
    .expect("wrong parent fixture should be valid");
    assert_contract_outcome(
        &fixture,
        create_intent(&fixture, "create-wrong-parent"),
        MutationRemoteOutcome::Committed {
            item: Some(wrong_parent),
        },
    )
    .await;

    let wrong_name = CloudItem::file(
        CloudItemKey::new(
            fixture.scope().clone(),
            CloudItemId::new("wrong-name-create").expect("item id should be valid"),
        ),
        fixture.root_key().item_id().clone(),
        "other.txt",
        metadata_revision("wrong-name-m1"),
        content_metadata("wrong-name-c1", 0),
    )
    .expect("wrong name fixture should be valid");
    assert_contract_outcome(
        &fixture,
        create_intent(&fixture, "create-wrong-name"),
        MutationRemoteOutcome::Committed {
            item: Some(wrong_name),
        },
    )
    .await;

    let wrong_kind = CloudItem::directory(
        CloudItemKey::new(
            fixture.scope().clone(),
            CloudItemId::new("wrong-kind-create").expect("item id should be valid"),
        ),
        Some(fixture.root_key().item_id().clone()),
        "created.txt",
        metadata_revision("wrong-kind-m1"),
    )
    .expect("wrong kind fixture should be valid");
    assert_contract_outcome(
        &fixture,
        create_intent(&fixture, "create-wrong-kind"),
        MutationRemoteOutcome::Committed {
            item: Some(wrong_kind),
        },
    )
    .await;
}

#[tokio::test]
async fn existing_item_outcomes_must_match_target_and_requested_shape() {
    let fixture = SyntheticBackend::full();
    assert_contract_outcome(
        &fixture,
        content_intent(&fixture, "content-missing-item"),
        MutationRemoteOutcome::Committed { item: None },
    )
    .await;
    assert_contract_outcome(
        &fixture,
        content_intent(&fixture, "content-wrong-item"),
        MutationRemoteOutcome::Committed {
            item: Some(fixture.deleted_file().clone()),
        },
    )
    .await;
    let directory = CloudItem::directory(
        fixture.moved_file().key().clone(),
        fixture.moved_file().parent_id().cloned(),
        fixture.moved_file().name(),
        metadata_revision("content-directory-m1"),
    )
    .expect("directory outcome fixture should be valid");
    assert_contract_outcome(
        &fixture,
        content_intent(&fixture, "content-directory"),
        MutationRemoteOutcome::Committed {
            item: Some(directory),
        },
    )
    .await;

    assert_contract_outcome(
        &fixture,
        metadata_intent(&fixture, "metadata-wrong-item"),
        MutationRemoteOutcome::Committed {
            item: Some(fixture.deleted_file().clone()),
        },
    )
    .await;
    let wrong_metadata_parent = fixture
        .moved_file_before()
        .clone()
        .moved(
            fixture.root_key().item_id().clone(),
            fixture.moved_file().name(),
            metadata_revision("metadata-wrong-parent"),
        )
        .expect("wrong metadata parent fixture should be valid");
    assert_contract_outcome(
        &fixture,
        metadata_intent(&fixture, "metadata-wrong-parent"),
        MutationRemoteOutcome::Committed {
            item: Some(wrong_metadata_parent),
        },
    )
    .await;
    let wrong_metadata_name = fixture
        .moved_file_before()
        .clone()
        .moved(
            fixture
                .moved_file()
                .parent_id()
                .expect("moved file should have a parent")
                .clone(),
            "wrong-metadata-name.txt",
            metadata_revision("metadata-wrong-name"),
        )
        .expect("wrong metadata name fixture should be valid");
    assert_contract_outcome(
        &fixture,
        metadata_intent(&fixture, "metadata-wrong-name"),
        MutationRemoteOutcome::Committed {
            item: Some(wrong_metadata_name),
        },
    )
    .await;
}

#[tokio::test]
async fn matching_content_and_metadata_outcomes_reach_completion() {
    let fixture = SyntheticBackend::full();

    let content_store = MemoryCloudFilesStore::default();
    activate(&content_store, &fixture, 1).await;
    let content_backend = ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed {
        item: Some(fixture.moved_file().clone()),
    });
    assert_eq!(
        MutationRunner
            .submit(
                content_intent(&fixture, "content-matching"),
                generation(1),
                &content_store,
                &content_backend,
            )
            .await
            .expect("matching content outcome should complete"),
        MutationRunOutcome::Completed
    );

    let metadata_store = MemoryCloudFilesStore::default();
    activate(&metadata_store, &fixture, 1).await;
    let metadata_backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::AlreadyCommitted {
            item: Some(fixture.moved_file().clone()),
        });
    assert_eq!(
        MutationRunner
            .submit(
                metadata_intent(&fixture, "metadata-matching"),
                generation(1),
                &metadata_store,
                &metadata_backend,
            )
            .await
            .expect("matching metadata outcome should complete"),
        MutationRunOutcome::Completed
    );
}

#[tokio::test]
async fn delete_accepts_no_item_but_rejects_another_item() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed { item: None });
    assert_eq!(
        MutationRunner
            .submit(
                delete_intent(&fixture, "delete-without-item"),
                generation(1),
                &store,
                &backend,
            )
            .await
            .expect("delete without current metadata should complete"),
        MutationRunOutcome::Completed
    );

    let matching_store = MemoryCloudFilesStore::default();
    activate(&matching_store, &fixture, 1).await;
    let matching_backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::AlreadyCommitted {
            item: Some(fixture.deleted_file().clone()),
        });
    assert_eq!(
        MutationRunner
            .submit(
                delete_intent(&fixture, "delete-matching-item"),
                generation(1),
                &matching_store,
                &matching_backend,
            )
            .await
            .expect("delete with matching current metadata should complete"),
        MutationRunOutcome::Completed
    );

    assert_contract_outcome(
        &fixture,
        delete_intent(&fixture, "delete-wrong-item"),
        MutationRemoteOutcome::AlreadyCommitted {
            item: Some(fixture.moved_file().clone()),
        },
    )
    .await;
}

#[tokio::test]
async fn reconciliation_outcome_is_validated_before_platform_state_changes() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = create_intent(&fixture, "invalid-reconciliation");
    let operation_id = intent.operation_id().clone();
    let backend = ScriptedMutationBackend::new(
        [BackendStep::outcome(
            MutationRemoteOutcome::RemoteOutcomeUnknown,
        )],
        [BackendStep::outcome(
            MutationRemoteOutcome::AlreadyCommitted { item: None },
        )],
    );
    assert_eq!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await
            .expect("initial unknown should remain pending"),
        MutationRunOutcome::RemoteOutcomePending
    );
    assert!(matches!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await,
        Err(MutationRunError::Contract(_))
    ));
    assert_eq!(
        store
            .load_mutation(&operation_id)
            .await
            .expect("mutation load should succeed")
            .expect("mutation should exist")
            .state(),
        MutationState::RemoteOutcomeUnknown
    );
}

#[tokio::test]
async fn completed_replay_does_not_repeat_the_remote_effect() {
    let fixture = SyntheticBackend::full();
    let store = MemoryCloudFilesStore::default();
    activate(&store, &fixture, 1).await;
    let intent = delete_intent(&fixture, "completed-replay");
    let operation_id = intent.operation_id().clone();
    let backend =
        ScriptedMutationBackend::fixed_apply(MutationRemoteOutcome::Committed { item: None });
    assert_eq!(
        MutationRunner
            .submit(intent, generation(1), &store, &backend)
            .await
            .expect("initial mutation should complete"),
        MutationRunOutcome::Completed
    );
    assert_eq!(
        MutationRunner
            .resume(&operation_id, generation(1), &store, &backend)
            .await
            .expect("completed replay should remain complete"),
        MutationRunOutcome::Completed
    );
    assert_eq!(backend.calls(), (1, 0));
}
