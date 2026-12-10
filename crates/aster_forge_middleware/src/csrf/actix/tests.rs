use actix_web::cookie_0_18::Cookie;

use crate::csrf::{CSRF_COOKIE, CSRF_HEADER, CsrfErrorKind};

use super::{
    CsrfTokenNames, RequestSourceMode, ensure_double_submit_token, ensure_headers_allowed,
    ensure_request_source_allowed,
};

fn host_with_len(len: usize) -> String {
    let suffix = ".example.com";
    format!("{}{}", "a".repeat(len - suffix.len()), suffix)
}

#[test]
fn configured_header_name_remains_usable_with_actix_header_apis() {
    let names = CsrfTokenNames::new("custom_csrf", "X-Custom-CSRF").unwrap();
    let req = actix_web::test::TestRequest::post()
        .cookie_0_18(Cookie::new("custom_csrf", "token"))
        .insert_header((names.header_name_str(), "token"))
        .to_http_request();
    assert!(ensure_double_submit_token(&req, &names).is_ok());
}

#[test]
fn opaque_source_headers_are_rejected_in_optional_mode() {
    for (name, expected) in [
        ("origin", CsrfErrorKind::RequestOriginInvalid),
        ("referer", CsrfErrorKind::RequestSchemeInvalid),
        ("sec-fetch-site", CsrfErrorKind::RequestHeaderValueInvalid),
    ] {
        let req = actix_web::test::TestRequest::post()
            .insert_header((
                name,
                actix_web::http::header::HeaderValue::from_bytes(&[0xff]).unwrap(),
            ))
            .to_http_request();
        assert_eq!(
            ensure_request_source_allowed(&req, &[], RequestSourceMode::OptionalWhenPresent)
                .unwrap_err()
                .kind(),
            expected
        );
    }
}

#[test]
fn rejects_oversized_request_source_values_before_normalization() {
    let max_host = host_with_len(512);
    let req = actix_web::test::TestRequest::post()
        .insert_header(("Host", max_host.as_str()))
        .insert_header(("Origin", format!("http://{max_host}")))
        .to_http_request();
    assert!(ensure_request_source_allowed(&req, &[], RequestSourceMode::Required).is_ok());

    let long_host = host_with_len(513);
    let req = actix_web::test::TestRequest::post()
        .insert_header(("Host", long_host))
        .insert_header(("Origin", "https://forge.example.com"))
        .to_http_request();
    let err = ensure_request_source_allowed(&req, &[], RequestSourceMode::Required).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestHostInvalid);

    let req = actix_web::test::TestRequest::post()
        .insert_header(("Host", "forge.example.com"))
        .insert_header(("X-Forwarded-Proto", "x".repeat(17)))
        .insert_header(("Origin", "https://forge.example.com"))
        .to_http_request();
    let err = ensure_request_source_allowed(&req, &[], RequestSourceMode::Required).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestSchemeInvalid);

    let max_origin = format!("https://{}", host_with_len(2040));
    assert_eq!(max_origin.len(), 2048);
    assert!(
        ensure_headers_allowed(
            Some(&max_origin),
            None,
            None,
            "https://forge.example.com",
            std::slice::from_ref(&max_origin),
            RequestSourceMode::OptionalWhenPresent,
        )
        .is_ok()
    );

    let long_origin = format!("https://{}", host_with_len(2041));
    assert_eq!(long_origin.len(), 2049);
    let err = ensure_headers_allowed(
        Some(&long_origin),
        None,
        None,
        "https://forge.example.com",
        &[],
        RequestSourceMode::OptionalWhenPresent,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestOriginInvalid);

    let max_referer_authority = host_with_len(528);
    let max_referer_origin = format!("https://{max_referer_authority}");
    let max_referer = format!("{max_referer_origin}/settings");
    assert!(
        ensure_headers_allowed(
            None,
            Some(&max_referer),
            None,
            "https://forge.example.com",
            &[max_referer_origin],
            RequestSourceMode::OptionalWhenPresent,
        )
        .is_ok()
    );

    let long_referer_authority = format!("https://{}.example.com/settings", "a".repeat(600));
    let err = ensure_headers_allowed(
        None,
        Some(&long_referer_authority),
        None,
        "https://forge.example.com",
        &[],
        RequestSourceMode::OptionalWhenPresent,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestRefererInvalid);

    let max_fetch_site = "x".repeat(64);
    assert!(
        ensure_headers_allowed(
            None,
            None,
            Some(&max_fetch_site),
            "https://forge.example.com",
            &[],
            RequestSourceMode::OptionalWhenPresent,
        )
        .is_ok()
    );

    let long_fetch_site = "x".repeat(65);
    let err = ensure_headers_allowed(
        None,
        None,
        Some(&long_fetch_site),
        "https://forge.example.com",
        &[],
        RequestSourceMode::OptionalWhenPresent,
    )
    .unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::RequestHeaderValueInvalid);
}

