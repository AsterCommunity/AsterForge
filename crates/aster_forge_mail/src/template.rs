//! Product-neutral mail template registration and rendering helpers.
//!
//! Products still own template codes, default subject/body content, runtime configuration keys,
//! payload types, URLs, and localization. This module only provides the shared mechanics around a
//! registered template catalog: variable metadata, placeholder substitution, HTML escaping, and
//! text fallback generation.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;

use crate::MailTemplateCode;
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

/// Variable metadata exposed to product admin UIs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TemplateVariableItem {
    /// Placeholder token displayed in UI, such as `{{username}}`.
    pub token: String,
    /// Product-owned i18n label key.
    pub label_i18n_key: String,
    /// Product-owned i18n description key.
    pub description_i18n_key: String,
}

/// Variable metadata for one registered template.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TemplateVariableGroup {
    /// Product-owned configuration category.
    pub category: String,
    /// Stable product template code.
    pub template_code: String,
    /// Product-owned i18n group label key.
    pub label_i18n_key: String,
    /// Variables accepted by the template.
    pub variables: Vec<TemplateVariableItem>,
}

/// One placeholder accepted by a template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateVariableSpec {
    /// Placeholder key without braces.
    pub key: &'static str,
    /// Product-owned i18n label key.
    pub label_i18n_key: &'static str,
    /// Product-owned i18n description key.
    pub description_i18n_key: &'static str,
}

impl TemplateVariableSpec {
    /// Creates a variable spec.
    #[must_use]
    pub const fn new(
        key: &'static str,
        label_i18n_key: &'static str,
        description_i18n_key: &'static str,
    ) -> Self {
        Self {
            key,
            label_i18n_key,
            description_i18n_key,
        }
    }
}

/// Registered metadata for one product mail template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTemplateDefinition {
    /// The product's template code, the one its outbox rows store.
    pub code: MailTemplateCode,
    /// Product-owned configuration category.
    pub category: &'static str,
    /// Product-owned i18n group label key.
    pub label_i18n_key: &'static str,
    /// Variables accepted by the template.
    pub variables: &'static [TemplateVariableSpec],
}

impl MailTemplateDefinition {
    /// Creates a registered template definition.
    #[must_use]
    pub const fn new(
        code: MailTemplateCode,
        category: &'static str,
        label_i18n_key: &'static str,
        variables: &'static [TemplateVariableSpec],
    ) -> Self {
        Self {
            code,
            category,
            label_i18n_key,
            variables,
        }
    }

    /// Converts this definition into API-facing variable metadata.
    #[must_use]
    pub fn variable_group(&self) -> TemplateVariableGroup {
        TemplateVariableGroup {
            category: self.category.to_string(),
            template_code: self.code.to_string(),
            label_i18n_key: self.label_i18n_key.to_string(),
            variables: self
                .variables
                .iter()
                .map(|variable| TemplateVariableItem {
                    token: format!("{{{{{}}}}}", variable.key),
                    label_i18n_key: variable.label_i18n_key.to_string(),
                    description_i18n_key: variable.description_i18n_key.to_string(),
                })
                .collect(),
        }
    }
}

/// A product-owned template registry.
#[derive(Debug, Clone, Copy)]
pub struct MailTemplateRegistry {
    definitions: &'static [MailTemplateDefinition],
}

impl MailTemplateRegistry {
    /// Creates a registry from static product definitions.
    #[must_use]
    pub const fn new(definitions: &'static [MailTemplateDefinition]) -> Self {
        Self { definitions }
    }

    /// Returns registered definitions in product order.
    #[must_use]
    pub const fn definitions(&self) -> &'static [MailTemplateDefinition] {
        self.definitions
    }

    /// Returns variable groups in product registration order.
    pub fn variable_groups(&self) -> Vec<TemplateVariableGroup> {
        self.definitions
            .iter()
            .map(MailTemplateDefinition::variable_group)
            .collect()
    }

    /// Looks up a template definition by code.
    #[must_use]
    pub fn get(&self, code: &str) -> Option<&'static MailTemplateDefinition> {
        self.definitions
            .iter()
            .find(|definition| definition.code.as_str() == code)
    }

    /// Validates that this static registry has unique template codes and variable keys.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateRegistryError`] when template codes or variable definitions are invalid.
    pub fn validate(&self) -> Result<(), MailTemplateRegistryError> {
        validate_definitions(self.definitions.iter())
    }
}

/// Runtime-composed template registry built from product and subsystem registrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailTemplateCatalog {
    definitions: Vec<&'static MailTemplateDefinition>,
}

