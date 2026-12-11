//! Worker panics outside the sink, yielding, and flush scopes.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;

#[derive(Debug)]
struct PanicOnClone {
    id: usize,
    should_panic: Arc<std::sync::atomic::AtomicBool>,
}

impl Clone for PanicOnClone {
    fn clone(&self) -> Self {
        assert!(
            !self.should_panic.swap(false, Ordering::SeqCst),
            "record clone panicked"
        );
        Self {
            id: self.id,
            should_panic: self.should_panic.clone(),
        }
    }
}

/// Both lanes hold their record after a panicking `Clone`, and the worker goes on by itself. The
/// panic is an unknown commit: no write boundary is reliable outside the sink.
#[tokio::test(start_paused = true)]
async fn a_worker_panic_outside_the_sink_holds_the_lanes_and_heals() {
    let stored = Arc::new(Mutex::new(Vec::new()));
    let storing = stored.clone();
    let writer = ManagedBatchWriter::<PanicOnClone, &'static str>::new(
        config(1, 1),
        OverflowPolicy::DirectWrite,
        SinkReplay::Idempotent,
        None,
        move |items| {
            let ids = items.iter().map(|item| item.id).collect::<Vec<_>>();
            storing.lock().unwrap().extend(ids);
            async { Ok(()) }
        },
    );
    writer.start().await.unwrap();
    let before = Instant::now();
    let record = |id| PanicOnClone {
        id,
        should_panic: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    writer.record(record(1)).await.unwrap();
    let Err(RecordError::DirectFailed(failure)) = writer.record(record(2)).await else {
        panic!("the waiting caller must see the panic")
    };
    assert_eq!(Instant::now(), before);
    assert!(matches!(failure.cause, WriteFailureCause::Panicked));
    assert_eq!(failure.class, WriteFailureClass::UnknownCommit);
    let snapshot = writer.snapshot();
    assert_eq!(snapshot.state, BufferedWriterState::Running);
    assert!(snapshot.batch_retry.is_some() && snapshot.direct_retry.is_some());
    writer.flush(minute()).await.unwrap();
    let mut stored = stored.lock().unwrap().clone();
    stored.sort_unstable();
    assert_eq!(stored, [1, 2]);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
}

/// A drain that begins right after a panic writes at once.
#[tokio::test(start_paused = true)]
async fn stop_does_not_wait_out_the_pause_after_a_worker_panic() {
    let writer = ManagedBatchWriter::<PanicOnClone, &'static str>::new(
        config(1, 1),
        OverflowPolicy::Reject,
        SinkReplay::Idempotent,
        None,
        |_| async { Ok(()) },
    );
    writer.start().await.unwrap();
    let record = PanicOnClone {
        id: 1,
        should_panic: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    writer.record(record).await.unwrap();
    settle().await;
    assert!(writer.snapshot().batch_retry.is_some());
    let before = Instant::now();
    let report = writer.stop(minute()).await;
    assert_eq!(Instant::now(), before);
    assert_eq!(report.snapshot.persisted, 1);
}

/// The queued original panics when it is dropped; its clones do not.
#[derive(Debug)]
struct PanicOnDrop(bool);

impl Clone for PanicOnDrop {
    fn clone(&self) -> Self {
        Self(false)
    }
}

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        assert!(!self.0, "record drop panicked");
    }
}

/// An acknowledged write counts before its records are dropped.
#[tokio::test(start_paused = true)]
async fn a_panicking_record_drop_does_not_undo_its_acknowledgment() {
    let writer = ManagedBatchWriter::<PanicOnDrop, &'static str>::new(
        config(1, 1),
        OverflowPolicy::Reject,
        SinkReplay::Idempotent,
        None,
        |_| async { Ok(()) },
    );
    writer.start().await.unwrap();
    writer.record(PanicOnDrop(true)).await.unwrap();
    let before = Instant::now();
    writer.flush(minute()).await.unwrap();
    assert_eq!(Instant::now(), before);
    assert_eq!(writer.snapshot().persisted, 1);
    assert_eq!(writer.stop(deadline()).await.snapshot.queued, 0);
}

/// Panics on every clone, and counts them.
#[derive(Debug)]
struct NeverCloned(Arc<AtomicUsize>);

impl Clone for NeverCloned {
    fn clone(&self) -> Self {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("record clone panicked")
    }
}

