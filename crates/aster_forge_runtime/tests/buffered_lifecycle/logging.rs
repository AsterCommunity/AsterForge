//! What the writer logs about its batch lane (#294).

use super::*;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

const FAILED: &str =
    "buffered writer batch write failed; retrying with backoff while later batches wait";
const FAILED_AGAIN: &str = "buffered writer batch write failed again; retrying with backoff";
const BLOCKED: &str = "buffered writer batch write failed and is not retried; its records stay queued and later batches wait";

/// The level and message of every event about a lane's writes, in order.
fn lane_events(logs: &CapturedLogs) -> Vec<(Level, String)> {
    logs.events()
        .into_iter()
        .filter(|event| {
            event.message.starts_with("buffered writer batch write")
                || event.message.starts_with("buffered writer direct write")
        })
        .map(|event| (event.level, event.message))
        .collect()
}

/// A batch that fails and whose retries fail logs one WARN and DEBUG repeats; the first batch
/// persisted after that logs one INFO. The sink's error is never logged.
#[tokio::test(start_paused = true)]
async fn batch_failures_are_edge_triggered_with_an_info_on_recovery() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let sink_attempts = attempts.clone();
    let writer = Writer::new(config(4, 1), OverflowPolicy::Reject, None, move |_| {
        let attempt = sink_attempts.fetch_add(1, Ordering::SeqCst);
        async move {
            if attempt < 3 {
                Err(WriteFailure::new(
                    WriteFailureClass::Retryable,
                    "SECRET-sink-error-canary",
                ))
            } else {
                Ok(())
            }
        }
    });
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
            (
                Level::Info,
                "buffered writer batch writes recovered".to_owned()
            ),
        ],
        "{}",
        logs.text()
    );
    for failure in logs
        .events()
        .iter()
        .filter(|event| event.message == FAILED || event.message == FAILED_AGAIN)
    {
        assert_eq!(failure.field("class"), Some("retryable"));
        assert_eq!(failure.field("cause"), Some("persistence"));
        assert_eq!(failure.field("batch"), Some("1"));
    }
    assert!(
        !logs.text().contains("SECRET-sink-error-canary"),
        "{}",
        logs.text()
    );
}

/// A run of retries that ends in a blocked lane warns again: nothing else would say that the
/// writer stopped trying.
#[tokio::test(start_paused = true)]
async fn a_lane_that_stops_being_retried_warns_once_more() {
    for direct in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let writer = Writer::new(
            config(1, 8),
            OverflowPolicy::DirectWrite,
            None,
            move |items| {
                let fails = direct == (items == [2]);
                let attempt = if fails {
                    attempts.fetch_add(1, Ordering::SeqCst)
                } else {
                    0
                };
                async move {
                    match (fails, attempt) {
                        (false, _) => Ok(()),
                        (true, 0 | 1) => Err(WriteFailure::new(WriteFailureClass::Retryable, "a")),
                        (true, _) => Err(WriteFailure::new(WriteFailureClass::Permanent, "b")),
                    }
                }
            },
        );
        let logs = CapturedLogs::new();
        logs.capture_future(async {
            writer.start().await.unwrap();
            writer.record(1).await.unwrap();
            assert_eq!(writer.record(2).await.is_err(), direct);
            assert!(matches!(
                writer.flush(minute()).await,
                Err(BufferFlushError::Write(_))
            ));
            writer.stop(deadline()).await;
        })
        .await;
        let expected = if direct {
            // The first failure went back to the caller.
            vec![
                (
                    Level::Debug,
                    "buffered writer direct write failed again; retrying with backoff".to_owned(),
                ),
                (
                    Level::Warn,
                    "buffered writer direct write failed and is not retried; its record keeps the overflow slot".to_owned(),
                ),
            ]
        } else {
            vec![
                (Level::Warn, FAILED.to_owned()),
                (Level::Debug, FAILED_AGAIN.to_owned()),
                (Level::Warn, BLOCKED.to_owned()),
            ]
        };
        assert_eq!(lane_events(&logs), expected, "{}", logs.text());
    }
}

/// A direct write's failure goes back to its caller, so the writer does not log it.
#[tokio::test]
async fn a_failed_direct_write_is_returned_not_logged() {
    let writer = Writer::new(
        config(1, 8),
        OverflowPolicy::DirectWrite,
        None,
        |batch| async move {
            if batch == [2] {
                Err(WriteFailure::new(WriteFailureClass::Permanent, "direct"))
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
        writer.stop(deadline()).await;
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