/// Function exported by a product subsystem to register its mail templates.
pub type MailTemplateRegistrar = fn(&mut MailTemplateCatalogBuilder);

impl MailTemplateCatalog {
    /// Creates an empty catalog builder.
    #[must_use]
    pub fn builder() -> MailTemplateCatalogBuilder {
        MailTemplateCatalogBuilder::new()
    }

    /// Builds a catalog from subsystem registrar functions.
    ///
    /// Each registrar receives the same builder and can add one or more static template
    /// definitions. This keeps product bootstrapping declarative without forcing subsystems to
    /// share a concrete registry type.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateRegistryError`] when any registrar adds an invalid or duplicate template.
    pub fn from_registrars(
        registrars: &[MailTemplateRegistrar],
    ) -> Result<Self, MailTemplateRegistryError> {
        let mut builder = Self::builder();
        for registrar in registrars {
            registrar(&mut builder);
        }
        builder.build()
    }

    /// Returns registered definitions in registration order.
    #[must_use]
    pub fn definitions(&self) -> &[&'static MailTemplateDefinition] {
        &self.definitions
    }

    /// Returns variable groups in registration order.
    #[must_use]
    pub fn variable_groups(&self) -> Vec<TemplateVariableGroup> {
        self.definitions
            .iter()
            .map(|definition| definition.variable_group())
            .collect()
    }

    /// Looks up a template definition by code.
    #[must_use]
    pub fn get(&self, code: &str) -> Option<&'static MailTemplateDefinition> {
        self.definitions
            .iter()
            .copied()
            .find(|definition| definition.code.as_str() == code)
    }
}

/// Builder used by products to assemble a mail template catalog from multiple subsystems.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailTemplateCatalogBuilder {
    definitions: Vec<&'static MailTemplateDefinition>,
}

impl MailTemplateCatalogBuilder {
    /// Creates an empty builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one template definition.
    pub fn register(&mut self, definition: &'static MailTemplateDefinition) -> &mut Self {
        self.definitions.push(definition);
        self
    }

    /// Registers all definitions from a static slice.
    pub fn register_all(&mut self, definitions: &'static [MailTemplateDefinition]) -> &mut Self {
        self.definitions.extend(definitions.iter());
        self
    }

    /// Builds a catalog after validating duplicate template codes and variable keys.
    ///
    /// # Errors
    ///
    /// Returns [`MailTemplateRegistryError`] when the accumulated template catalog is invalid.
    pub fn build(self) -> Result<MailTemplateCatalog, MailTemplateRegistryError> {
        validate_definitions(self.definitions.iter().copied())?;
        Ok(MailTemplateCatalog {
            definitions: self.definitions,
        })
    }
}

/// Validation error returned when a template registry has ambiguous registrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailTemplateRegistryError {
    /// The same template code was registered more than once.
    DuplicateTemplateCode {
        /// Duplicated template code.
        code: MailTemplateCode,
    },
    /// A variable key is empty for a template.
    EmptyVariableKey {
        /// Template code containing the empty variable key.
        template_code: MailTemplateCode,
    },
    /// The same variable key was registered more than once for one template.
    DuplicateVariableKey {
        /// Template code containing the duplicated variable key.
        template_code: MailTemplateCode,
        /// Duplicated variable key.
        key: &'static str,
    },
}

impl fmt::Display for MailTemplateRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTemplateCode { code } => {
                write!(
                    formatter,
                    "mail template code `{code}` is registered more than once"
                )
            }
            Self::EmptyVariableKey { template_code } => write!(
                formatter,
                "mail template `{template_code}` contains an empty variable key"
            ),
            Self::DuplicateVariableKey { template_code, key } => write!(
                formatter,
                "mail template `{template_code}` registers variable `{key}` more than once"
            ),
        }
    }
}

impl Error for MailTemplateRegistryError {}

