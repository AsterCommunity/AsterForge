//! The JSON line format: tracing-subscriber's shape, plus error source chains.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::JsonFields;
use tracing_subscriber::layer::SubscriberExt as _;

use super::JsonLines;
use crate::output::fmt::SourceLocation;
use crate::{Instrument as _, span};

/// The bytes every writer made from it appends to.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Buffer {
    fn lines(&self) -> Vec<serde_json::Value> {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone())
            .expect("UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
            .collect()
    }
}

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for Buffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

/// Runs `action` with Forge's JSON format and with tracing-subscriber's `json()`, both with the
/// call site, and returns each one's lines.
fn both(action: impl Fn()) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let ours = Buffer::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(ours.clone())
            .with_ansi(false)
            .fmt_fields(JsonFields::new())
            .event_format(JsonLines::new(SourceLocation::Written)),
    );
    tracing::subscriber::with_default(subscriber, &action);

    let upstream = Buffer::default();
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(upstream.clone())
            .json()
            .with_file(true)
            .with_line_number(true),
    );
    tracing::subscriber::with_default(subscriber, &action);
    (ours.lines(), upstream.lines())
}

fn without_timestamp(mut lines: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    for line in &mut lines {
        let timestamp = line
            .as_object_mut()
            .expect("an object")
            .remove("timestamp")
            .expect("a timestamp");
        assert!(timestamp.is_string(), "{timestamp}");
    }
    lines
}

#[derive(Debug, thiserror::Error)]
#[error("the lease store failed")]
struct Outer(#[source] Middle);

#[derive(Debug, thiserror::Error)]
#[error("database operation failed")]
struct Middle(#[source] io::Error);

fn chained() -> Outer {
    Outer(Middle(io::Error::other("connection reset")))
}

/// Without error fields, every line is what tracing-subscriber writes, key for key: fields of
/// each kind, the call site, the current span and the span list.
#[test]
fn lines_match_tracing_subscriber() {
    let (ours, upstream) = both(|| {
        crate::info!(
            attempt = 2_u32,
            delta = -3_i64,
            ratio = 0.5_f64,
            ok = true,
            task_kind = "lease",
            "first"
        );
        let outer = span!(INFO, "outer", namespace = "drive", outcome = _);
        crate::record!(outer, outcome = "found");
        let _outer = outer.enter();
        let inner = span!(INFO, "inner", attempt = 1_u32);
        let _inner = inner.enter();
        let shown = std::path::Path::new("x");
        crate::warn!(shown = %shown.display(), debugged = ?Some(7), "second");
    });
    assert_eq!(ours.len(), 2, "{ours:?}");
    assert_eq!(without_timestamp(ours), without_timestamp(upstream));
}

/// An error field keeps its `Display` under its name and adds its source chain under
/// `<name>.sources`, nearest cause first; tracing-subscriber writes the top `Display` only.
#[test]
fn error_fields_carry_their_sources() {
    let (ours, upstream) = both(|| {
        let error = chained();
        crate::warn!(
            error = &error as &dyn std::error::Error,
            "lease renewal failed"
        );
        let alone = io::Error::other("refused");
        crate::warn!(error = &alone as &dyn std::error::Error, "no cause");
    });
    let fields = &ours[0]["fields"];
    assert_eq!(fields["message"], "lease renewal failed");
    assert_eq!(fields["error"], "the lease store failed");
    assert_eq!(
        fields["error.sources"],
        serde_json::json!(["database operation failed", "connection reset"])
    );
    assert_eq!(upstream[0]["fields"]["error"], "the lease store failed");
    assert!(upstream[0]["fields"].get("error.sources").is_none());

    // An error without a source has no `.sources` key, as in tracing-subscriber's text format.
    assert_eq!(ours[1]["fields"]["error"], "refused");
    assert!(
        ours[1]["fields"].get("error.sources").is_none(),
        "{}",
        ours[1]
    );
    assert_eq!(
        without_timestamp(vec![ours[1].clone()]),
        without_timestamp(vec![upstream[1].clone()])
    );
}

/// The span a future runs in is the current span of its events.
#[test]
fn an_instrumented_future_names_its_span() {
    let (ours, _) = both(|| {
        let span = span!(DEBUG, "db_transaction", attempt = 1_u32);
        block_on(async { crate::debug!("inside") }.instrument(span));
    });
    assert_eq!(ours[0]["span"]["name"], "db_transaction");
    assert_eq!(ours[0]["span"]["attempt"], 1);
    assert_eq!(ours[0]["spans"][0]["name"], "db_transaction");
}

/// Polls a future that never waits to completion.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut context) {
        std::task::Poll::Ready(output) => output,
        std::task::Poll::Pending => panic!("the future waited"),
    }
}
