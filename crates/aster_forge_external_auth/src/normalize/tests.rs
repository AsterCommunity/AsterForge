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
fn icon_url_allows_root_relative_and_https_or_loopback_http() {
    assert_eq!(
        normalize_icon_url_input(Some("/assets/icon.svg".to_string()), 2048).unwrap(),
        Some("/assets/icon.svg".to_string())
    );
    assert!(normalize_icon_url_input(Some("http://localhost/icon.svg".to_string()), 2048).is_ok());
    assert!(
        normalize_icon_url_input(Some("//cdn.example.com/icon.svg".to_string()), 2048).is_err()
    );
    assert!(
        normalize_icon_url_input(Some("http://example.com/icon.svg".to_string()), 2048).is_err()
    );
}

#[test]
fn issuer_url_rejects_query_and_strips_trailing_slash() {
    assert_eq!(
        normalize_issuer_url_input(Some("https://id.example.com/".to_string()), true, 512).unwrap(),
        Some("https://id.example.com".to_string())
    );
    assert!(
        normalize_issuer_url_input(Some("https://id.example.com/?x=1".to_string()), true, 512)
            .is_err()
    );
    assert!(normalize_issuer_url_input(None, true, 512).is_err());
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
fn state_and_token_hash_use_sha256_hex() {
    // FIPS 180-2 vector for "abc".
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(token_hash("abc").as_str(), abc);
    assert_eq!(state_hash("abc").as_str(), abc);
    assert_eq!(state_hash("state"), token_hash("state"));
    assert_eq!(
        token_hash("").as_str(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn token_hash_persists_as_its_string_and_compares_with_the_stored_column() {
    let stored: String = token_hash("browser-proof").into();
    assert_eq!(stored, token_hash("browser-proof").as_str());
    assert_eq!(stored.len(), 64);
    // `PartialEq<str>` and `PartialEq<&str>`, the hash on the left.
    assert_eq!(token_hash("browser-proof"), *stored.as_str());
    assert_eq!(token_hash("browser-proof"), stored.as_str());
    assert_eq!(token_hash("browser-proof"), token_hash("browser-proof"));
}

#[test]
fn token_hash_refuses_everything_but_its_own_stored_form() {
    let hash = token_hash("browser-proof");
    let stored = hash.as_str().to_owned();
    let mut last_changed = stored.clone();
    last_changed.replace_range(63.., if stored.ends_with('0') { "1" } else { "0" });
    for other in [
        // The raw token is not its hash.
        "browser-proof".to_owned(),
        // Another token's hash.
        token_hash("browser-proof2").as_str().to_owned(),
        // The stored form is lowercase hex; another case is another value.
        stored.to_ascii_uppercase(),
        // A truncated, an extended and an empty column.
        stored[..63].to_owned(),
        format!("{stored}0"),
        String::new(),
        last_changed,
    ] {
        assert_ne!(hash, other.as_str(), "{other:?}");
    }
    assert_ne!(hash, token_hash("browser-proof2"));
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
            Some("http://example.com/icon.svg".to_string()),
            2048
        )),
        ("icon_url", Problem::NotPathOrHttps)
    );
    assert_eq!(
        refusal(normalize_icon_url_input(Some("a b".to_string()), 2048)),
        ("icon_url", Problem::ContainsWhitespace)
    );
    assert_eq!(
        refusal(normalize_issuer_url_input(None, true, 512)),
        ("issuer_url", Problem::Empty)
    );
    assert_eq!(
        refusal(normalize_issuer_url_input(
            Some("https://id.example.com/?x=1".to_string()),
            true,
            512
        )),
        ("issuer_url", Problem::HasQuery)
    );
    assert_eq!(
        refusal(normalize_manual_endpoint_input(
            Some("https://id.example.com/token#f".to_string()),
            "token_url",
            false,
            true,
            2048
        )),
        ("token_url", Problem::HasFragment)
    );
    assert_eq!(
        refusal(normalize_manual_endpoint_input(
            Some("http://id.example.com/token".to_string()),
            "token_url",
            false,
            true,
            2048
        )),
        ("token_url", Problem::NotHttps)
    );
    assert_eq!(
        refusal(normalize_manual_endpoint_input(
            Some("https://id.example.com/token".to_string()),
            "token_url",
            false,
            false,
            2048
        )),
        ("token_url", Problem::NotSupported)
    );
    assert!(matches!(
        refusal(normalize_manual_endpoint_input(
            Some("not a url".to_string()),
            "token_url",
            false,
            true,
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