fn validate_definitions<'a, I>(definitions: I) -> Result<(), MailTemplateRegistryError>
where
    I: IntoIterator<Item = &'a MailTemplateDefinition>,
{
    let mut template_codes = HashSet::new();

    for definition in definitions {
        if !template_codes.insert(&definition.code) {
            return Err(MailTemplateRegistryError::DuplicateTemplateCode {
                code: definition.code.clone(),
            });
        }

        let mut variable_keys = HashSet::new();
        for variable in definition.variables {
            if variable.key.is_empty() {
                return Err(MailTemplateRegistryError::EmptyVariableKey {
                    template_code: definition.code.clone(),
                });
            }
            if !variable_keys.insert(variable.key) {
                return Err(MailTemplateRegistryError::DuplicateVariableKey {
                    template_code: definition.code.clone(),
                    key: variable.key,
                });
            }
        }
    }

    Ok(())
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

/// Converts simple HTML email content into a plain-text fallback.
#[must_use]
pub fn html_to_text(html: &str) -> String {
    let mut output = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag = String::new();
    let mut ignored_tags = IgnoredTags::default();

    for ch in html.chars() {
        if in_tag {
            if ch == '>' {
                if let Some(parsed_tag) = parse_tag(&tag) {
                    if ignored_tags.is_empty() {
                        apply_tag_to_text(&mut output, &parsed_tag);
                    }
                    update_ignored_tags(&mut ignored_tags, &parsed_tag);
                }
                tag.clear();
                in_tag = false;
            } else {
                tag.push(ch);
            }
            continue;
        }

        if ch == '<' {
            in_tag = true;
            continue;
        }

        if ignored_tags.is_empty() {
            output.push(ch);
        }
    }

    let decoded = decode_html_entities(&output);
    normalize_text_fallback(&decoded)
}

fn apply_tag_to_text(output: &mut String, tag: &ParsedTag) {
    if tag.is_closing {
        return;
    }

    if tag.name == "li" && !output.ends_with("- ") {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("- ");
        return;
    }

    let needs_newline = matches!(
        tag.name.as_str(),
        "p" | "div"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "tr"
            | "table"
            | "br"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    );

    if needs_newline && !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
}

fn parse_tag(tag: &str) -> Option<ParsedTag> {
    let trimmed = tag.trim();
    if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
        return None;
    }

    let is_closing = trimmed.starts_with('/');
    let content = if is_closing { &trimmed[1..] } else { trimmed };
    let is_self_closing = content.ends_with('/');
    let name = content
        .trim_end_matches('/')
        .split_whitespace()
        .next()?
        .to_ascii_lowercase();

    Some(ParsedTag {
        name,
        is_closing,
        is_self_closing,
    })
}

#[derive(Default)]
struct IgnoredTags {
    stack: Vec<usize>,
    positions: [Vec<usize>; 4],
}

impl IgnoredTags {
    fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }
}

fn update_ignored_tags(ignored_tags: &mut IgnoredTags, tag: &ParsedTag) {
    if tag.is_self_closing {
        return;
    }
    let index = match tag.name.as_str() {
        "head" => 0,
        "script" => 1,
        "style" => 2,
        "title" => 3,
        _ => return,
    };
    if tag.is_closing {
        if let Some(position) = ignored_tags.positions[index].last().copied() {
            while ignored_tags.stack.len() > position {
                if let Some(popped) = ignored_tags.stack.pop() {
                    ignored_tags.positions[popped].pop();
                }
            }
        }
    } else {
        ignored_tags.positions[index].push(ignored_tags.stack.len());
        ignored_tags.stack.push(index);
    }
}

fn decode_html_entities(value: &str) -> String {
    // "&amp;" must decode last: it is the escape introducer for every other
    // entity, so decoding it first would double-decode inputs like "&amp;lt;"
    // (the encoding of the literal text "&lt;") into a bare "<".
    value
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn normalize_text_fallback(value: &str) -> String {
    let mut normalized = String::new();
    let mut last_blank = true;

    for line in value.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !last_blank {
                normalized.push('\n');
            }
            last_blank = true;
            continue;
        }

        if !normalized.is_empty() && !normalized.ends_with('\n') {
            normalized.push('\n');
        }
        normalized.push_str(trimmed);
        last_blank = false;
    }

    normalized.trim().to_string()
}

struct ParsedTag {
    name: String,
    is_closing: bool,
    is_self_closing: bool,
}

#[cfg(test)]
mod tests {
    use super::{
        MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateDefinition,
        MailTemplateRegistry, MailTemplateRegistryError, TemplatePlaceholderSet,
        TemplateVariableSpec, html_to_text, render_placeholders, render_template,
    };
    use crate::MailTemplateCode;
    use aster_forge_utils::html::escape_html;

    const WELCOME: MailTemplateCode = MailTemplateCode::new("welcome");
    const PASSWORD_RESET: MailTemplateCode = MailTemplateCode::new("password_reset");

