//! What the writer logs about its batch lane (#294).

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::*;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

const FAILED: &str =
    "buffered writer write failed; retrying with backoff while later records of the lane wait";
const FAILED_AGAIN: &str = "buffered writer write failed; retrying with backoff";
const HELD: &str =
    "buffered writer lane is held; its records wait in memory until the write succeeds";
const BLOCKED: &str = "buffered writer lane is blocked until the writer stops; its write may have committed and is not repeated";
const STOPPED: &str = "buffered writer stopped with a failed write; its records stay unconfirmed";
const RECOVERED: &str = "buffered writer lane recovered";

/// The level and message of every event about a lane, in order.
fn lane_events(logs: &CapturedLogs) -> Vec<(Level, String)> {
    logs.events()
        .into_iter()
        .filter(|event| event.field("lane").is_some())
        .map(|event| (event.level, event.message))
        .collect()
}

/// The same, without the DEBUG repeats.
fn alerts(logs: &CapturedLogs) -> Vec<(Level, String)> {
    let mut events = lane_events(logs);
    events.retain(|(level, _)| *level != Level::Debug);
    events
}

/// A writer over batches of `batch` records whose sink runs `write` for every attempt.
fn sink(
    batch: usize,
    replay: SinkReplay,
    write: impl Fn(Vec<usize>) -> Result<(), WriteFailure<&'static str>> + Send + Sync + 'static,
) -> Writer {
    Writer::new(
        config(1024, batch),
        OverflowPolicy::Reject,
        replay,
        None,
        move |items| std::future::ready(write(items)),
    )
}

/// A hold is one WARN, then an ERROR once it has lasted a minute and every five minutes after
/// that, then one INFO. The ERROR carries shapes: the sink's reason and code, sizes and times.
#[tokio::test(start_paused = true)]
async fn a_long_hold_escalates_to_periodic_errors() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let switch = failing.clone();
    let writer = sink(4, SinkReplay::Idempotent, move |_| {
        if !switch.load(Ordering::SeqCst) {
            return Ok(());
        }
        Err(WriteFailure {
            reason: Some("read_only"),
            native_code: Some("sqlstate 25006".to_owned()),
            ..WriteFailure::new(WriteFailureClass::NotCommitted, "SECRET-canary")
        })
    });
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        for item in 0..4 {
            writer.record(item).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(alerts(&logs), [(Level::Warn, FAILED.to_owned())]);
        // Within one backoff of a minute, and of every five minutes after it.
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(alerts(&logs).len(), 2);
        tokio::time::sleep(Duration::from_secs(290)).await;
        assert_eq!(alerts(&logs).len(), 2);
        tokio::time::sleep(Duration::from_secs(16)).await;
        assert_eq!(alerts(&logs).len(), 3);
        failing.store(false, Ordering::SeqCst);
        writer.flush(minute()).await.unwrap();
        writer.stop(deadline()).await;
    })
    .await;
    assert_eq!(
        alerts(&logs),
        [
            (Level::Warn, FAILED.to_owned()),
            (Level::Error, HELD.to_owned()),
            (Level::Error, HELD.to_owned()),
            (Level::Info, RECOVERED.to_owned()),
        ],
        "{}",
        logs.text()
    );
    let events = logs.events();
    let held = events
        .iter()
        .find(|event| event.level == Level::Error)
        .unwrap();
    assert_eq!(held.field("reason"), Some("read_only"));
    assert_eq!(held.field("native_code"), Some("sqlstate 25006"));
    assert_eq!(held.field("records"), Some("1"));
    assert!(held.field("held_ms").unwrap().parse::<u64>().unwrap() >= 60_000);
    assert!(!logs.text().contains("SECRET-canary"), "{}", logs.text());
}

