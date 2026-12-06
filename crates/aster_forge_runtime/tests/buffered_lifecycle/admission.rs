//! Error contracts, construction, admission, thresholds, overflow and retry of failed chunks.

use super::*;

#[test]
fn public_error_types_preserve_display_and_source_contracts() {
    use std::error::Error;
    let persistence = WriteFailure::new(WriteFailureClass::Permanent, std::io::Error::other("db"));
    assert!(persistence.to_string().contains("db"));
    assert!(persistence.source().is_some());
    for cause in [
        WriteFailureCause::Panicked,
        WriteFailureCause::Cancelled,
        WriteFailureCause::NotAttempted,
    ] {
        let failure = WriteFailure::<std::io::Error> {
            class: WriteFailureClass::UnknownCommit,
            cause,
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
            WriteFailureClass::Permanent,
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
    let writer = Writer::new(config(2, 1), OverflowPolicy::Reject, None, move |_| {
        called.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }
    });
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
async fn failures_retain_original_records_and_only_safe_retry_resumes() {
    for class in [
        WriteFailureClass::Retryable,
        WriteFailureClass::Permanent,
        WriteFailureClass::UnknownCommit,
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let called = calls.clone();
        let writer = Writer::new(config(4, 2), OverflowPolicy::Reject, None, move |_| {
            let attempt = called.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    Err(WriteFailure::new(class, "native-error"))
                } else {
                    Ok(())
                }
            }
        });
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
        assert_eq!(writer.unconfirmed(), [10, 11]);
        assert_eq!(writer.snapshot().persisted, 0);
        advance(Duration::from_secs(100)).await;
        settle().await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no failure is retried implicitly"
        );
        writer.retry_failed();
        if class == WriteFailureClass::Retryable {
            writer.flush(deadline()).await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(writer.snapshot().persisted, 2);
        } else {
            assert!(matches!(
                writer.flush(deadline()).await,
                Err(BufferFlushError::Write(_))
            ));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
        let report = writer.stop(deadline()).await;
        assert_eq!(
            report.snapshot.queued,
            if class == WriteFailureClass::Retryable {
                0
            } else {
                2
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn successful_chunks_are_not_replayed_after_later_chunk_failure() {
    let (send, mut events) = mpsc::channel(10);
    let writer = Writer::new(
        config(5, 2),
        OverflowPolicy::Reject,
        Some(send),
        |items| async move {
            if items.contains(&2) {
                Err(WriteFailure::new(WriteFailureClass::Permanent, "bad chunk"))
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

#[tokio::test(start_paused = true)]
async fn direct_failure_retains_bounded_slot_and_can_be_explicitly_retried() {
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = Writer::new(config(1, 9), OverflowPolicy::DirectWrite, None, move |_| {
        let attempt = called.fetch_add(1, Ordering::SeqCst);
        async move {
            if attempt == 0 {
                Err(WriteFailure::new(WriteFailureClass::Retryable, "offline"))
            } else {
                Ok(())
            }
        }
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    assert!(matches!(
        writer.record(2).await,
        Err(RecordError::DirectFailed(_))
    ));
    assert_eq!(writer.unconfirmed(), [1, 2]);
    assert!(matches!(writer.record(3).await, Err(RecordError::Full(3))));
    assert!(matches!(
        writer.flush(deadline()).await,
        Err(BufferFlushError::Write(_))
    ));
    writer.retry_failed();
    writer.flush(deadline()).await.unwrap();
    assert_eq!(writer.snapshot().direct_persisted, 1);
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 2);
}
