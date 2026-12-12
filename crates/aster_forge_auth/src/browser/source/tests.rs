//! The source and double-submit checks, moved with them from `aster_forge_middleware::csrf`.

#![expect(
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]

use aster_forge_utils::net::Scheme;

use super::*;
use crate::cookies::tests::request_origin;

/// The configured origins `https://forge.example.com` and `https://site.example.com`; the
/// request came in on `https://attacker.example`, which only they decide against.
fn check(
    origin: Option<&str>,
    referer: Option<&str>,
    sec_fetch_site: Option<&str>,
    mode: RequestSourceMode,
) -> Result<(), BrowserRefusal> {
    let configured: PublicSiteOrigins =
        r#"["https://forge.example.com", "https://site.example.com"]"#
            .parse()
            .expect("origins");
    check_source(
        SourceHeaders {
            origin,
            referer,
            sec_fetch_site,
        },
        &request_origin(Scheme::Https, Some("attacker.example")),
        &configured,
        mode,
    )
    .map_err(|refused| refused.refusal)
}

use RequestSourceMode::{OptionalWhenPresent, Required};

#[test]
fn the_token_comparison_checks_every_byte_and_the_length() {
    let token = new_csrf_token();
    assert_eq!(token.len(), 43, "256 bits, URL-safe, unpadded");
    assert!(
        token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    );
    assert_ne!(token, new_csrf_token());
    assert!(check_token(Some(&token), Some(&token)).is_ok());
    for index in 0..token.len() {
        let mut changed = token.as_bytes().to_vec();
        changed[index] = if changed[index] == b'a' { b'b' } else { b'a' };
        let changed = String::from_utf8(changed).expect("ASCII");
        assert_eq!(
            check_token(Some(&token), Some(&changed)).map_err(|refused| refused.refusal),
            Err(BrowserRefusal::CsrfInvalid)
        );
    }
    assert_eq!(
        check_token(Some(&token), Some(&token[..token.len() - 1])).map_err(|r| r.refusal),
        Err(BrowserRefusal::CsrfInvalid)
    );
    for (cookie, header) in [
        (None, Some("t")),
        (Some("t"), None),
        (Some("t"), Some("  ")),
    ] {
        assert_eq!(
            check_token(cookie, header).map_err(|refused| refused.refusal),
            Err(BrowserRefusal::CsrfMissing)
        );
    }
}

#[test]
fn the_own_and_the_trusted_origins_pass() {
    for origin in ["https://forge.example.com", "https://site.example.com"] {
        assert_eq!(
            check(Some(origin), None, Some("same-origin"), Required),
            Ok(())
        );
    }
    assert_eq!(
        check(
            None,
            Some("https://forge.example.com/a/b?c#d"),
            None,
            Required
        ),
        Ok(())
    );
}

#[test]
fn an_untrusted_or_missing_source_is_refused() {
    assert_eq!(
        check(
            Some("https://attacker.example"),
            None,
            None,
            OptionalWhenPresent
        ),
        Err(BrowserRefusal::UntrustedSource),
        "never the request's own origin once origins are configured"
    );
    assert_eq!(
        check(
            None,
            Some("https://attacker.example/x"),
            None,
            OptionalWhenPresent
        ),
        Err(BrowserRefusal::UntrustedSource)
    );
    for fetch in ["cross-site", "none", "Cross-Site"] {
        assert_eq!(
            check(None, None, Some(fetch), OptionalWhenPresent),
            Err(BrowserRefusal::UntrustedSource),
            "{fetch}"
        );
    }
    assert_eq!(
        check(None, None, Some("same-site"), OptionalWhenPresent),
        Err(BrowserRefusal::UntrustedSource),
        "a sibling site must name itself"
    );
    assert_eq!(
        check(None, None, None, Required),
        Err(BrowserRefusal::UntrustedSource)
    );
    assert_eq!(check(None, None, None, OptionalWhenPresent), Ok(()));
}

#[test]
fn a_malformed_or_oversized_source_is_refused() {
    let long = format!("https://{}", "a".repeat(MAX_SOURCE_HEADER_LEN));
    let long_fetch = "s".repeat(MAX_SEC_FETCH_SITE_LEN + 1);
    for (origin, referer, fetch) in [
        (Some(long.as_str()), None, None),
        (Some("not an origin"), None, None),
        // An opaque origin (a sandboxed frame, a `data:` page, a cross-origin redirect).
        (Some("null"), None, None),
        (None, Some("no-scheme"), None),
        (None, None, Some(long_fetch.as_str())),
    ] {
        assert_eq!(
            check(origin, referer, fetch, OptionalWhenPresent),
            Err(BrowserRefusal::MalformedSource),
            "{origin:?} {referer:?} {fetch:?}"
        );
    }
}

#[test]
fn a_fresh_install_trusts_the_request_s_own_origin_only() {
    let check = |origin: &str, request: RequestOrigin| {
        check_source(
            SourceHeaders {
                origin: Some(origin),
                referer: None,
                sec_fetch_site: None,
            },
            &request,
            &PublicSiteOrigins::default(),
            Required,
        )
        .map_err(|refused| refused.refusal)
    };
    let lan = || request_origin(Scheme::Http, Some("lan.box:8080"));
    assert_eq!(check("http://lan.box:8080", lan()), Ok(()));
    assert_eq!(
        check("https://lan.box:8080", lan()),
        Err(BrowserRefusal::UntrustedSource),
        "another scheme is another origin"
    );
    assert_eq!(
        check("http://lan.box:8081", lan()),
        Err(BrowserRefusal::UntrustedSource),
        "another port is another origin"
    );
    assert_eq!(
        check("http://lan.box:8080", request_origin(Scheme::Http, None)),
        Err(BrowserRefusal::UntrustedSource),
        "a request that names no origin trusts none"
    );
}

#[test]
fn only_the_safe_methods_are_safe() {
    for method in ["GET", "HEAD", "OPTIONS", "TRACE"] {
        assert!(!is_unsafe(method), "{method}");
    }
    for method in ["POST", "PUT", "PATCH", "DELETE", "get"] {
        assert!(is_unsafe(method), "{method}");
    }
}