/// A hold of more than a minute that ends once the batch is small enough is no ERROR: only a
/// failed write of one record rules out the batch's size.
#[tokio::test(start_paused = true)]
async fn a_long_hold_without_a_one_record_failure_is_no_error() {
    let writer = Writer::new(
        config(8, 4),
        OverflowPolicy::Reject,
        SinkReplay::Idempotent,
        None,
        |items| async move {
            if items.len() > 1 {
                // Until the attempt limit.
                std::future::pending::<()>().await;
            }
            Ok(())
        },
    );
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        for item in 0..4 {
            writer.record(item).await.unwrap();
        }
        // Four records fail after a minute, two a minute after that.
        tokio::time::sleep(Duration::from_mins(3)).await;
    })
    .await;
    assert_eq!(writer.snapshot().persisted, 4);
    assert_eq!(
        alerts(&logs),
        [
            (Level::Warn, FAILED.to_owned()),
            (Level::Info, RECOVERED.to_owned()),
        ]
    );
}

/// A sink panic is a bug to fix: an ERROR at once, not after a minute, and not per retry.
#[tokio::test(start_paused = true)]
async fn a_sink_panic_is_an_error_at_once() {
    let writer = sink(1, SinkReplay::Idempotent, |_| panic!("sink panicked"));
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        tokio::time::sleep(Duration::from_mins(4)).await;
    })
    .await;
    assert_eq!(alerts(&logs), [(Level::Error, HELD.to_owned())]);
}

/// The first panic of a hold is an ERROR even right after the hold's own ERROR.
#[tokio::test(start_paused = true)]
async fn a_panic_during_a_long_hold_is_an_error_of_its_own() {
    let panics = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switch = panics.clone();
    let writer = sink(1, SinkReplay::Idempotent, move |_| {
        assert!(!switch.load(Ordering::SeqCst), "sink panicked");
        Err(WriteFailure::new(WriteFailureClass::NotCommitted, "down"))
    });
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        tokio::time::sleep(Duration::from_secs(70)).await;
        panics.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_mins(1)).await;
    })
    .await;
    assert_eq!(
        alerts(&logs),
        [
            (Level::Warn, FAILED.to_owned()),
            (Level::Error, HELD.to_owned()),
            (Level::Error, HELD.to_owned()),
        ]
    );
}

/// An overflow record that recovers after a failure its caller got is no news.
#[tokio::test(start_paused = true)]
async fn a_direct_recovery_is_logged_only_after_an_alert() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let writer = Writer::new(
        config(1, 8),
        OverflowPolicy::DirectWrite,
        SinkReplay::Idempotent,
        None,
        move |_| {
            let first = attempts.fetch_add(1, Ordering::SeqCst) == 0;
            std::future::ready(if first {
                Err(WriteFailure::new(WriteFailureClass::NotCommitted, "once"))
            } else {
                Ok(())
            })
        },
    );
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        assert!(writer.record(2).await.is_err());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(writer.snapshot().direct_persisted, 1);
    })
    .await;
    assert_eq!(alerts(&logs), []);
}

/// A batch size the sink never accepts fails again each time it grows back. Only the first
/// failure of that run warns; the probes are DEBUG.
#[tokio::test(start_paused = true)]
async fn a_batch_size_that_keeps_failing_warns_once() {
    let writer = sink(8, SinkReplay::Idempotent, |items| {
        if items.len() > 4 {
            return Err(WriteFailure::new(WriteFailureClass::NotCommitted, "size"));
        }
        Ok(())
    });
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        for item in 0..200 {
            writer.record(item).await.unwrap();
        }
        writer.flush(minute()).await.unwrap();
    })
    .await;
    assert_eq!(writer.snapshot().persisted, 200);
    let failures = lane_events(&logs)
        .iter()
        .filter(|(_, message)| message != RECOVERED)
        .count();
    assert!(failures > 2, "the size was probed again: {failures}");
    assert_eq!(
        alerts(&logs),
        [
            (Level::Warn, FAILED.to_owned()),
            (Level::Info, RECOVERED.to_owned()),
        ],
        "{}",
        logs.text()
    );
}

