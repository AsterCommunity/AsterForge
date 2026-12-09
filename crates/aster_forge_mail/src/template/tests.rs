use super::{
    MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateDefinition, MailTemplateRegistry,
    MailTemplateRegistryError, TemplatePlaceholderSet, TemplateVariableSpec, html_to_text,
    render_placeholders, render_template,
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
const DUPLICATE_VARIABLE_DEFINITIONS: &[MailTemplateDefinition] = &[MailTemplateDefinition::new(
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
        MailTemplateCatalog::from_registrars(&[register_welcome, register_password_reset]).unwrap();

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
