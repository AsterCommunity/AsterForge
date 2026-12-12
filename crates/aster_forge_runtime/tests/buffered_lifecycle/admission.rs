//! Error contracts, construction, admission, thresholds, overflow and retained failures.

use super::*;

#[test]
fn public_error_types_preserve_display_and_source_contracts() {
    use std::error::Error;
    let persistence =
        WriteFailure::new(WriteFailureClass::NotCommitted, std::io::Error::other("db"));
    assert!(persistence.to_string().contains("db"));
    assert!(persistence.source().is_some());
    for cause in [
        WriteFailureCause::Panicked,
        WriteFailureCause::TimedOut,
        WriteFailureCause::Cancelled,
        WriteFailureCause::NotAttempted,
    ] {
        let failure = WriteFailure::<std::io::Error> {
            class: WriteFailureClass::UnknownCommit,
            cause,
            reason: None,
            native_code: None,
        };
        assert!(failure.to_string().contains("write failed"));
        assert!(failure.source().is_none());
    }
    assert!(
        RecordError::<u8, std::io::Error>::NotRunning(1)
            .to_string()
            .contains("closed")
    );
    assert!(
        RecordError::<u8, std::io::Error>::Full(1)
            .to_string()
            .contains("capacity")
    );
    let direct: RecordError<u8, std::io::Error> = RecordError::DirectFailed(WriteFailure::new(
        WriteFailureClass::UnknownCommit,
        std::io::Error::other("db"),
    ));
    assert!(direct.to_string().contains("unconfirmed"));
    assert!(direct.source().is_some());
    assert_eq!(
        BufferFlushError::<std::io::Error>::NotStarted.to_string(),
        "writer has not started"
    );
    assert_eq!(
        BufferFlushError::<std::io::Error>::Stopped.to_string(),
        "writer stopped with unconfirmed records"
    );
    assert_eq!(
        BufferFlushError::<std::io::Error>::Deadline.to_string(),
        "flush deadline elapsed; records remain unconfirmed"
    );
    assert!(
        BufferFlushError::Write(WriteFailure::new(
            WriteFailureClass::NotCommitted,
            std::io::Error::other("db"),
        ))
        .source()
        .is_some()
    );
}

#[test]
fn construction_and_drop_work_without_a_tokio_runtime() {
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = Writer::new(
        config(2, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            called.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        },
    );
    assert_eq!(writer.snapshot().state, BufferedWriterState::Created);
    drop(writer);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn startup_admission_and_repeated_stop_boundaries() {
    let (writer, _) = memory(config(2, 1), OverflowPolicy::Reject);
    assert!(matches!(
        writer.record(7).await,
        Err(RecordError::NotRunning(7))
    ));
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::NotStarted)
    ));
    writer.start().await.unwrap();
    assert_eq!(writer.start().await, Err(BufferedWriterState::Running));
    writer.begin_drain();
    assert!(matches!(
        writer.record(8).await,
        Err(RecordError::NotRunning(8))
    ));
    assert_eq!(writer.start().await, Err(BufferedWriterState::Draining));
    for _ in 0..2 {
        let report = writer.stop(deadline()).await;
        assert_eq!(report.snapshot.state, BufferedWriterState::Stopped);
        assert_eq!(report.snapshot.persisted, 0);
    }
    assert_eq!(writer.start().await, Err(BufferedWriterState::Stopped));
    let (never_started, _) = memory(config(1, 1), OverflowPolicy::Reject);
    assert_eq!(
        never_started.stop(deadline()).await.snapshot.state,
        BufferedWriterState::Stopped
    );
    assert_eq!(
        never_started.start().await,
        Err(BufferedWriterState::Stopped)
    );
}

#[tokio::test(start_paused = true)]
async fn threshold_chunking_delay_and_manual_flush_reset() {
    let (writer, batches) = memory(config(8, 3), OverflowPolicy::Reject);
    writer.start().await.unwrap();
    for i in 0..7 {
        assert_eq!(writer.record(i).await.unwrap(), RecordAdmission::Queued);
    }
    settle().await;
    assert_eq!(*batches.lock().unwrap(), vec![vec![0, 1, 2], vec![3, 4, 5]]);
    advance(Duration::from_secs(9)).await;
    settle().await;
    assert_eq!(writer.snapshot().queued, 1);
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(writer.snapshot().persisted, 7);
    writer.record(7).await.unwrap();
    writer.flush(deadline()).await.unwrap();
    advance(Duration::from_secs(9)).await;
    writer.record(8).await.unwrap();
    settle().await;
    advance(Duration::from_secs(1)).await;
    settle().await;
    assert_eq!(
        writer.snapshot().queued,
        1,
        "previous partial-batch timer must not flush new records"
    );
    advance(Duration::from_secs(9)).await;
    settle().await;
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 9);
}

