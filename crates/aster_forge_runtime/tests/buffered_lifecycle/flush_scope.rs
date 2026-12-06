//! Flush scopes against later admissions, failures, timeouts and stop.

use super::*;

#[tokio::test(start_paused = true)]
async fn forced_partial_flush_does_not_pull_later_records_into_its_transaction() {
    let (writer, batches) = memory(config(4, 3), OverflowPolicy::Reject);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let flush = writer.flush(deadline());
    tokio::pin!(flush);
    assert!(futures::poll!(&mut flush).is_pending());
    writer.record(2).await.unwrap();
    settle().await;
    flush.await.unwrap();
    assert_eq!(*batches.lock().unwrap(), [vec![1]]);
    assert_eq!(writer.unconfirmed(), [2]);
    advance(Duration::from_secs(9)).await;
    settle().await;
    assert_eq!(writer.snapshot().persisted, 1);
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(*batches.lock().unwrap(), [vec![1], vec![2]]);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn later_direct_admission_and_failure_do_not_extend_the_original_flush_scope() {
    for later_fails in [false, true] {
        let first = Arc::new(Semaphore::new(0));
        let second = Arc::new(Semaphore::new(0));
        let entered = Arc::new(Notify::new());
        let (one, two, notify) = (first.clone(), second.clone(), entered.clone());
        let writer = Writer::new(
            config(1, 10),
            OverflowPolicy::DirectWrite,
            None,
            move |items| {
                let (first, second, entered) = (one.clone(), two.clone(), notify.clone());
                async move {
                    if items == [1] {
                        entered.notify_one();
                        first.acquire().await.unwrap().forget();
                    } else if later_fails {
                        return Err(WriteFailure::new(
                            WriteFailureClass::UnknownCommit,
                            "later direct commit unknown",
                        ));
                    } else {
                        second.acquire().await.unwrap().forget();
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
        entered.notified().await;
        let direct = writer.record(2);
        tokio::pin!(direct);
        assert!(futures::poll!(&mut direct).is_pending());
        first.add_permits(1);
        settle().await;
        flush.await.unwrap();
        assert_eq!(writer.snapshot().persisted, 1);
        if later_fails {
            assert!(matches!(direct.await, Err(RecordError::DirectFailed(_))));
            assert!(matches!(
                writer.flush(deadline()).await,
                Err(BufferFlushError::Write(_))
            ));
            assert_eq!(writer.unconfirmed(), [2]);
        } else {
            let later_flush = writer.flush(deadline());
            tokio::pin!(later_flush);
            assert!(futures::poll!(&mut later_flush).is_pending());
            second.add_permits(1);
            assert_eq!(direct.await.unwrap(), RecordAdmission::DirectPersisted);
            later_flush.await.unwrap();
        }
        let report = writer.stop(deadline()).await;
        assert_eq!(report.snapshot.direct_pending, usize::from(later_fails));
        assert_eq!(report.snapshot.direct_persisted, u64::from(!later_fails));
    }
}

#[tokio::test(start_paused = true)]
async fn direct_acknowledgment_cannot_satisfy_a_captured_batch_watermark() {
    let gate = Arc::new(Semaphore::new(0));
    let block = gate.clone();
    let writer = Writer::new(
        config(1, 10),
        OverflowPolicy::DirectWrite,
        None,
        move |items| {
            let gate = block.clone();
            async move {
                if items == [1] {
                    gate.acquire().await.unwrap().forget();
                }
                Ok(())
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let direct = writer.record(2);
    tokio::pin!(direct);
    assert!(futures::poll!(&mut direct).is_pending());
    let flush = writer.flush(deadline());
    tokio::pin!(flush);
    assert!(futures::poll!(&mut flush).is_pending());
    assert_eq!(direct.await.unwrap(), RecordAdmission::DirectPersisted);
    assert_eq!(writer.snapshot().direct_persisted, 1);
    assert!(
        futures::poll!(&mut flush).is_pending(),
        "direct persistence cannot acknowledge the queued record"
    );
    gate.add_permits(1);
    flush.await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
}

#[tokio::test(start_paused = true)]
async fn empty_expired_flush_succeeds_without_forcing_a_future_admission() {
    let (writer, batches) = memory(config(2, 2), OverflowPolicy::Reject);
    writer.start().await.unwrap();
    writer.flush(Instant::now()).await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    assert!(batches.lock().unwrap().is_empty());
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
}

#[tokio::test(start_paused = true)]
async fn flush_scope_is_captured_when_polled_instead_of_when_constructed() {
    let (writer, batches) = memory(config(4, 4), OverflowPolicy::Reject);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let flush = writer.flush(deadline());
    writer.record(2).await.unwrap();
    flush.await.unwrap();
    assert_eq!(*batches.lock().unwrap(), [vec![1, 2]]);
    assert_eq!(writer.snapshot().persisted, 2);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn concurrent_flush_timeout_does_not_cancel_another_waiters_owned_write() {
    let gate = Arc::new(Semaphore::new(0));
    let block = gate.clone();
    let writer = Writer::new(config(2, 2), OverflowPolicy::Reject, None, move |_| {
        let gate = block.clone();
        async move {
            gate.acquire().await.unwrap().forget();
            Ok(())
        }
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let short = writer.flush(Instant::now() + Duration::from_millis(10));
    let long = writer.flush(deadline());
    tokio::pin!(short, long);
    assert!(futures::poll!(&mut short).is_pending());
    assert!(futures::poll!(&mut long).is_pending());
    advance(Duration::from_millis(10)).await;
    assert!(matches!(short.await, Err(BufferFlushError::Deadline)));
    assert!(futures::poll!(&mut long).is_pending());
    assert_eq!(writer.unconfirmed(), [1]);
    gate.add_permits(1);
    long.await.unwrap();
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
}

#[tokio::test(start_paused = true)]
async fn a_flush_started_before_stop_reports_stopped_after_worker_join() {
    let gate = Arc::new(Semaphore::new(0));
    let block = gate.clone();
    let writer = Arc::new(Writer::new(
        config(1, 1),
        OverflowPolicy::Reject,
        None,
        move |_| {
            let gate = block.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(())
            }
        },
    ));
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    writer.stop(Instant::now()).await;
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Stopped)
    ));
}

#[tokio::test(start_paused = true)]
async fn simultaneous_lane_failures_retry_only_safe_records_without_replaying_unknown_commits() {
    let classes = [
        WriteFailureClass::Retryable,
        WriteFailureClass::Permanent,
        WriteFailureClass::UnknownCommit,
    ];
    for batch_class in classes {
        for direct_class in classes {
            simultaneous_lane_failure_contract(batch_class, direct_class).await;
        }
    }
}

async fn simultaneous_lane_failure_contract(
    batch_class: WriteFailureClass,
    direct_class: WriteFailureClass,
) {
    let attempts = Arc::new(Mutex::new([0; 2]));
    let durable = Arc::new(Mutex::new(Vec::new()));
    let (calls, committed) = (attempts.clone(), durable.clone());
    let writer = Writer::new(
        config(2, 2),
        OverflowPolicy::DirectWrite,
        None,
        move |items| {
            let direct = items == [3];
            let lane = usize::from(direct);
            let class = if direct { direct_class } else { batch_class };
            let attempt = {
                let mut calls = calls.lock().unwrap();
                calls[lane] += 1;
                calls[lane]
            };
            // An unknown commit deliberately writes before returning failure: checking only
            // writer counters would miss a duplicate physical insert after an unsafe replay.
            if attempt > 1 || class == WriteFailureClass::UnknownCommit {
                committed.lock().unwrap().extend(items);
            }
            async move {
                if attempt == 1 {
                    Err(WriteFailure::new(
                        class,
                        if direct { "direct" } else { "batch" },
                    ))
                } else {
                    Ok(())
                }
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    writer.record(2).await.unwrap();
    let direct = writer.record(3);
    tokio::pin!(direct);
    assert!(futures::poll!(&mut direct).is_pending());
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    let Err(RecordError::DirectFailed(failure)) = direct.await else {
        panic!("direct failure must reach its original waiter")
    };
    assert_eq!(failure.class, direct_class);
    assert_eq!(writer.unconfirmed(), [1, 2, 3]);
    assert_eq!(*attempts.lock().unwrap(), [1, 1]);
    advance(Duration::from_secs(100)).await;
    settle().await;
    assert_eq!(
        *attempts.lock().unwrap(),
        [1, 1],
        "neither lane retries implicitly"
    );

    writer.retry_failed();
    let all_safe =
        batch_class == WriteFailureClass::Retryable && direct_class == WriteFailureClass::Retryable;
    let result = writer.flush(deadline()).await;
    assert_eq!(result.is_ok(), all_safe);
    let report = writer.stop(deadline()).await;
    let batch_safe = batch_class == WriteFailureClass::Retryable;
    let direct_safe = direct_class == WriteFailureClass::Retryable;
    assert_eq!(
        report.snapshot.persisted,
        2 * u64::from(batch_safe) + u64::from(direct_safe)
    );
    assert_eq!(report.snapshot.direct_persisted, u64::from(direct_safe));
    assert_eq!(
        *attempts.lock().unwrap(),
        [1 + usize::from(batch_safe), 1 + usize::from(direct_safe)]
    );
    let mut expected_unconfirmed = Vec::new();
    if !batch_safe {
        expected_unconfirmed.extend([1, 2]);
    }
    if !direct_safe {
        expected_unconfirmed.push(3);
    }
    assert_eq!(writer.unconfirmed(), expected_unconfirmed);
    let mut expected_durable = Vec::new();
    if batch_class != WriteFailureClass::Permanent {
        expected_durable.extend([1, 2]);
    }
    if direct_class != WriteFailureClass::Permanent {
        expected_durable.push(3);
    }
    let mut actual = durable.lock().unwrap().clone();
    actual.sort_unstable();
    assert_eq!(
        actual, expected_durable,
        "unknown commits must never be replayed"
    );
    writer.retry_failed();
    assert_eq!(writer.unconfirmed(), expected_unconfirmed);
}
