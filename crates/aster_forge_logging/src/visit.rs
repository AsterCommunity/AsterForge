//! Collects an event's or span's fields as text, for the `log` output and the test capture.

use std::fmt::{self, Write as _};

use tracing::field::{Field, Visit};

/// An event's message and fields, or a span's fields, rendered once.
///
/// Fields `tracing-log` adds to a bridged `log` record (`log.target`, `log.file`, ...) are
/// skipped; the normalized metadata carries them.
#[derive(Debug, Default)]
pub(crate) struct Fields {
    pub(crate) message: String,
    pub(crate) fields: Vec<(&'static str, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            name if name.starts_with("log.") => {}
            name => self.fields.push((name, value.to_owned())),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "message" => {
                // Writing to a String cannot fail.
                let _ = write!(self.message, "{value:?}");
            }
            name if name.starts_with("log.") => {}
            name => self.fields.push((name, format!("{value:?}"))),
        }
    }
}

/// A span's fields, stored in its registry extensions when the span is created.
#[derive(Debug, Default)]
pub(crate) struct SpanFields(pub(crate) Vec<(&'static str, String)>);
