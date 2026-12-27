//! Record validation at admission and the recovery file.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use super::*;

/// A stop deadline before a drain's second retry: no write is interrupted, so the failure's class
/// is known.
#[cfg(unix)]
fn between_retries() -> Instant {
    Instant::now() + Duration::from_millis(125)
}

#[tokio::test]
async fn malformed_audit_record_is_rejected_before_queue_or_overflow_admission() {
    let db = sqlite().await;
    let writer = writer(&db, 1, 100, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    for full in [false, true] {
        if full {
            writer.record(request(1)).await.unwrap();
        }
        let mut invalid = request(2);
        invalid.action = "a".repeat(65);
        assert!(writer.record(invalid).await.is_err());
        assert!(writer.snapshot().writer.batch_failure.is_none());
        assert!(writer.snapshot().writer.direct_failure.is_none());
    }
    writer.flush(deadline()).await.unwrap();
    writer.record(request(3)).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    assert!(
        writer
            .stop(deadline())
            .await
            .snapshot
            .batch_failure
            .is_none()
    );
}

/// What the product controls is refused one character over its limit; free text is cut, marked
/// and counted.
#[tokio::test]
async fn admission_refuses_names_and_fits_free_text() {
    let db = sqlite().await;
    let writer = writer(&db, 16, 16, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    let mut at_limit = request(1);
    at_limit.action = "x".repeat(64);
    at_limit.user_agent = Some("u".repeat(512));
    writer.record(at_limit).await.unwrap();
    let mut refused = request(2);
    refused.entity_type = "x".repeat(65);
    let Err(AuditRecordError::Invalid { field, problem }) = writer.record(refused).await else {
        panic!("expected an invalid record");
    };
    assert_eq!(
        (field, problem),
        (
            AuditLogField::EntityType,
            AuditLogFieldProblem::TooLong { max_characters: 64 }
        )
    );
    let mut cut = request(3);
    cut.user_agent = Some("u".repeat(513));
    cut.entity_name = Some("a\0b".to_owned());
    writer.record(cut).await.unwrap();
    let accepted = writer.unconfirmed();
    assert_eq!(accepted[1].truncated().user_agent, Some(513));
    assert_eq!(accepted[1].truncated().entity_name, Some(3));
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    let snapshot = writer.snapshot();
    assert_eq!((snapshot.refusals().invalid, snapshot.truncated), (1, 1));
    writer.stop(deadline()).await;
    db.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_file_preserves_unconfirmed_records_without_replay() {
    use aster_forge_test::temp::TestTempDir;

    let (db, writer) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(991)).await.unwrap();
    let report = writer.stop(between_retries()).await;
    assert_eq!(report.snapshot.queued, 1);
    assert_eq!(writer.unconfirmed().len(), 1);

    let directory = TestTempDir::new("audit-recovery");
    let recovery_directory = directory.path().canonicalize().unwrap().join("private");
    let recovery_path = preserve_unconfirmed(&writer, &recovery_directory)
        .unwrap()
        .expect("unconfirmed record should be preserved");
    let envelope: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&recovery_path).unwrap()).unwrap();
    assert_eq!(envelope["version"], 2);
    assert_eq!(envelope["requires_database_reconciliation"], true);
    assert_eq!(envelope["queued"], 1);
    assert_eq!(envelope["batch_failure_class"], "NotCommitted");
    assert!(envelope["direct_failure_class"].is_null());
    assert!(!envelope.to_string().contains("no such table"));
    assert_eq!(envelope["records"][0]["entity_id"], 991);
    // The key lets the operator write the record again without duplicating an entry an unknown
    // commit stored.
    assert_eq!(
        envelope["records"][0]["idempotency_key"],
        writer.unconfirmed()[0].request().idempotency_key.as_str()
    );
    // And the time the writer accepted it, which a replay stores.
    assert_eq!(
        envelope["records"][0]["created_at"],
        writer.unconfirmed()[0].created_at().to_rfc3339()
    );
    assert_eq!(writer.unconfirmed().len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&recovery_directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&recovery_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    db.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_requires_stopped_writer_and_finish_never_hides_incomplete_drain() {
    let (db, writer) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    let root = aster_forge_test::temp::TestTempDir::new("audit-finish");
    let directory = root.path().canonicalize().unwrap().join("private");
    assert_eq!(
        preserve_unconfirmed(&writer, &directory)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert!(!directory.exists());
    writer.start().await.unwrap();
    writer.record(request(992)).await.unwrap();
    let error = finish_audit(
        Err::<(), _>(std::io::Error::other("original service failure")),
        &writer,
        &directory,
        Duration::from_secs(1),
    )
    .await
    .unwrap_err();
    // The service's error keeps its type, beside the recovery file.
    let AuditFinishError::Preserved {
        path,
        remaining,
        service: Some(service),
    } = &error
    else {
        panic!("expected the records preserved, got {error:?}");
    };
    assert!(path.starts_with(&directory));
    assert_eq!(*remaining, 1);
    assert_eq!(service.to_string(), "original service failure");
    assert!(
        std::error::Error::source(&error)
            .is_some_and(<dyn std::error::Error>::is::<std::io::Error>)
    );
    assert!(matches!(
        finish_audit(
            Ok::<(), std::io::Error>(()),
            &writer,
            &directory,
            Duration::ZERO
        )
        .await,
        Err(AuditFinishError::Preserved { service: None, .. })
    ));
    assert_eq!(writer.unconfirmed().len(), 1);
    let alias = root.path().canonicalize().unwrap().join("alias");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&directory, &alias).unwrap();
        assert!(preserve_unconfirmed(&writer, &alias).is_err());
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn empty_recovery_preserves_service_result_without_creating_storage() {
    let db = sqlite().await;
    let writer = AuditWriter::new(store(&db).await);
    let root = aster_forge_test::temp::TestTempDir::new("audit-empty");
    let directory = root.join("absent");
    assert_eq!(
        finish_audit(
            Ok::<_, std::io::Error>(42),
            &writer,
            &directory,
            Duration::ZERO
        )
        .await
        .unwrap(),
        42
    );
    assert!(preserve_unconfirmed(&writer, &directory).unwrap().is_none());
    assert!(!directory.exists());
    let error = finish_audit(
        Err::<(), _>(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "service",
        )),
        &writer,
        &directory,
        Duration::ZERO,
    )
    .await
    .unwrap_err();
    let AuditFinishError::Service(service) = error else {
        panic!("expected the service's own error, got {error:?}");
    };
    assert_eq!(service.kind(), std::io::ErrorKind::Interrupted);
    db.close().await.unwrap();
}

#[cfg(not(unix))]
#[tokio::test]
async fn unsupported_recovery_platform_fails_closed() {
    let (db, writer) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    writer.record(request(993)).await.unwrap();
    writer.stop(deadline()).await;
    let root = aster_forge_test::temp::TestTempDir::new("audit-unsupported");
    let path = root.join("absent");
    assert_eq!(
        preserve_unconfirmed(&writer, &path).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(!path.exists());
}

/// The operator's reconciliation after a restart: the recovery file is all that is left of the
/// writer's unconfirmed records, and `recovered` plus `AuditLogStore::create_many` store them
/// with the times the writer accepted them, not the replay's.
#[cfg(unix)]
#[tokio::test]
async fn recovered_records_replay_with_their_accepted_times() {
    use aster_forge_test::temp::TestTempDir;
    use aster_forge_utils::time::ManualClock;

    let clocked = |db: DatabaseConnection, clock: &ManualClock| {
        let clock = clock.clone();
        async move {
            let ready =
                SchemaPreflight::new(&db, aster_forge_db::clock::Clock::new(Arc::new(clock)))
                    .require::<AuditLogStore>()
                    .run()
                    .await
                    .unwrap();
            AuditLogStore::connect(&ready, aster_forge_db::DbHandles::single(db.clone())).unwrap()
        }
    };
    // A writer whose every write fails: its table is dropped after the store was connected.
    let failing_db = sqlite().await;
    let accepting = ManualClock::new(time(10));
    let writer = AuditWriter::with_config(
        clocked(failing_db.clone(), &accepting).await,
        AuditLogBufferConfig::new(4, 4, Duration::from_secs(30)),
        OverflowPolicy::Reject,
        None,
    );
    failing_db
        .execute_sql("DROP TABLE aster_forge_audit_logs")
        .await
        .unwrap();
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    accepting.set(time(11));
    // Cut when it was accepted: the file keeps the mark.
    let mut long = request(2);
    long.user_agent = Some("u".repeat(600));
    writer.record(long).await.unwrap();
    writer.stop(between_retries()).await;
    let directory = TestTempDir::new("audit-recovered");
    // A directory the recovery file creates itself, owner-only.
    let recovery_directory = directory.path().canonicalize().unwrap().join("private");
    let path = preserve_unconfirmed(&writer, &recovery_directory)
        .unwrap()
        .expect("two unconfirmed records");

    // After a restart, on a database that works, with a clock reading much later.
    let db = sqlite().await;
    let store = clocked(db.clone(), &ManualClock::new(time(9_000))).await;
    let records = recovered(&path).unwrap();
    assert_eq!(records, writer.unconfirmed(), "the records, field by field");
    store.create_many(records.clone()).await.unwrap();
    let mut stored = store
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter::default(),
            order: AuditLogOrder::default(),
            limit: PageLimit::new(10, u64::MAX),
            cursor: None,
        })
        .await
        .unwrap()
        .items;
    stored.sort_by_key(|entry| entry.entity_id);
    assert_eq!(
        stored
            .iter()
            .map(|entry| (entry.entity_id, entry.created_at))
            .collect::<Vec<_>>(),
        [(Some(1), time(10)), (Some(2), time(11))],
        "each row has the time its record was accepted"
    );
    assert_eq!(
        stored
            .iter()
            .map(|entry| entry.truncated.user_agent)
            .collect::<Vec<_>>(),
        [None, Some(600)]
    );
    // A second reconciliation of the same file stores nothing new.
    store.create_many(recovered(&path).unwrap()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    db.close().await.unwrap();
    failing_db.close().await.unwrap();
}

/// `recovered` refuses a file it cannot replay faithfully, naming the problem and never a record
/// value: another version (in its own layout too), one that asks for no reconciliation, malformed JSON, an invalid key,
/// an unreadable time and a time no backend stores.
#[test]
fn recovered_refuses_what_it_cannot_replay() {
    use aster_forge_test::temp::TestTempDir;

    let directory = TestTempDir::new("audit-recovered-refusals");
    let file = |name: &str, version: u32, reconcile: bool, key: &str, created_at: &str| {
        let path = directory.join(name);
        let envelope = serde_json::json!({
            "version": version,
            "requires_database_reconciliation": reconcile,
            "queued": 1,
            "direct_pending": 0,
            "batch_failure_records": 1,
            "batch_failure_class": "NotCommitted",
            "direct_failure_class": null,
            "records": [{
                "idempotency_key": key,
                "user_id": 42,
                "action": "secret_action",
                "entity_type": "test_entity",
                "entity_id": 1,
                "entity_name": null,
                "details": null,
                "ip_address": null,
                "user_agent": null,
                "created_at": created_at,
            }],
        });
        std::fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        path
    };
    let good_time = "2027-01-15T08:00:00.123456+00:00";
    assert_eq!(
        recovered(&file("ok.json", 2, true, "k:1", good_time))
            .unwrap()
            .len(),
        1
    );
    let refused = |path: std::path::PathBuf| {
        let error = recovered(&path).expect_err("refused");
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("secret_action"), "{shown}");
        error
    };
    assert!(matches!(
        refused(file("v1.json", 1, true, "k:1", good_time)),
        AuditRecoveryError::UnsupportedVersion { found: 1 }
    ));
    // Version 1 records had no idempotency key: the version alone refuses the file.
    let version_1 = directory.join("v1-layout.json");
    let layout = serde_json::json!({
        "version": 1,
        "requires_database_reconciliation": true,
        "records": [{ "user_id": 42, "action": "secret_action", "entity_type": "test_entity" }],
    });
    std::fs::write(&version_1, serde_json::to_vec(&layout).unwrap()).unwrap();
    assert!(matches!(
        refused(version_1),
        AuditRecoveryError::UnsupportedVersion { found: 1 }
    ));
    assert!(matches!(
        refused(file("v3.json", 3, true, "k:1", good_time)),
        AuditRecoveryError::UnsupportedVersion { found: 3 }
    ));
    assert!(matches!(
        refused(file("done.json", 2, false, "k:1", good_time)),
        AuditRecoveryError::NotForReconciliation
    ));
    assert!(matches!(
        refused(file("key.json", 2, true, "", good_time)),
        AuditRecoveryError::InvalidKey {
            index: 0,
            problem: aster_forge_utils::idempotency_key::IdempotencyKeyError::Empty,
        }
    ));
    assert!(matches!(
        refused(file("time.json", 2, true, "k:1", "yesterday")),
        AuditRecoveryError::UnreadableTime { index: 0 }
    ));
    assert!(matches!(
        refused(file("leap.json", 2, true, "k:1", "2016-12-31T23:59:60.5Z")),
        AuditRecoveryError::UnstorableTime { index: 0, .. }
    ));
    let malformed = directory.join("malformed.json");
    std::fs::write(
        &malformed,
        br#"{"version": 2, "records": [{"action": "secret_action""#,
    )
    .unwrap();
    assert!(matches!(
        refused(malformed),
        AuditRecoveryError::Malformed { .. }
    ));
    assert!(matches!(
        refused(directory.join("missing.json")),
        AuditRecoveryError::Read(_)
    ));
}
