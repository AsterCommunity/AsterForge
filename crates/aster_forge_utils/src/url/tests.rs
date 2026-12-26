//! The URL helpers' tests.

use super::UrlProblem;
use super::{
    HttpBaseUrlOptions, OriginWildcard, PublicSiteOrigins, RequestOrigin, has_http_scheme,
    normalize_http_base_url, normalize_origin, parse_url, url_with_credentials,
};
use crate::UtilsError;
use percent_encoding::percent_decode_str;
use url::Url;

fn decode_userinfo(value: &str) -> String {
    percent_decode_str(value)
        .decode_utf8()
        .unwrap()
        .into_owned()
}

#[test]
fn credentials_are_percent_encoded_once_and_round_trip() {
    let username = "user#[]{}^+=*@:/?%\u{63a7}\u{5236}";
    let password = "pass#[]{}^+=*@:/?%\u{0001}\u{5bc6}\u{7801}";
    let url = url_with_credentials(
        "postgres://db.example:5432/app?sslmode=require#driver",
        Some(username),
        Some(password),
        "database base URL",
    )
    .unwrap();

    assert_eq!(url.host_str(), Some("db.example"));
    assert_eq!(url.path(), "/app");
    assert_eq!(url.query(), Some("sslmode=require"));
    assert_eq!(url.fragment(), Some("driver"));
    assert_eq!(decode_userinfo(url.username()), username);
    assert_eq!(decode_userinfo(url.password().unwrap()), password);
    assert!(!url.as_str().contains(username));
    assert!(!url.as_str().contains(password));
    assert_eq!(Url::parse(url.as_str()).unwrap(), url);
}

#[test]
fn credentials_with_percent_escapes_round_trip_unchanged() {
    // A raw `%2F` must stay the three characters `%`, `2`, `F` after the consumer decodes
    // the userinfo, not become `/`.
    for raw in ["raw%2F#\u{5bc6}\u{7801}", "%41%", "100%25"] {
        let url = url_with_credentials(
            "redis://cache.example:6379/0",
            Some(raw),
            Some(raw),
            "Redis base URL",
        )
        .unwrap();
        assert_eq!(decode_userinfo(url.username()), raw);
        assert_eq!(decode_userinfo(url.password().unwrap()), raw);
    }
}

#[test]
fn credentials_support_password_only_and_empty_username() {
    let password_only = url_with_credentials(
        "redis://cache.example:6379/2?protocol=resp3",
        None,
        Some("#secret[]"),
        "Redis base URL",
    )
    .unwrap();
    assert_eq!(password_only.username(), "");
    assert_eq!(
        decode_userinfo(password_only.password().unwrap()),
        "#secret[]"
    );

    let empty_username = url_with_credentials(
        "redis://cache.example:6379/2",
        Some(""),
        Some("secret"),
        "Redis base URL",
    )
    .unwrap();
    assert_eq!(empty_username.username(), "");
    assert_eq!(empty_username.password(), Some("secret"));
}

#[test]
fn credentials_reject_existing_userinfo_without_exposing_raw_password() {
    for base_url in [
        "redis://user@cache.example/0",
        "redis://:password@cache.example/0",
        "redis://@cache.example/0",
    ] {
        let error = url_with_credentials(
            base_url,
            Some("replacement"),
            Some("raw#replacement"),
            "Redis base URL",
        )
        .unwrap_err();
        assert_eq!(
            error,
            UtilsError::InvalidUrl {
                field: "Redis base URL",
                problem: UrlProblem::HasUserinfo
            }
        );
        assert!(!error.to_string().contains("raw#replacement"));
    }
}

#[test]
fn credentials_reject_hostless_and_invalid_base_urls() {
    for base_url in [
        "mailto:user@example.com",
        "data:text/plain,hello",
        "redis+unix:///tmp/redis.sock",
    ] {
        let error = url_with_credentials(base_url, None, Some("raw#secret"), "credential base URL")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid credential base URL: must include an authority host for credentials"
        );
        assert!(!error.to_string().contains("raw#secret"));
    }

    let error = url_with_credentials(
        "not a URL",
        Some("user"),
        Some("raw#secret"),
        "credential base URL",
    )
    .unwrap_err();
    assert!(matches!(
        error,
        UtilsError::InvalidUrl {
            problem: UrlProblem::NotAbsolute(_),
            ..
        }
    ));
    assert!(!error.to_string().contains("raw#secret"));
}

#[test]
fn parse_url_maps_parser_errors_with_the_field() {
    let parsed = parse_url("https://example.com/callback", "callback URL").unwrap();
    assert_eq!(parsed.scheme(), "https");
    assert_eq!(parsed.host_str(), Some("example.com"));

    let error = parse_url("not a url", "callback URL").unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid callback URL: must be an absolute URL (relative URL without a base)"
    );
}

