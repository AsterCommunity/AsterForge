//! Worker panics outside the sink, yielding, and flush scopes.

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

#[tokio::test(start_paused = true)]
async fn worker_panic_outside_sink_closes_admission_and_wakes_batch_flush() {
    let sink_calls = Arc::new(AtomicUsize::new(0));
    let called = sink_calls.clone();
    let writer = ManagedBatchWriter::<PanicOnClone, &'static str>::new(
        config(2, 1),
        OverflowPolicy::Reject,
        None,
        move |_| {
            called.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        },
    );
    writer.start().await.unwrap();
    writer
        .record(PanicOnClone {
            id: 1,
            should_panic: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        })
        .await
        .unwrap();
    let before = Instant::now();
    let Err(BufferFlushError::Write(error)) = writer.flush(deadline()).await else {
        panic!("worker failure must reach the flush waiter immediately")
    };
    assert_eq!(
        Instant::now(),
        before,
        "worker panic must not wait for the caller deadline"
    );
    assert!(matches!(error.cause, WriteFailureCause::Panicked));
    assert_eq!(error.class, WriteFailureClass::UnknownCommit);
    assert_eq!(writer.snapshot().state, BufferedWriterState::Stopped);
    assert_eq!(sink_calls.load(Ordering::SeqCst), 0);
    let report = writer.stop(deadline()).await;
    assert_eq!(
        (
            report.snapshot.queued,
            report.snapshot.batch_failure_records,
            report.snapshot.persisted
        ),
        (1, 1, 0)
    );
    assert_eq!(writer.unconfirmed()[0].id, 1);
}

#[tokio::test(start_paused = true)]
async fn worker_panic_outside_sink_wakes_accepted_direct_waiter_and_retains_both_lanes() {
    let writer = ManagedBatchWriter::<PanicOnClone, &'static str>::new(
        config(1, 10),
        OverflowPolicy::DirectWrite,
        None,
        |_| async { Ok(()) },
    );
    writer.start().await.unwrap();
    writer
        .record(PanicOnClone {
            id: 1,
            should_panic: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
        .await
        .unwrap();
    let before = Instant::now();
    let direct = writer.record(PanicOnClone {
        id: 2,
        should_panic: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    });
    let Err(RecordError::DirectFailed(error)) =
        tokio::time::timeout_at(deadline(), direct).await.unwrap()
    else {
        panic!("accepted direct waiter must see the worker failure")
    };
    assert_eq!(Instant::now(), before);
    assert!(matches!(error.cause, WriteFailureCause::Panicked));
    let report = writer.stop(deadline()).await;
    assert_eq!(
        (
            report.snapshot.queued,
            report.snapshot.direct_pending,
            report.snapshot.persisted
        ),
        (1, 1, 0)
    );
    assert_eq!(
        writer
            .unconfirmed()
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        [1, 2]
    );
}

#[tokio::test(start_paused = true)]
async fn ready_sinks_yield_to_other_runtime_tasks_before_draining_the_whole_queue() {
    let entered = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (notify, called) = (entered.clone(), calls.clone());
    let writer = Writer::new(config(1024, 1), OverflowPolicy::Reject, None, move |_| {
        if called.fetch_add(1, Ordering::SeqCst) == 0 {
            notify.notify_one();
        }
        async { Ok(()) }
    });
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
    let writer = Writer::new(config(2, 1), OverflowPolicy::Reject, None, move |items| {
        let gate = block.clone();
        async move {
            if items == [2] {
                gate.acquire().await.unwrap().forget();
            }
            Ok(())
        }
    });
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
