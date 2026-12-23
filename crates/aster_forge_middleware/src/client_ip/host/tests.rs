use http::Version;

use super::{InvalidHost, request_host};

#[test]
fn host_accepts_uri_hosts_and_decimal_ports_without_a_dns_or_socket_policy() {
    for value in [
        "localhost",
        "EXAMPLE.org.",
        "_srv-1.example:0",
        "192.0.2.1:65535",
        "example:65536",
        "example:000080",
        "a%2Db%2ec",
        "a~!$&'()*+,;=",
        "[::1]",
        "[2001:db8::1]:8443",
        "[::ffff:192.0.2.1]:80",
        "[v1.a:b]",
        "[VfF.test!]:123",
    ] {
        assert_eq!(
            request_host(Version::HTTP_11, None, None, [Some(value)].into_iter()),
            Ok(Some(value)),
            "{value}"
        );
    }
    for (value, expected) in [("example:", "example"), ("[::1]:", "[::1]")] {
        assert_eq!(
            request_host(Version::HTTP_11, None, None, [Some(value)].into_iter()),
            Ok(Some(expected))
        );
    }
}

#[test]
fn neither_a_valid_target_nor_a_valid_field_masks_an_invalid_authority() {
    for value in [
        "",
        ":",
        ":80",
        "user@host",
        "host/",
        "host?a",
        "host#f",
        "bad host",
        "host\t",
        "höst",
        "host, other",
        "host:1:2",
        "host:+1",
        "host:-1",
        "host:8a",
        "%",
        "%2",
        "%2g",
        "%x0",
        "[",
        "[]",
        "::1",
        "[xyz]",
        "[127.0.0.1]",
        "[::1",
        "[::1]x",
        "a[::1]",
        "[::1]:x",
        "[v.a]",
        "[vG.a]",
        "[v1.]",
        "[v1.a%20]",
    ] {
        let check = |target, field| {
            request_host(
                Version::HTTP_11,
                Some("http"),
                target,
                [Some(field)].into_iter(),
            )
        };
        assert_eq!(check(None, value), Err(InvalidHost), "field {value:?}");
        assert_eq!(
            check(Some("target"), value),
            Err(InvalidHost),
            "extra field {value:?}"
        );
        assert_eq!(
            check(Some(value), "host"),
            Err(InvalidHost),
            "target {value:?}"
        );
    }
}

#[test]
fn missing_non_text_and_repeated_fields_are_distinct() {
    for version in [
        Version::HTTP_09,
        Version::HTTP_10,
        Version::HTTP_11,
        Version::HTTP_2,
        Version::HTTP_3,
    ] {
        let check = |fields: &[Option<&'static str>]| {
            request_host(version, Some("https"), Some("site"), fields.iter().copied())
        };
        assert_eq!(check(&[None]), Err(InvalidHost), "non-text {version:?}");
        assert_eq!(
            check(&[Some("site"), None]),
            Err(InvalidHost),
            "second non-text {version:?}"
        );
        assert_eq!(
            check(&[Some("site"), Some("site")]),
            Err(InvalidHost),
            "duplicate {version:?}"
        );
        if version == Version::HTTP_11 {
            assert_eq!(check(&[]), Err(InvalidHost));
        } else {
            assert_eq!(check(&[]), Ok(Some("site")), "{version:?}");
        }
        let missing = request_host(version, None, None, std::iter::empty());
        if matches!(version, Version::HTTP_09 | Version::HTTP_10) {
            assert_eq!(missing, Ok(None), "{version:?}");
        } else {
            assert_eq!(missing, Err(InvalidHost), "{version:?}");
        }
    }
}

#[test]
fn http2_compares_the_target_entity_but_http3_requires_the_same_value() {
    for (scheme, target, field) in [
        ("http", "site", "SITE:080"),
        ("https", "site:443", "site:"),
        ("https", "site:0", "SITE:000"),
        ("https", "[::1]:8443", "[0:0:0:0:0:0:0:1]:08443"),
    ] {
        let check = |version| {
            request_host(
                version,
                Some(scheme),
                Some(target),
                [Some(field)].into_iter(),
            )
        };
        assert_eq!(check(Version::HTTP_2), Ok(Some(target)), "{target} {field}");
        assert_eq!(check(Version::HTTP_3), Err(InvalidHost), "{target} {field}");
    }
    for field in ["site:80", "site:0", "other:443"] {
        assert_eq!(
            request_host(
                Version::HTTP_2,
                Some("https"),
                Some("site"),
                [Some(field)].into_iter()
            ),
            Err(InvalidHost),
            "{field}"
        );
    }
}
