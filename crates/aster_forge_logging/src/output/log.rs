//! The `log` output: forwards every event to a `log::Log`, with its span scope.
//!
//! A span's fields are rendered once, when the span is created or recorded. Each event becomes one
//! `log::Record` with the event's target, module, file and line; the message is prefixed with
//! the span path (`migrations:migrator: Applying all pending migrations`) for loggers that print
//! only the message, and the key-values carry each span's fields as `span.field` followed by the
//! event's own fields. Events disabled by the level filter never reach this layer.

use std::sync::Arc;

use tracing::{Event, Subscriber, span};
use tracing_log::NormalizeEvent;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::visit::{Fields, SpanFields};

/// Where the `log` output sends records.
///
/// ```
/// use aster_forge_logging::{LogTarget, Logging, LoggingConfig, OutputConfig};
///
/// struct Stderr;
/// impl log::Log for Stderr {
///     fn enabled(&self, _: &log::Metadata<'_>) -> bool { true }
///     fn log(&self, _record: &log::Record<'_>) { /* write the record */ }
///     fn flush(&self) {}
/// }
///
/// let config = LoggingConfig { outputs: vec![OutputConfig::Log {}], ..LoggingConfig::default() };
/// let logging = Logging::from_config(&config).log_target(LogTarget::Logger(Box::new(Stderr)));
/// // `logging.init(notes)?` installs it, once per process.
/// # drop(logging);
/// ```
pub enum LogTarget {
    /// The product hands over its logger, which is **not** installed as the global `log` logger.
    /// Logging installs the `tracing-log` bridge as the global logger and calls this one
    /// directly, so events from `log`-only crates (reqwest, rustls) carry span context too.
    /// The logger must not log through the `log` macros itself: that would come back here.
    Logger(Box<dyn log::Log>),
    /// The product already installed its logger globally (`log::set_logger`, or
    /// `fast_log::init`, which cannot hand its logger over without installing it). Logging
    /// forwards to `log::logger()` and installs no bridge: `log`-only crates reach the logger
    /// directly, without span context. Initialization fails when no logger is installed.
    Installed,
}

impl std::fmt::Debug for LogTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Logger(_) => "LogTarget::Logger(..)",
            Self::Installed => "LogTarget::Installed",
        })
    }
}

/// The resolved target, shared by the layer and the guard that flushes it.
#[derive(Clone)]
pub(crate) enum Sink {
    Owned(Arc<dyn log::Log>),
    Installed,
}

impl Sink {
    pub(crate) fn new(target: LogTarget) -> Self {
        match target {
            LogTarget::Logger(logger) => Self::Owned(Arc::from(logger)),
            LogTarget::Installed => Self::Installed,
        }
    }

    fn logger(&self) -> &dyn log::Log {
        match self {
            Self::Owned(logger) => logger.as_ref(),
            Self::Installed => log::logger(),
        }
    }

    pub(crate) fn flush(&self) {
        self.logger().flush();
    }
}

/// The layer forwarding events to a [`Sink`].
pub(crate) struct LogForward {
    sink: Sink,
}

impl LogForward {
    pub(crate) fn new(sink: Sink) -> Self {
        Self { sink }
    }
}

fn log_level(level: tracing::Level) -> log::Level {
    match level {
        tracing::Level::ERROR => log::Level::Error,
        tracing::Level::WARN => log::Level::Warn,
        tracing::Level::INFO => log::Level::Info,
        tracing::Level::DEBUG => log::Level::Debug,
        tracing::Level::TRACE => log::Level::Trace,
    }
}

impl<S> Layer<S> for LogForward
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
        let level = log_level(*metadata.level());
        let logger = self.sink.logger();
        let enabled = log::Metadata::builder()
            .level(level)
            .target(metadata.target())
            .build();
        if !logger.enabled(&enabled) {
            return;
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut path = String::new();
        let mut pairs: Vec<(String, String)> = Vec::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if !path.is_empty() {
                    path.push(':');
                }
                path.push_str(span.name());
                if let Some(stored) = span.extensions().get::<SpanFields>() {
                    pairs.extend(
                        stored.0.iter().map(|(name, value)| {
                            (format!("{}.{name}", span.name()), value.clone())
                        }),
                    );
                }
            }
        }
        pairs.extend(
            fields
                .fields
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value)),
        );
        let key_values: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let separator = if path.is_empty() { "" } else { ": " };
        logger.log(
            &log::Record::builder()
                .level(level)
                .target(metadata.target())
                .module_path(metadata.module_path())
                .file(metadata.file())
                .line(metadata.line())
                .key_values(&key_values)
                .args(format_args!("{path}{separator}{}", fields.message))
                .build(),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests;
