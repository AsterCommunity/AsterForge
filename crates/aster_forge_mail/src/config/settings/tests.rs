use std::fmt::Display;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};

use super::{MailFromAddress, MailFromName, MailTemplateBody, MailTemplateSubject, SmtpHost};
use crate::{MailConfigError, MailConfigField, MailConfigProblem};

/// `value` parsed as `T` and stored, as the registry's write check stores it.
fn stored<T>(value: &str) -> String
where
    T: FromStr<Err = MailConfigError> + Display,
{
    value.parse::<T>().unwrap().to_string()
}

/// What is stored parses again to the same stored text: an existing row is never rewritten.
fn assert_stable<T>(value: &str)
where
    T: FromStr<Err = MailConfigError> + Display,
{
    let once = stored::<T>(value);
    assert_eq!(stored::<T>(&once), once, "{value:?}");
}

#[test]
fn refusals_name_the_setting_and_the_rule_never_the_value() {
    let refused = |field, problem| MailConfigError { field, problem };
    assert_eq!(
        "smtp example.com".parse::<SmtpHost>().unwrap_err(),
        refused(
            MailConfigField::SmtpHost,
            MailConfigProblem::ContainsWhitespace
        )
    );
    let address = "secret-user@example"
        .parse::<MailFromAddress>()
        .unwrap_err();
    assert_eq!(address.field, MailConfigField::FromAddress);
    assert!(
        matches!(
            &address.problem,
            MailConfigProblem::InvalidEmail(error)
                if error.kind() == aster_forge_validation::ValidationErrorKind::Malformed
        ),
        "{address:?}"
    );
    assert_eq!(
        "a".repeat(129).parse::<MailFromName>().unwrap_err(),
        refused(
            MailConfigField::FromName,
            MailConfigProblem::TooLong { max_bytes: 128 }
        )
    );
    assert_eq!(
        "a\nb".parse::<MailTemplateSubject>().unwrap_err(),
        refused(
            MailConfigField::TemplateSubject,
            MailConfigProblem::MultipleLines
        )
    );
    assert_eq!(
        " ".parse::<MailTemplateBody>().unwrap_err(),
        refused(MailConfigField::TemplateBody, MailConfigProblem::Empty)
    );

    let error = "secret-user@example"
        .parse::<MailFromAddress>()
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid mail setting from_address: email domain must contain a dot"
    );
    assert!(!format!("{error:?}").contains("secret-user"));
}

/// `code()` is a stable, bounded label composing the field and the rule, never the value: the
/// same refusal always yields the same code, and an invalid address yields an email rule code.
#[test]
fn mail_config_error_code_names_the_field_and_rule_and_never_the_value() {
    use MailConfigField as F;
    use MailConfigProblem as P;
    let code_of = |value: &str| -> &'static str {
        match value.parse::<MailFromName>() {
            Ok(_) => panic!("must be refused"),
            Err(error) => error.code(),
        }
    };
    assert_eq!(code_of(&"a".repeat(129)), "from_name.too_long");
    let missing = "  ".parse::<MailTemplateSubject>().unwrap_err();
    assert_eq!(missing.code(), "template_subject.empty");
    let address = "secret-user@example"
        .parse::<MailFromAddress>()
        .unwrap_err();
    assert_eq!(address.code(), "from_address.invalid_email");
    assert!(
        !address.code().contains("secret"),
        "the code never holds the value"
    );
    assert_eq!(
        "smtp example.com".parse::<SmtpHost>().unwrap_err().code(),
        "smtp_host.contains_whitespace"
    );
    assert_eq!(
        "hello\nworld"
            .parse::<MailTemplateSubject>()
            .unwrap_err()
            .code(),
        "template_subject.multiple_lines"
    );
    assert_eq!(
        " ".parse::<MailTemplateBody>().unwrap_err().code(),
        "template_body.empty"
    );
    // Every field-and-problem pair has a distinct code.
    let pairs = [
        (F::SmtpHost, P::Empty),
        (F::SmtpHost, P::ContainsWhitespace),
        (F::SmtpHost, P::MultipleLines),
        (F::SmtpHost, P::TooLong { max_bytes: 1 }),
        (
            F::FromAddress,
            P::InvalidEmail(
                aster_forge_validation::email::NormalizedEmail::parse("a@b")
                    .expect_err("malformed"),
            ),
        ),
        (F::FromName, P::Empty),
        (F::TemplateSubject, P::MultipleLines),
        (F::TemplateBody, P::TooLong { max_bytes: 1 }),
    ];
    for (i, (field, problem)) in pairs.iter().enumerate() {
        for (j, (other_field, other_problem)) in pairs.iter().enumerate() {
            let same = MailConfigError {
                field: *field,
                problem: problem.clone(),
            }
            .code()
                == MailConfigError {
                    field: *other_field,
                    problem: other_problem.clone(),
                }
                .code();
            assert_eq!(i == j, same, "{i} vs {j}");
        }
    }
}

