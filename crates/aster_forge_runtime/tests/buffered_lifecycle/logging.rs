//! What the writer logs about its batch lane (#294).

use super::*;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;

const FAILED: &str =
    "buffered writer batch write failed; its records stay queued and later batches wait";

/// A batch that fails, is retried and fails again logs one WARN and DEBUG repeats; the first
/// batch persisted after that logs one INFO. The sink's error is never logged.
#[tokio::test]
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
        for _ in 0..3 {
            assert!(matches!(
                writer.flush(deadline()).await,
                Err(BufferFlushError::Write(_))
            ));
            writer.retry_failed();
        }
        writer.flush(deadline()).await.unwrap();
        // A second persisted batch is no recovery.
        writer.record(2).await.unwrap();
        writer.flush(deadline()).await.unwrap();
        writer.stop(deadline()).await;
    })
    .await;
    assert_eq!(attempts.load(Ordering::SeqCst), 5);

    let events = logs.events();
    let failures = events
        .iter()
        .filter(|event| event.message == FAILED)
        .collect::<Vec<_>>();
    assert_eq!(
        failures.iter().map(|event| event.level).collect::<Vec<_>>(),
        [Level::Warn, Level::Debug, Level::Debug],
        "{}",
        logs.text()
    );
    for failure in &failures {
        assert_eq!(failure.field("class"), Some("retryable"));
        assert_eq!(failure.field("cause"), Some("persistence"));
        assert_eq!(failure.field("batch"), Some("1"));
    }
    let recoveries = events
        .iter()
        .filter(|event| event.message == "buffered writer batch writes recovered")
        .collect::<Vec<_>>();
    assert_eq!(recoveries.len(), 1, "{}", logs.text());
    assert_eq!(recoveries[0].level, Level::Info);
    assert!(
        !logs.text().contains("SECRET-sink-error-canary"),
        "{}",
        logs.text()
    );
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