/// A batch that fails and whose retries fail logs one WARN and DEBUG repeats; the first batch
/// persisted after that logs one INFO. The sink's error is never logged.
#[tokio::test(start_paused = true)]
async fn batch_failures_are_edge_triggered_with_an_info_on_recovery() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let sink_attempts = attempts.clone();
    let writer = Writer::new(
        config(4, 1),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        None,
        move |_| {
            let attempt = sink_attempts.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 3 {
                    Err(WriteFailure::new(
                        WriteFailureClass::NotCommitted,
                        "SECRET-sink-error-canary",
                    ))
                } else {
                    Ok(())
                }
            }
        },
    );
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        writer.flush(minute()).await.unwrap();
        // A second persisted batch is no recovery.
        writer.record(2).await.unwrap();
        writer.flush(deadline()).await.unwrap();
        writer.stop(deadline()).await;
    })
    .await;
    assert_eq!(attempts.load(Ordering::SeqCst), 5);
    assert_eq!(
        lane_events(&logs),
        [
            (Level::Warn, FAILED.to_owned()),
            (Level::Debug, FAILED_AGAIN.to_owned()),
            (Level::Debug, FAILED_AGAIN.to_owned()),
            (Level::Info, RECOVERED.to_owned()),
        ],
        "{}",
        logs.text()
    );
    for failure in logs
        .events()
        .iter()
        .filter(|event| event.message == FAILED || event.message == FAILED_AGAIN)
    {
        assert_eq!(failure.field("class"), Some("not_committed"));
        assert_eq!(failure.field("cause"), Some("persistence"));
        assert_eq!(failure.field("records"), Some("1"));
    }
    assert!(
        !logs.text().contains("SECRET-sink-error-canary"),
        "{}",
        logs.text()
    );
}

/// A lane that is never written again is an ERROR. What a drain could not write is one WARN at its
/// end, however often it tried.
#[tokio::test(start_paused = true)]
async fn a_blocked_lane_is_an_error_and_a_failed_drain_a_warning() {
    for (class, expected) in [
        (
            WriteFailureClass::UnknownCommit,
            vec![(Level::Error, BLOCKED.to_owned())],
        ),
        (
            WriteFailureClass::NotCommitted,
            vec![
                (Level::Warn, FAILED.to_owned()),
                (Level::Warn, STOPPED.to_owned()),
            ],
        ),
    ] {
        let writer = sink(1, SinkReplay::NotIdempotent, move |_| {
            Err(WriteFailure::new(class, "failed"))
        });
        let logs = CapturedLogs::new();
        logs.capture_future(async {
            writer.start().await.unwrap();
            writer.record(1).await.unwrap();
            settle().await;
            writer.stop(deadline()).await;
        })
        .await;
        assert_eq!(alerts(&logs), expected, "{class:?}");
    }
}

/// A direct write's failure goes back to its caller, so the writer does not log it.
#[tokio::test]
async fn a_failed_direct_write_is_returned_not_logged() {
    let writer = Writer::new(
        config(1, 8),
        OverflowPolicy::DirectWrite,
        SinkReplay::NotIdempotent,
        None,
        |batch| async move {
            if batch == [2] {
                Err(WriteFailure::new(WriteFailureClass::NotCommitted, "direct"))
            } else {
                Ok(())
            }
        },
    );
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        writer.record(1).await.unwrap();
        assert!(matches!(
            writer.record(2).await,
            Err(RecordError::DirectFailed(_))
        ));
    })
    .await;
    assert!(
        logs.events()
            .iter()
            .all(|event| event.level != Level::Warn && event.level != Level::Error),
        "{}",
        logs.text()
    );
}

/// The first event the bounded observer channel drops is logged once, at DEBUG.
#[tokio::test]
async fn the_first_dropped_observer_event_is_logged_once() {
    let (events, _receiver) = mpsc::channel(1);
    let writer = Writer::new(
        config(8, 8),
        OverflowPolicy::Reject,
        SinkReplay::NotIdempotent,
        Some(events),
        |_| async { Ok(()) },
    );
    let logs = CapturedLogs::new();
    logs.capture_future(async {
        writer.start().await.unwrap();
        for record in 0..4 {
            writer.record(record).await.unwrap();
        }
    })
    .await;
    assert_eq!(writer.snapshot().observer_events_dropped, 3);
    let dropped = logs
        .events()
        .into_iter()
        .filter(|event| {
            event
                .message
                .starts_with("buffered writer observer event dropped")
        })
        .collect::<Vec<_>>();
    assert_eq!(dropped.len(), 1, "{}", logs.text());
    assert_eq!(dropped[0].level, Level::Debug);
}
