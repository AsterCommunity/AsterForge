//! Spans: fields, deferred records, nesting and futures.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use crate::test_support::CapturedLogs;
use crate::{Instrument, Span};

/// Polls a future that never waits to completion.
fn run<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

/// Events inside nested entered spans carry each span with its fields, outermost first; a
/// deferred field appears once recorded.
#[test]
fn nested_spans_frame_events_with_their_fields() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let outer = crate::span!(INFO, "migrations", namespace = "drive", backend = "sqlite");
        let _outer = outer.enter();
        let inner = crate::span!(DEBUG, "migrator", migrator = "forge", applied = _);
        let _inner = inner.enter();
        crate::info!("applying pending migrations");
        crate::record!(inner, applied = 2_u32);
        crate::info!("migrations applied");
    });
    let events = logs.events();
    assert_eq!(events.len(), 2);
    let names: Vec<_> = events[0].spans.iter().map(|span| span.name).collect();
    assert_eq!(names, ["migrations", "migrator"]);
    assert_eq!(
        events[0].spans[0].fields,
        [
            ("namespace", "drive".to_owned()),
            ("backend", "sqlite".to_owned())
        ]
    );
    assert_eq!(
        events[0].spans[1].fields,
        [("migrator", "forge".to_owned())]
    );
    assert_eq!(
        events[1].spans[1].fields,
        [
            ("migrator", "forge".to_owned()),
            ("applied", "2".to_owned())
        ]
    );
}

/// `record!` takes the three value forms.
#[test]
fn record_takes_every_value_form() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(TRACE, "db_row_lock", outcome = _, rows = _, mode = _);
        crate::record!(span, outcome = "found");
        crate::record!(span, rows = %3_u64);
        crate::record!(span, mode = ?Some("update"));
        let _entered = span.enter();
        crate::trace!("locked");
    });
    assert_eq!(
        logs.events()[0].spans[0].fields,
        [
            ("outcome", "found".to_owned()),
            ("rows", "3".to_owned()),
            ("mode", "Some(\"update\")".to_owned()),
        ]
    );
}

/// A span without fields, with a trailing comma, and with shorthand fields all compile.
#[test]
fn span_field_forms() {
    let logs = CapturedLogs::new();
    let (attempt, task_kind) = (1_u32, "probe");
    logs.capture(|| {
        let bare = crate::span!(DEBUG, "bare");
        let trailing = crate::span!(DEBUG, "trailing", attempt,);
        let shorthand = crate::span!(DEBUG, "shorthand", attempt, %task_kind, ?task_kind);
        for span in [bare, trailing, shorthand] {
            let _entered = span.enter();
            crate::debug!("inside");
        }
    });
    let spans: Vec<_> = logs
        .events()
        .into_iter()
        .map(|event| event.spans[0].fields.len())
        .collect();
    assert_eq!(spans, [0, 1, 3]);
}

/// `instrument` frames every poll; `in_current_span` takes the span entered where it is called.
#[test]
fn futures_run_inside_their_span() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(DEBUG, "task_run", task_id = 9_i64);
        run(async { crate::debug!("step") }.instrument(span.clone()));
        let entered = span.enter();
        let current = async { crate::debug!("current") }.in_current_span();
        drop(entered);
        run(current);
    });
    let events = logs.events();
    assert!(
        events
            .iter()
            .all(|event| event.spans.len() == 1 && event.spans[0].name == "task_run")
    );
    assert_eq!(events.len(), 2);
}

/// A future wrapped with `with_current_dispatch` inside a capture stays captured when it runs on
/// another thread, outside the capture.
#[test]
fn with_current_dispatch_keeps_the_capture_on_another_thread() {
    let logs = CapturedLogs::new();
    let future = logs.capture(|| async { crate::info!("spawned work") }.with_current_dispatch());
    std::thread::spawn(move || run(future))
        .join()
        .expect("the thread runs the future");
    assert_eq!(logs.events()[0].message, "spawned work");
}

/// `Span::none` is disabled, and so is the current span outside any span.
#[test]
fn none_and_current_outside_a_span_are_disabled() {
    assert!(Span::none().is_disabled());
    CapturedLogs::new().capture(|| assert!(Span::current().is_disabled()));
}

/// `record!` takes a temporary span, such as the current one.
#[test]
fn record_into_the_current_span() {
    let logs = CapturedLogs::new();
    logs.capture(|| {
        let span = crate::span!(DEBUG, "task_run", outcome = _);
        let _entered = span.enter();
        crate::record!(Span::current(), outcome = "done");
        crate::debug!("finished");
    });
    assert_eq!(
        logs.events()[0].spans[0].fields,
        [("outcome", "done".to_owned())]
    );
}
