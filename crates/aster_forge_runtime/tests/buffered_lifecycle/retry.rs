//! The writer's own retries: order, backoff, the bound on suspect failures, overflow, flush
//! deadlines and shutdown during a backoff.

use super::*;

/// One sink call: when, and with which records.
type Attempt = (Instant, Vec<usize>);

/// What a scripted sink saw: every attempt, and what it stored.
#[derive(Clone, Default)]
struct Seen {
    attempts: Arc<Mutex<Vec<Attempt>>>,
    stored: Arc<Mutex<Vec<usize>>>,
}

impl Seen {
    fn attempts(&self) -> Vec<Vec<usize>> {
        let attempts = self.attempts.lock().unwrap();
        attempts.iter().map(|(_, items)| items.clone()).collect()
    }

    fn count(&self) -> usize {
        self.attempts.lock().unwrap().len()
    }

    /// The waits between consecutive attempts; the scripted sink itself takes no time.
    fn waits(&self) -> Vec<Duration> {
        let attempts = self.attempts.lock().unwrap();
        attempts
            .windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .collect()
    }

    fn stored(&self) -> Vec<usize> {
        self.stored.lock().unwrap().clone()
    }
}

/// A writer whose sink fails attempt `n` (from 0) with `script(n, items)`.
fn scripted(
    config: BufferedBatchConfig,
    overflow: OverflowPolicy,
    script: impl Fn(usize, &[usize]) -> Option<WriteFailureClass> + Send + Sync + 'static,
) -> (Writer, Seen) {
    let seen = Seen::default();
    let sink = seen.clone();
    let writer = Writer::new(config, overflow, None, move |items| {
        let attempt = {
            let mut attempts = sink.attempts.lock().unwrap();
            attempts.push((Instant::now(), items.clone()));
            attempts.len() - 1
        };
        let failure = script(attempt, &items);
        if failure.is_none() {
            sink.stored.lock().unwrap().extend(items);
        }
        async move { failure.map_or(Ok(()), |class| Err(WriteFailure::new(class, "offline"))) }
    });
    (writer, seen)
}

