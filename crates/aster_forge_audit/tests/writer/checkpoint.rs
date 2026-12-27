//! Delta reads of the writer's counters (#914): a health check keeps a checkpoint and sees what
//! grew since, so one historical refusal does not latch degraded forever.

use super::*;
use aster_forge_utils::time::ManualClock;

/// A store over `db` whose clock is `clock` (the reading its writer dates records with).
async fn clocked_store(db: &DatabaseConnection, clock: &ManualClock) -> AuditLogStore {
    let clock = aster_forge_db::clock::Clock::new(Arc::new(clock.clone()));
    let ready = SchemaPreflight::new(db, clock)
        .require::<AuditLogStore>()
        .run()
        .await
        .unwrap();
    AuditLogStore::connect(&ready, DbHandles::single(db.clone())).unwrap()
}

#[tokio::test]
async fn a_checkpoint_reports_only_what_grew_since_it_was_taken() {
    let db = sqlite().await;
    let clock = ManualClock::new(time(0));
    let store = clocked_store(&db, &clock).await;
    let writer = AuditWriter::with_config(
        store,
        AuditLogBufferConfig::new(16, 16, Duration::from_secs(30)),
        OverflowPolicy::DirectWrite,
        None,
    );
    let mut checkpoint = writer.checkpoint();

    // Before anything ran: no growth, and the writer is not started.
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.refused, AuditWriterRefusals::default());
    assert!(!delta.refused.any());
    assert_eq!(delta.refused.total(), 0);
    assert_eq!(delta.truncated, 0);
    assert_eq!(delta.key_conflicts, 0);
    assert_eq!(delta.state, BufferedWriterState::Created);
    assert_eq!((delta.batch_failure, delta.direct_failure), (None, None));

    writer.start().await.unwrap();
    assert_eq!(
        writer.snapshot_since(&mut checkpoint).state,
        BufferedWriterState::Running
    );

    // One refusal per writer-side counter (validation, clock), the truncated admission and a key
    // conflict, and the rows they leave.
    let mut invalid = request(1);
    invalid.action = String::new();
    assert!(matches!(
        writer.record(invalid).await,
        Err(AuditRecordError::Invalid { .. })
    ));
    clock.set(DateTime::<Utc>::UNIX_EPOCH - chrono::TimeDelta::seconds(1));
    assert!(matches!(
        writer.record(request(2)).await,
        Err(AuditRecordError::Clock(_))
    ));
    clock.set(time(0));
    let mut first = request(3);
    first.user_agent = Some("u".repeat(513));
    let mut conflict = first.clone();
    conflict.entity_id = Some(99);
    conflict.user_agent = None;
    writer.record(first).await.unwrap();
    writer.record(conflict).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(count(&db).await, 2);

    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(
        delta.refused,
        AuditWriterRefusals {
            full: 0,
            not_running: 0,
            invalid: 1,
            clock: 1,
        }
    );
    assert_eq!(delta.truncated, 1);
    assert_eq!(delta.key_conflicts, 1);
    assert_eq!(delta.state, BufferedWriterState::Running);
    assert_eq!((delta.batch_failure, delta.direct_failure), (None, None));

    // A check with no activity since the last one reports nothing, while the cumulative snapshot
    // still holds the totals: one historical drop no longer latches a health check.
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.refused, AuditWriterRefusals::default());
    assert_eq!(delta.truncated, 0);
    assert_eq!(delta.key_conflicts, 0);
    assert_eq!(
        writer.snapshot().refusals(),
        AuditWriterRefusals {
            full: 0,
            not_running: 0,
            invalid: 1,
            clock: 1,
        }
    );

    // Draining refuses admission as NotRunning, recorded in its own interval and state.
    writer.begin_drain();
    assert!(matches!(
        writer.record(request(4)).await,
        Err(AuditRecordError::NotRunning)
    ));
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(
        delta.refused,
        AuditWriterRefusals {
            not_running: 1,
            ..AuditWriterRefusals::default()
        }
    );
    assert_eq!(delta.state, BufferedWriterState::Draining);

    let report = writer.stop(deadline()).await;
    assert_eq!(report.snapshot.persisted, 2);
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.state, BufferedWriterState::Stopped);
    assert_eq!(delta.refused, AuditWriterRefusals::default());
    db.close().await.unwrap();
}

