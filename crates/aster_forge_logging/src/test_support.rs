//! Log capture for tests (feature `test-support`), so a crate asserts on its events without
//! depending on `tracing` or `tracing-subscriber`.
//!
//! The capture is scoped to the closure or future it wraps: no global subscriber is installed, so
//! tests run in parallel. Every level is captured, so a test proves a value is absent at TRACE.
//!
//! ```
//! use aster_forge_logging::test_support::CapturedLogs;
//!
//! let logs = CapturedLogs::new();
//! logs.capture(|| aster_forge_logging::debug!(attempt = 2_u32, "retry scheduled"));
//! let events = logs.events();
//! assert_eq!(events[0].message, "retry scheduled");
//! assert_eq!(events[0].field("attempt"), Some("2"));
//! assert!(!logs.text().contains("password"));
//! ```
#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]

use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tracing::{Event, Subscriber, span};
use tracing_log::NormalizeEvent as _;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

use crate::Level;
use crate::visit::{Fields, SpanFields};

/// One captured event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedEvent {
    /// The event's level.
    pub level: Level,
    /// The event's target, the calling module's path.
    pub target: String,
    /// The message.
    pub message: String,
    /// The event's fields in order, each rendered as the output would (`%` as `Display`, `?` as
    /// `Debug`).
    pub fields: Vec<(&'static str, String)>,
    /// The enclosing spans, outermost first.
    pub spans: Vec<CapturedSpan>,
}

impl CapturedEvent {
    /// The rendered value of the event's field `name`.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| *field == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A span enclosing a captured event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedSpan {
    /// The span's name.
    pub name: &'static str,
    /// The span's fields, recorded ones included.
    pub fields: Vec<(&'static str, String)>,
}

/// Captures every event emitted inside [`capture`](Self::capture) or
/// [`capture_future`](Self::capture_future).
///
/// Every capture of one instance (and of its clones) goes to the same registry, so a span
/// created in one capture keeps its fields and context when it is entered in a later one.
#[derive(Debug, Clone)]
pub struct CapturedLogs {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
    dispatch: tracing::Dispatch,
}

impl Default for CapturedLogs {
    fn default() -> Self {
        register_peer_dispatchers();
        let events = Arc::default();
        let dispatch = tracing::Dispatch::new(Registry::default().with(CaptureLayer {
            events: Arc::clone(&events),
        }));
        Self { events, dispatch }
    }
}

/// Registers two permanent dispatchers that capture nothing, once per process, when the first
/// capture is built.
///
/// `tracing-core` caches each callsite's interest. While at most one dispatcher is registered, a
/// callsite's first registration asks only the registering thread's default and holds no lock
/// while it does: a thread that captures nothing answers "never", and that answer is stored
/// even when a capture's dispatcher registered meanwhile and rebuilt the cache, hiding the
/// callsite from the capture (#375). With two dispatchers registered, every registration asks
/// every registered dispatcher under the dispatcher list's read lock, and a new capture's
/// registration rebuilds the cache under its write lock, so no answer computed without the
/// capture lands after it. The peers answer "never" and raise no level, so a callsite no capture
/// is alive for stays disabled.
///
/// Only [`CapturedLogs::new`] runs this, so no callsite carries a test hook (#490). From the
/// first capture on, registrations and rebuilds are ordered by the dispatcher list's lock. A
/// registration that began earlier, without the lock, can still store its "never" after the
/// capture was built; so every [`CapturedLogs::capture`] and [`CapturedLogs::capture_future`]
/// rebuilds the cache before it runs, and re-asks every callsite with the capture registered.
/// What is left is a registration that began before the process's first capture and whose write
/// lands after a capture call's rebuild: it may hide its callsite from that one call. That needs
/// a thread preempted inside a microseconds-long critical section across the capture's creation
/// and rebuild. Compared with the old callsite hook, the window is narrower for direct `tracing`
/// callsites (it was the capture's whole life) and slightly wider for the macros' callsites (it
/// was closed); closing it without a callsite hook would need code running before `main`.
fn register_peer_dispatchers() {
    static PEERS: OnceLock<[tracing::Dispatch; 2]> = OnceLock::new();
    PEERS.get_or_init(|| [peer_dispatcher(), peer_dispatcher()]);
}

/// The [`Level`] of a `tracing` level.
fn level_of(level: tracing::Level) -> Level {
    match level {
        tracing::Level::ERROR => Level::Error,
        tracing::Level::WARN => Level::Warn,
        tracing::Level::INFO => Level::Info,
        tracing::Level::DEBUG => Level::Debug,
        tracing::Level::TRACE => Level::Trace,
    }
}

fn peer_dispatcher() -> tracing::Dispatch {
    tracing::Dispatch::new(Registry::default().with(tracing::level_filters::LevelFilter::OFF))
}

impl CapturedLogs {
    /// An empty capture.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `action` with this capture as the current thread's subscriber.
    pub fn capture<T>(&self, action: impl FnOnce() -> T) -> T {
        // See `register_peer_dispatchers`: an answer cached before this capture existed is
        // re-asked before the capture runs.
        tracing::callsite::rebuild_interest_cache();
        tracing::dispatcher::with_default(&self.dispatch, action)
    }

    /// Captures every poll of `future`, wherever it runs. Tasks it spawns are captured when they
    /// are wrapped with [`Instrument::with_current_dispatch`](crate::Instrument).
    pub async fn capture_future<F: Future>(&self, future: F) -> F::Output {
        tracing::callsite::rebuild_interest_cache();
        tracing::instrument::WithSubscriber::with_subscriber(future, self.dispatch.clone()).await
    }

    /// The events captured so far, in order.
    #[must_use]
    pub fn events(&self) -> Vec<CapturedEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// One line per event: `LEVEL target span{field=value}:span: message field=value`.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        for event in self.events() {
            // Writing to a String cannot fail.
            let _ = write!(
                text,
                "{} {} ",
                event.level.as_str().to_uppercase(),
                event.target
            );
            for span in &event.spans {
                text.push_str(span.name);
                if !span.fields.is_empty() {
                    text.push('{');
                    push_fields(&mut text, &span.fields);
                    text.push('}');
                }
                text.push_str(": ");
            }
            text.push_str(&event.message);
            if !event.fields.is_empty() {
                text.push(' ');
                push_fields(&mut text, &event.fields);
            }
            text.push('\n');
        }
        text
    }
}

fn push_fields(text: &mut String, fields: &[(&'static str, String)]) {
    for (index, (name, value)) in fields.iter().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        let _ = write!(text, "{name}={value}");
    }
}

struct CaptureLayer {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl<S> Layer<S> for CaptureLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attributes: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanFields(fields.fields));
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        values.record(&mut fields);
        if let Some(span) = ctx.span(id)
            && let Some(stored) = span.extensions_mut().get_mut::<SpanFields>()
        {
            stored.record(fields.fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let mut fields = Fields::default();
        event.record(&mut fields);
        let spans = ctx
            .event_scope(event)
            .map(|scope| {
                scope
                    .from_root()
                    .map(|span| CapturedSpan {
                        name: span.name(),
                        fields: span
                            .extensions()
                            .get::<SpanFields>()
                            .map(|stored| stored.0.clone())
                            .unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CapturedEvent {
                level: level_of(*metadata.level()),
                target: metadata.target().to_owned(),
                message: fields.message,
                fields: fields.fields,
                spans,
            });
    }
}

#[cfg(test)]
mod tests;