#[test]
fn smtp_host_is_trimmed_lower_cased_and_may_be_empty() {
    assert_eq!(stored::<SmtpHost>("  "), "");
    assert_eq!(stored::<SmtpHost>(" SMTP.Example.COM "), "smtp.example.com");
    assert!("smtp example.com".parse::<SmtpHost>().is_err());
    assert_eq!(SmtpHost::default().as_str(), "");
}

#[test]
fn from_address_is_normalized_and_may_be_empty() {
    assert_eq!(stored::<MailFromAddress>("  "), "");
    assert_eq!(
        stored::<MailFromAddress>(" Ops@Example.COM "),
        "ops@example.com"
    );
    assert!("ops@example".parse::<MailFromAddress>().is_err());
}

#[test]
fn from_name_is_trimmed_and_limited() {
    assert_eq!(stored::<MailFromName>("  Aster Ops  "), "Aster Ops");
    assert_eq!(stored::<MailFromName>(&"a".repeat(128)).len(), 128);
    assert!("a".repeat(129).parse::<MailFromName>().is_err());
}

#[test]
fn template_subject_is_one_trimmed_line_of_at_most_255_bytes() {
    assert_eq!(stored::<MailTemplateSubject>("  Hello  "), "Hello");
    assert!("  ".parse::<MailTemplateSubject>().is_err());
    assert!("hello\nworld".parse::<MailTemplateSubject>().is_err());
    assert!("hello\rworld".parse::<MailTemplateSubject>().is_err());
    assert_eq!(stored::<MailTemplateSubject>(&"a".repeat(255)).len(), 255);
    assert!("a".repeat(256).parse::<MailTemplateSubject>().is_err());
}

#[test]
fn template_body_stores_line_feeds_and_is_limited() {
    assert_eq!(
        stored::<MailTemplateBody>("line1\r\nline2\rline3"),
        "line1\nline2\nline3"
    );
    // Surrounding whitespace is kept: only line breaks are rewritten.
    assert_eq!(stored::<MailTemplateBody>(" <p>x</p>\n"), " <p>x</p>\n");
    assert!("  \r\n".parse::<MailTemplateBody>().is_err());
    assert!(
        "a".repeat(64 * 1024 + 1)
            .parse::<MailTemplateBody>()
            .is_err()
    );
    assert_eq!(
        "Hi".parse::<MailTemplateBody>().unwrap().into_string(),
        "Hi"
    );
}

#[test]
fn stored_forms_parse_back_unchanged() {
    assert_stable::<SmtpHost>(" SMTP.Example.COM ");
    assert_stable::<SmtpHost>("");
    assert_stable::<MailFromAddress>(" Ops@Example.COM ");
    assert_stable::<MailFromAddress>("");
    assert_stable::<MailFromName>("  Aster Ops  ");
    assert_stable::<MailTemplateSubject>("  Hello  ");
    assert_stable::<MailTemplateBody>("line1\r\nline2\r");
}

