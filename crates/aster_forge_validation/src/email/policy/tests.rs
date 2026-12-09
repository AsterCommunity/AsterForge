use super::{
    EmailPolicyEntry, EmailPolicyList, normalize_email_policy_domain, normalized_email_and_domain,
    parse_email_policy_item,
};

#[test]
fn policy_items_are_trimmed_lowercased_deduplicated_and_sorted() {
    let normalized = EmailPolicyList::from_items([
        " Example.COM ",
        "alice@Example.com",
        "example.com",
        " ALICE@example.COM ",
        "@Team.Example",
    ])
    .unwrap()
    .entries();

    assert_eq!(
        normalized,
        vec![
            "alice@example.com".to_string(),
            "example.com".to_string(),
            "team.example".to_string(),
        ]
    );
}

#[test]
fn policy_item_parser_classifies_emails_and_domains() {
    assert_eq!(
        parse_email_policy_item("alice@example.com").unwrap(),
        EmailPolicyEntry::Email("alice@example.com".to_string())
    );
    assert_eq!(
        parse_email_policy_item("@example.com").unwrap(),
        EmailPolicyEntry::Domain("example.com".to_string())
    );
    assert_eq!(
        parse_email_policy_item("example.com").unwrap(),
        EmailPolicyEntry::Domain("example.com".to_string())
    );
}

#[test]
fn invalid_domains_are_rejected() {
    assert!(normalize_email_policy_domain("localhost").is_err());
    assert!(normalize_email_policy_domain("用户.中国").is_err());
    assert_eq!(
        normalize_email_policy_domain("xn--fiq228c.xn--fiqs8s").unwrap(),
        "xn--fiq228c.xn--fiqs8s"
    );
}

#[test]
fn policy_list_matches_exact_emails_and_domains() {
    let list =
        EmailPolicyList::from_items(["example.com", "alice@other.test", "blocked.test"]).unwrap();

    assert!(list.matches("bob@example.com", "example.com"));
    assert!(list.matches("alice@other.test", "other.test"));
    assert!(!list.matches("bob@sub.example.com", "sub.example.com"));
}

#[test]
fn normalized_email_and_domain_returns_exact_match_parts() {
    assert_eq!(
        normalized_email_and_domain(" Alice@Example.COM ").unwrap(),
        ("alice@example.com".to_string(), "example.com".to_string())
    );
}

/// Policy domains are written in punycode; an address with a Unicode domain must still match
/// them, and email entries match whatever spelling of the address was submitted.
#[test]
fn unicode_domains_and_address_spellings_match_their_policy_entries() {
    let list =
        EmailPolicyList::from_items(["xn--bcher-kva.example", "\u{C9}@corp.example"]).unwrap();
    for submitted in [
        "user@b\u{FC}cher.example",
        "user@B\u{DC}CHER.example",
        "user@xn--bcher-kva.example",
    ] {
        let (email, domain) = normalized_email_and_domain(submitted).unwrap();
        assert_eq!(domain, "xn--bcher-kva.example", "{submitted:?}");
        assert!(list.matches(&email, &domain), "{submitted:?}");
    }
    let (email, domain) = normalized_email_and_domain("E\u{301}@CORP.example").unwrap();
    assert!(
        list.matches(&email, &domain),
        "decomposed spelling of a listed address"
    );
    let (email, domain) = normalized_email_and_domain("\u{E9}@corp.example").unwrap();
    assert!(
        !list.matches(&email, &domain),
        "non-ASCII case is significant"
    );
    assert!(normalized_email_and_domain("\u{FF41}lice@corp.example").is_err());
    // A trailing dot is not a second spelling that escapes the domain entry.
    assert!(normalized_email_and_domain("user@xn--bcher-kva.example.").is_err());
    assert!(parse_email_policy_item("\u{FF41}lice@corp.example").is_err());
}

use super::normalize_email_policy_email;
use crate::ValidationErrorKind;
use crate::tests::assert_log_safe;

#[test]
fn email_policy_errors_never_echo_the_domain_or_email() {
    let overlong_domain = format!("{}example", "secretlabel.".repeat(25));
    assert!(overlong_domain.len() > 253);
    let cases = [
        ("   ", ValidationErrorKind::Empty),
        ("@", ValidationErrorKind::Empty),
        (overlong_domain.as_str(), ValidationErrorKind::TooLong),
        ("用户.中国", ValidationErrorKind::NonAscii),
        ("secret.exämple", ValidationErrorKind::NonAscii),
        ("secret\t.example", ValidationErrorKind::ControlChar),
        ("localhost-secret", ValidationErrorKind::Malformed),
        (".secret.example", ValidationErrorKind::Malformed),
        ("secret.example.", ValidationErrorKind::Malformed),
        ("secret..example", ValidationErrorKind::Malformed),
        ("secret_name.example", ValidationErrorKind::Malformed),
        ("secret name.example", ValidationErrorKind::Malformed),
    ];
    for (input, kind) in cases {
        let error = normalize_email_policy_domain(input).unwrap_err();
        assert_eq!(error.kind(), kind, "{input:?}");
        assert_eq!(error.field(), "email policy domain");
        if !input.trim().is_empty() && input != "@" {
            assert_log_safe(&error, input.trim());
        }
        assert!(!error.to_string().contains("secret"), "{error}");
    }

    // Exact-email entries report through the email field.
    let error = parse_email_policy_item("alice@@secret.example").unwrap_err();
    assert_eq!(error.field(), "email");
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_log_safe(&error, "alice@@secret.example");
    let error = normalize_email_policy_email("bob\n@secret.example").unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::ControlChar);
    let error = normalized_email_and_domain("carol@secret").unwrap_err();
    assert_log_safe(&error, "carol@secret");
}

#[test]
fn policy_list_write_path_attaches_the_item_for_the_ui_only() {
    let error = EmailPolicyList::from_items(["ok.example", "  secret-host  ", "never.reached"])
        .unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_eq!(error.field(), "email policy domain");
    assert_eq!(error.input(), Some("secret-host"));
    assert_log_safe(&error, "secret-host");

    let error = r#"["alice@secret"]"#.parse::<EmailPolicyList>().unwrap_err();
    assert_eq!(error.input(), Some("alice@secret"));
    assert_log_safe(&error, "alice@secret");

    let error = r#"{"secret-host": 1}"#.parse::<EmailPolicyList>().unwrap_err();
    assert_eq!(error.kind(), ValidationErrorKind::Malformed);
    assert_eq!(error.field(), "email policy list");
    assert_log_safe(&error, "secret-host");
}

/// The setting's stored form is compact JSON of the sorted, de-duplicated entries, which parses
/// back unchanged: an existing row is never rewritten.
#[test]
fn policy_list_setting_stores_its_entries_and_reads_them_back() {
    let list: EmailPolicyList = r#"[" Ops@Example.com ", "@Corp.Example", "", "ops@example.com"]"#
        .parse()
        .unwrap();
    let stored = list.to_string();
    assert_eq!(stored, r#"["corp.example","ops@example.com"]"#);
    assert_eq!(stored.parse::<EmailPolicyList>().unwrap(), list);
    assert_eq!(EmailPolicyList::default().to_string(), "[]");
    assert_eq!(
        "[]".parse::<EmailPolicyList>().unwrap(),
        EmailPolicyList::default()
    );
}
