//! The JSON line format: the object tracing-subscriber's `json()` writes, plus the source chain of
//! every error field.
//!
//! An event field recorded as an error (`error = &e as &dyn std::error::Error`) is written as its
//! `Display` under its name, as before, and, when the error has a source, its chain as an array of
//! `Display` strings under `<name>.sources`, nearest cause first:
//!
//! ```json
//! {"timestamp":"…","level":"WARN","fields":{"message":"lease renewal failed","error":"the lease store failed","error.sources":["database operation failed","connection reset"]},"target":"…"}
//! ```
//!
//! tracing-subscriber's JSON formatter writes an error's top `Display` only, so the cause chain
//! that the text format prints as `error.sources=[..]` was lost. Everything else matches it key
//! for key (a test compares the two): `timestamp`, `level`, `fields`, `target`, `filename` and
//! `line_number` in debug builds, the current `span` and the `spans` list. Span fields are still
//! rendered by tracing-subscriber's `JsonFields`.

use std::fmt;
use std::io;

use serde::ser::{SerializeMap, SerializeSeq, Serializer as _};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_log::NormalizeEvent as _;
use tracing_subscriber::fmt::format::{JsonFields, Writer};
use tracing_subscriber::fmt::time::{FormatTime as _, SystemTime as WallClock};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormattedFields};
use tracing_subscriber::registry::{LookupSpan, SpanRef};

use super::SourceLocation;

/// The JSON event format of the `fmt` output.
pub(crate) struct JsonLines {
    /// Whether to write `filename` and `line_number`: debug builds point at the call site.
    location: SourceLocation,
}

impl JsonLines {
    pub(crate) fn new(location: SourceLocation) -> Self {
        Self { location }
    }
}

impl<S> FormatEvent<S, JsonFields> for JsonLines
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, JsonFields>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut timestamp = String::new();
        WallClock.format_time(&mut Writer::new(&mut timestamp))?;
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let current = event
            .parent()
            .and_then(|id| ctx.span(id))
            .or_else(|| ctx.lookup_current());

        let mut write = || -> Result<(), serde_json::Error> {
            let mut serializer = serde_json::Serializer::new(WriteAdaptor(&mut writer));
            let mut map = serializer.serialize_map(None)?;
            map.serialize_entry("timestamp", &timestamp)?;
            map.serialize_entry("level", metadata.level().as_str())?;
            map.serialize_entry("fields", &EventFields(event))?;
            map.serialize_entry("target", metadata.target())?;
            if self.location == SourceLocation::Written {
                if let Some(file) = metadata.file() {
                    map.serialize_entry("filename", file)?;
                }
                if let Some(line) = metadata.line() {
                    map.serialize_entry("line_number", &line)?;
                }
            }
            if let Some(span) = &current {
                map.serialize_entry("span", &JsonSpan(span))?;
                map.serialize_entry("spans", &SpanList(ctx))?;
            }
            SerializeMap::end(map)
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "`fmt::Error` is a unit struct with no room for a source"
        )]
        write().map_err(|_| fmt::Error)?;
        writeln!(writer)
    }
}

/// The event's fields as one JSON object.
struct EventFields<'event, 'fields>(&'event Event<'fields>);

impl serde::Serialize for EventFields<'_, '_> {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let mut visitor = FieldVisitor {
            map: serializer.serialize_map(None)?,
            state: Ok(()),
        };
        self.0.record(&mut visitor);
        visitor.state?;
        visitor.map.end()
    }
}

/// Writes each field as `tracing-serde`'s map visitor does, and an error's source chain.
struct FieldVisitor<M: SerializeMap> {
    map: M,
    state: Result<(), M::Error>,
}

impl<M: SerializeMap> FieldVisitor<M> {
    fn entry(&mut self, name: &str, value: &(impl serde::Serialize + ?Sized)) {
        if self.state.is_ok() {
            self.state = self.map.serialize_entry(name, value);
        }
    }
}

impl<M: SerializeMap> Visit for FieldVisitor<M> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.entry(field.name(), &value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.entry(field.name(), &value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.entry(field.name(), &value);
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.entry(field.name(), &value);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.entry(field.name(), value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.entry(field.name(), &format_args!("{value}"));
        if value.source().is_some() && self.state.is_ok() {
            self.state = self
                .map
                .serialize_entry(&format_args!("{}.sources", field.name()), &Sources(value));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.entry(field.name(), &format_args!("{value:?}"));
    }
}

/// The `Display` of each source of an error, nearest first.
struct Sources<'error>(&'error (dyn std::error::Error + 'static));

impl serde::Serialize for Sources<'_> {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        serializer.collect_seq(
            std::iter::successors(self.0.source(), |source| source.source())
                .map(|source| format!("{source}")),
        )
    }
}

/// A span's fields, as `JsonFields` stored them, and its name.
struct JsonSpan<'span, 'registry, S: LookupSpan<'registry>>(&'span SpanRef<'registry, S>);

impl<'registry, S: LookupSpan<'registry>> serde::Serialize for JsonSpan<'_, 'registry, S> {
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let mut map = serializer.serialize_map(None)?;
        let extensions = self.0.extensions();
        if let Some(fields) = extensions.get::<FormattedFields<JsonFields>>() {
            match serde_json::from_str::<serde_json::Value>(fields) {
                Ok(serde_json::Value::Object(fields)) => {
                    for (name, value) in fields {
                        map.serialize_entry(&name, &value)?;
                    }
                }
                // `JsonFields` writes an object; anything else is reported, not dropped silently.
                Ok(value) => {
                    map.serialize_entry("field", &value)?;
                    map.serialize_entry("field_error", "span fields are not a JSON object")?;
                }
                Err(error) => map.serialize_entry("field_error", &format_args!("{error}"))?,
            }
        }
        map.serialize_entry("name", self.0.metadata().name())?;
        map.end()
    }
}

/// The spans the current thread is inside, outermost first.
struct SpanList<'context, 'writer, S>(&'context FmtContext<'writer, S, JsonFields>)
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>;

impl<S> serde::Serialize for SpanList<'_, '_, S>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn serialize<Ser: serde::Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let mut list = serializer.serialize_seq(None)?;
        if let Some(leaf) = self.0.lookup_current() {
            for span in leaf.scope().from_root() {
                list.serialize_element(&JsonSpan(&span))?;
            }
        }
        SerializeSeq::end(list)
    }
}

/// Lets `serde_json` write into the formatter's `Writer`.
struct WriteAdaptor<'writer, 'buffer>(&'writer mut Writer<'buffer>);

impl io::Write for WriteAdaptor<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // serde_json splits its output only at ASCII bytes, so every chunk is UTF-8.
        let text = std::str::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.0.write_str(text).map_err(io::Error::other)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
