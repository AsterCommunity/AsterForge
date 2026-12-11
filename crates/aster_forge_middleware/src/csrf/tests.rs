#![expect(
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use super::*;
#[test]
fn token_comparison_checks_every_byte_and_public_length() {
    let token = build_csrf_token();
    assert!(ensure_token_values(Some(&token), Some(&token)).is_ok());
    for index in 0..token.len() {
        let mut changed = token.as_bytes().to_vec();
        changed[index] = if changed[index] == b'a' { b'b' } else { b'a' };
        let changed = String::from_utf8(changed).unwrap();
        assert_eq!(
            ensure_token_values(Some(&token), Some(&changed))
                .unwrap_err()
                .kind(),
            CsrfErrorKind::TokenInvalid
        );
    }
    assert_eq!(
        ensure_token_values(Some(&token), Some(&token[..token.len() - 1]))
            .unwrap_err()
            .kind(),
        CsrfErrorKind::TokenInvalid
    );
}
#[test]
fn accepts_same_origin_and_public_site_origin() {
    assert!(
        ensure_headers_allowed(
            Some("http://localhost"),
            None,
            Some("same-origin"),
            "http://localhost",
            &["https://forge.example.com".to_string()],
            RequestSourceMode::Required,
        )
        .is_ok()
    );

    assert!(
        ensure_headers_allowed(
            Some("https://forge.example.com"),
            None,
            Some("same-origin"),
            "http://127.0.0.1:3000",
            &["https://forge.example.com".to_string()],
            RequestSourceMode::Required,
        )
        .is_ok()
    );
}
#[test]
fn same_site_fetch_metadata_requires_trusted_origin_or_referer() {
    assert!(
        ensure_headers_allowed(
            Some("https://panel.example.com"),
            None,
            Some("same-site"),
            "https://api.example.com",
            &[
                "https://api.example.com".to_string(),
                "https://panel.example.com".to_string(),
            ],
            RequestSourceMode::OptionalWhenPresent,
        )
        .is_ok()
    );

    assert!(
        ensure_headers_allowed(
            None,
            Some("https://panel.example.com/settings"),
            Some("same-site"),
            "https://api.example.com",
            &[
                "https://api.example.com".to_string(),
                "https://panel.example.com".to_string(),
            ],
            RequestSourceMode::OptionalWhenPresent,
        )
        .is_ok()
    );

    let err = ensure_headers_allowed(
        None,
        None,
        Some("same-site"),
        "https://api.example.com",
        &["https://api.example.com".to_string()],
        RequestSourceMode::OptionalWhenPresent,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestSourceUntrusted);
    assert!(err.message().contains("missing trusted request source"));
}
#[test]
fn rejects_untrusted_fetch_metadata_values() {
    for fetch_site in ["cross-site", "none"] {
        let err = ensure_headers_allowed(
            None,
            None,
            Some(fetch_site),
            "https://forge.example.com",
            &[],
            RequestSourceMode::OptionalWhenPresent,
        )
        .unwrap_err();
        assert_eq!(err.kind(), CsrfErrorKind::RequestSourceUntrusted);
        assert!(err.message().contains("untrusted request source"));
    }
}
#[test]
fn rejects_untrusted_origin_and_missing_required_source() {
    let err = ensure_headers_allowed(
        Some("https://evil.example.com"),
        None,
        None,
        "https://forge.example.com",
        &[],
        RequestSourceMode::OptionalWhenPresent,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestOriginUntrusted);

    let err = ensure_headers_allowed(
        None,
        None,
        None,
        "https://forge.example.com",
        &[],
        RequestSourceMode::Required,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestSourceMissing);
}
#[test]
fn referer_source_check_ignores_long_path_after_bounded_origin() {
    let long_referer = format!("https://forge.example.com/settings/{}", "a".repeat(10_000));

    assert!(
        ensure_headers_allowed(
            None,
            Some(&long_referer),
            Some("same-origin"),
            "https://forge.example.com",
            &[],
            RequestSourceMode::Required,
        )
        .is_ok()
    );
}
#[test]
fn invalid_referer_missing_scheme_reports_invalid_scheme() {
    let err = ensure_headers_allowed(
        None,
        Some("forge.example.com/settings"),
        None,
        "https://forge.example.com",
        &[],
        RequestSourceMode::OptionalWhenPresent,
    )
    .unwrap_err();

    assert_eq!(err.kind(), CsrfErrorKind::RequestSchemeInvalid);
}
#[test]
fn accepts_missing_optional_source() {
    assert!(
        ensure_headers_allowed(
            None,
            None,
            None,
            "https://forge.example.com",
            &[],
            RequestSourceMode::OptionalWhenPresent,
        )
        .is_ok()
    );
}
#[test]
fn build_csrf_token_returns_url_safe_random_value() {
    let token_a = build_csrf_token();
    let token_b = build_csrf_token();

    assert_ne!(token_a, token_b);
    assert!(token_a.len() >= 32);
    assert!(
        token_a
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    );
}
#[test]
fn csrf_token_names_reject_invalid_cookie_and_header_names() {
    let err = CsrfTokenNames::new("", "X-CSRF-Token").unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::TokenNameInvalid);

    let err = CsrfTokenNames::new("aster csrf", "X-CSRF-Token").unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::TokenNameInvalid);

    let err = CsrfTokenNames::new("aster_csrf", "bad header").unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::TokenNameInvalid);
}