/// A full queue refuses the next record deterministically without touching the table: the first
/// record holds the only queue slot while its delayed flush is an hour away.
#[tokio::test]
async fn a_full_refusal_is_delta_counted_without_the_store() {
    let db = sqlite().await;
    let writer = AuditWriter::with_config(
        store(&db).await,
        AuditLogBufferConfig::new(1, 100, Duration::from_hours(1)),
        OverflowPolicy::Reject,
        None,
    );
    let mut checkpoint = writer.checkpoint();
    writer.start().await.unwrap();
    writer.record(request(1)).await.unwrap();
    assert!(matches!(
        writer.record(request(2)).await,
        Err(AuditRecordError::Full)
    ));
    let delta = writer.snapshot_since(&mut checkpoint);
    assert_eq!(delta.refused.full, 1);
    assert_eq!(delta.state, BufferedWriterState::Running);
    assert_eq!(writer.snapshot().writer.refused.full, 1);
    assert_eq!(writer.snapshot_since(&mut checkpoint).refused.full, 0);
    writer.stop(deadline()).await;
    db.close().await.unwrap();
}

/// A checkpoint from another writer (the product rebuilt the writer) counts the new writer's
/// totals from zero instead of letting the old baseline swallow them.
#[tokio::test]
async fn a_checkpoint_from_another_writer_counts_the_new_writers_totals() {
    let db = sqlite().await;
    let old = writer(&db, 8, 8, Duration::from_secs(30)).await;
    old.start().await.unwrap();
    for id in 0..3 {
        let mut invalid = request(id);
        invalid.action = String::new();
        assert!(old.record(invalid).await.is_err());
    }
    let mut checkpoint = old.checkpoint();
    old.stop(deadline()).await;

    let rebuilt = writer(&db, 8, 8, Duration::from_secs(30)).await;
    rebuilt.start().await.unwrap();
    let mut invalid = request(9);
    invalid.action = String::new();
    assert!(rebuilt.record(invalid).await.is_err());
    let delta = rebuilt.snapshot_since(&mut checkpoint);
    assert_eq!(
        delta.refused.invalid, 1,
        "the old writer's baseline must not swallow the rebuilt writer's refusal"
    );
    assert_eq!(rebuilt.snapshot_since(&mut checkpoint).refused.invalid, 0);
    rebuilt.stop(deadline()).await;
    db.close().await.unwrap();
}

/// A failing batch or direct lane shows up in the delta with its failure class.
#[tokio::test]
async fn a_failing_lane_shows_in_the_delta() {
    // Batch lane: its table is gone, so the attempt fails as not committed.
    let (db, batch) = writer_without_table(4, 1, Duration::from_secs(30)).await;
    let mut checkpoint = batch.checkpoint();
    batch.start().await.unwrap();
    batch.record(request(1)).await.unwrap();
    assert!(matches!(
        batch
            .flush(Instant::now() + Duration::from_millis(300))
            .await,
        Err(BufferFlushError::Deadline)
    ));
    let delta = batch.snapshot_since(&mut checkpoint);
    assert_eq!(delta.batch_failure, Some(WriteFailureClass::NotCommitted));
    assert_eq!(delta.direct_failure, None);
    assert_eq!(delta.state, BufferedWriterState::Running);
    batch.stop(Instant::now()).await;
    db.close().await.unwrap();

    // Direct lane: the overflow record's first attempt fails the same way.
    let (db, direct) = writer_without_table(1, 100, Duration::from_secs(30)).await;
    let mut checkpoint = direct.checkpoint();
    direct.start().await.unwrap();
    direct.record(request(1)).await.unwrap();
    assert!(matches!(
        direct.record(request(2)).await,
        Err(AuditRecordError::DirectFailed(_))
    ));
    let delta = direct.snapshot_since(&mut checkpoint);
    assert_eq!(delta.direct_failure, Some(WriteFailureClass::NotCommitted));
    assert_eq!(delta.batch_failure, None);
    direct.stop(Instant::now()).await;
    db.close().await.unwrap();
}

/// A combined refusal view sums with saturation and `any` names every refusal reason.
#[test]
fn refusal_totals_saturate_and_any_covers_each_reason() {
    let none = AuditWriterRefusals::default();
    assert!(!none.any());
    assert_eq!(none.total(), 0);
    for refusals in [
        AuditWriterRefusals { full: 1, ..none },
        AuditWriterRefusals {
            not_running: 1,
            ..none
        },
        AuditWriterRefusals { invalid: 1, ..none },
        AuditWriterRefusals { clock: 1, ..none },
    ] {
        assert!(refusals.any(), "{refusals:?}");
        assert_eq!(refusals.total(), 1, "{refusals:?}");
    }
    let all = AuditWriterRefusals {
        full: u64::MAX,
        not_running: 1,
        invalid: 2,
        clock: 3,
    };
    assert!(all.any());
    assert_eq!(all.total(), u64::MAX, "total saturates");
}
