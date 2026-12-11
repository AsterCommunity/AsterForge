//! Collects an event's or span's fields as text, for the `log` output and the test capture.

use std::fmt::{self, Write as _};

use tracing::field::{Field, Visit};

/// An event's message and fields, or a span's fields, rendered once.
///
/// Fields `tracing-log` adds to a bridged `log` record (`log.target`, `log.file`, ...) are
/// skipped; the normalized metadata carries them. An error value (`error = &e as &dyn Error`)
/// renders as the text output does: its `Display`, then `<name>.sources=[..]` with the `Display`
/// of each source when it has any, so the cause chain is in the value.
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

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let Some(source) = value.source() else {
            self.record_debug(field, &format_args!("{value}"));
            return;
        };
        let mut rendered = format!("{value} {}.sources=[", field.name());
        for (index, source) in
            std::iter::successors(Some(source), |source| source.source()).enumerate()
        {
            if index > 0 {
                rendered.push_str(", ");
            }
            #[expect(
                clippy::let_underscore_must_use,
                reason = "writing to a `String` never fails"
            )]
            let _ = write!(rendered, "{source}");
        }
        rendered.push(']');
        self.record_debug(field, &format_args!("{rendered}"));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "message" => {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "writing to a `String` never fails"
                )]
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

impl SpanFields {
    /// Applies a later `record`: a field recorded again replaces its value in place, a deferred
    /// field recorded the first time is appended.
    pub(crate) fn record(&mut self, fields: Vec<(&'static str, String)>) {
        for (name, value) in fields {
            match self.0.iter_mut().find(|(existing, _)| *existing == name) {
                Some((_, stored)) => *stored = value,
                None => self.0.push((name, value)),
            }
        }
    }
}