#[tokio::test(start_paused = true)]
async fn zero_bounds_and_zero_delay_normalize_without_hanging() {
    let (writer, batches) = memory(
        BufferedBatchConfig::new(0, 0, Duration::ZERO),
        OverflowPolicy::Reject,
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    assert!(matches!(writer.record(2).await, Err(RecordError::Full(2))));
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 1);
    assert_eq!(*batches.lock().unwrap(), vec![vec![1]]);
}

#[tokio::test(start_paused = true)]
async fn direct_overflow_acknowledges_only_the_direct_record() {
    let (writer, batches) = memory(config(1, 10), OverflowPolicy::DirectWrite);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    assert_eq!(
        writer.record(2).await.unwrap(),
        RecordAdmission::DirectPersisted
    );
    assert_eq!(*batches.lock().unwrap(), vec![vec![2]]);
    let snapshot = writer.snapshot();
    assert_eq!(
        (
            snapshot.queued,
            snapshot.direct_pending,
            snapshot.persisted,
            snapshot.direct_persisted
        ),
        (1, 0, 1, 1)
    );
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
}

#[tokio::test(start_paused = true)]
async fn an_unknown_commit_of_a_sink_that_is_not_idempotent_is_never_written_again() {
    let class = WriteFailureClass::UnknownCommit;
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = Writer::new(
        config(4, 2),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            called.fetch_add(1, Ordering::SeqCst);
            async move { Err(WriteFailure::new(class, "native-error")) }
        },
    );
    writer.start().await.unwrap();
    writer.record(10).await.unwrap();
    writer.record(11).await.unwrap();
    let Err(BufferFlushError::Write(failure)) = writer.flush(deadline()).await else {
        panic!("expected write failure")
    };
    assert_eq!(failure.class, class);
    let WriteFailureCause::Persistence(source) = failure.cause else {
        panic!("lost original error")
    };
    assert_eq!(*source, "native-error");
    advance(Duration::from_secs(100)).await;
    settle().await;
    let snapshot = writer.snapshot();
    assert!(snapshot.batch_failure.is_some());
    assert_eq!((snapshot.batch_retry, snapshot.persisted), (None, 0));
    let report = writer.stop(deadline()).await;
    assert_eq!(report.drain, DrainDeadline::Met);
    assert_eq!(report.snapshot.queued, 2);
    assert_eq!(writer.unconfirmed(), [10, 11]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn successful_chunks_are_not_replayed_after_later_chunk_failure() {
    let (send, mut events) = mpsc::channel(10);
    let writer = Writer::new(
        config(5, 2),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        Some(send),
        |items| async move {
            if items.contains(&2) {
                Err(WriteFailure::new(
                    WriteFailureClass::UnknownCommit,
                    "bad chunk",
                ))
            } else {
                Ok(())
            }
        },
    );
    writer.start().await.unwrap();
    for i in 0..5 {
        writer.record(i).await.unwrap();
    }
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    assert_eq!(writer.snapshot().persisted, 2);
    assert_eq!(writer.unconfirmed(), [2, 3, 4]);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| e == BufferedWriterEvent::BatchPersisted)
    );
    writer.stop(deadline()).await;
}

/// How the first attempt of the slow batch ends, once its gate opens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlowAttempt {
    Succeeds,
    Fails,
}

/// A sink whose first attempt of the batch `[slow]` waits for `gate`, then ends as `attempt` says.
fn gated(
    capacity: usize,
    batch: usize,
    gate: Arc<Semaphore>,
    slow: usize,
    attempt: SlowAttempt,
) -> (Writer, Arc<Mutex<Vec<Vec<usize>>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let attempts = seen.clone();
    let writer = Writer::new(
        config(capacity, batch),
        OverflowPolicy::DirectWrite,
        SinkReplay::Idempotent,
        None,
        move |records| {
            let gate = gate.clone();
            let first = !attempts.lock().unwrap().contains(&records);
            attempts.lock().unwrap().push(records.clone());
            async move {
                if records == [slow] && first {
                    gate.acquire().await.unwrap().forget();
                }
                if attempt == SlowAttempt::Fails && records == [slow] && first {
                    return Err(WriteFailure::new(WriteFailureClass::NotCommitted, "slow"));
                }
                Ok(())
            }
        },
    );
    (writer, seen)
}