/// A panic that repeats backs off like any failed write: about 16 attempts a minute, not a spin.
#[tokio::test(start_paused = true)]
async fn a_repeated_worker_panic_backs_off() {
    let clones = Arc::new(AtomicUsize::new(0));
    let writer = ManagedBatchWriter::<NeverCloned, &'static str>::new(
        config(1, 1),
        OverflowPolicy::Reject,
        SinkReplay::Idempotent,
        None,
        |_| async { Ok(()) },
    );
    writer.start().await.unwrap();
    writer.record(NeverCloned(clones.clone())).await.unwrap();
    tokio::time::sleep(Duration::from_mins(1)).await;
    let attempts = clones.load(Ordering::SeqCst);
    assert!((8..=20).contains(&attempts), "{attempts}");
    assert!(writer.snapshot().batch_retry.is_some());
    let report = writer.stop(deadline()).await;
    assert_eq!(report.snapshot.queued, 1);
}

/// Without idempotence, nothing is written after such a panic.
#[tokio::test(start_paused = true)]
async fn a_worker_panic_blocks_the_lane_of_a_sink_that_is_not_idempotent() {
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = ManagedBatchWriter::<PanicOnClone, &'static str>::new(
        config(1, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            called.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        },
    );
    writer.start().await.unwrap();
    let before = Instant::now();
    writer
        .record(PanicOnClone {
            id: 1,
            should_panic: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        })
        .await
        .unwrap();
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    assert_eq!(Instant::now(), before, "the flush fails at once");
    tokio::time::sleep(Duration::from_mins(1)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(writer.stop(deadline()).await.snapshot.queued, 1);
    assert_eq!(writer.unconfirmed()[0].id, 1);
}

#[tokio::test(start_paused = true)]
async fn ready_sinks_yield_to_other_runtime_tasks_before_draining_the_whole_queue() {
    let entered = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (notify, called) = (entered.clone(), calls.clone());
    let writer = Writer::new(
        config(1024, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            if called.fetch_add(1, Ordering::SeqCst) == 0 {
                notify.notify_one();
            }
            async { Ok(()) }
        },
    );
    writer.start().await.unwrap();
    for item in 0..1024 {
        writer.record(item).await.unwrap();
    }
    entered.notified().await;
    assert!(
        calls.load(Ordering::SeqCst) < 1024,
        "a ready sink must not monopolize the executor until every queued record is drained"
    );
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1024);
}

#[tokio::test(start_paused = true)]
async fn flush_does_not_wait_for_records_admitted_after_its_first_poll() {
    let gate = Arc::new(Semaphore::new(0));
    let block = gate.clone();
    let writer = Writer::new(
        config(2, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |items| {
            let gate = block.clone();
            async move {
                if items == [2] {
                    gate.acquire().await.unwrap().forget();
                }
                Ok(())
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let flush = writer.flush(deadline());
    tokio::pin!(flush);
    assert!(futures::poll!(&mut flush).is_pending());
    writer.record(2).await.unwrap();
    let later_flush = writer.flush(deadline());
    tokio::pin!(later_flush);
    assert!(futures::poll!(&mut later_flush).is_pending());
    settle().await;
    assert_eq!(
        (writer.snapshot().persisted, writer.snapshot().queued),
        (1, 1)
    );
    assert!(
        flush.await.is_ok(),
        "later records must not extend an existing flush indefinitely"
    );
    assert!(futures::poll!(&mut later_flush).is_pending());
    gate.add_permits(1);
    later_flush.await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
}

#[tokio::test(start_paused = true)]
async fn later_batch_failure_does_not_poison_an_already_acknowledged_flush_scope() {
    let writer = Writer::new(
        config(2, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        |items| async move {
            if items == [2] {
                Err(WriteFailure::new(
                    WriteFailureClass::UnknownCommit,
                    "later commit response lost",
                ))
            } else {
                Ok(())
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let flush = writer.flush(deadline());
    tokio::pin!(flush);
    assert!(futures::poll!(&mut flush).is_pending());
    writer.record(2).await.unwrap();
    settle().await;
    assert_eq!(writer.snapshot().persisted, 1);
    assert!(
        flush.await.is_ok(),
        "failure outside the captured flush scope cannot undo a durable acknowledgment"
    );
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    assert_eq!(writer.unconfirmed(), [2]);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn expired_flush_does_not_schedule_a_new_write_without_budget() {
    let (writer, batches) = memory(config(2, 2), OverflowPolicy::Reject);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    assert!(matches!(
        writer.flush(Instant::now()).await,
        Err(BufferFlushError::Deadline)
    ));
    settle().await;
    assert!(
        batches.lock().unwrap().is_empty(),
        "expired flush must not force a fresh database attempt"
    );
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
}