    const VARIABLES: &[TemplateVariableSpec] = &[
        TemplateVariableSpec::new("username", "username_label", "username_desc"),
        TemplateVariableSpec::new("site_name", "site_name_label", "site_name_desc"),
    ];
    const DEFINITIONS: &[MailTemplateDefinition] = &[MailTemplateDefinition::new(
        WELCOME,
        "mail_template",
        "welcome_label",
        VARIABLES,
    )];
    // A single definition is a `static`: the code's `Cow` keeps a `const` from being promoted to
    // `&'static` at `register(&...)`.
    static SECOND_DEFINITION: MailTemplateDefinition = MailTemplateDefinition::new(
        PASSWORD_RESET,
        "mail_template",
        "password_reset_label",
        VARIABLES,
    );
    const DUPLICATE_CODE_DEFINITIONS: &[MailTemplateDefinition] = &[
        MailTemplateDefinition::new(WELCOME, "mail_template", "welcome_label", VARIABLES),
        MailTemplateDefinition::new(WELCOME, "mail_template", "welcome_label", VARIABLES),
    ];
    const DUPLICATE_VARIABLES: &[TemplateVariableSpec] = &[
        TemplateVariableSpec::new("username", "username_label", "username_desc"),
        TemplateVariableSpec::new("username", "username_label", "username_desc"),
    ];
    const DUPLICATE_VARIABLE_DEFINITIONS: &[MailTemplateDefinition] =
        &[MailTemplateDefinition::new(
            WELCOME,
            "mail_template",
            "welcome_label",
            DUPLICATE_VARIABLES,
        )];

