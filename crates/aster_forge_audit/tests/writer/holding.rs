//! A database that refuses writes holds the records; the writer stores them once it is fixed.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

/// A schema change that refuses every write, then is undone: nothing is lost or set aside, and
/// nobody restarts the writer.
#[tokio::test]
async fn a_refused_write_waits_until_the_database_is_fixed() {
    let db = sqlite().await;
    let writer = writer(&db, 8, 2, Duration::from_secs(30)).await;
    writer.start().await.unwrap();
    db.execute_sql("ALTER TABLE aster_forge_audit_logs RENAME TO aside")
        .await
        .unwrap();
    for id in 1..=3 {
        writer.record(request(id)).await.unwrap();
    }
    assert!(matches!(
        writer
            .flush(Instant::now() + Duration::from_millis(300))
            .await,
        Err(BufferFlushError::Deadline)
    ));
    let snapshot = writer.snapshot().writer;
    let failure = snapshot.batch_failure.expect("no such table");
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
    assert_eq!(failure.native_code.as_deref(), Some("sqlite code 1"));
    assert!(snapshot.batch_retry.is_some() && snapshot.batch_held_for.is_some());
    assert!(snapshot.oldest_pending_age.unwrap() >= Duration::from_millis(300));
    db.execute_sql("ALTER TABLE aside RENAME TO aster_forge_audit_logs")
        .await
        .unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 3);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 3);
    db.close().await.unwrap();
}

/// A reused key is one ERROR with counts, not one per record, and never shows the key.
#[tokio::test]
async fn reused_keys_are_counted_and_logged_once() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let db = sqlite().await;
    let writer = writer(&db, 8, 1, Duration::from_secs(30)).await;
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        let first = request(1);
        for id in 1..=4 {
            let reused = AuditLogCreate {
                entity_id: Some(id),
                ..first.clone()
            };
            writer.record(reused).await.unwrap();
            writer.flush(deadline()).await.unwrap();
        }
        assert!(!logs.text().contains(first.idempotency_key.as_str()));
    })
    .await;
    assert_eq!(count(&db).await, 4);
    assert_eq!(writer.snapshot().key_conflicts, 3);
    let errors: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.level == Level::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{}", logs.text());
    assert_eq!(errors[0].field("conflicts"), Some("1"));
    writer.stop(deadline()).await;
    db.close().await.unwrap();
}