#[test]
fn accepts_ipv6_request_host_origin_match() {
    let req = actix_web::test::TestRequest::post()
        .insert_header(("Host", "[2001:db8::1]:8443"))
        .insert_header(("Origin", "http://[2001:db8::1]:8443"))
        .to_http_request();

    assert!(ensure_request_source_allowed(&req, &[], RequestSourceMode::Required).is_ok());
}

#[test]
fn csrf_token_check_requires_cookie_for_cookie_authenticated_writes() {
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/profile")
        .to_http_request();

    let err = ensure_double_submit_token(&req, &CsrfTokenNames::default()).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::CookieMissing);
}

#[test]
fn csrf_token_check_requires_matching_cookie_and_header() {
    let req = actix_web::test::TestRequest::patch()
        .uri("/api/v1/auth/profile")
        .insert_header(("Origin", "http://localhost"))
        .cookie_0_18(Cookie::new(CSRF_COOKIE, "token-a"))
        .insert_header((CSRF_HEADER, "token-a"))
        .to_http_request();
    assert!(ensure_double_submit_token(&req, &CsrfTokenNames::default()).is_ok());

    let missing_header = actix_web::test::TestRequest::patch()
        .uri("/api/v1/auth/profile")
        .insert_header(("Origin", "http://localhost"))
        .cookie_0_18(Cookie::new(CSRF_COOKIE, "token-a"))
        .to_http_request();
    let err = ensure_double_submit_token(&missing_header, &CsrfTokenNames::default()).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::HeaderMissing);

    let mismatch = actix_web::test::TestRequest::patch()
        .uri("/api/v1/auth/profile")
        .insert_header(("Origin", "http://localhost"))
        .cookie_0_18(Cookie::new(CSRF_COOKIE, "token-a"))
        .insert_header((CSRF_HEADER, "token-b"))
        .to_http_request();
    let err = ensure_double_submit_token(&mismatch, &CsrfTokenNames::default()).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::TokenInvalid);
}

#[test]
fn csrf_token_check_rejects_tokens_of_different_lengths() {
    let req = actix_web::test::TestRequest::patch()
        .uri("/api/v1/auth/profile")
        .cookie_0_18(Cookie::new(CSRF_COOKIE, "token-a"))
        .insert_header((CSRF_HEADER, "token-a-with-a-longer-value"))
        .to_http_request();
    let err = ensure_double_submit_token(&req, &CsrfTokenNames::default()).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::TokenInvalid);
}

#[test]
fn csrf_token_check_accepts_custom_cookie_and_header_names() {
    let names = CsrfTokenNames::new("aster_yggdrasil_csrf", "X-Yggdrasil-CSRF-Token")
        .expect("custom CSRF token names should be valid");
    assert_eq!(names.cookie_name(), "aster_yggdrasil_csrf");
    assert_eq!(names.header_name_str(), "x-yggdrasil-csrf-token");

    let req = actix_web::test::TestRequest::patch()
        .cookie_0_18(Cookie::new("aster_yggdrasil_csrf", "token-a"))
        .insert_header(("X-Yggdrasil-CSRF-Token", "token-a"))
        .to_http_request();
    assert!(ensure_double_submit_token(&req, &names).is_ok());

    let default_req = actix_web::test::TestRequest::patch()
        .cookie_0_18(Cookie::new(CSRF_COOKIE, "token-a"))
        .insert_header((CSRF_HEADER, "token-a"))
        .to_http_request();
    let err = ensure_double_submit_token(&default_req, &names).unwrap_err();
    assert_eq!(err.kind(), CsrfErrorKind::CookieMissing);
}
