//! The behaviour both adapters share by construction (#615 follow-up): each case runs the same
//! request through the Actix and the Axum adapter and compares what they decide.

use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};

use actix_web::{App, HttpResponse, test as actix_test, web};
use aster_forge_cache::GcraLimitConfig;
use aster_forge_utils::net::{ClientAddress, TrustedProxies};
use axum::{
    Extension, Router, body::Body, extract::ConnectInfo, middleware, response::IntoResponse,
};
use http::{Request, StatusCode};
use tower::ServiceExt;

use crate::csrf::{
    CsrfErrorKind, CsrfTokenNames, OwnOrigin, RequestSourceMode, RequestSourcePolicy,
};
use crate::rate_limit::{RateLimitRejection, RateLimitRejectionReason};

fn trusted() -> TrustedProxies {
    TrustedProxies::parse(&["10.0.0.0/8", "2001:db8:ffff::/48"]).unwrap()
}

/// One request's parts, built for both stacks.
#[derive(Clone, Copy, Debug)]
struct Parts {
    peer: Option<&'static str>,
    headers: &'static [(&'static str, &'static str)],
}

fn actix_request(parts: Parts) -> actix_test::TestRequest {
    let mut request = actix_test::TestRequest::post();
    if let Some(peer) = parts.peer {
        request = request.peer_addr(peer.parse::<SocketAddr>().unwrap());
    }
    // Appended, as the Axum builder does: a repeated header stays repeated.
    for (name, value) in parts.headers {
        request = request.append_header((*name, *value));
    }
    request
}

fn axum_request(parts: Parts) -> Request<Body> {
    let mut builder = Request::builder().method("POST").uri("/");
    for (name, value) in parts.headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    if let Some(peer) = parts.peer {
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    }
    request
}

/// The client-address middleware resolves alike on both stacks, and handlers read it with the
/// framework's own extension extractor: the peer, the forwarded hop only behind a trusted proxy
/// (the rightmost hop that is not a trusted proxy, so a client-forged leftmost entry is ignored),
/// and loopback without a peer, whatever the headers say. `Forwarded` is never read.
#[actix_web::test]
async fn the_client_address_resolves_alike() {
    let cases: [(Parts, Option<&str>); 10] = [
        // A client-forged leftmost hop is ignored: the trusted proxy appended the real one.
        (
            Parts {
                peer: Some("10.0.0.5:1234"),
                headers: &[("x-forwarded-for", "203.0.113.10, 198.51.100.2")],
            },
            Some("198.51.100.2"),
        ),
        // Trusted hops are skipped: the rightmost untrusted hop is the client.
        (
            Parts {
                peer: Some("10.0.0.5:1234"),
                headers: &[("x-forwarded-for", "203.0.113.10, 10.0.0.9")],
            },
            Some("203.0.113.10"),
        ),
        // An unparseable hop stops the walk at the peer.
        (
            Parts {
                peer: Some("10.0.0.5:1234"),
                headers: &[("x-forwarded-for", "203.0.113.10, not-an-ip, 10.0.0.9")],
            },
            Some("10.0.0.5"),
        ),
        // An untrusted peer is the client, whatever it forwards.
        (
            Parts {
                peer: Some("198.51.100.2:1234"),
                headers: &[("x-forwarded-for", "203.0.113.10")],
            },
            Some("198.51.100.2"),
        ),
        // No peer (a Unix socket): loopback, headers unread.
        (
            Parts {
                peer: None,
                headers: &[("x-forwarded-for", "203.0.113.10")],
            },
            Some("127.0.0.1"),
        ),
        // Two header lines: the line the trusted proxy appended last wins.
        (
            Parts {
                peer: Some("10.0.0.5:1234"),
                headers: &[
                    ("x-forwarded-for", "6.6.6.6"),
                    ("x-forwarded-for", "198.51.100.2"),
                ],
            },
            Some("198.51.100.2"),
        ),
        // Two lines form one chain: the client's hop is on the first line, a trusted proxy's
        // on the second (dropping either line would give another answer).
        (
            Parts {
                peer: Some("10.0.0.5:1234"),
                headers: &[
                    ("x-forwarded-for", "203.0.113.10"),
                    ("x-forwarded-for", "10.0.0.9"),
                ],
            },
            Some("203.0.113.10"),
        ),
        // A `Forwarded: for=` from a trusted peer is never read.
        (
            Parts {
                peer: Some("10.0.0.5:1234"),
                headers: &[("forwarded", "for=6.6.6.6")],
            },
            Some("10.0.0.5"),
        ),
        // IPv6: a trusted peer forwards, an untrusted one is the client.
        (
            Parts {
                peer: Some("[2001:db8:ffff::1]:443"),
                headers: &[("x-forwarded-for", "2001:db8::1")],
            },
            Some("2001:db8::1"),
        ),
        (
            Parts {
                peer: Some("[2001:db8::7]:443"),
                headers: &[("x-forwarded-for", "203.0.113.10")],
            },
            Some("2001:db8::7"),
        ),
    ];
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                trusted(),
            ))
            .default_service(web::to(|client: web::ReqData<ClientAddress>| async move {
                HttpResponse::Ok().body(client.to_string())
            })),
    )
    .await;
    let axum = Router::new()
        .fallback(|Extension(client): Extension<ClientAddress>| async move { client.to_string() })
        .layer(middleware::from_fn_with_state(
            trusted(),
            crate::client_ip::axum::client_address,
        ));
    for (parts, expected) in cases {
        let expected = expected.expect("every request has a client address");
        let left = actix_test::call_and_read_body(&actix, actix_request(parts).to_request()).await;
        let right = axum.clone().oneshot(axum_request(parts)).await.unwrap();
        let right = axum::body::to_bytes(right.into_body(), 1024).await.unwrap();
        assert_eq!(left, expected.as_bytes(), "actix {parts:?}");
        assert_eq!(right, expected.as_bytes(), "axum {parts:?}");
    }
}

