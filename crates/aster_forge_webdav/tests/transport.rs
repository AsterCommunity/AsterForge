//! One suite for both transports: every case runs through the Actix and the Axum adapter, and each
//! must give the expected result, not only agree with the other.
//!
//! The request's origin follows [`DavRequestOrigin`]: the product's configured origin, else the
//! request's own target authority or `Host` (RFC 9110 §7.2, RFC 9112 §3.2), never `Forwarded` or
//! `X-Forwarded-*` (RFC 7239 §8).

#![cfg(all(feature = "actix", feature = "axum"))]

use actix_web::http::Method as ActixMethod;
use aster_forge_webdav::{
    transport,
    wire::request::DavRequestOrigin,
    wire::response::{DavResponse, DavResponseBody},
};
use axum::body::Body;
use http::{HeaderValue, StatusCode};

/// What one request carries: method, target and header lines, each sent as its own line.
struct Request {
    method: &'static str,
    uri: &'static str,
    headers: &'static [(&'static str, &'static str)],
}

fn actix(request: &Request) -> actix_web::HttpRequest {
    let mut builder = actix_web::test::TestRequest::default()
        .method(ActixMethod::from_bytes(request.method.as_bytes()).expect("method"))
        .uri(request.uri);
    for (name, value) in request.headers {
        builder = builder.append_header((*name, *value));
    }
    builder.to_http_request()
}

fn axum(request: &Request) -> axum::extract::Request {
    let mut builder = http::Request::builder()
        .method(request.method)
        .uri(request.uri);
    for (name, value) in request.headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).expect("request")
}

/// The origin each adapter takes for `request`, or `None` when it refuses the request.
fn origins(request: &Request, configured: Option<&DavRequestOrigin>) -> [Option<String>; 2] {
    let actix = transport::actix::request_target(&actix(request), "/webdav", configured)
        .ok()
        .map(|target| target.origin.to_string());
    let axum = transport::axum::request_target(&axum(request), "/webdav", configured)
        .ok()
        .map(|target| target.origin.to_string());
    [actix, axum]
}

/// Whether each adapter accepts the request's head (its `Destination` among the rest).
fn heads(request: &Request, configured: Option<&DavRequestOrigin>) -> [bool; 2] {
    [
        transport::actix::request_head(
            &actix(request),
            "/webdav",
            configured,
            aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
        )
        .is_ok(),
        transport::axum::request_head(
            &axum(request),
            "/webdav",
            configured,
            aster_forge_webdav::wire::headers::DavPropfindDepthPolicy::AllowInfinity,
        )
        .is_ok(),
    ]
}

/// Headers a client sends to claim another origin. No adapter reads them.
const FORWARDING: [(&str, &str); 4] = [
    ("Forwarded", "host=evil.example;proto=https"),
    ("X-Forwarded-Host", "evil.example"),
    ("X-Forwarded-Proto", "https"),
    ("X-Forwarded-Port", "8443"),
];

fn configured() -> DavRequestOrigin {
    "https://dav.example".parse().expect("origin")
}

#[test]
fn a_configured_origin_is_the_origin_whatever_the_request_says() {
    let configured = configured();
    for headers in [
        &[("Host", "evil.example")][..],
        &[
            ("Host", "evil.example"),
            FORWARDING[0],
            FORWARDING[1],
            FORWARDING[2],
            FORWARDING[3],
        ][..],
        &[][..],
    ] {
        let request = Request {
            method: "PROPFIND",
            uri: "/webdav/a.txt",
            headers,
        };
        assert_eq!(
            origins(&request, Some(&configured)),
            [
                Some("https://dav.example".to_owned()),
                Some("https://dav.example".to_owned())
            ],
            "{headers:?}"
        );
    }
}

