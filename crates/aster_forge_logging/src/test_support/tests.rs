//! The capture itself: text rendering, isolation and futures.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use super::CapturedLogs;
use crate::Level;

/// `text` renders level, target, spans with their fields, message and fields.
#[test]
fn text_renders_one_line_per_event() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(DEBUG, "request", request_id = "r-1");
        let _entered = span.enter();
        let inner = crate::span!(DEBUG, "handler");
        let _inner = inner.enter();
        crate::warn!(attempt = 2_u32, error_kind = "timeout", "upstream slow");
    });
    crate::info!("outside every capture");
    assert_eq!(
        logs.text(),
        format!(
            "WARN {} request{{request_id=r-1}}: handler: upstream slow attempt=2 error_kind=timeout\n",
            module_path!()
        )
    );
    let event = &logs.events()[0];
    assert_eq!(event.level, Level::Warn);
    assert_eq!(event.field("error_kind"), Some("timeout"));
    assert_eq!(event.field("missing"), None);
}

/// Two captures in the same test see only their own events.
#[test]
fn captures_are_isolated() {
    let (first, second) = (CapturedLogs::new(), CapturedLogs::new());
    first.capture(|| crate::info!("first"));
    second.capture(|| crate::info!("second"));
    assert_eq!(first.events().len(), 1);
    assert_eq!(second.events()[0].message, "second");
    // A clone shares the events.
    let shared = first.clone();
    shared.capture(|| crate::info!("again"));
    assert_eq!(first.events().len(), 2);
}

/// A span created in one capture keeps its fields and context when it is entered in a later
/// capture of the same instance, through `capture` and `capture_future` alike.
#[test]
fn a_span_from_one_capture_frames_events_of_a_later_one() {
    let logs = CapturedLogs::new();
    let span = logs.capture(|| crate::span!(DEBUG, "request", request_id = "r-1", outcome = _));
    assert!(!span.is_disabled());

    logs.capture(|| {
        crate::record!(span, outcome = "served");
        let _entered = span.enter();
        crate::info!("inside the earlier span");
    });
    let future = logs.capture_future(crate::Instrument::instrument(
        async { crate::info!("inside it again") },
        span.clone(),
    ));
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(future.as_mut().poll(&mut context).is_ready());

    let events = logs.events();
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(
            event.spans,
            [super::CapturedSpan {
                name: "request",
                fields: vec![
                    ("request_id", "r-1".to_owned()),
                    ("outcome", "served".to_owned())
                ],
            }],
            "{event:?}"
        );
    }
}

/// `capture_future` captures every poll of the future.
#[test]
fn capture_future_captures_every_poll() {
    let logs = CapturedLogs::new();
    let future = logs.capture_future(async {
        crate::info!("before yield");
        YieldOnce(false).await;
        crate::info!("after yield");
        7
    });
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let output = loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut context) {
            break output;
        }
        crate::info!("between polls, not captured");
    };
    assert_eq!(output, 7);
    let messages: Vec<_> = logs
        .events()
        .into_iter()
        .map(|event| event.message)
        .collect();
    assert_eq!(messages, ["before yield", "after yield"]);
}

/// Pending once, then ready.
struct YieldOnce(bool);

impl std::future::Future for YieldOnce {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            std::task::Poll::Ready(())
        } else {
            self.0 = true;
            std::task::Poll::Pending
        }
    }
}

/// A field recorded again replaces its value: an event before the record keeps the old value,
/// one after sees only the new one.
#[test]
fn a_recorded_field_replaces_its_value() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(DEBUG, "batch", rows = 0_u32, outcome = _);
        let _entered = span.enter();
        crate::debug!("started");
        crate::record!(span, rows = 1_u32);
        crate::record!(span, outcome = "partial");
        crate::record!(span, rows = 2_u32);
        crate::debug!("finished");
    });
    let events = logs.events();
    assert_eq!(events[0].spans[0].fields, [("rows", "0".to_owned())]);
    assert_eq!(
        events[1].spans[0].fields,
        [("rows", "2".to_owned()), ("outcome", "partial".to_owned())]
    );
}

#[derive(Debug, thiserror::Error)]
#[error("the lease store failed")]
struct Outer(#[source] std::io::Error);

/// An error field renders as the text output does: its `Display`, then the source chain, so a
/// redaction test sees a cause's text too.
#[test]
fn an_error_field_renders_its_sources() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let error = Outer(std::io::Error::other("connection reset"));
        crate::warn!(
            error = &error as &dyn std::error::Error,
            "lease renewal failed"
        );
        let alone = std::io::Error::other("refused");
        crate::warn!(error = &alone as &dyn std::error::Error, "no cause");
    });
    let events = logs.events();
    assert_eq!(
        events[0].field("error"),
        Some("the lease store failed error.sources=[connection reset]")
    );
    assert_eq!(events[1].field("error"), Some("refused"));
}

fn shared_callsite() {
    crate::info!("shared callsite");
}

/// A callsite first hit on a thread that captures nothing, while this capture is the only one,
/// is still captured afterwards: its interest is not cached as "never".
#[test]
fn a_callsite_first_hit_outside_every_capture_is_captured_later() {
    let logs = CapturedLogs::new();
    std::thread::spawn(shared_callsite).join().unwrap();
    logs.capture(shared_callsite);
    assert_eq!(logs.events().len(), 1);
}

mod registration_order;
