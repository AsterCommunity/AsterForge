//! Both adapters read the same request the same way: every header present, none present,
//! repeated `Cookie` headers in order, a value that is not UTF-8, and no `RequestOrigin`.

use aster_forge_auth::browser::{BrowserRequest, CSRF_HEADER};
use aster_forge_utils::net::{OriginFields, Scheme, TrustedProxies};
use aster_forge_utils::url::RequestOrigin;

use super::{BrowserHeaders, MissingRequestOrigin};

/// The origin the client-address middleware resolves for an HTTPS request to `forge.example.com`.
fn origin() -> RequestOrigin {
    TrustedProxies::default().request_origin(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7)),
        OriginFields {
            scheme: Scheme::Https,
            host: Some("forge.example.com"),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

/// A request's headers, in order (a name may repeat), as bytes.
type Headers = &'static [(&'static str, &'static [u8])];

/// Every header the transport reads, and a second `Cookie`.
const ALL: Headers = &[
    ("cookie", b"a=1; b=2"),
    ("origin", b"https://forge.example.com"),
    ("referer", b"https://forge.example.com/panel"),
    ("sec-fetch-site", b"same-origin"),
    (CSRF_HEADER, b"token"),
    ("authorization", b"Bearer abc"),
    ("cookie", b"c=3"),
    ("x-unrelated", b"ignored"),
];

/// A `Cookie` and an `Origin` that are not UTF-8.
const NOT_UTF8: Headers = &[
    ("cookie", b"a=1"),
    ("cookie", b"b=\xff"),
    ("origin", b"https://\xfe.example"),
];

/// What the request reads as, owned, to compare.
#[derive(Debug, PartialEq, Eq)]
struct Read {
    method: String,
    cookies: Vec<String>,
    request_origin: RequestOrigin,
    origin: Option<String>,
    referer: Option<String>,
    sec_fetch_site: Option<String>,
    csrf_token: Option<String>,
    authorization: Option<String>,
}

impl From<BrowserRequest<'_>> for Read {
    fn from(request: BrowserRequest<'_>) -> Self {
        let owned = |value: Option<&str>| value.map(str::to_owned);
        Self {
            method: request.method.to_owned(),
            cookies: request
                .cookie_headers
                .iter()
                .map(|&cookie| cookie.to_owned())
                .collect(),
            request_origin: request.request_origin.clone(),
            origin: owned(request.origin),
            referer: owned(request.referer),
            sec_fetch_site: owned(request.sec_fetch_site),
            csrf_token: owned(request.csrf_token),
            authorization: owned(request.authorization),
        }
    }
}

/// The expected reads of [`ALL`], of no headers and of [`NOT_UTF8`], by a `POST`.
fn expected() -> [Read; 3] {
    let some = |value: &str| Some(value.to_owned());
    [
        Read {
            method: "POST".to_owned(),
            cookies: vec!["a=1; b=2".to_owned(), "c=3".to_owned()],
            request_origin: origin(),
            origin: some("https://forge.example.com"),
            referer: some("https://forge.example.com/panel"),
            sec_fetch_site: some("same-origin"),
            csrf_token: some("token"),
            authorization: some("Bearer abc"),
        },
        Read {
            method: "POST".to_owned(),
            cookies: Vec::new(),
            request_origin: origin(),
            origin: None,
            referer: None,
            sec_fetch_site: None,
            csrf_token: None,
            authorization: None,
        },
        Read {
            method: "POST".to_owned(),
            cookies: vec!["a=1".to_owned(), "\u{fffd}".to_owned()],
            request_origin: origin(),
            origin: some("\u{fffd}"),
            referer: None,
            sec_fetch_site: None,
            csrf_token: None,
            authorization: None,
        },
    ]
}

#[cfg(feature = "actix")]
#[test]
fn actix_reads_every_header_the_transport_reads() {
    use actix_web::HttpMessage as _;
    use actix_web::http::header::{HeaderName, HeaderValue};
    use actix_web::test::TestRequest;

    let request = |headers: Headers, with_origin: bool| {
        let mut request = TestRequest::post();
        for (name, value) in headers {
            request = request.append_header((
                HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_bytes(value).expect("a header value"),
            ));
        }
        let request = request.to_http_request();
        if with_origin {
            request.extensions_mut().insert(origin());
        }
        request
    };
    let read = |headers: Headers| {
        let request = request(headers, true);
        Read::from(
            BrowserHeaders::from_actix(&request)
                .expect("an origin")
                .request(),
        )
    };
    assert_eq!([read(ALL), read(&[]), read(NOT_UTF8)], expected());
    assert_eq!(
        BrowserHeaders::from_actix(&request(ALL, false)).err(),
        Some(MissingRequestOrigin)
    );
}

#[cfg(feature = "axum")]
#[test]
fn axum_reads_every_header_the_transport_reads() {
    use http::{HeaderName, HeaderValue, Method, Request};

    let parts = |headers: Headers, with_origin: bool| {
        let mut request = Request::builder().method(Method::POST);
        for (name, value) in headers {
            request = request.header(
                HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_bytes(value).expect("a header value"),
            );
        }
        let mut request = request.body(()).expect("a request");
        if with_origin {
            request.extensions_mut().insert(origin());
        }
        request.into_parts().0
    };
    let read = |headers: Headers| {
        let parts = parts(headers, true);
        Read::from(
            BrowserHeaders::from_axum(&parts)
                .expect("an origin")
                .request(),
        )
    };
    assert_eq!([read(ALL), read(&[]), read(NOT_UTF8)], expected());
    assert_eq!(
        BrowserHeaders::from_axum(&parts(ALL, false)).err(),
        Some(MissingRequestOrigin)
    );
}

/// The answer without the client-address middleware names it under both frameworks.
#[test]
fn a_missing_origin_names_the_middleware() {
    assert_eq!(
        MissingRequestOrigin.to_string(),
        "the request has no RequestOrigin: the client-address middleware \
         (ClientAddressMiddleware or client_address) is not installed"
    );
}