/// A direct write waiting behind a batch that does not end: the caller gets `DirectPending`
/// after five seconds, the next record `Full` at once, and the record is written once later.
#[tokio::test(start_paused = true)]
async fn a_direct_write_behind_a_slow_batch_returns_after_the_wait() {
    let gate = Arc::new(Semaphore::new(0));
    let (writer, seen) = gated(1, 1, gate.clone(), 1, SlowAttempt::Succeeds);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    let before = Instant::now();
    assert!(matches!(
        writer.record(2).await,
        Err(RecordError::DirectPending)
    ));
    assert_eq!(Instant::now() - before, Duration::from_secs(5));
    assert_eq!(writer.snapshot().direct_pending, 1);
    let at = Instant::now();
    assert!(matches!(writer.record(3).await, Err(RecordError::Full(3))));
    assert_eq!(Instant::now(), at, "the slot is taken: Full at once");
    gate.add_permits(1);
    let snapshot = writer.stop(minute()).await.snapshot;
    assert_eq!((snapshot.persisted, snapshot.direct_persisted), (2, 1));
    assert_eq!(*seen.lock().unwrap(), vec![vec![1], vec![2]]);
}

/// A direct attempt that takes long itself: the caller leaves after five seconds; the attempt
/// then fails, and the writer retries the record without a caller and stores it once.
#[tokio::test(start_paused = true)]
async fn a_slow_direct_attempt_returns_after_the_wait_and_is_retried() {
    let gate = Arc::new(Semaphore::new(0));
    let (writer, seen) = gated(1, 9, gate.clone(), 2, SlowAttempt::Fails);
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let before = Instant::now();
    assert!(matches!(
        writer.record(2).await,
        Err(RecordError::DirectPending)
    ));
    assert_eq!(Instant::now() - before, Duration::from_secs(5));
    assert_eq!(*seen.lock().unwrap(), vec![vec![2]], "attempted at once");
    gate.add_permits(1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let snapshot = writer.snapshot();
    assert_eq!((snapshot.direct_pending, snapshot.direct_persisted), (0, 1));
    assert_eq!(snapshot.retries, 1);
    let report = writer.stop(minute()).await.snapshot;
    assert_eq!(report.persisted, 2);
    assert_eq!(*seen.lock().unwrap(), vec![vec![2], vec![2], vec![1]]);
}

/// Polls `future` once, so a record call is admitted without waiting for its write.
async fn admit<F: std::future::Future>(
    future: std::pin::Pin<&mut F>,
) -> std::task::Poll<F::Output> {
    let mut future = future;
    std::future::poll_fn(|context| std::task::Poll::Ready(future.as_mut().poll(context))).await
}

/// When both lanes are ready, the worker alternates them, starting with the overflow lane, so a
/// flood of overflow records cannot starve a queued batch (and the reverse).
#[tokio::test(start_paused = true)]
async fn ready_lanes_alternate_starting_with_the_direct_lane() {
    let gate = Arc::new(Semaphore::new(0));
    let written = Arc::new(Mutex::new(Vec::new()));
    let (sink_gate, sink_written) = (gate.clone(), written.clone());
    let writer = Writer::new(
        config(2, 1),
        OverflowPolicy::DirectWrite,
        SinkReplay::NotIdempotent,
        None,
        move |batch| {
            sink_written.lock().unwrap().push(batch);
            let gate = sink_gate.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(())
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    writer.record(2).await.unwrap();
    // The queue is full: 3 takes the overflow lane, admitted before the worker first runs.
    let mut third = std::pin::pin!(writer.record(3));
    assert!(admit(third.as_mut()).await.is_pending());
    settle().await;
    assert_eq!(
        *written.lock().unwrap(),
        vec![vec![3]],
        "both ready: direct first"
    );

    gate.add_permits(1);
    settle().await;
    assert_eq!(
        *written.lock().unwrap(),
        vec![vec![3], vec![1]],
        "only the batch is ready"
    );
    // While the batch writes, 4 takes the freed overflow lane.
    let mut fourth = std::pin::pin!(writer.record(4));
    assert!(admit(fourth.as_mut()).await.is_pending());

    gate.add_permits(1);
    settle().await;
    assert_eq!(
        *written.lock().unwrap(),
        vec![vec![3], vec![1], vec![4]],
        "both ready after a batch: direct"
    );
    gate.add_permits(2);
    settle().await;
    assert_eq!(
        *written.lock().unwrap(),
        vec![vec![3], vec![1], vec![4], vec![2]]
    );
    gate.add_permits(4);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 4);
}
