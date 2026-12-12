//! Tests of the normalization helpers.

use super::*;

#[test]
fn provider_key_is_lowercase_hyphenated_identifier() {
    assert_eq!(normalize_provider_key(" GitHub ").unwrap(), "github");
    assert_eq!(
        normalize_provider_key("microsoft-work").unwrap(),
        "microsoft-work"
    );
    assert!(normalize_provider_key("-bad").is_err());
    assert!(normalize_provider_key("bad_underscore").is_err());
}

#[test]
fn scopes_are_deduplicated_and_oidc_scopes_include_openid() {
    assert_eq!(
        normalize_scopes_with_default(
            Some("email profile email"),
            "",
            ExternalAuthProtocol::OAuth2
        )
        .unwrap(),
        "email profile"
    );
    assert_eq!(
        normalize_scopes_with_default(Some("email"), "", ExternalAuthProtocol::Oidc).unwrap(),
        "openid email"
    );
}

#[test]
fn icon_url_allows_root_relative_and_http_or_https() {
    assert_eq!(
        normalize_icon_url_input(Some("/assets/icon.svg".to_string()), 2048).unwrap(),
        Some("/assets/icon.svg".to_string())
    );
    // Plain http is the operator's choice: a LAN host as well as localhost.
    assert!(normalize_icon_url_input(Some("http://localhost/icon.svg".to_string()), 2048).is_ok());
    assert!(
        normalize_icon_url_input(Some("http://192.168.1.10/icon.svg".to_string()), 2048).is_ok()
    );
    assert!(
        normalize_icon_url_input(Some("https://cdn.example.com/icon.svg".to_string()), 2048)
            .is_ok()
    );
    assert!(
        normalize_icon_url_input(Some("//cdn.example.com/icon.svg".to_string()), 2048).is_err()
    );
}

#[test]
fn issuer_url_rejects_query_and_strips_trailing_slash() {
    assert_eq!(
        normalize_issuer_url_input(
            Some("https://id.example.com/".to_string()),
            EndpointRequirement::Required,
            512
        )
        .unwrap(),
        Some("https://id.example.com".to_string())
    );
    assert!(
        normalize_issuer_url_input(
            Some("https://id.example.com/?x=1".to_string()),
            EndpointRequirement::Required,
            512
        )
        .is_err()
    );
    assert!(normalize_issuer_url_input(None, EndpointRequirement::Required, 512).is_err());
}