/// An oversized value is reported with its limit, never with the value.
#[test]
fn oversized_source_headers_report_the_limit_without_the_value() {
    let origin = format!("https://{}.example", "canary".repeat(400));
    let err = ensure_headers_allowed(
        Some(&origin),
        None,
        None,
        "https://app.example",
        &[],
        RequestSourceMode::Required,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestOriginInvalid);
    assert_eq!(err.message(), "Origin header is too long");
    assert_eq!(err.max_bytes(), Some(MAX_SOURCE_HEADER_LEN));
    assert_eq!(
        err.to_string(),
        format!("Origin header is too long (more than {MAX_SOURCE_HEADER_LEN} bytes)")
    );
    assert!(!format!("{err:?}").contains("canary"));
}

#[test]
fn refusals_are_debug_events_with_the_reason_and_never_a_token_or_header() {
    use aster_forge_logging::{Level, test_support::CapturedLogs};

    let logs = CapturedLogs::new();
    logs.capture(|| {
        let token = "canary-token-value";
        assert!(ensure_token_values(Some(token), Some(token)).is_ok());
        assert!(ensure_token_values(Some(token), Some("canary-token-other")).is_err());
        assert!(ensure_token_values(None, Some(token)).is_err());
        assert!(
            ensure_headers_allowed(
                Some("https://canary-evil.example"),
                None,
                None,
                "https://app.example",
                &[],
                RequestSourceMode::Required,
            )
            .is_err()
        );
    });

    let events = logs.events();
    let reasons: Vec<_> = events.iter().map(|event| event.field("reason")).collect();
    assert_eq!(
        reasons,
        [
            Some("token_invalid"),
            Some("cookie_missing"),
            Some("request_origin_untrusted")
        ]
    );
    assert!(events.iter().all(|event| event.level == Level::Debug));
    assert!(!logs.text().contains("canary"));
}

#[test]
fn every_kind_has_a_distinct_snake_case_name() {
    let kinds = [
        CsrfErrorKind::TokenNameInvalid,
        CsrfErrorKind::CookieMissing,
        CsrfErrorKind::HeaderMissing,
        CsrfErrorKind::TokenInvalid,
        CsrfErrorKind::RequestSourceUntrusted,
        CsrfErrorKind::RequestOriginUntrusted,
        CsrfErrorKind::RequestRefererUntrusted,
        CsrfErrorKind::RequestSourceMissing,
        CsrfErrorKind::RequestSchemeInvalid,
        CsrfErrorKind::RequestHostInvalid,
        CsrfErrorKind::RequestOriginInvalid,
        CsrfErrorKind::RequestRefererInvalid,
        CsrfErrorKind::RequestHeaderValueInvalid,
    ];
    let names: std::collections::BTreeSet<_> = kinds.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(names.len(), kinds.len());
    assert!(names.iter().all(|name| {
        name.bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    }));
}