#[test]
fn http_base_url_normalization_trims_and_removes_trailing_slashes() {
    assert_eq!(
        normalize_http_base_url(
            " https://example.test/root// ",
            "demo_url",
            HttpBaseUrlOptions::required_without_query_fragment(),
        )
        .unwrap(),
        Some("https://example.test/root".to_string())
    );
}

#[test]
fn http_base_url_normalization_handles_empty_values() {
    assert_eq!(
        normalize_http_base_url(
            "  ",
            "demo_url",
            HttpBaseUrlOptions::optional_without_query_fragment(),
        )
        .unwrap(),
        None
    );
    assert!(
        normalize_http_base_url(
            "  ",
            "demo_url",
            HttpBaseUrlOptions::required_without_query_fragment(),
        )
        .is_err()
    );
}

#[test]
fn http_base_url_normalization_rejects_bad_scheme_and_query_fragment() {
    assert!(
        normalize_http_base_url(
            "ftp://example.test/root",
            "demo_url",
            HttpBaseUrlOptions::required_without_query_fragment(),
        )
        .is_err()
    );
    assert!(
        normalize_http_base_url(
            "https://example.test/root?x=1",
            "demo_url",
            HttpBaseUrlOptions::required_without_query_fragment(),
        )
        .is_err()
    );
    assert!(
        normalize_http_base_url(
            "https://example.test/root#frag",
            "demo_url",
            HttpBaseUrlOptions::required_without_query_fragment(),
        )
        .is_err()
    );
}

#[test]
fn normalize_origin_trims_trailing_slash_and_lowercases() {
    assert_eq!(
        normalize_origin(" HTTPS://Example.COM:8443/ ", OriginWildcard::Refused).unwrap(),
        "https://example.com:8443"
    );
}

#[test]
fn normalize_origin_accepts_wildcard_only_when_allowed() {
    assert_eq!(normalize_origin("*", OriginWildcard::Allowed).unwrap(), "*");
    assert!(normalize_origin("*", OriginWildcard::Refused).is_err());
}

#[test]
fn normalize_origin_rejects_invalid_origin_components() {
    for (origin, expected) in [
        ("  ", UrlProblem::Empty),
        ("https://app.example.com/path", UrlProblem::HasPath),
        ("https://app.example.com?x=1", UrlProblem::HasQuery),
        ("https://user@app.example.com", UrlProblem::HasUserinfo),
        ("ftp://app.example.com", UrlProblem::UnsupportedScheme),
        ("app.example.com", UrlProblem::MissingScheme),
        ("https://bad host", UrlProblem::MalformedOrigin),
    ] {
        let error = normalize_origin(origin, OriginWildcard::Refused).unwrap_err();
        assert_eq!(
            error,
            UtilsError::InvalidUrl {
                field: "origin",
                problem: expected
            },
            "{origin}"
        );
        if !origin.trim().is_empty() {
            assert!(!error.to_string().contains(origin.trim()), "{error}");
        }
    }
    assert!(normalize_origin("https:///missing-host", OriginWildcard::Refused).is_err());
}

#[test]
fn normalize_origin_accepts_only_explicit_additional_schemes() {
    use super::normalize_origin_with_additional_schemes;

    let extension_origin = "chrome-extension://iikmkjmpaadaobahmlepeloendndfphd";
    assert!(normalize_origin(extension_origin, OriginWildcard::Refused).is_err());
    assert_eq!(
        normalize_origin_with_additional_schemes(
            extension_origin,
            OriginWildcard::Refused,
            &["chrome-extension"],
        )
        .unwrap(),
        extension_origin
    );
    assert!(
        normalize_origin_with_additional_schemes(
            "custom-extension://example",
            OriginWildcard::Refused,
            &["chrome-extension"],
        )
        .is_err()
    );
}

#[test]
fn public_site_origins_are_normalized_and_deduplicated() {
    let origins: PublicSiteOrigins =
        r#"[" HTTPS://Forge.EXAMPLE.com/ ","https://Panel.example.com","https://forge.example.com"]"#
            .parse()
            .unwrap();
    let stored = origins.to_string();
    assert_eq!(
        stored,
        r#"["https://forge.example.com","https://panel.example.com"]"#
    );
    // The stored form parses back unchanged, so an existing row is never rewritten.
    assert_eq!(stored.parse::<PublicSiteOrigins>().unwrap(), origins);
    assert_eq!(
        r#"["https://forge.example.com","","https://api.example.com"]"#
            .parse::<PublicSiteOrigins>()
            .unwrap()
            .into_vec(),
        vec![
            "https://forge.example.com".to_string(),
            "https://api.example.com".to_string()
        ]
    );
    assert_eq!(PublicSiteOrigins::default().to_string(), "[]");
    assert_eq!(
        "[]".parse::<PublicSiteOrigins>().unwrap(),
        PublicSiteOrigins::default()
    );
}

