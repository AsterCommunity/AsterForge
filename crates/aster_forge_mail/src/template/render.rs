//! Rendering: placeholder substitution into a template's subject and bodies.

use std::fmt;

use super::html_to_text;
use crate::redacted::Redacted;

/// Rendered mail bodies produced from a template and placeholder values.
///
/// `Debug` prints none of them: rendered content can carry one-time codes and links.
#[derive(Clone, PartialEq, Eq)]
pub struct RenderedMail {
    /// Rendered message subject.
    pub subject: String,
    /// Plain-text fallback body.
    pub text_body: String,
    /// Rendered HTML body.
    pub html_body: String,
}

impl fmt::Debug for RenderedMail {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            subject: _,
            text_body: _,
            html_body: _,
        } = self;
        formatter
            .debug_struct("RenderedMail")
            .field("subject", &Redacted)
            .field("text_body", &Redacted)
            .field("html_body", &Redacted)
            .finish()
    }
}

/// Placeholder values for a render pass.
///
/// `Debug` lists the placeholder keys but never their values, which can be one-time codes and
/// links.
#[derive(Clone, PartialEq, Eq)]
pub struct TemplatePlaceholderSet {
    text_values: Vec<(&'static str, String)>,
    html_values: Vec<(&'static str, String)>,
}

impl fmt::Debug for TemplatePlaceholderSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TemplatePlaceholderSet")
            .field("text_values", &RedactedValues(&self.text_values))
            .field("html_values", &RedactedValues(&self.html_values))
            .finish()
    }
}

/// Placeholder pairs as `{key: <redacted>, ..}`.
struct RedactedValues<'a>(&'a [(&'static str, String)]);

impl fmt::Debug for RedactedValues<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_map()
            .entries(self.0.iter().map(|(key, _)| (key, Redacted)))
            .finish()
    }
}

impl TemplatePlaceholderSet {
    /// Creates a placeholder set from separate text and HTML values.
    #[must_use]
    pub fn new(
        text_values: Vec<(&'static str, String)>,
        html_values: Vec<(&'static str, String)>,
    ) -> Self {
        Self {
            text_values,
            html_values,
        }
    }

    /// Returns placeholder values for plain text and subject rendering.
    #[must_use]
    pub fn text_values(&self) -> &[(&'static str, String)] {
        &self.text_values
    }

    /// Returns placeholder values for HTML rendering.
    #[must_use]
    pub fn html_values(&self) -> &[(&'static str, String)] {
        &self.html_values
    }
}

/// Renders a subject and HTML template with placeholder values and derives text fallback.
#[must_use]
pub fn render_template(
    subject_template: &str,
    html_template: &str,
    placeholders: &TemplatePlaceholderSet,
) -> RenderedMail {
    let subject = render_placeholders(subject_template, placeholders.text_values());
    let html_body = render_placeholders(html_template, placeholders.html_values());
    let text_body = html_to_text(&html_body);

    RenderedMail {
        subject,
        text_body,
        html_body,
    }
}

/// Replaces `{{key}}` placeholders with provided values.
///
/// Replacement is a single left-to-right pass: substituted values are never
/// re-scanned, so a user-controlled value containing `{{another_key}}` cannot
/// trigger a second expansion. Unknown or unterminated tokens stay literal.
#[must_use]
pub fn render_placeholders(template: &str, values: &[(&'static str, String)]) -> String {
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(open) = rest.find("{{") {
        let key_start = open + 2;
        let Some(close) = rest[key_start..].find("}}") else {
            // Unterminated `{{`: emit the remainder literally.
            break;
        };
        let token_end = key_start + close + 2;
        let key = &rest[key_start..key_start + close];

        rendered.push_str(&rest[..open]);
        match values.iter().find(|(name, _)| *name == key) {
            Some((_, value)) => rendered.push_str(value),
            None => rendered.push_str(&rest[open..token_end]),
        }
        rest = &rest[token_end..];
    }

    rendered.push_str(rest);
    rendered
}
