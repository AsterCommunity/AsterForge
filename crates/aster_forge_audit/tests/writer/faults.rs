//! Fault injection for `AuditWriter` (feature `test-support`, #913): deterministic refusals and
//! failing write attempts on demand, without touching the store's table.

use super::*;
use aster_forge_audit::testing::AuditWriterFault;

/// The next event the writer's observer channel delivers.
async fn next_event(
    events: &mut tokio::sync::mpsc::Receiver<BufferedWriterEvent>,
) -> BufferedWriterEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("a writer event arrives")
        .expect("the event channel stays open")
}

#[tokio::test]
async fn injected_refusals_answer_admission_and_count_in_the_snapshot() {
    let db = sqlite().await;
    let writer = writer(&db, 4, 4, Duration::from_secs(30)).await;
    let faults = writer.faults();
    let clone = faults.clone();
    assert_eq!(faults.armed(), None);
    clone.arm(AuditWriterFault::Full);
    assert_eq!(faults.armed(), Some(AuditWriterFault::Full));
    faults.clear();
    assert_eq!(clone.armed(), None);

    let mut checkpoint = writer.checkpoint();
    writer.start().await.unwrap();

    // No fault armed: admission and persistence work as usual.
    writer.record(request(0)).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 1);
    assert_eq!(writer.snapshot().writer.refused, RecordRefusals::default());

    faults.arm(AuditWriterFault::Full);
    assert!(matches!(
        writer.record(request(1)).await,
        Err(AuditRecordError::Full)
    ));
    // Validation still precedes admission: an invalid record is Invalid, not Full.
    let mut invalid = request(2);
    invalid.action = String::new();
    assert!(matches!(
        writer.record(invalid).await,
        Err(AuditRecordError::Invalid { .. })
    ));
    let snapshot = writer.snapshot();
    assert_eq!(
        snapshot.refusals(),
        AuditWriterRefusals {
            full: 1,
            not_running: 0,
            invalid: 1,
            clock: 0,
        }
    );
    assert_eq!(
        snapshot.writer.queued, 0,
        "an injected refusal never queues a record"
    );

    faults.arm(AuditWriterFault::NotRunning);
    assert!(matches!(
        writer.record(request(3)).await,
        Err(AuditRecordError::NotRunning)
    ));
    let snapshot = writer.snapshot();
    assert_eq!(snapshot.writer.refused.not_running, 1);
    assert_eq!(snapshot.writer.refused.full, 1);
    assert_eq!(writer.unconfirmed(), []);
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(
        delta.refused,
        AuditWriterRefusals {
            full: 1,
            not_running: 1,
            invalid: 1,
            clock: 0,
        }
    );
    assert!(delta.refused.any());
    assert_eq!(delta.refused.total(), 3);

    // Clearing the fault resumes normal admission and writes.
    faults.clear();
    writer.record(request(4)).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    assert_eq!(writer.snapshot().writer.persisted, 2);
    assert_eq!(
        writer.snapshot().writer.refused,
        RecordRefusals {
            full: 1,
            not_running: 1
        }
    );
    assert_eq!(writer.snapshot_since(&mut checkpoint).refused.full, 0);
    writer.stop(deadline()).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn injected_write_failure_fails_the_batch_attempt_until_cleared() {
    let db = sqlite().await;
    let (events_tx, mut events) = tokio::sync::mpsc::channel(8);
    let writer = AuditWriter::with_config(
        store(&db).await,
        AuditLogBufferConfig::new(4, 1, Duration::from_secs(30)),
        OverflowPolicy::DirectWrite,
        Some(events_tx),
    );
    let faults = writer.faults();
    let mut checkpoint = writer.checkpoint();
    writer.start().await.unwrap();
    faults.arm(AuditWriterFault::WriteFailure(
        WriteFailureClass::NotCommitted,
    ));
    writer.record(request(1)).await.unwrap();
    assert_eq!(next_event(&mut events).await, BufferedWriterEvent::Queued);
    assert_eq!(next_event(&mut events).await, BufferedWriterEvent::Failed);

    let snapshot = writer.snapshot();
    let failure = snapshot
        .writer
        .batch_failure
        .expect("the armed fault failed the batch attempt");
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
    assert_eq!(failure.reason, Some("injected_fault"));
    assert_eq!(failure.native_code, None);
    let WriteFailureCause::Persistence(error) = &failure.cause else {
        panic!("an injected write failure stays a persistence failure");
    };
    assert!(matches!(
        &**error,
        AuditLogStoreError::Database(aster_forge_db::DbError::Driver(_))
    ));
    assert_eq!(error.to_string(), "the audit log database operation failed");
    assert_eq!(snapshot.writer.persisted, 0);
    assert_eq!(snapshot.writer.queued, 1);
    assert!(snapshot.writer.batch_retry.is_some());
    assert_eq!(
        count(&db).await,
        0,
        "the injected failure never reached the table"
    );
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.batch_failure, Some(WriteFailureClass::NotCommitted));
    assert_eq!(delta.direct_failure, None);

    // Clearing the fault lets the retry store the held record.
    faults.clear();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 1);
    let snapshot = writer.snapshot();
    assert_eq!(snapshot.writer.persisted, 1);
    assert!(snapshot.writer.batch_failure.is_none());
    assert_eq!(writer.snapshot_since(&mut checkpoint).batch_failure, None);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
    db.close().await.unwrap();
}

#[tokio::test]
async fn injected_write_failure_fails_the_direct_lane_attempt() {
    let db = sqlite().await;
    let (events_tx, mut events) = tokio::sync::mpsc::channel(8);
    let writer = AuditWriter::with_config(
        store(&db).await,
        AuditLogBufferConfig::new(1, 100, Duration::from_secs(30)),
        OverflowPolicy::DirectWrite,
        Some(events_tx),
    );
    let faults = writer.faults();
    let mut checkpoint = writer.checkpoint();
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap(); // takes the sole queue slot
    assert_eq!(next_event(&mut events).await, BufferedWriterEvent::Queued);
    faults.arm(AuditWriterFault::WriteFailure(
        WriteFailureClass::UnknownCommit,
    ));
    let Err(AuditRecordError::DirectFailed(failure)) = writer.record(request(2)).await else {
        panic!("an overflow record's first attempt must fail while the fault is armed");
    };
    assert_eq!(failure.class, WriteFailureClass::UnknownCommit);
    assert_eq!(failure.reason, Some("injected_fault"));
    assert_eq!(next_event(&mut events).await, BufferedWriterEvent::Failed);

    let snapshot = writer.snapshot();
    assert_eq!(
        snapshot
            .writer
            .direct_failure
            .as_ref()
            .map(|failure| failure.class),
        Some(WriteFailureClass::UnknownCommit)
    );
    assert_eq!(snapshot.writer.direct_commit, CommitRisk::MayHaveCommitted);
    assert!(
        snapshot.writer.batch_failure.is_none(),
        "the delayed batch was not attempted yet"
    );
    assert_eq!(count(&db).await, 0);
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.direct_failure, Some(WriteFailureClass::UnknownCommit));
    assert_eq!(delta.batch_failure, None);

    // Clearing the fault stores both records through their retries.
    faults.clear();
    writer.begin_drain();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);
    assert_eq!(writer.unconfirmed(), []);
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.direct_failure, None);
    writer.stop(deadline()).await;
    db.close().await.unwrap();
}