/// Without a configured origin, the request's own `Host` is the origin (RFC 9110 §7.2), on a
/// plain listener with the `http` scheme; `Forwarded` and `X-Forwarded-*` change nothing.
#[test]
fn without_a_configured_origin_the_host_is_the_origin_and_forwarding_headers_are_ignored() {
    let request = Request {
        method: "PROPFIND",
        uri: "/webdav/a.txt",
        headers: &[
            ("Host", "dav.example:8080"),
            FORWARDING[0],
            FORWARDING[1],
            FORWARDING[2],
            FORWARDING[3],
        ],
    };
    assert_eq!(
        origins(&request, None),
        [
            Some("http://dav.example:8080".to_owned()),
            Some("http://dav.example:8080".to_owned())
        ]
    );
}

/// RFC 9112 §3.2.2: an absolute-form target names its own authority, and `Host` is ignored.
#[test]
fn an_absolute_form_target_names_its_own_origin() {
    let request = Request {
        method: "PROPFIND",
        uri: "https://dav.example/webdav/a.txt",
        headers: &[("Host", "evil.example")],
    };
    assert_eq!(
        origins(&request, None),
        [
            Some("https://dav.example".to_owned()),
            Some("https://dav.example".to_owned())
        ]
    );
}

/// RFC 9112 §3.2: a request without `Host`, with two `Host` lines or with an invalid one is 400
/// when no origin is configured.
#[test]
fn a_missing_repeated_or_invalid_host_is_refused_without_a_configured_origin() {
    for headers in [
        &[][..],
        &[("Host", "dav.example"), ("Host", "evil.example")][..],
        &[("Host", "dav example")][..],
        &[("Host", "user@dav.example")][..],
        &[FORWARDING[1]][..],
    ] {
        let request = Request {
            method: "PROPFIND",
            uri: "/webdav/a.txt",
            headers,
        };
        assert_eq!(origins(&request, None), [None, None], "{headers:?}");
    }
    // RFC 9112 §3.2: two Host lines are 400 even with an absolute-form target or a configured
    // origin.
    let repeated_with_authority = Request {
        method: "PROPFIND",
        uri: "https://dav.example/webdav/a.txt",
        headers: &[("Host", "dav.example"), ("Host", "evil.example")],
    };
    let configured = configured();
    assert_eq!(origins(&repeated_with_authority, None), [None, None]);
    assert_eq!(
        origins(&repeated_with_authority, Some(&configured)),
        [None, None]
    );
}

/// RFC 4918 §10.3: an absolute `Destination` must name this server's origin, the configured one,
/// and one that only a forwarding header or `Host` claims is refused.
#[test]
fn a_destination_is_checked_against_the_same_origin_on_both() {
    let configured = configured();
    for (destination, accepted) in [
        ("https://dav.example/webdav/b.txt", true),
        ("/webdav/b.txt", true),
        ("https://evil.example/webdav/b.txt", false),
        ("http://dav.example/webdav/b.txt", false),
    ] {
        let headers: &'static [(&'static str, &'static str)] = Box::leak(Box::new([
            ("Host", "evil.example"),
            FORWARDING[0],
            ("Destination", destination),
        ]));
        let request = Request {
            method: "COPY",
            uri: "/webdav/a.txt",
            headers,
        };
        assert_eq!(
            heads(&request, Some(&configured)),
            [accepted, accepted],
            "{destination}"
        );
    }
}