    #[test]
    fn registry_returns_variable_groups_in_definition_order() {
        let registry = MailTemplateRegistry::new(DEFINITIONS);

        let groups = registry.variable_groups();

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].category, "mail_template");
        assert_eq!(groups[0].template_code, "welcome");
        assert_eq!(groups[0].label_i18n_key, "welcome_label");
        assert_eq!(groups[0].variables[0].token, "{{username}}");
        assert_eq!(
            registry.get("welcome").map(|definition| &definition.code),
            Some(&WELCOME)
        );
        assert!(registry.get("missing").is_none());
        registry.validate().unwrap();
    }

    #[test]
    fn catalog_builder_registers_multiple_sources_in_order() {
        let mut builder = MailTemplateCatalog::builder();
        builder.register_all(DEFINITIONS);
        builder.register(&SECOND_DEFINITION);
        let catalog = builder.build().unwrap();

        let codes = catalog
            .definitions()
            .iter()
            .map(|definition| definition.code.as_str())
            .collect::<Vec<_>>();

        assert_eq!(codes, vec!["welcome", "password_reset"]);
        assert_eq!(
            catalog
                .variable_groups()
                .into_iter()
                .map(|group| group.template_code)
                .collect::<Vec<_>>(),
            vec!["welcome", "password_reset"]
        );
        assert_eq!(
            catalog
                .get("password_reset")
                .map(|definition| &definition.code),
            Some(&PASSWORD_RESET)
        );
    }

    #[test]
    fn catalog_can_be_built_from_registrars() {
        fn register_welcome(builder: &mut MailTemplateCatalogBuilder) {
            builder.register_all(DEFINITIONS);
        }

        fn register_password_reset(builder: &mut MailTemplateCatalogBuilder) {
            builder.register(&SECOND_DEFINITION);
        }

        let catalog =
            MailTemplateCatalog::from_registrars(&[register_welcome, register_password_reset])
                .unwrap();

        assert_eq!(
            catalog
                .definitions()
                .iter()
                .map(|definition| definition.code.as_str())
                .collect::<Vec<_>>(),
            vec!["welcome", "password_reset"]
        );
    }

    #[test]
    fn registry_validation_rejects_duplicate_template_codes() {
        let registry = MailTemplateRegistry::new(DUPLICATE_CODE_DEFINITIONS);

        assert_eq!(
            registry.validate(),
            Err(MailTemplateRegistryError::DuplicateTemplateCode { code: WELCOME })
        );
    }

    #[test]
    fn catalog_builder_rejects_duplicate_variable_keys() {
        let mut builder = MailTemplateCatalog::builder();
        builder.register_all(DUPLICATE_VARIABLE_DEFINITIONS);
        let error = builder.build().unwrap_err();

        assert_eq!(
            error,
            MailTemplateRegistryError::DuplicateVariableKey {
                template_code: WELCOME,
                key: "username",
            }
        );
    }

    #[test]
    fn render_template_replaces_subject_html_and_text_placeholders() {
        let rendered = render_template(
            "Hello {{username}}",
            "<p>Hello {{username}}</p><p>{{site_name}}</p>",
            &TemplatePlaceholderSet::new(
                vec![
                    ("username", "A&B".to_string()),
                    ("site_name", "Aster".to_string()),
                ],
                vec![
                    ("username", escape_html("A&B")),
                    ("site_name", escape_html("Aster")),
                ],
            ),
        );

        assert_eq!(rendered.subject, "Hello A&B");
        assert_eq!(rendered.html_body, "<p>Hello A&amp;B</p><p>Aster</p>");
        assert_eq!(rendered.text_body, "Hello A&B\nAster");
    }

    #[test]
    fn html_to_text_ignores_head_script_and_style_content() {
        let html = "<!doctype html><html><head><title>Ignore</title><style>.x {}</style></head><body><p>Hello</p><script>bad()</script><ul><li>One</li></ul></body></html>";

        assert_eq!(html_to_text(html), "Hello\n- One");
    }

    #[test]
    fn render_placeholders_does_not_expand_placeholders_inside_values() {
        // A user-controlled value must never be re-scanned: sequential
        // replacement would expand the "{{reset_url}}" smuggled in via
        // `username` and splice an href-only unescaped URL into the body.
        let rendered = render_placeholders(
            "Hello {{username}}, reset here: {{reset_url}}",
            &[
                ("username", "{{reset_url}}".to_string()),
                ("reset_url", "https://evil.example.com/reset".to_string()),
            ],
        );

        assert_eq!(
            rendered,
            "Hello {{reset_url}}, reset here: https://evil.example.com/reset"
        );
    }

    #[test]
    fn rendered_mail_and_placeholder_debug_hide_the_values() {
        let placeholders = TemplatePlaceholderSet::new(
            vec![("code", "314159".to_string())],
            vec![("link", "https://example.com/?token=s3cr3t-link".to_string())],
        );
        let rendered = render_template("Code {{code}}", "<a>{{link}}</a>", &placeholders);
        assert_eq!(
            format!("{placeholders:?}"),
            "TemplatePlaceholderSet { text_values: {\"code\": <redacted>}, \
             html_values: {\"link\": <redacted>} }"
        );
        assert_eq!(
            format!("{rendered:?}"),
            "RenderedMail { subject: <redacted>, text_body: <redacted>, html_body: <redacted> }"
        );
        for debug in [format!("{placeholders:#?}"), format!("{rendered:#?}")] {
            assert!(!debug.contains("314159"), "{debug}");
            assert!(!debug.contains("s3cr3t-link"), "{debug}");
        }
    }

    #[test]
    fn render_placeholders_keeps_unknown_and_unterminated_tokens_literal() {
        let rendered = render_placeholders(
            "Hi {{username}}, {{unknown}} and {{unterminated",
            &[("username", "Aster".to_string())],
        );

        assert_eq!(rendered, "Hi Aster, {{unknown}} and {{unterminated");
    }

    #[test]
    fn html_to_text_decodes_ampersand_entities_once() {
        // "&amp;lt;" is the HTML encoding of the literal text "&lt;"; decoding
        // "&amp;" before "&lt;" would double-decode it into a literal "<".
        assert_eq!(
            html_to_text("<p>&amp;lt; &amp;amp; &lt;</p>"),
            "&lt; &amp; <"
        );
    }

    #[test]
    fn html_to_text_recovers_from_misnested_ignored_tags() {
        // `<script><style></script>` mis-nesting must not wedge the ignore
        // stack: the body text after it is still part of the message.
        let html = "<script>bad()</script><p>Hello</p><script><style></script><p>Still here</p>";

        assert_eq!(html_to_text(html), "Hello\nStill here");
    }
    #[test]
    fn html_fallback_handles_large_unmatched_closing_tags_and_recovers() {
        let html = format!(
            "{}{}{}<p>visible</p>",
            "<head>".repeat(20_000),
            "</script>".repeat(20_000),
            "</head>".repeat(20_000)
        );
        assert_eq!(html_to_text(&html), "visible");
        assert_eq!(
            html_to_text("<head><script>x</head><p>visible</p>"),
            "visible"
        );
    }
    #[test]
    #[ignore = "controlled before/after CPU measurement"]
    #[expect(
        clippy::print_stdout,
        reason = "timing probe: prints the duration for a run with --nocapture"
    )]
    fn measure_ignored_tag_workload() {
        let html = format!(
            "{}{}{}<p>visible</p>",
            "<head>".repeat(12_000),
            "</script>".repeat(12_000),
            "</head>".repeat(12_000)
        );
        let start = std::time::Instant::now();
        assert_eq!(html_to_text(&html), "visible");
        println!("mail_html_us={}", start.elapsed().as_micros());
    }
}