#[test]
fn value_types_match_the_settings() {
    assert_eq!(SmtpHost::VALUE_TYPE, ConfigValueType::String);
    assert_eq!(MailFromAddress::VALUE_TYPE, ConfigValueType::String);
    assert_eq!(MailFromName::VALUE_TYPE, ConfigValueType::String);
    assert_eq!(MailTemplateSubject::VALUE_TYPE, ConfigValueType::String);
    assert_eq!(MailTemplateBody::VALUE_TYPE, ConfigValueType::Multiline);
}

aster_forge_config::define_config_registry! {
    static REGISTRY: ConfigRegistry<Registry> = [Settings];
}
aster_forge_config::define_config_group! {
    group Settings: ConfigGroup<Registry>;
    const HOST: SmtpHost = ("mail_smtp_host", SmtpHost::default);
}

#[test]
fn a_config_key_of_a_mail_setting_checks_and_reads_it() {
    use aster_forge_config::ConfigCoreError;

    let lookup = REGISTRY.lookup(std::collections::HashMap::<String, String>::new());
    let saved = REGISTRY
        .normalize_value(&lookup, "mail_smtp_host", " SMTP.Example.COM ")
        .unwrap();
    assert_eq!(saved.as_str(), "smtp.example.com");
    let refused = REGISTRY
        .normalize_value(&lookup, "mail_smtp_host", "smtp example.com")
        .unwrap_err();
    let ConfigCoreError::InvalidTypedValue { key, source } = &refused else {
        panic!("unexpected {refused:?}");
    };
    assert_eq!(key, "mail_smtp_host");
    assert_eq!(
        source
            .downcast_ref::<MailConfigError>()
            .map(|error| error.field),
        Some(MailConfigField::SmtpHost)
    );
    let stored = REGISTRY.lookup(std::collections::HashMap::from([(
        "mail_smtp_host".to_owned(),
        saved.as_str().to_owned(),
    )]));
    assert_eq!(HOST.read(&stored).unwrap().as_str(), "smtp.example.com");
}

aster_forge_config::define_config_registry! {
    static MAIL_SETTINGS: ConfigRegistry<MailSettings> = [Mail];
}
aster_forge_config::define_config_group! {
    group Mail: ConfigGroup<MailSettings>;
    const SMTP_HOST: SmtpHost = ("mail_smtp_host", SmtpHost::default);
    const PORT: crate::SmtpPort = ("mail_smtp_port", || crate::DEFAULT_MAIL_SMTP_PORT);
    const SECURITY: aster_forge_utils::setting::Switch = ("mail_security", || aster_forge_utils::setting::Switch::from(crate::DEFAULT_MAIL_SECURITY.encrypts()));
    const FROM: MailFromAddress = ("mail_from_address", MailFromAddress::default);
    const NAME: MailFromName = ("mail_from_name", MailFromName::default);
    const SUBJECT: MailTemplateSubject = ("mail_subject", || "Reset your password".parse().unwrap());
    const BODY: MailTemplateBody = ("mail_body", || "<p>Hi</p>".parse().unwrap());
}

/// A sender address the registry refuses: the rule it broke is the text of the error's source, once,
/// and no link of the chain holds the address, in `Display` or `Debug`.
#[test]
fn a_refused_sender_address_says_which_rule_it_broke() {
    use std::error::Error as _;

    let error = MAIL_SETTINGS
        .normalize_value(
            &MAIL_SETTINGS.lookup(std::collections::HashMap::<String, String>::new()),
            "mail_from_address",
            "distinctive-sender@localhost",
        )
        .unwrap_err();
    let source = error.source().expect("the type's own refusal");
    assert_eq!(
        source.to_string(),
        "invalid mail setting from_address: email domain must contain a dot"
    );
    assert!(source.source().is_none(), "the rule is not said twice");
    let mut link: Option<&dyn std::error::Error> = Some(&error);
    while let Some(current) = link {
        for text in [current.to_string(), format!("{current:?}")] {
            for part in ["distinctive-sender", "localhost"] {
                assert!(!text.contains(part), "{text}");
            }
        }
        link = current.source();
    }
}