/// Without the middleware the extraction fails on both stacks (a 500): a missing middleware is
/// never a silent fallback to the peer.
#[actix_web::test]
async fn without_the_middleware_the_client_address_is_a_server_error() {
    let parts = Parts {
        peer: Some("198.51.100.2:1"),
        headers: &[],
    };
    let actix = actix_test::init_service(App::new().default_service(web::to(
        |_client: web::ReqData<ClientAddress>| async { HttpResponse::Ok().finish() },
    )))
    .await;
    let axum = Router::new().fallback(|Extension(_client): Extension<ClientAddress>| async {});
    let left = actix_test::call_service(&actix, actix_request(parts).to_request()).await;
    let right = axum.oneshot(axum_request(parts)).await.unwrap();
    assert_eq!(left.status().as_u16(), 500);
    assert_eq!(right.status().as_u16(), 500);
}

/// A request's headers, as name and value.
type Headers = &'static [(&'static str, &'static str)];

/// The source headers of a request, the policy's mode, and the refusal expected (`None`: passes).
type SourceCase = (
    &'static [(&'static str, &'static str)],
    RequestSourceMode,
    Option<CsrfErrorKind>,
);

fn source_policy(mode: RequestSourceMode) -> RequestSourcePolicy {
    RequestSourcePolicy {
        own_origin: OwnOrigin::Configured {
            scheme: "https".to_owned(),
            host: "forge.example.com".to_owned(),
        },
        public_site_origins: vec!["https://panel.example.com".to_owned()],
        mode,
    }
}

/// The CSRF source check decides alike on both stacks, from the product's policy only: the
/// request's `Host` and forwarded headers never make an origin trusted.
#[test]
fn csrf_source_checks_decide_alike() {
    let cases: [SourceCase; 7] = [
        (
            &[("origin", "https://forge.example.com")],
            RequestSourceMode::Required,
            None,
        ),
        (
            &[("origin", "https://panel.example.com")],
            RequestSourceMode::Required,
            None,
        ),
        (&[], RequestSourceMode::OptionalWhenPresent, None),
        (
            &[],
            RequestSourceMode::Required,
            Some(CsrfErrorKind::RequestSourceMissing),
        ),
        (
            &[("origin", "https://evil.example")],
            RequestSourceMode::OptionalWhenPresent,
            Some(CsrfErrorKind::RequestOriginUntrusted),
        ),
        (
            &[
                ("host", "evil.example"),
                ("x-forwarded-host", "evil.example"),
                ("forwarded", "host=evil.example;proto=https"),
                ("origin", "https://evil.example"),
            ],
            RequestSourceMode::Required,
            Some(CsrfErrorKind::RequestOriginUntrusted),
        ),
        (
            &[("sec-fetch-site", "cross-site")],
            RequestSourceMode::OptionalWhenPresent,
            Some(CsrfErrorKind::RequestSourceUntrusted),
        ),
    ];
    for (headers, mode, expected) in cases {
        let parts = Parts {
            peer: Some("10.0.0.5:1234"),
            headers,
        };
        let policy = source_policy(mode);
        let actix = crate::csrf::actix::ensure_request_source_allowed(
            &actix_request(parts).to_http_request(),
            &policy,
        )
        .err()
        .map(|error| error.kind());
        let axum = crate::csrf::axum::ensure_request_source_allowed(&axum_request(parts), &policy)
            .err()
            .map(|error| error.kind());
        assert_eq!(actix, axum, "{headers:?}");
        assert_eq!(actix, expected, "{headers:?}");
    }
}