/// The safe methods of RFC 9110 §9.2.1 are the only ones left alone, whichever `http` version
/// the method comes from (#615: one check for Actix and Axum).
#[test]
fn only_the_safe_methods_are_safe_for_both_method_types() {
    for method in ["GET", "HEAD", "OPTIONS", "TRACE"] {
        assert!(!super::is_unsafe_method(
            &http::Method::from_bytes(method.as_bytes()).unwrap()
        ));
        assert!(!super::is_unsafe_method(&method));
    }
    for method in [
        "POST", "PUT", "PATCH", "DELETE", "CONNECT", "PROPFIND", "get",
    ] {
        assert!(super::is_unsafe_method(
            &http::Method::from_bytes(method.as_bytes()).unwrap()
        ));
    }
    #[cfg(feature = "actix")]
    {
        assert!(!super::is_unsafe_method(&actix_web::http::Method::GET));
        assert!(super::is_unsafe_method(&actix_web::http::Method::POST));
    }
}

/// The request origin a policy names is bounded and normalized before it is compared.
#[test]
fn the_request_origin_is_bounded_and_normalized() {
    assert_eq!(
        super::request_origin("https", "forge.example.com").unwrap(),
        "https://forge.example.com"
    );
    assert_eq!(
        super::request_origin("https", &"h".repeat(513))
            .unwrap_err()
            .kind(),
        CsrfErrorKind::RequestHostInvalid
    );
    assert_eq!(
        super::request_origin(&"x".repeat(17), "forge.example.com")
            .unwrap_err()
            .kind(),
        CsrfErrorKind::RequestSchemeInvalid
    );
}

/// The own origin is the configured one, or the host the request arrived with: under
/// `RequestHost` the `Host` header (the URI authority without one) is the service's own over
/// `http` or `https`; under `Configured` that `Host` means nothing.
#[test]
fn the_own_origin_is_configured_or_the_arrival_host() {
    let request_host = RequestSourcePolicy {
        own_origin: OwnOrigin::RequestHost,
        public_site_origins: Vec::new(),
        mode: RequestSourceMode::Required,
    };
    let configured = RequestSourcePolicy {
        own_origin: OwnOrigin::Configured {
            scheme: "https".to_owned(),
            host: "forge.example.com".to_owned(),
        },
        ..request_host.clone()
    };
    let check = |policy: &RequestSourcePolicy, origin: &str, host: Option<&str>| {
        ensure_request_source(Some(origin), None, None, policy, host).map_err(|error| error.kind())
    };
    let host = super::arrival_host(Some(b"evil.example".as_slice()), Some("forge.example.com"));
    assert_eq!(host, Some("evil.example"), "the Host header wins");
    assert_eq!(
        super::arrival_host(None, Some("forge.example.com")),
        Some("forge.example.com")
    );

    for origin in ["https://forge.example.com", "http://forge.example.com"] {
        assert_eq!(
            check(&request_host, origin, Some("forge.example.com")),
            Ok(())
        );
    }
    assert_eq!(
        check(
            &request_host,
            "https://evil.example",
            Some("forge.example.com")
        ),
        Err(CsrfErrorKind::RequestOriginUntrusted)
    );
    assert_eq!(
        check(&request_host, "https://forge.example.com", None),
        Err(CsrfErrorKind::RequestOriginUntrusted)
    );
    assert_eq!(
        check(
            &configured,
            "https://forge.example.com",
            Some("evil.example")
        ),
        Ok(())
    );
    assert_eq!(
        check(&configured, "https://evil.example", Some("evil.example")),
        Err(CsrfErrorKind::RequestOriginUntrusted)
    );
}
