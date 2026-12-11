//! Drain timeouts, cancellation, panics, independent instances and concurrent producers.

use super::*;

struct Active(Arc<AtomicUsize>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn drain_timeout_cancels_and_joins_inflight_before_dependency_close() {
    let active = Arc::new(AtomicUsize::new(0));
    let inside = active.clone();
    let writer = Writer::new(
        config(1, 1),
        OverflowPolicy::DirectWrite,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let active = inside.clone();
            async move {
                active.fetch_add(1, Ordering::SeqCst);
                let _guard = Active(active);
                std::future::pending::<Result<(), WriteFailure<&'static str>>>().await
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    assert_eq!(active.load(Ordering::SeqCst), 1);
    let direct = writer.record(2);
    tokio::pin!(direct);
    assert!(futures::poll!(&mut direct).is_pending());
    assert!(matches!(writer.record(3).await, Err(RecordError::Full(3))));
    let report = writer.stop(deadline()).await;
    assert_eq!(report.drain, DrainDeadline::Elapsed);
    assert_eq!(
        active.load(Ordering::SeqCst),
        0,
        "database may close only after sink future dropped"
    );
    assert_eq!(
        (report.snapshot.queued, report.snapshot.direct_pending),
        (1, 1)
    );
    assert_eq!(
        report.snapshot.batch_failure.unwrap().class,
        WriteFailureClass::UnknownCommit
    );
    assert!(matches!(direct.await, Err(RecordError::DirectFailed(_))));
    assert_eq!(writer.unconfirmed(), [1, 2]);
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 0);
}

#[tokio::test(start_paused = true)]
async fn cancelled_flush_and_stop_callers_leave_worker_owned_for_later_stop() {
    let gate = Arc::new(Semaphore::new(0));
    let persist = gate.clone();
    let writer = Arc::new(Writer::new(
        config(2, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let gate = persist.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(())
            }
        },
    ));
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    {
        let flush = writer.flush(deadline());
        tokio::pin!(flush);
        assert!(futures::poll!(&mut flush).is_pending());
    } // Dropping the flush future must leave the write owned by the worker.
    let stopping = writer.clone();
    let task = tokio::spawn(async move {
        stopping
            .stop(Instant::now() + Duration::from_secs(100))
            .await
    });
    settle().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    gate.add_permits(1);
    let (first, second) = tokio::join!(writer.stop(deadline()), writer.stop(deadline()));
    assert_eq!(
        (first.snapshot.persisted, second.snapshot.persisted),
        (1, 1)
    );
    assert_eq!(
        writer.stop(deadline()).await.snapshot.state,
        BufferedWriterState::Stopped
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_direct_waiter_does_not_drop_accepted_overflow() {
    let gate = Arc::new(Semaphore::new(0));
    let persist = gate.clone();
    let writer = Arc::new(Writer::new(
        config(1, 9),
        OverflowPolicy::DirectWrite,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let gate = persist.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(())
            }
        },
    ));
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let recording = writer.clone();
    let task = tokio::spawn(async move { recording.record(2).await });
    settle().await;
    assert_eq!(writer.snapshot().direct_pending, 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    gate.add_permits(2);
    let report = writer.stop(deadline()).await;
    assert_eq!(
        (report.snapshot.persisted, report.snapshot.direct_persisted),
        (2, 1)
    );
}

#[tokio::test(start_paused = true)]
async fn sink_panics_are_isolated_at_future_construction_and_polling() {
    for synchronous in [true, false] {
        let writer = Writer::new(
            config(2, 1),
            OverflowPolicy::Reject,
            SinkReplay::NotIdempotent,
            None,
            move |_| {
                assert!(!synchronous, "sink construction panic");
                async { panic!("sink polling panic") }
            },
        );
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        assert!(matches!(
            writer.flush(deadline()).await,
            Err(BufferFlushError::Write(_))
        ));
        let failure = writer
            .stop(deadline())
            .await
            .snapshot
            .batch_failure
            .unwrap();
        assert_eq!(failure.class, WriteFailureClass::UnknownCommit);
        assert!(matches!(failure.cause, WriteFailureCause::Panicked));
        assert_eq!(writer.unconfirmed(), [1]);
    }
}

#[tokio::test(start_paused = true)]
async fn slow_or_panicking_observers_cannot_block_persistence() {
    let (events, mut receiver) = mpsc::channel(1);
    let writer = Writer::new(
        config(4, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        Some(events),
        |_| async { Ok(()) },
    );
    writer.start().await.unwrap();
    for i in 0..4 {
        writer.record(i).await.unwrap();
    }
    writer.flush(deadline()).await.unwrap();
    assert!(writer.snapshot().observer_events_dropped > 0);
    let observer = tokio::spawn(async move {
        receiver.recv().await;
        panic!("observer failure")
    });
    assert!(observer.await.unwrap_err().is_panic());
    writer.record(5).await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 5);
}

#[tokio::test(start_paused = true)]
async fn instances_have_independent_queues_counters_and_shutdown() {
    let (one, first) = memory(config(2, 2), OverflowPolicy::Reject);
    let (two, second) = memory(config(2, 2), OverflowPolicy::Reject);
    one.start().await.unwrap();
    two.start().await.unwrap();
    one.record(1).await.unwrap();
    two.record(2).await.unwrap();
    one.stop(deadline()).await;
    assert_eq!(two.snapshot().state, BufferedWriterState::Running);
    assert_eq!(two.snapshot().persisted, 0);
    two.record(3).await.unwrap();
    two.stop(deadline()).await;
    assert_eq!(*first.lock().unwrap(), [vec![1]]);
    assert_eq!(*second.lock().unwrap(), [vec![2, 3]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_producers_drain_and_stop_account_for_every_accepted_record() {
    for policy in [OverflowPolicy::Reject, OverflowPolicy::DirectWrite] {
        // Keep the direct-policy batch below threshold so concurrent overflow must actually
        // exercise the direct lane, rather than depending on how fast the batch worker runs.
        let capacity = if matches!(policy, OverflowPolicy::DirectWrite) {
            1
        } else {
            32
        };
        let (writer, batches) = memory(config(capacity, 5), policy);
        let writer = Arc::new(writer);
        writer.start().await.unwrap();
        writer.record(usize::MAX).await.unwrap();
        let accepted = Arc::new(Mutex::new(vec![usize::MAX]));
        let start = Arc::new(tokio::sync::Barrier::new(9));
        let mut producers = Vec::new();
        for producer in 0..8 {
            let (writer, accepted, start) = (writer.clone(), accepted.clone(), start.clone());
            producers.push(tokio::spawn(async move {
                start.wait().await;
                for i in 0..100 {
                    let item = producer * 100 + i;
                    match writer.record(item).await {
                        Ok(RecordAdmission::Queued | RecordAdmission::DirectPersisted) => {
                            accepted.lock().unwrap().push(item);
                        }
                        Err(RecordError::Full(returned) | RecordError::NotRunning(returned)) => {
                            assert_eq!(returned, item);
                        }
                        result => panic!("unexpected result: {result:?}"),
                    }
                    tokio::task::yield_now().await;
                }
            }));
        }
        start.wait().await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        if matches!(policy, OverflowPolicy::DirectWrite) {
            tokio::time::timeout(Duration::from_secs(1), async {
                while writer.snapshot().direct_persisted == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("concurrent accounting must exercise acknowledged direct writes");
        }
        let (one, two) = tokio::join!(writer.stop(deadline()), writer.stop(deadline()));
        for producer in producers {
            producer.await.unwrap();
        }
        assert_eq!(one.snapshot.persisted, two.snapshot.persisted);
        let mut durable: Vec<_> = batches.lock().unwrap().iter().flatten().copied().collect();
        durable.sort_unstable();
        let mut expected = accepted.lock().unwrap().clone();
        expected.sort_unstable();
        assert_eq!(durable, expected);
        assert_eq!(durable.len() as u64, one.snapshot.persisted);
        assert_eq!(writer.unconfirmed(), [] as [usize; 0]);
    }
}

#[tokio::test(start_paused = true)]
async fn drop_cancels_owner_task_without_a_detached_timer_or_write() {
    let active = Arc::new(AtomicUsize::new(0));
    let inside = active.clone();
    let entered = Arc::new(Notify::new());
    let notify = entered.clone();
    let writer = Writer::new(
        config(1, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let (active, notify) = (inside.clone(), notify.clone());
            async move {
                active.fetch_add(1, Ordering::SeqCst);
                let _guard = Active(active);
                notify.notify_one();
                std::future::pending().await
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    entered.notified().await;
    drop(writer);
    settle().await;
    assert_eq!(active.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn batch_failure_still_drains_accepted_direct_record() {
    let gate = Arc::new(Semaphore::new(0));
    let entered = Arc::new(Notify::new());
    let (persist, notify) = (gate.clone(), entered.clone());
    let writer = Writer::new(
        config(1, 1),
        OverflowPolicy::DirectWrite,
        SinkReplay::NotIdempotent,
        None,
        move |items| {
            let (gate, entered) = (persist.clone(), notify.clone());
            async move {
                if items == [1] {
                    entered.notify_one();
                    gate.acquire().await.unwrap().forget();
                    Err(WriteFailure::new(
                        WriteFailureClass::NotCommitted,
                        "batch rejected",
                    ))
                } else {
                    Ok(())
                }
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    entered.notified().await;
    let direct = writer.record(2);
    tokio::pin!(direct);
    assert!(futures::poll!(&mut direct).is_pending());
    gate.add_permits(1);
    let report = writer.stop(deadline()).await;
    assert_eq!(direct.await.unwrap(), RecordAdmission::DirectPersisted);
    assert_eq!(
        (
            report.snapshot.persisted,
            report.snapshot.queued,
            report.snapshot.direct_pending
        ),
        (1, 1, 0)
    );
    assert_eq!(report.snapshot.batch_failure_records, 1);
}

#[tokio::test(start_paused = true)]
async fn cancelled_inflight_direct_write_is_unknown_and_never_replayed() {
    let entered = Arc::new(Notify::new());
    let notify = entered.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = Writer::new(
        config(1, 9),
        OverflowPolicy::DirectWrite,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let (notify, calls) = (notify.clone(), called.clone());
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                notify.notify_one();
                std::future::pending().await
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let direct = writer.record(2);
    tokio::pin!(direct);
    assert!(futures::poll!(&mut direct).is_pending());
    entered.notified().await;
    let report = writer.stop(deadline()).await;
    assert_eq!(report.drain, DrainDeadline::Elapsed);
    assert_eq!(
        report.snapshot.direct_failure.unwrap().class,
        WriteFailureClass::UnknownCommit
    );
    assert!(matches!(direct.await, Err(RecordError::DirectFailed(_))));
    advance(Duration::from_secs(100)).await;
    settle().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(writer.unconfirmed(), [1, 2]);
}

#[tokio::test(start_paused = true)]
async fn concurrent_start_allows_exactly_one_owner_worker() {
    let (writer, _) = memory(config(1, 1), OverflowPolicy::Reject);
    let (one, two) = tokio::join!(writer.start(), writer.start());
    assert_ne!(one.is_ok(), two.is_ok());
    assert!(one == Err(BufferedWriterState::Running) || two == Err(BufferedWriterState::Running));
    writer.record(1).await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
}

#[tokio::test(start_paused = true)]
async fn dropping_partial_batch_owner_cancels_timer_without_invoking_sink() {
    let (writer, batches) = memory(config(2, 2), OverflowPolicy::Reject);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    drop(writer);
    advance(Duration::from_secs(20)).await;
    settle().await;
    assert!(batches.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn unknown_commit_that_reached_storage_is_not_duplicated_by_time_flush_or_stop() {
    let durable = Arc::new(Mutex::new(Vec::new()));
    let storage = durable.clone();
    let writer = Writer::new(
        config(2, 2),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |items| {
            storage.lock().unwrap().extend(items);
            async {
                Err(WriteFailure::new(
                    WriteFailureClass::UnknownCommit,
                    "commit response lost",
                ))
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    writer.record(2).await.unwrap();
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    advance(Duration::from_secs(100)).await;
    settle().await;
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    let report = writer.stop(deadline()).await;
    assert_eq!(
        report.snapshot.persisted, 0,
        "writer never received a durable acknowledgment"
    );
    assert_eq!(
        *durable.lock().unwrap(),
        [1, 2],
        "unknown result must never be automatically replayed"
    );
    assert_eq!(writer.unconfirmed(), [1, 2]);
}

#[tokio::test(start_paused = true)]
async fn unrepresentable_delay_still_allows_explicit_drain() {
    let (writer, _) = memory(
        BufferedBatchConfig::new(2, 2, Duration::MAX),
        OverflowPolicy::Reject,
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    assert_eq!(writer.snapshot().persisted, 0);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
}