/// [`OwnOrigin::RequestHost`] (a product without a configured public origin yet): on both stacks
/// an `Origin` or `Referer` on the host the request arrived with passes, over `http` or `https`;
/// a cross-site origin is refused; `X-Forwarded-Host` and `Forwarded` naming the attacker are
/// never read; and without a `Host` only the public origins are trusted.
#[test]
fn csrf_request_host_decides_alike() {
    let policy = RequestSourcePolicy {
        own_origin: OwnOrigin::RequestHost,
        public_site_origins: vec!["https://panel.example.com".to_owned()],
        mode: RequestSourceMode::Required,
    };
    let cases: [(Headers, Option<CsrfErrorKind>); 8] = [
        (
            &[
                ("host", "forge.local:8080"),
                ("origin", "http://forge.local:8080"),
            ],
            None,
        ),
        (
            &[
                ("host", "forge.example.com"),
                ("origin", "https://forge.example.com"),
            ],
            None,
        ),
        (
            &[
                ("host", "forge.example.com"),
                ("referer", "https://forge.example.com/admin/settings"),
            ],
            None,
        ),
        (
            &[
                ("host", "forge.example.com"),
                ("origin", "https://evil.example"),
            ],
            Some(CsrfErrorKind::RequestOriginUntrusted),
        ),
        // A different port is a different origin.
        (
            &[
                ("host", "forge.example.com"),
                ("origin", "https://forge.example.com:8443"),
            ],
            Some(CsrfErrorKind::RequestOriginUntrusted),
        ),
        (
            &[
                ("host", "forge.example.com"),
                ("x-forwarded-host", "evil.example"),
                ("forwarded", "host=evil.example;proto=https"),
                ("origin", "https://evil.example"),
            ],
            Some(CsrfErrorKind::RequestOriginUntrusted),
        ),
        // No host to compare: the request's origin is not its own, the public origin still is.
        (
            &[("origin", "https://forge.example.com")],
            Some(CsrfErrorKind::RequestOriginUntrusted),
        ),
        (&[("origin", "https://panel.example.com")], None),
    ];
    for (headers, expected) in cases {
        let parts = Parts {
            peer: Some("10.0.0.5:1234"),
            headers,
        };
        let actix = crate::csrf::actix::ensure_request_source_allowed(
            &actix_request(parts).to_http_request(),
            &policy,
        )
        .err()
        .map(|error| error.kind());
        let axum = crate::csrf::axum::ensure_request_source_allowed(&axum_request(parts), &policy)
            .err()
            .map(|error| error.kind());
        assert_eq!(actix, expected, "actix {headers:?}");
        assert_eq!(axum, expected, "axum {headers:?}");
    }
}

/// The double-submit check decides alike: matching values pass, a missing or different one is
/// refused with the same kind.
#[test]
fn csrf_double_submit_decides_alike() {
    let names = CsrfTokenNames::new("app_csrf", "X-App-CSRF").unwrap();
    for (headers, expected) in [
        (
            &[("cookie", "app_csrf=token-a"), ("x-app-csrf", "token-a")][..],
            None,
        ),
        (
            &[("cookie", "app_csrf=token-a")][..],
            Some(CsrfErrorKind::HeaderMissing),
        ),
        (
            &[("x-app-csrf", "token-a")][..],
            Some(CsrfErrorKind::CookieMissing),
        ),
        (
            &[("cookie", "app_csrf=token-a"), ("x-app-csrf", "token-b")][..],
            Some(CsrfErrorKind::TokenInvalid),
        ),
    ] {
        let parts = Parts {
            peer: None,
            headers,
        };
        let actix = crate::csrf::actix::ensure_double_submit_token(
            &actix_request(parts).to_http_request(),
            &names,
        )
        .err()
        .map(|error| error.kind());
        let axum =
            crate::csrf::axum::ensure_double_submit_token(axum_request(parts).headers(), &names)
                .err()
                .map(|error| error.kind());
        assert_eq!(actix, axum, "{headers:?}");
        assert_eq!(actix, expected, "{headers:?}");
    }
}