#[tokio::test(start_paused = true)]
async fn an_outage_is_ridden_out_in_order_without_a_product_call() {
    // Far more failures than a suspect write is allowed.
    let (writer, seen) = scripted(config(8, 2), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 40).then_some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    for item in 0..5 {
        writer.record(item).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert_eq!(seen.stored(), [0, 1, 2, 3, 4]);
    let attempts = seen.attempts();
    assert!(
        attempts[..=40].iter().all(|items| *items == [0, 1]),
        "a retry writes exactly the failed records"
    );
    assert_eq!(attempts[41..], [vec![2, 3], vec![4]]);
    let snapshot = writer.snapshot();
    assert_eq!((snapshot.persisted, snapshot.queued), (5, 0));
    assert!(snapshot.batch_failure.is_none() && snapshot.batch_retry.is_none());
    writer.stop(deadline()).await;
}

/// Records admitted during the backoff have room in the failed batch, and still wait for their own.
#[tokio::test(start_paused = true)]
async fn a_retried_partial_batch_takes_no_later_records() {
    let (writer, seen) = scripted(config(8, 4), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 2).then_some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    writer.record(0).await.unwrap();
    writer.record(1).await.unwrap();
    // Past the batch delay, and before the first retry 200 ms later at the earliest.
    tokio::time::sleep(Duration::from_millis(10_050)).await;
    assert_eq!(seen.attempts(), [[0, 1]]);
    writer.record(2).await.unwrap();
    writer.record(3).await.unwrap();
    writer.flush(minute()).await.unwrap();
    assert_eq!(seen.attempts(), [[0, 1], [0, 1], [0, 1], [2, 3]]);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn the_wait_doubles_with_jitter_up_to_five_seconds() {
    let (writer, seen) = scripted(config(1, 1), OverflowPolicy::Reject, |_, _| {
        Some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    tokio::time::sleep(Duration::from_mins(2)).await;
    let waits = seen.waits();
    assert!(waits.len() > 12, "{waits:?}");
    // Timers fire on the next millisecond.
    let tick = Duration::from_millis(1);
    for (index, wait) in waits.iter().enumerate() {
        let nominal = Duration::from_millis(250 << index.min(5)).min(Duration::from_secs(5));
        let longest = (nominal * 120 / 100).min(Duration::from_secs(5)) + tick;
        assert!(
            (nominal * 80 / 100..=longest).contains(wait),
            "wait {index}: {wait:?}"
        );
    }
    assert!(
        waits[5..].iter().any(|wait| *wait != waits[5]),
        "no jitter: {waits:?}"
    );
    drop(writer);
}

#[tokio::test(start_paused = true)]
async fn a_suspect_write_is_given_up_after_ten_failures_and_blocks_its_lane() {
    let (writer, seen) = scripted(config(8, 2), OverflowPolicy::Reject, |_, items| {
        items.contains(&13).then_some(WriteFailureClass::Suspect)
    });
    writer.start().await.unwrap();
    for item in [1, 2, 13, 4, 5, 6] {
        writer.record(item).await.unwrap();
    }
    let Err(BufferFlushError::Write(failure)) = writer.flush(minute()).await else {
        panic!("the poisoned batch must be given up before the deadline")
    };
    assert_eq!(failure.class, WriteFailureClass::Suspect);
    tokio::time::sleep(Duration::from_mins(10)).await;
    assert_eq!(seen.count(), 1 + 10, "{:?}", seen.attempts());
    let snapshot = writer.snapshot();
    assert_eq!(snapshot.batch_retry, None);
    assert_eq!(snapshot.batch_failure_records, 2);
    let report = writer.stop(deadline()).await;
    assert!(!report.deadline_elapsed);
    assert_eq!(seen.count(), 11, "draining does not revive a blocked lane");
    assert_eq!(writer.unconfirmed(), [13, 4, 5, 6]);
    assert_eq!(seen.stored(), [1, 2]);
}

/// A poisoned write that also takes the sink down for a while is still given up: the
/// unavailability between its failures does not clear them.
#[tokio::test(start_paused = true)]
async fn retryable_failures_in_between_do_not_reset_the_suspect_count() {
    let (writer, seen) = scripted(config(1, 1), OverflowPolicy::Reject, |attempt, _| {
        Some(if attempt % 2 == 0 {
            WriteFailureClass::Suspect
        } else {
            WriteFailureClass::Retryable
        })
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    tokio::time::sleep(Duration::from_mins(10)).await;
    assert_eq!(seen.count(), 19);
    assert!(writer.snapshot().batch_retry.is_none());
    writer.stop(deadline()).await;
}

/// The bound counts one write's failures: a success starts the next write from zero.
#[tokio::test(start_paused = true)]
async fn each_write_has_its_own_suspect_budget() {
    let (writer, seen) = scripted(config(8, 1), OverflowPolicy::Reject, |attempt, _| {
        (attempt % 10 != 9).then_some(WriteFailureClass::Suspect)
    });
    writer.start().await.unwrap();
    for item in 0..4 {
        writer.record(item).await.unwrap();
    }
    tokio::time::sleep(Duration::from_mins(10)).await;
    assert_eq!(seen.stored(), [0, 1, 2, 3]);
    assert_eq!(seen.count(), 40);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_direct_write_returns_at_once_and_is_retried_in_the_background() {
    let (writer, seen) = scripted(config(1, 9), OverflowPolicy::DirectWrite, |attempt, _| {
        (attempt < 2).then_some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let before = Instant::now();
    let Err(RecordError::DirectFailed(failure)) = writer.record(2).await else {
        panic!("the first failure reaches the caller")
    };
    assert_eq!(failure.class, WriteFailureClass::Retryable);
    assert_eq!(Instant::now(), before, "a caller never waits for a backoff");
    let snapshot = writer.snapshot();
    assert_eq!(snapshot.direct_pending, 1);
    assert_eq!(snapshot.direct_retry.map(|retry| retry.failures), Some(1));
    assert!(
        matches!(writer.record(3).await, Err(RecordError::Full(3))),
        "the slot stays bounded"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(seen.attempts(), [vec![2], vec![2], vec![2]]);
    let snapshot = writer.snapshot();
    assert_eq!((snapshot.direct_pending, snapshot.direct_persisted), (0, 1));
    assert!(snapshot.direct_failure.is_none());
    assert_eq!(
        writer.record(3).await.unwrap(),
        RecordAdmission::DirectPersisted,
        "the slot is free again"
    );
    assert_eq!(writer.stop(deadline()).await.snapshot.persisted, 3);
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_follows_the_overflow_policy_while_its_batch_is_retried() {
    for policy in [OverflowPolicy::Reject, OverflowPolicy::DirectWrite] {
        let (writer, seen) = scripted(config(2, 2), policy, |attempt, items| {
            (attempt < 3 && items == [1, 2]).then_some(WriteFailureClass::Retryable)
        });
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        writer.record(2).await.unwrap();
        settle().await;
        assert!(writer.snapshot().batch_retry.is_some());
        let before = Instant::now();
        match policy {
            OverflowPolicy::Reject => {
                assert!(matches!(writer.record(3).await, Err(RecordError::Full(3))));
            }
            OverflowPolicy::DirectWrite => assert_eq!(
                writer.record(3).await.unwrap(),
                RecordAdmission::DirectPersisted
            ),
        }
        assert_eq!(Instant::now(), before);
        tokio::time::sleep(Duration::from_secs(5)).await;
        let expected: &[usize] = match policy {
            OverflowPolicy::Reject => &[1, 2],
            OverflowPolicy::DirectWrite => &[3, 1, 2],
        };
        assert_eq!(seen.stored(), expected);
        assert_eq!(writer.record(4).await.unwrap(), RecordAdmission::Queued);
        writer.stop(deadline()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_flush_waits_for_the_retry_as_long_as_its_deadline_allows() {
    let (writer, seen) = scripted(config(4, 4), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 3).then_some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let start = Instant::now();
    let short = Duration::from_millis(100);
    assert!(matches!(
        writer.flush(start + short).await,
        Err(BufferFlushError::Deadline)
    ));
    assert!(Instant::now() >= start + short);
    assert_eq!(seen.count(), 1, "a flush does not shorten the backoff");
    let snapshot = writer.snapshot();
    assert_eq!(
        snapshot.batch_failure.map(|failure| failure.class),
        Some(WriteFailureClass::Retryable),
        "the failure behind a missed deadline is in the snapshot"
    );
    let retry = snapshot.batch_retry.unwrap();
    assert_eq!(retry.failures, 1);
    assert!(retry.next_attempt_at > Instant::now());
    writer.flush(start + Duration::from_secs(5)).await.unwrap();
    assert_eq!(seen.stored(), [1]);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn draining_ends_the_backoff_with_one_last_attempt_per_lane() {
    for recovers in [true, false] {
        // Both lanes fail twice (batch `[1]`, direct `[2]`), so each is in its second backoff.
        let (writer, seen) = scripted(
            config(1, 1),
            OverflowPolicy::DirectWrite,
            move |attempt, _| (attempt < 4 || !recovers).then_some(WriteFailureClass::Retryable),
        );
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        assert!(writer.record(2).await.is_err());
        while seen.count() < 4 {
            advance(Duration::from_millis(1)).await;
            settle().await;
        }
        let before = Instant::now();
        let report = writer.stop(minute()).await;
        assert_eq!(Instant::now(), before, "stop never sits out a backoff");
        assert!(!report.deadline_elapsed);
        assert_eq!(seen.count(), 6);
        let snapshot = report.snapshot;
        assert_eq!((snapshot.batch_retry, snapshot.direct_retry), (None, None));
        if recovers {
            assert_eq!(snapshot.persisted, 2);
            assert_eq!(writer.unconfirmed(), [] as [usize; 0]);
        } else {
            assert_eq!(snapshot.persisted, 0);
            assert_eq!(writer.unconfirmed(), [1, 2]);
            for failure in [snapshot.batch_failure, snapshot.direct_failure] {
                assert_eq!(failure.unwrap().class, WriteFailureClass::Retryable);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_expired_stop_during_a_backoff_reports_the_records_without_another_attempt() {
    let (writer, seen) = scripted(config(2, 1), OverflowPolicy::Reject, |_, _| {
        Some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    writer.record(2).await.unwrap();
    settle().await;
    let report = writer.stop(Instant::now()).await;
    assert!(report.deadline_elapsed);
    assert_eq!(seen.count(), 1);
    assert_eq!(
        report.snapshot.batch_failure.unwrap().class,
        WriteFailureClass::Retryable,
        "no write was interrupted, so the outcome is known"
    );
    assert_eq!(report.snapshot.batch_retry, None);
    assert_eq!(writer.unconfirmed(), [1, 2]);
}

#[tokio::test(start_paused = true)]
async fn a_retry_interrupted_by_stop_is_an_unknown_commit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = Writer::new(config(1, 1), OverflowPolicy::Reject, None, move |_| {
        let attempt = called.fetch_add(1, Ordering::SeqCst);
        async move {
            if attempt > 0 {
                std::future::pending::<()>().await;
            }
            Err(WriteFailure::new(WriteFailureClass::Retryable, "offline"))
        }
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let report = writer.stop(deadline()).await;
    assert!(report.deadline_elapsed);
    let failure = report.snapshot.batch_failure.unwrap();
    assert_eq!(failure.class, WriteFailureClass::UnknownCommit);
    assert!(matches!(failure.cause, WriteFailureCause::Cancelled));
    assert_eq!(writer.unconfirmed(), [1]);
}

/// The first attempt may have committed. A later attempt that committed nothing decides whether
/// the write is retried, but the report must not claim that for the write as a whole.
#[tokio::test(start_paused = true)]
async fn a_write_that_may_have_committed_stays_suspect() {
    for later in [WriteFailureClass::Retryable, WriteFailureClass::Permanent] {
        // Both lanes: batch `[1]`, direct `[2]`.
        let calls = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let (writer, seen) = scripted(
            config(1, 1),
            OverflowPolicy::DirectWrite,
            move |_, items| {
                let attempt = calls[items[0] - 1].fetch_add(1, Ordering::SeqCst);
                Some(if attempt == 0 {
                    WriteFailureClass::Suspect
                } else {
                    later
                })
            },
        );
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        assert!(writer.record(2).await.is_err());
        tokio::time::sleep(Duration::from_mins(2)).await;
        let retried = later == WriteFailureClass::Retryable;
        assert_eq!(writer.snapshot().batch_retry.is_some(), retried);
        assert_eq!(writer.snapshot().direct_retry.is_some(), retried);
        if retried {
            assert!(seen.count() > 2 * 10, "the outage is still retried");
        } else {
            assert_eq!(seen.count(), 2 * 2, "a rejection ends the retries");
        }
        let snapshot = writer.stop(deadline()).await.snapshot;
        for failure in [snapshot.batch_failure, snapshot.direct_failure] {
            assert_eq!(failure.unwrap().class, WriteFailureClass::Suspect);
        }
        assert_eq!(writer.unconfirmed(), [1, 2]);
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_the_owner_during_a_backoff_stops_the_retries() {
    let (writer, seen) = scripted(config(1, 1), OverflowPolicy::Reject, |_, _| {
        Some(WriteFailureClass::Retryable)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    drop(writer);
    tokio::time::sleep(Duration::from_mins(1)).await;
    assert_eq!(seen.count(), 1);
}