#[test]
fn public_site_origins_reject_invalid_entries() {
    for (value, expected) in [
        (r#"["https://forge.example.com/app"]"#, UrlProblem::HasPath),
        (
            r#"["ftp://forge.example.com"]"#,
            UrlProblem::UnsupportedScheme,
        ),
        (r#"["*"]"#, UrlProblem::Wildcard),
        (r#""https://forge.example.com""#, UrlProblem::NotOriginArray),
        ("", UrlProblem::NotOriginArray),
    ] {
        let error = value.parse::<PublicSiteOrigins>().unwrap_err();
        assert_eq!(
            error,
            UtilsError::InvalidUrl {
                field: "public_site_url",
                problem: expected
            },
            "{value}"
        );
        assert!(!error.to_string().contains("forge.example.com"), "{error}");
    }
}

/// A list built in code normalizes like the JSON text: trimmed, blank entries dropped,
/// lower-cased, de-duplicated in order, and the same entries as the JSON form.
#[test]
fn public_site_origins_from_a_list_normalize_like_the_json_form() {
    let from_vec = PublicSiteOrigins::try_from(vec![
        " HTTPS://Forge.EXAMPLE.com/ ".to_string(),
        String::new(),
        "   ".to_string(),
        "https://Panel.example.com".to_string(),
        "https://forge.example.com".to_string(),
    ])
    .expect("valid origins");
    assert_eq!(
        from_vec.as_slice(),
        [
            "https://forge.example.com".to_string(),
            "https://panel.example.com".to_string()
        ]
    );
    // The same entries through the stored JSON text are the same setting.
    assert_eq!(
        from_vec,
        r#"[" HTTPS://Forge.EXAMPLE.com/ ","","https://Panel.example.com","https://forge.example.com"]"#
            .parse::<PublicSiteOrigins>()
            .expect("valid JSON origins")
    );
    // An empty list is the default, and the stored form round-trips through the list form.
    assert_eq!(
        PublicSiteOrigins::try_from(Vec::new()).expect("empty"),
        PublicSiteOrigins::default()
    );
    assert_eq!(
        PublicSiteOrigins::try_from(from_vec.clone().into_vec()).expect("normalized"),
        from_vec
    );
}

/// An invalid entry is refused with the same typed error the JSON form gives, never echoing it.
#[test]
fn public_site_origins_from_a_list_reject_invalid_entries() {
    for (entries, expected) in [
        (
            vec!["https://forge.example.com/app".to_string()],
            UrlProblem::HasPath,
        ),
        (
            vec!["ftp://forge.example.com".to_string()],
            UrlProblem::UnsupportedScheme,
        ),
        (vec!["*".to_string()], UrlProblem::Wildcard),
        (vec!["not-an-origin".to_string()], UrlProblem::MissingScheme),
    ] {
        let error = PublicSiteOrigins::try_from(entries).unwrap_err();
        assert_eq!(
            error,
            UtilsError::InvalidUrl {
                field: "public_site_url",
                problem: expected
            }
        );
        assert!(!error.to_string().contains("forge.example.com"), "{error}");
    }
}

#[test]
fn for_request_picks_the_named_origin_else_the_first() {
    let origins: PublicSiteOrigins = r#"["https://forge.example.com",
        "https://panel.example.com", "http://lan.example.com:80", "https://alt.example.com:8443"]"#
        .parse()
        .unwrap();
    let pick = |scheme, host| {
        origins
            .for_request(&RequestOrigin::of(scheme, Some(host)))
            .map(|origin| origin.as_str().to_owned())
    };

    assert_eq!(
        pick("https", "Panel.Example.com").as_deref(),
        Some("https://panel.example.com")
    );
    assert_eq!(
        pick("https", "evil.example.com").as_deref(),
        Some("https://forge.example.com")
    );
    assert_eq!(
        pick("http", "panel.example.com").as_deref(),
        Some("https://forge.example.com")
    );
    assert_eq!(
        pick("https", "not a host").as_deref(),
        Some("https://forge.example.com")
    );
    // Default ports compare equal to none, on either side; the answer is as configured.
    assert_eq!(
        pick("https", "panel.example.com:443").as_deref(),
        Some("https://panel.example.com")
    );
    assert_eq!(
        pick("http", "lan.example.com").as_deref(),
        Some("http://lan.example.com:80")
    );
    assert_eq!(
        pick("https", "alt.example.com:8443").as_deref(),
        Some("https://alt.example.com:8443")
    );
    assert_eq!(
        pick("https", "alt.example.com").as_deref(),
        Some("https://forge.example.com")
    );
}

#[test]
fn the_http_scheme_predicate_takes_http_and_https() {
    let https = parse_url("https://example.com/callback", "callback").unwrap();
    let http_loopback = parse_url("http://127.0.0.1/callback", "callback").unwrap();
    let http_public = parse_url("http://example.com/callback", "callback").unwrap();
    let ftp = parse_url("ftp://example.com/file", "file").unwrap();

    assert!(has_http_scheme(&https));
    assert!(has_http_scheme(&http_loopback));
    assert!(!has_http_scheme(&ftp));
    assert!(has_http_scheme(&http_public));
}

#[test]
fn a_request_origin_compares_and_names_its_scheme_only() {
    let origin = RequestOrigin::of("https", Some("Forge.Example.com:443"));
    assert!(origin.is("https://forge.example.com"));
    assert!(
        origin.is("https://forge.example.com:443"),
        "default ports equal none"
    );
    assert!(!origin.is("http://forge.example.com"));
    assert!(!origin.is("https://forge.example.com:8443"));
    assert_eq!(origin.scheme(), Some(crate::net::Scheme::Https));
    assert_eq!(
        RequestOrigin::of("HTTP", Some("lan.box:8080")).scheme(),
        Some(crate::net::Scheme::Http)
    );
    for host in [None, Some("not a host")] {
        let nameless = RequestOrigin::of("https", host);
        assert!(!nameless.is("https://forge.example.com"), "{host:?}");
        assert_eq!(
            nameless.scheme(),
            Some(crate::net::Scheme::Https),
            "{host:?}: the scheme stays without an origin"
        );
    }
    assert_eq!(RequestOrigin::of("ftp", Some("a.test")).scheme(), None);
}

#[test]
fn the_configured_origins_contain_an_origin_by_its_default_port_too() {
    let origins: PublicSiteOrigins =
        r#"["https://forge.example.com", "http://lan.example.com:80"]"#
            .parse()
            .unwrap();
    assert!(origins.contains("https://forge.example.com"));
    assert!(origins.contains("https://forge.example.com:443"));
    assert!(origins.contains("http://lan.example.com"));
    assert!(!origins.contains("http://forge.example.com"));
    assert!(!PublicSiteOrigins::default().contains("https://forge.example.com"));
}

/// `contains` and `is` take the normalized `Origin`-header form (`normalize_origin`'s output) and
/// only strip a default port; they do not normalize their input.
#[test]
fn origin_predicates_require_already_normalized_input() {
    let origins: PublicSiteOrigins = r#"["https://forge.example.com"]"#.parse().unwrap();
    let request = RequestOrigin::of("https", Some("forge.example.com"));
    for raw in [
        "HTTPS://forge.example.com",
        "https://Forge.Example.com",
        "https://forge.example.com/",
        " https://forge.example.com",
    ] {
        assert!(!origins.contains(raw), "{raw:?}");
        assert!(!request.is(raw), "{raw:?}");
    }
    let normalized =
        normalize_origin("HTTPS://Forge.Example.com", OriginWildcard::Refused).unwrap();
    assert_eq!(normalized, "https://forge.example.com");
    assert!(origins.contains(&normalized));
    assert!(request.is(&normalized));
}

#[test]
fn the_configured_scheme_is_the_one_at_the_request_s_host() {
    use crate::net::Scheme::{Http, Https};

    let origins: PublicSiteOrigins =
        r#"["https://drive.example.com", "http://lan.box:8080", "https://dual.example.com", "http://dual.example.com"]"#
            .parse()
            .unwrap();
    let scheme = |scheme, host| origins.scheme_for(&RequestOrigin::of(scheme, host));
    // The host decides, whatever scheme the request reads as.
    assert_eq!(scheme("http", Some("drive.example.com")), Some(Https));
    assert_eq!(scheme("https", Some("Drive.Example.com:443")), Some(Https));
    assert_eq!(scheme("https", Some("lan.box:8080")), Some(Http));
    // Its own origin first when the host is configured with both.
    assert_eq!(scheme("http", Some("dual.example.com")), Some(Http));
    assert_eq!(scheme("https", Some("dual.example.com")), Some(Https));
    // Another port, another host, or no usable host: none.
    assert_eq!(scheme("http", Some("drive.example.com:8080")), None);
    assert_eq!(scheme("https", Some("lan.box")), None);
    assert_eq!(scheme("http", Some("other.example")), None);
    assert_eq!(scheme("https", None), None);
    assert_eq!(scheme("https", Some("not a host")), None);
    assert_eq!(
        PublicSiteOrigins::default().scheme_for(&RequestOrigin::of("https", Some("a.test"))),
        None
    );
}
