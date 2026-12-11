//! Holding a failed write: order, backoff, batch halving, the attempt limit, overflow, flush
//! deadlines and shutdown during a backoff.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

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

/// An idempotent writer whose sink fails attempt `n` (from 0) with `script(n, items)`.
fn scripted(
    config: BufferedBatchConfig,
    overflow: OverflowPolicy,
    script: impl Fn(usize, &[usize]) -> Option<WriteFailureClass> + Send + Sync + 'static,
) -> (Writer, Seen) {
    let seen = Seen::default();
    let sink = seen.clone();
    let writer = Writer::new(
        config,
        overflow,
        SinkReplay::Idempotent,
        None,
        move |items| {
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
        },
    );
    (writer, seen)
}

#[tokio::test(start_paused = true)]
async fn an_outage_is_ridden_out_in_order_without_a_product_call() {
    let (writer, seen) = scripted(config(8, 2), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 40).then_some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    for item in 0..5 {
        writer.record(item).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert_eq!(seen.stored(), [0, 1, 2, 3, 4]);
    let attempts = seen.attempts();
    assert_eq!(attempts[0], [0, 1]);
    assert!(
        attempts[1..=40].iter().all(|items| *items == [0]),
        "a batch of two is halved to its first record: {attempts:?}"
    );
    assert_eq!(attempts[41..], [[1], [2], [3], [4]]);
    let snapshot = writer.snapshot();
    assert_eq!((snapshot.persisted, snapshot.queued), (5, 0));
    assert!(snapshot.batch_failure.is_none() && snapshot.batch_retry.is_none());
    writer.stop(deadline()).await;
}

/// The rest of a halved batch is due at once, and takes no record admitted after the batch: that
/// one waits for its own delay.
#[tokio::test(start_paused = true)]
async fn the_rest_of_a_halved_batch_follows_at_once_without_later_records() {
    let (writer, seen) = scripted(config(16, 5), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 1).then_some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    for item in 0..5 {
        writer.record(item).await.unwrap();
    }
    settle().await;
    writer.record(5).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        seen.attempts(),
        [vec![0, 1, 2, 3, 4], vec![0, 1], vec![2, 3], vec![4]]
    );
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(seen.stored(), [0, 1, 2, 3, 4, 5]);
    writer.stop(deadline()).await;
}