fn one_per_minute() -> crate::rate_limit::RateLimitTier {
    crate::rate_limit::fixtures::tier(
        GcraLimitConfig::new(NonZeroU64::new(60).unwrap(), NonZeroU32::new(1).unwrap()).unwrap(),
    )
}

/// The IP limiters key alike and hand their mappers the same [`RateLimitRejection`]: the first
/// request of a key passes, the second is refused with a one-minute wait and `QuotaExhausted`.
/// Requests without a peer (a Unix socket) share one bucket on both stacks, whatever their
/// forwarded headers say; a trusted proxy's clients each have their own.
#[actix_web::test]
async fn ip_rate_limits_key_and_reject_alike() {
    let seen_actix: Arc<Mutex<Vec<RateLimitRejection>>> = Arc::default();
    let seen_axum: Arc<Mutex<Vec<RateLimitRejection>>> = Arc::default();
    let record = Arc::clone(&seen_actix);
    let actix_config = crate::rate_limit::actix::build_ip_rate_limit_config_with_rejection_response(
        &crate::rate_limit::fixtures::memory_limiter(),
        one_per_minute(),
        move |rejection, mut response| {
            record.lock().unwrap().push(rejection);
            response.finish()
        },
    );
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::rate_limit::actix::RateLimit::new(&actix_config))
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                trusted(),
            ))
            .route("/", web::post().to(HttpResponse::Ok)),
    )
    .await;
    let record = Arc::clone(&seen_axum);
    let axum_config = crate::rate_limit::axum::IpRateLimitConfig::new(
        crate::rate_limit::RateLimitEnforcement::Enforced,
        &crate::rate_limit::fixtures::memory_limiter(),
        one_per_minute(),
        move |rejection| {
            record.lock().unwrap().push(rejection);
            StatusCode::TOO_MANY_REQUESTS.into_response()
        },
    );
    let axum = Router::new()
        .route("/", axum::routing::post(|| async { "called" }))
        .layer(middleware::from_fn_with_state(
            axum_config,
            crate::rate_limit::axum::ip_rate_limit,
        ))
        .layer(middleware::from_fn_with_state(
            trusted(),
            crate::client_ip::axum::client_address,
        ));
    for (parts, expected) in [
        (
            Parts {
                peer: None,
                headers: &[("x-forwarded-for", "203.0.113.1")],
            },
            200,
        ),
        (
            Parts {
                peer: None,
                headers: &[("x-forwarded-for", "203.0.113.2")],
            },
            429,
        ),
        (
            Parts {
                peer: Some("10.0.0.5:1"),
                headers: &[("x-forwarded-for", "203.0.113.3")],
            },
            200,
        ),
        (
            Parts {
                peer: Some("10.0.0.6:1"),
                headers: &[("x-forwarded-for", "203.0.113.4")],
            },
            200,
        ),
        (
            Parts {
                peer: Some("10.0.0.7:1"),
                headers: &[("x-forwarded-for", "203.0.113.3")],
            },
            429,
        ),
    ] {
        let left = actix_test::call_service(&actix, actix_request(parts).to_request()).await;
        let right = axum.clone().oneshot(axum_request(parts)).await.unwrap();
        assert_eq!(
            left.status().as_u16(),
            right.status().as_u16(),
            "{:?}",
            parts.peer
        );
        assert_eq!(left.status().as_u16(), expected, "{:?}", parts.peer);
    }
    let actix_seen = seen_actix.lock().unwrap().clone();
    let axum_seen = seen_axum.lock().unwrap().clone();
    assert_eq!(actix_seen, axum_seen);
    assert_eq!(actix_seen.len(), 2);
    for rejection in actix_seen {
        assert_eq!(rejection.reason(), RateLimitRejectionReason::QuotaExhausted);
        assert_eq!(rejection.retry_after_seconds(), 60);
    }
}