/// Every mail setting type stores what it reads, the port and the encryption switch included.
#[test]
fn mail_setting_types_store_what_they_read() {
    use aster_forge_config::testing::assert_setting_round_trips;

    // The registry's write check stores what the type's round trip stores.
    assert_eq!(
        MAIL_SETTINGS
            .normalize_value(
                &MAIL_SETTINGS.lookup(std::collections::HashMap::<String, String>::new()),
                "mail_smtp_port",
                " 465 ",
            )
            .unwrap()
            .as_str(),
        "465"
    );
    assert_setting_round_trips(&SMTP_HOST, &["", " SMTP.Example.COM "]);
    assert_setting_round_trips(&PORT, &["587", " 465 ", "65535"]);
    assert_setting_round_trips(&SECURITY, &["true", " off "]);
    assert_setting_round_trips(&FROM, &["", " Ops@Example.COM "]);
    assert_setting_round_trips(&NAME, &["", "  Aster Ops  "]);
    assert_setting_round_trips(&SUBJECT, &["  Hello  "]);
    assert_setting_round_trips(&BODY, &["line1\r\nline2\r", " <p>x</p>\n"]);
}

/// Texts around each rule of the text settings: trimming, line breaks, blank and the bounds.
fn candidates() -> Vec<&'static str> {
    let mut texts = vec![
        "",
        " ",
        "Aster",
        " Aster",
        "Aster ",
        "\u{3000}Aster",
        "Aster Ops",
        "line1\nline2",
        "line1\r\nline2",
        "line1\rline2",
        " <p>x</p>\n",
        "\n",
        " \u{85} ",
        "\u{e9}t\u{e9}",
    ];
    for length in [128, 129, 255, 256, 65_536, 65_537] {
        texts.push(Box::leak("a".repeat(length).into_boxed_str()));
    }
    texts
}

/// Whether `from_static` takes `text`, run outside a constant, where a refusal panics.
fn takes<T>(from_static: fn(&'static str) -> T, text: &'static str) -> bool {
    std::panic::catch_unwind(|| from_static(text)).is_ok()
}

/// Whether `T` stores `text` unchanged.
fn unchanged<T: std::str::FromStr + std::fmt::Display>(text: &str) -> bool {
    text.parse::<T>()
        .is_ok_and(|value| value.to_string() == text)
}

/// `from_static` takes exactly the texts the type stores unchanged, and stores them as given.
#[test]
fn from_static_takes_exactly_what_parsing_stores_unchanged() {
    for text in candidates() {
        assert_eq!(
            takes(MailFromName::from_static, text),
            unchanged::<MailFromName>(text),
            "{text:?}"
        );
        assert_eq!(
            takes(MailTemplateSubject::from_static, text),
            unchanged::<MailTemplateSubject>(text),
            "{text:?}"
        );
        assert_eq!(
            takes(MailTemplateBody::from_static, text),
            unchanged::<MailTemplateBody>(text),
            "{text:?}"
        );
        if unchanged::<MailTemplateSubject>(text) {
            assert_eq!(
                MailTemplateSubject::from_static(text),
                text.parse().unwrap()
            );
        }
    }
}

#[test]
fn from_static_builds_constants() {
    const NAME: MailFromName = MailFromName::from_static("Aster");
    const NO_NAME: MailFromName = MailFromName::from_static("");
    const SUBJECT: MailTemplateSubject = MailTemplateSubject::from_static("Reset your password");
    const BODY: MailTemplateBody = MailTemplateBody::from_static("<p>{{link}}</p>\n");
    assert_eq!(NAME.into_string(), "Aster");
    assert_eq!(NO_NAME, MailFromName::default());
    assert_eq!(SUBJECT.as_str(), "Reset your password");
    assert_eq!(BODY.to_string(), "<p>{{link}}</p>\n");
}