#[tokio::test(start_paused = true)]
async fn the_wait_doubles_with_jitter_up_to_five_seconds() {
    let (writer, seen) = scripted(config(1, 1), OverflowPolicy::Reject, |_, _| {
        Some(WriteFailureClass::NotCommitted)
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

/// The same for an unknown commit: an idempotent sink gets the records again without end.
#[tokio::test(start_paused = true)]
async fn an_idempotent_sink_rides_out_unknown_commits() {
    let (writer, seen) = scripted(config(1, 1), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 40).then_some(WriteFailureClass::UnknownCommit)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    tokio::time::sleep(Duration::from_secs(30)).await;
    let snapshot = writer.snapshot();
    assert_eq!(snapshot.batch_may_have_committed, 1);
    assert!(snapshot.batch_held_for.unwrap() >= Duration::from_secs(29));
    assert!(snapshot.oldest_pending_age.unwrap() >= Duration::from_secs(30));
    assert_eq!(snapshot.retries, seen.count() as u64 - 1);
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert_eq!((seen.stored(), seen.count()), (vec![1], 41));
    let snapshot = writer.stop(deadline()).await.snapshot;
    assert_eq!((snapshot.persisted, snapshot.retries), (1, 40));
    assert_eq!(snapshot.batch_may_have_committed, 0);
    assert!(snapshot.batch_held_for.is_none() && snapshot.oldest_pending_age.is_none());
}

/// Each failure halves the batch down to one record; eight stored batches in a row double it.
#[tokio::test(start_paused = true)]
async fn a_failing_batch_is_halved_and_grows_back() {
    let (writer, seen) = scripted(config(1024, 16), OverflowPolicy::Reject, |attempt, _| {
        (attempt < 5).then_some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    for item in 0..300 {
        writer.record(item).await.unwrap();
    }
    writer.flush(minute()).await.unwrap();
    let sizes: Vec<usize> = seen.attempts().iter().map(Vec::len).collect();
    let mut expected = vec![16, 8, 4, 2, 1];
    for size in [1, 2, 4, 8] {
        expected.extend([size; 8]);
    }
    assert_eq!(sizes[..expected.len()], expected);
    assert_eq!(sizes[expected.len()], 16);
    assert_eq!(seen.stored(), (0..300).collect::<Vec<_>>(), "in order");
    writer.stop(deadline()).await;
}

/// A record the sink always refuses holds the batch lane, the records before it stored; nothing
/// is set aside, and the overflow slot still works.
#[tokio::test(start_paused = true)]
async fn a_refused_record_holds_the_batch_lane_until_the_sink_accepts_it() {
    let accepts = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted = accepts.clone();
    let (writer, seen) = scripted(
        config(4, 4),
        OverflowPolicy::DirectWrite,
        move |_, items| {
            (items.contains(&13) && !accepted.load(Ordering::SeqCst))
                .then_some(WriteFailureClass::NotCommitted)
        },
    );
    writer.start().await.unwrap();
    for item in [1, 2, 13, 4] {
        writer.record(item).await.unwrap();
    }
    tokio::time::sleep(Duration::from_mins(30)).await;
    assert_eq!(seen.stored(), [1, 2]);
    assert_eq!(writer.unconfirmed(), [13, 4]);
    for item in [5, 6] {
        assert_eq!(writer.record(item).await.unwrap(), RecordAdmission::Queued);
    }
    assert_eq!(
        writer.record(7).await.unwrap(),
        RecordAdmission::DirectPersisted
    );
    accepts.store(true, Ordering::SeqCst);
    writer.flush(minute()).await.unwrap();
    assert_eq!(seen.stored(), [1, 2, 7, 13, 4, 5, 6]);
    writer.stop(deadline()).await;
}

/// A sink that takes a second per record never stores 100 of them within the attempt limit;
/// halving gets below it, so the writer goes on.
#[tokio::test(start_paused = true)]
async fn a_slow_sink_gets_batches_it_finishes_in_time() {
    let stored = Arc::new(Mutex::new(Vec::new()));
    let storing = stored.clone();
    let writer = Writer::new(
        config(1024, 100),
        OverflowPolicy::Reject,
        SinkReplay::Idempotent,
        None,
        move |items| {
            let stored = storing.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(items.len() as u64)).await;
                stored.lock().unwrap().extend(items);
                Ok(())
            }
        },
    );
    writer.start().await.unwrap();
    for item in 0..1000 {
        writer.record(item).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(60_010)).await;
    let failure = writer.snapshot().batch_failure.expect("100 s is too long");
    assert_eq!(failure.class, WriteFailureClass::UnknownCommit);
    assert!(matches!(failure.cause, WriteFailureCause::TimedOut));
    writer
        .flush(Instant::now() + Duration::from_mins(30))
        .await
        .unwrap();
    assert_eq!(*stored.lock().unwrap(), (0..1000).collect::<Vec<_>>());
    writer.stop(deadline()).await;
}

/// The limit is exactly a minute, and only for a sink whose dropped write may be repeated.
#[tokio::test(start_paused = true)]
async fn only_an_idempotent_sink_has_an_attempt_limit() {
    for (replay, seconds, timed_out) in [
        (SinkReplay::Idempotent, 59, false),
        (SinkReplay::Idempotent, 61, true),
        (SinkReplay::NotIdempotent, 3_600, false),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let called = calls.clone();
        let writer = Writer::new(
            config(1, 1),
            OverflowPolicy::Reject,
            replay,
            None,
            move |_| {
                called.fetch_add(1, Ordering::SeqCst);
                async move {
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    Ok(())
                }
            },
        );
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        tokio::time::sleep(Duration::from_secs(seconds + 10)).await;
        assert_eq!(writer.snapshot().persisted, u64::from(!timed_out));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1 + usize::from(timed_out),
            "{replay:?} {seconds} s"
        );
        writer.stop(Instant::now()).await;
    }
}

#[tokio::test(start_paused = true)]
async fn refused_records_are_counted_by_reason() {
    let (writer, _) = scripted(config(1, 9), OverflowPolicy::Reject, |_, _| None);
    assert!(writer.record(0).await.is_err());
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    for item in 2..5 {
        assert!(writer.record(item).await.is_err());
    }
    let refused = writer.stop(deadline()).await.snapshot.refused;
    assert_eq!(
        refused,
        RecordRefusals {
            full: 3,
            not_running: 1
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_direct_write_returns_at_once_and_is_retried_in_the_background() {
    let (writer, seen) = scripted(config(1, 9), OverflowPolicy::DirectWrite, |attempt, _| {
        (attempt < 2).then_some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    let before = Instant::now();
    let Err(RecordError::DirectFailed(failure)) = writer.record(2).await else {
        panic!("the first failure reaches the caller")
    };
    assert_eq!(failure.class, WriteFailureClass::NotCommitted);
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
            (attempt < 3 && items[0] == 1).then_some(WriteFailureClass::NotCommitted)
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
        (attempt < 3).then_some(WriteFailureClass::NotCommitted)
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
        Some(WriteFailureClass::NotCommitted),
        "the failure behind a missed deadline is in the snapshot"
    );
    let retry = snapshot.batch_retry.unwrap();
    assert_eq!(retry.failures, 1);
    assert!(retry.next_attempt_at > Instant::now());
    writer.flush(start + Duration::from_secs(5)).await.unwrap();
    assert_eq!(seen.stored(), [1]);
    writer.stop(deadline()).await;
}

/// A drain starts both lanes' retries at once and repeats them every 250 ms, not after their long
/// backoff, until they succeed or its deadline passes.
#[tokio::test(start_paused = true)]
async fn a_drain_retries_until_its_deadline() {
    for recovers in [true, false] {
        // Both lanes fail twice (batch `[1]`, direct `[2]`), so each is in its second backoff;
        // then twice more each while draining.
        let (writer, seen) = scripted(
            config(1, 1),
            OverflowPolicy::DirectWrite,
            move |attempt, _| (attempt < 8 || !recovers).then_some(WriteFailureClass::NotCommitted),
        );
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        assert!(writer.record(2).await.is_err());
        while seen.count() < 4 {
            advance(Duration::from_millis(1)).await;
            settle().await;
        }
        let before = Instant::now();
        // Between two retries, so no write is interrupted.
        let budget = Duration::from_millis(60_100);
        let report = writer.stop(before + budget).await;
        let took = Instant::now() - before;
        assert_eq!(
            report.drain,
            if recovers {
                DrainDeadline::Met
            } else {
                DrainDeadline::Elapsed
            }
        );
        let snapshot = report.snapshot;
        assert_eq!((snapshot.batch_retry, snapshot.direct_retry), (None, None));
        if recovers {
            assert!(took < Duration::from_millis(600), "{took:?}");
            assert_eq!((seen.count(), snapshot.persisted), (10, 2));
            assert_eq!(writer.unconfirmed(), [] as [usize; 0]);
        } else {
            assert!(took >= budget, "{took:?}");
            assert!(seen.count() > 400, "{}", seen.count());
            assert_eq!(snapshot.persisted, 0);
            assert_eq!(writer.unconfirmed(), [1, 2]);
            for failure in [snapshot.batch_failure, snapshot.direct_failure] {
                assert_eq!(failure.unwrap().class, WriteFailureClass::NotCommitted);
            }
        }
    }
}

/// One failed batch does not end a drain with time left: its halves are written.
#[tokio::test(start_paused = true)]
async fn a_batch_that_fails_while_draining_is_halved_and_stored() {
    let (writer, seen) = scripted(config(8, 8), OverflowPolicy::Reject, |_, items| {
        (items.len() > 2).then_some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    for item in 0..7 {
        writer.record(item).await.unwrap();
    }
    let report = writer.stop(minute()).await;
    assert_eq!(
        (report.snapshot.persisted, report.drain),
        (7, DrainDeadline::Met)
    );
    assert_eq!(seen.stored(), (0..7).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn an_expired_stop_during_a_backoff_reports_the_records_without_another_attempt() {
    let (writer, seen) = scripted(config(2, 1), OverflowPolicy::Reject, |_, _| {
        Some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    writer.record(2).await.unwrap();
    settle().await;
    let report = writer.stop(Instant::now()).await;
    assert_eq!(report.drain, DrainDeadline::Elapsed);
    assert_eq!(seen.count(), 1);
    assert_eq!(
        report.snapshot.batch_failure.unwrap().class,
        WriteFailureClass::NotCommitted,
        "no write was interrupted, so the outcome is known"
    );
    assert_eq!(report.snapshot.batch_retry, None);
    assert_eq!(writer.unconfirmed(), [1, 2]);
}

#[tokio::test(start_paused = true)]
async fn a_retry_interrupted_by_stop_is_an_unknown_commit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let writer = Writer::new(
        config(1, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let attempt = called.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt > 0 {
                    std::future::pending::<()>().await;
                }
                Err(WriteFailure::new(
                    WriteFailureClass::NotCommitted,
                    "offline",
                ))
            }
        },
    );
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let report = writer.stop(deadline()).await;
    assert_eq!(report.drain, DrainDeadline::Elapsed);
    let failure = report.snapshot.batch_failure.unwrap();
    assert_eq!(failure.class, WriteFailureClass::UnknownCommit);
    assert!(matches!(failure.cause, WriteFailureCause::Cancelled));
    assert_eq!(writer.unconfirmed(), [1]);
}

/// The first attempt may have committed. Later attempts that committed nothing do not hide that.
#[tokio::test(start_paused = true)]
async fn a_write_that_may_have_committed_stays_marked() {
    // Both lanes: batch `[1, 2, 3, 4]`, direct `[5]`.
    let calls = [AtomicUsize::new(0), AtomicUsize::new(0)];
    let (writer, _) = scripted(
        config(4, 4),
        OverflowPolicy::DirectWrite,
        move |_, items| {
            let lane = usize::from(items == [5]);
            let attempt = calls[lane].fetch_add(1, Ordering::SeqCst);
            match (attempt, items) {
                (0, _) => Some(WriteFailureClass::UnknownCommit),
                (1, [1, 2]) => None,
                _ => Some(WriteFailureClass::NotCommitted),
            }
        },
    );
    writer.start().await.unwrap();
    for item in 1..=4 {
        writer.record(item).await.unwrap();
    }
    assert!(writer.record(5).await.is_err());
    tokio::time::sleep(Duration::from_mins(2)).await;
    let snapshot = writer.stop(deadline()).await.snapshot;
    for failure in [snapshot.batch_failure, snapshot.direct_failure] {
        assert_eq!(failure.unwrap().class, WriteFailureClass::NotCommitted);
    }
    assert_eq!(snapshot.batch_failure_records, 1);
    assert_eq!(snapshot.batch_may_have_committed, 2, "[1, 2] are stored");
    assert_eq!(snapshot.direct_commit, CommitRisk::MayHaveCommitted);
    assert_eq!(writer.unconfirmed(), [3, 4, 5]);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_owner_during_a_backoff_stops_the_retries() {
    let (writer, seen) = scripted(config(1, 1), OverflowPolicy::Reject, |_, _| {
        Some(WriteFailureClass::NotCommitted)
    });
    writer.start().await.unwrap();
    writer.record(1).await.unwrap();
    settle().await;
    drop(writer);
    tokio::time::sleep(Duration::from_mins(1)).await;
    assert_eq!(seen.count(), 1);
}