/// Both adapters carry the status and every header line of a response, repeated ones included,
/// in order.
#[test]
fn a_response_keeps_its_status_and_every_header_line_on_both() {
    let response = || {
        let mut response = DavResponse::empty(StatusCode::MULTI_STATUS);
        response
            .headers
            .append("DAV", HeaderValue::from_static("1, 2"));
        response
            .headers
            .append("DAV", HeaderValue::from_static("version-control"));
        response
            .headers
            .append("Lock-Token", HeaderValue::from_static("<urn:uuid:a>"));
        response.body = DavResponseBody::Empty;
        response
    };
    let actix = transport::actix::into_response(response());
    let axum = transport::axum::into_response(response());
    assert_eq!(actix.status().as_u16(), 207);
    assert_eq!(axum.status(), StatusCode::MULTI_STATUS);
    let actix_dav = actix
        .headers()
        .get_all("dav")
        .map(|value| value.to_str().expect("DAV").to_owned())
        .collect::<Vec<_>>();
    let axum_dav = axum
        .headers()
        .get_all("dav")
        .iter()
        .map(|value| value.to_str().expect("DAV").to_owned())
        .collect::<Vec<_>>();
    assert_eq!(actix_dav, ["1, 2", "version-control"]);
    assert_eq!(axum_dav, ["1, 2", "version-control"]);
    assert_eq!(
        actix.headers().get("lock-token").expect("Lock-Token"),
        "<urn:uuid:a>"
    );
    assert_eq!(
        axum.headers().get("lock-token").expect("Lock-Token"),
        "<urn:uuid:a>"
    );
}

/// PROPFIND Depth policy: `FiniteOnly` refuses `Depth: infinity` and an absent Depth with the
/// finite-depth precondition on both adapters, while `0`, `1` and `AllowInfinity` serve.
#[test]
fn propfind_depth_policy_is_alike_on_both() {
    use aster_forge_webdav::wire::headers::{DavPropfindDepthPolicy, DavProtocolErrorKind, Depth};
    const REFUSED: [&[(&str, &str)]; 3] = [&[], &[("Depth", "infinity")], &[("Depth", "Infinity")]];
    const ALLOWED: [&[(&str, &str)]; 2] = [&[("Depth", "0")], &[("Depth", "1")]];
    const INFINITE: [&[(&str, &str)]; 2] = [&[], &[("Depth", "infinity")]];
    let configured = configured();
    for headers in REFUSED {
        let request = Request {
            method: "PROPFIND",
            uri: "/webdav/",
            headers,
        };
        for (label, error) in [
            (
                "actix",
                transport::actix::request_head(
                    &actix(&request),
                    "/webdav",
                    Some(&configured),
                    DavPropfindDepthPolicy::FiniteOnly,
                )
                .err(),
            ),
            (
                "axum",
                transport::axum::request_head(
                    &axum(&request),
                    "/webdav",
                    Some(&configured),
                    DavPropfindDepthPolicy::FiniteOnly,
                )
                .err(),
            ),
        ] {
            let error = error.expect("finite-only refuses infinity and an absent Depth");
            assert_eq!(
                error.kind(),
                DavProtocolErrorKind::PropfindFiniteDepth,
                "{label} {headers:?}"
            );
            assert_eq!(error.status(), StatusCode::FORBIDDEN, "{label} {headers:?}");
        }
    }
    for headers in ALLOWED {
        let request = Request {
            method: "PROPFIND",
            uri: "/webdav/",
            headers,
        };
        assert!(
            transport::actix::request_head(
                &actix(&request),
                "/webdav",
                Some(&configured),
                DavPropfindDepthPolicy::FiniteOnly
            )
            .expect("finite depth is served")
            .is_some()
        );
        assert!(
            transport::axum::request_head(
                &axum(&request),
                "/webdav",
                Some(&configured),
                DavPropfindDepthPolicy::FiniteOnly
            )
            .expect("finite depth is served")
            .is_some()
        );
    }
    for headers in INFINITE {
        let request = Request {
            method: "PROPFIND",
            uri: "/webdav/",
            headers,
        };
        let actix = transport::actix::request_head(
            &actix(&request),
            "/webdav",
            Some(&configured),
            DavPropfindDepthPolicy::AllowInfinity,
        )
        .expect("allow-infinity parses")
        .expect("PROPFIND head");
        let axum = transport::axum::request_head(
            &axum(&request),
            "/webdav",
            Some(&configured),
            DavPropfindDepthPolicy::AllowInfinity,
        )
        .expect("allow-infinity parses")
        .expect("PROPFIND head");
        assert_eq!(actix.depth, Some(Depth::Infinity));
        assert_eq!(axum.depth, Some(Depth::Infinity));
    }
}