#[test]
fn allowed_domains_are_normalized_and_deduplicated() {
    assert_eq!(
        normalize_allowed_domains(Some(vec![
            " Example.COM ".to_string(),
            "@example.com".to_string(),
            "sub.example.com".to_string(),
        ]))
        .unwrap()
        .as_deref(),
        Some(r#"["example.com","sub.example.com"]"#)
    );
    assert!(email_domain_allowed(Some(r#"["example.com"]"#), "user@example.com").unwrap());
    assert!(!email_domain_allowed(Some(r#"["example.com"]"#), "user@test.com").unwrap());
}

#[test]
fn return_path_and_flow_token_reject_unsafe_values() {
    assert_eq!(normalize_return_path(None, 2048).unwrap(), "/");
    assert_eq!(
        normalize_return_path(Some("/dashboard?tab=auth"), 2048).unwrap(),
        "/dashboard?tab=auth"
    );
    assert!(normalize_return_path(Some("//evil.example.com"), 2048).is_err());
    assert!(normalize_return_path(Some("/bad\\path"), 2048).is_err());
    // Control characters (CR/LF, TAB, NUL) must not pass: products may emit
    // the stored path into redirects or logs where they become injection
    // primitives. The scopes/claims/provider-key normalizers already reject
    // `char::is_control`; return_path must match.
    assert!(normalize_return_path(Some("/ok\r\nhttps://evil.example.com"), 2048).is_err());
    assert!(normalize_return_path(Some("/tab\ttab"), 2048).is_err());
    assert!(normalize_return_path(Some("/nul\0byte"), 2048).is_err());

    assert_eq!(normalize_flow_token(" token ", 128).unwrap(), "token");
    assert!(normalize_flow_token("bad token", 128).is_err());
}

#[test]
#[ignore = "controlled before/after CPU measurement"]
#[expect(
    clippy::print_stdout,
    reason = "timing probe: prints the duration for a run with --nocapture"
)]
fn measure_scope_workload() {
    let input: String = (0..20_000)
        .map(|i| format!("scope{i} "))
        .collect::<Vec<_>>()
        .concat();
    let start = std::time::Instant::now();
    let output =
        super::normalize_scopes(Some(&input), super::ExternalAuthProtocol::OAuth2).unwrap();
    assert_eq!(output.split_whitespace().count(), 20_000);
    println!("auth_scopes_us={}", start.elapsed().as_micros());
}

/// The refusal of `result`, which must be [`ExternalAuthError::InvalidInput`].
fn refusal<T: std::fmt::Debug>(result: Result<T>) -> (&'static str, Problem) {
    match result {
        Err(ExternalAuthError::InvalidInput { field, problem }) => (field, problem),
        other => panic!("expected a refused input: {other:?}"),
    }
}

#[test]
fn text_refusals_name_the_field_and_the_rule() {
    assert_eq!(
        refusal(normalize_provider_key("x")),
        (
            "key",
            Problem::LengthOutOfRange {
                min_bytes: 2,
                max_bytes: 64
            }
        )
    );
    assert_eq!(
        refusal(normalize_provider_key("bad_underscore")),
        ("key", Problem::NotKeyCharacters)
    );
    assert_eq!(
        refusal(normalize_provider_key("-bad")),
        ("key", Problem::EdgeHyphen)
    );
    assert_eq!(
        refusal(normalize_required_field("  ", "client_id", 8)),
        ("client_id", Problem::Empty)
    );
    assert_eq!(
        refusal(normalize_required_field("123456789", "client_id", 8)),
        ("client_id", Problem::TooLong { max_bytes: 8 })
    );
    assert_eq!(
        refusal(normalize_optional_claim(
            Some("c".repeat(129)),
            "email_claim"
        )),
        ("email_claim", Problem::TooLong { max_bytes: 128 })
    );
    assert_eq!(
        refusal(normalize_scopes(
            Some("openid bad\u{1}scope"),
            ExternalAuthProtocol::Oidc
        )),
        ("scopes", Problem::ContainsControl)
    );
    assert_eq!(
        refusal(normalize_scopes(
            Some(&"s".repeat(129)),
            ExternalAuthProtocol::Oidc
        )),
        ("scopes", Problem::TooLong { max_bytes: 128 })
    );
}

#[test]
fn url_and_path_refusals_name_the_field_and_the_rule() {
    assert_eq!(
        refusal(normalize_icon_url_input(
            Some("ftp://example.com/icon.svg".to_string()),
            2048
        )),
        ("icon_url", Problem::NotPathOrHttpUrl)
    );
    assert_eq!(
        refusal(normalize_icon_url_input(Some("a b".to_string()), 2048)),
        ("icon_url", Problem::ContainsWhitespace)
    );
    assert_eq!(
        refusal(normalize_issuer_url_input(
            None,
            EndpointRequirement::Required,
            512
        )),
        ("issuer_url", Problem::Empty)
    );
    assert_eq!(
        refusal(normalize_issuer_url_input(
            Some("https://id.example.com/?x=1".to_string()),
            EndpointRequirement::Required,
            512
        )),
        ("issuer_url", Problem::HasQuery)
    );
    assert_eq!(
        refusal(normalize_manual_endpoint_input(
            Some("https://id.example.com/token#f".to_string()),
            "token_url",
            EndpointRequirement::Optional,
            2048
        )),
        ("token_url", Problem::HasFragment)
    );
    assert_eq!(
        refusal(normalize_manual_endpoint_input(
            Some("ftp://id.example.com/token".to_string()),
            "token_url",
            EndpointRequirement::Optional,
            2048
        )),
        ("token_url", Problem::NotHttpScheme)
    );
    // Plain http is the operator's choice: a self-hosted provider on a LAN.
    assert_eq!(
        normalize_manual_endpoint_input(
            Some("http://idp.lan/token".to_string()),
            "token_url",
            EndpointRequirement::Optional,
            2048
        )
        .unwrap(),
        Some("http://idp.lan/token".to_string())
    );
    assert_eq!(
        refusal(normalize_manual_endpoint_input(
            Some("https://id.example.com/token".to_string()),
            "token_url",
            EndpointRequirement::Unsupported,
            2048
        )),
        ("token_url", Problem::NotSupported)
    );
    assert!(matches!(
        refusal(normalize_manual_endpoint_input(
            Some("not a url".to_string()),
            "token_url",
            EndpointRequirement::Optional,
            2048
        )),
        ("token_url", Problem::NotUrl(_))
    ));
    let error = normalize_allowed_domains(Some(vec!["canary private".to_string()]))
        .expect_err("not a domain");
    assert!(!error.to_string().contains("canary"), "{error}");
    assert_eq!(
        refusal::<Option<String>>(Err(error)),
        ("allowed_domains", Problem::NotDomain)
    );
    assert_eq!(
        refusal(normalize_return_path(Some("//evil.example.com"), 2048)),
        ("return_path", Problem::NotRootRelativePath)
    );
    assert_eq!(
        refusal(normalize_return_path(Some("/long"), 3)),
        ("return_path", Problem::TooLong { max_bytes: 3 })
    );
    assert_eq!(
        refusal(normalize_flow_token(" ", 128)),
        ("flow_token", Problem::Empty)
    );
    assert_eq!(
        refusal(normalize_flow_token("bad token", 128)),
        ("flow_token", Problem::ContainsWhitespace)
    );
    assert_eq!(
        refusal(normalize_flow_token("long", 3)),
        ("flow_token", Problem::TooLong { max_bytes: 3 })
    );
}

/// Stored allowed domains that do not decode are a stored-state failure that keeps only the
/// decoder's position, never the stored text.
#[test]
fn malformed_stored_allowed_domains_are_refused_without_their_value() {
    let error =
        parse_allowed_domains(Some(r#"["canary.example", 7]"#)).expect_err("not a string list");
    assert!(
        matches!(
            error,
            ExternalAuthError::InvalidStored {
                field: "allowed_domains",
                problem: Problem::NotJson { line: 1, .. },
            }
        ),
        "{error:?}"
    );
    assert!(!format!("{error} {error:?}").contains("canary"));
}

#[test]
fn serialized_allowed_domains_match_serde_json() {
    let domains = vec!["example.com".to_string(), "sub.example-2.org".to_string()];
    let stored = normalize_allowed_domains(Some(domains.clone()))
        .expect("valid domains")
        .expect("domains are kept");
    assert_eq!(stored, serde_json::to_string(&domains).expect("serializes"));
    assert_eq!(
        parse_allowed_domains(Some(&stored)).expect("decodes"),
        domains
    );
}

/// What each requirement does with a value and without one, for a manual endpoint and for the
/// issuer: `Required` refuses nothing, `Unsupported` refuses a value, `Optional` takes either.
#[test]
fn every_requirement_decides_with_and_without_a_value() {
    use EndpointRequirement::{Optional, Required, Unsupported};

    enum Expected {
        Kept,
        Absent,
        Refused(Problem),
    }

    let value = || Some("https://id.example.com/path".to_string());
    for (input, requirement, expected) in [
        (None, Required, Expected::Refused(Problem::Empty)),
        (None, Optional, Expected::Absent),
        (None, Unsupported, Expected::Absent),
        (value(), Required, Expected::Kept),
        (value(), Optional, Expected::Kept),
        (
            value(),
            Unsupported,
            Expected::Refused(Problem::NotSupported),
        ),
    ] {
        let label = format!("{input:?} {requirement:?}");
        let endpoint =
            normalize_manual_endpoint_input(input.clone(), "token_url", requirement, 2048);
        let issuer = normalize_issuer_url_input(input, requirement, 512);
        match expected {
            Expected::Kept => {
                assert_eq!(
                    endpoint.unwrap().as_deref(),
                    Some("https://id.example.com/path"),
                    "{label}"
                );
                assert_eq!(
                    issuer.unwrap().as_deref(),
                    Some("https://id.example.com/path"),
                    "{label}"
                );
            }
            Expected::Absent => {
                assert_eq!(endpoint.unwrap(), None, "{label}");
                assert_eq!(issuer.unwrap(), None, "{label}");
            }
            Expected::Refused(problem) => {
                assert_eq!(refusal(endpoint), ("token_url", problem), "{label}");
                assert_eq!(refusal(issuer), ("issuer_url", problem), "{label}");
            }
        }
    }
}
