//! The behaviour both adapters share by construction (#615 follow-up): each case runs the same
//! request through the Actix and the Axum adapter and compares what they decide.

use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::{Arc, Mutex};

use actix_web::{App, HttpResponse, test as actix_test, web};
use aster_forge_cache::GcraLimitConfig;
use aster_forge_logging::Level;
use aster_forge_logging::test_support::{CapturedEvent, CapturedLogs};
use aster_forge_utils::net::{ClientAddress, Scheme, TrustedProxies};
use aster_forge_utils::url::{PublicSiteOrigins, RequestOrigin};
use axum::{
    Extension, Router, body::Body, extract::ConnectInfo, middleware, response::IntoResponse,
};
use http::{Request, StatusCode};
use tower::ServiceExt;

use crate::rate_limit::{RateLimitRejection, RateLimitRejectionReason};

fn trusted() -> TrustedProxies {
    TrustedProxies::parse(&["10.0.0.0/8", "2001:db8:ffff::/48"]).unwrap()
}

/// The axum middleware's configuration: [`trusted`], in front of a listener speaking `scheme`.
fn client_address_config(scheme: Scheme) -> crate::client_ip::axum::ClientAddressConfig {
    crate::client_ip::axum::ClientAddressConfig::new(trusted(), scheme)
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
        // No peer (a Unix socket): refused (a 500), headers unread.
        (
            Parts {
                peer: None,
                headers: &[("x-forwarded-for", "203.0.113.10")],
            },
            None,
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
                HttpResponse::Ok().body(client.ip().to_string())
            })),
    )
    .await;
    let axum = Router::new()
        .fallback(
            |Extension(client): Extension<ClientAddress>| async move { client.ip().to_string() },
        )
        .layer(middleware::from_fn_with_state(
            client_address_config(Scheme::Http),
            crate::client_ip::axum::client_address,
        ));
    for (parts, expected) in cases {
        let logs = CapturedLogs::new();
        let left = logs
            .capture_future(actix_test::try_call_service(
                &actix,
                actix_request(parts).to_request(),
            ))
            .await;
        let right = logs
            .capture_future(axum.clone().oneshot(axum_request(parts)))
            .await
            .unwrap();
        let Some(expected) = expected else {
            // Refused with a 500 and one ERROR per stack naming the fix.
            let left = left.expect_err("actix refuses a request without a peer");
            assert_eq!(
                left.as_response_error().status_code(),
                500,
                "actix {parts:?}"
            );
            assert_eq!(
                right.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "axum {parts:?}"
            );
            let errors: Vec<_> = logs
                .events()
                .into_iter()
                .filter(|event| event.level == Level::Error)
                .collect();
            assert_eq!(errors.len(), 2, "{parts:?}");
            assert!(
                errors.iter().all(|event| event
                    .message
                    .contains("Unix-socket listeners are not supported")),
                "{errors:?}"
            );
            continue;
        };
        let left = actix_test::read_body(left.unwrap()).await;
        let right = axum::body::to_bytes(right.into_body(), 1024).await.unwrap();
        assert_eq!(left, expected.as_bytes(), "actix {parts:?}");
        assert_eq!(right, expected.as_bytes(), "axum {parts:?}");
    }
}

/// The WARN events each stack's client-address middleware logs for `requests`, sent in order
/// through one fresh middleware per stack trusting `entries` (each stack parses its own list, so
/// neither consumes the other's one-time warning). Every request is served.
#[expect(
    clippy::future_not_send,
    reason = "test helper: it drives an Actix test service, which is not `Send`, on the test's own runtime"
)]
async fn forwarding_warnings(entries: &[&str], requests: &[Parts]) -> [Vec<CapturedEvent>; 2] {
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                TrustedProxies::parse(entries).unwrap(),
            ))
            .default_service(web::to(HttpResponse::Ok)),
    )
    .await;
    let axum = Router::new()
        .fallback(|| async { "ok" })
        .layer(middleware::from_fn_with_state(
            crate::client_ip::axum::ClientAddressConfig::new(
                TrustedProxies::parse(entries).unwrap(),
                Scheme::Http,
            ),
            crate::client_ip::axum::client_address,
        ));
    let (left, right) = (CapturedLogs::new(), CapturedLogs::new());
    for parts in requests {
        let response = left
            .capture_future(actix_test::call_service(
                &actix,
                actix_request(*parts).to_request(),
            ))
            .await;
        assert!(response.status().is_success(), "actix {parts:?}");
        let response = right
            .capture_future(axum.clone().oneshot(axum_request(*parts)))
            .await
            .unwrap();
        assert!(response.status().is_success(), "axum {parts:?}");
    }
    [left, right].map(|logs| {
        logs.events()
            .into_iter()
            .filter(|event| event.level == Level::Warn)
            .collect()
    })
}

/// A peer outside `trusted_proxies` that sends forwarding headers (a proxy missing from the list)
/// gets one WARN per list on both stacks, naming the headers and the setting, never an address
/// or a header value; later requests log nothing more.
#[actix_web::test]
async fn an_untrusted_peer_forwarding_warns_once_alike() {
    const PEER: Option<&str> = Some("203.0.113.9:4000");
    let forwarding = Parts {
        peer: PEER,
        headers: &[
            ("x-forwarded-for", "198.51.100.2"),
            ("forwarded", "for=198.51.100.7"),
            ("x-forwarded-proto", "https"),
            ("x-forwarded-host", "evil.example"),
        ],
    };
    let later = Parts {
        peer: Some("198.51.100.30:4000"),
        headers: &[("x-forwarded-for", "198.51.100.2")],
    };
    for warnings in forwarding_warnings(&["10.0.0.0/8"], &[forwarding, forwarding, later]).await {
        let [warning] = warnings.as_slice() else {
            panic!("one WARN expected: {warnings:?}");
        };
        assert_eq!(
            warning.field("forwarding_header_list"),
            Some("x-forwarded-for, forwarded, x-forwarded-proto, x-forwarded-host")
        );
        assert_eq!(warning.field("peer_scope"), Some("public"));
        assert_eq!(warning.field("peer_ip_version"), Some("v4"));
        assert!(warning.message.contains("trusted_proxies"), "{warning:?}");
        assert!(
            warning.message.contains("Forwarded is never read"),
            "{warning:?}"
        );
        let logged = format!("{warning:?}");
        for value in ["203.0.113.9", "198.51.100", "https", "evil.example"] {
            assert!(!logged.contains(value), "{value} in {logged}");
        }
    }
}

/// Nothing is logged on either stack for a trusted proxy's forwarding headers, for a request
/// without forwarding headers, or for a direct deployment (no trusted proxy) without them.
#[actix_web::test]
async fn no_untrusted_forwarding_logs_nothing_alike() {
    let cases: [(&[&str], Parts); 3] = [
        (
            &["10.0.0.0/8"],
            Parts {
                peer: Some("10.0.0.5:4000"),
                headers: &[
                    ("x-forwarded-for", "198.51.100.2"),
                    ("forwarded", "for=198.51.100.2"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "drive.example.com"),
                ],
            },
        ),
        (
            &["10.0.0.0/8"],
            Parts {
                peer: Some("203.0.113.9:4000"),
                headers: &[("host", "drive.example.com")],
            },
        ),
        (
            &[],
            Parts {
                peer: Some("203.0.113.9:4000"),
                headers: &[],
            },
        ),
    ];
    for (entries, parts) in cases {
        for warnings in forwarding_warnings(entries, &[parts, parts]).await {
            assert!(warnings.is_empty(), "{entries:?} {parts:?}: {warnings:?}");
        }
    }
}

/// The configured origin the request's origin picks, on both stacks: the connection's scheme and
/// `Host` from any peer, a trusted proxy's `X-Forwarded-Proto` / `X-Forwarded-Host` instead, and
/// never a client's forwarded fields or forged `Host` (the first origin then). The test server
/// speaks plain HTTP.
#[actix_web::test]
async fn the_request_origin_resolves_alike() {
    const CLIENT: Option<&str> = Some("203.0.113.9:4000");
    const PROXY: Option<&str> = Some("10.0.0.2:4000");
    let cases: [(Parts, &str); 6] = [
        // The connection's own scheme and host.
        (
            Parts {
                peer: CLIENT,
                headers: &[("host", "lan.example.com")],
            },
            "http://lan.example.com",
        ),
        // A forged `Host` names no configured origin: the first.
        (
            Parts {
                peer: CLIENT,
                headers: &[("host", "evil.example")],
            },
            "http://lan.example.com",
        ),
        // A client's forwarded fields are ignored.
        (
            Parts {
                peer: CLIENT,
                headers: &[
                    ("host", "evil.example"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "drive.example.com"),
                ],
            },
            "http://lan.example.com",
        ),
        // The scheme is the connection's: plain HTTP to the HTTPS origin's host is not it.
        (
            Parts {
                peer: CLIENT,
                headers: &[("host", "drive.example.com")],
            },
            "http://lan.example.com",
        ),
        // A trusted proxy's last forwarded fields name the origin, a default port dropped.
        (
            Parts {
                peer: PROXY,
                headers: &[
                    ("host", "backend:8080"),
                    ("x-forwarded-proto", "https"),
                    ("x-forwarded-host", "evil.example"),
                    ("x-forwarded-host", "drive.example.com:443"),
                ],
            },
            "https://drive.example.com",
        ),
        // A trusted proxy forwarding plain HTTP: not the HTTPS origin.
        (
            Parts {
                peer: PROXY,
                headers: &[
                    ("x-forwarded-proto", "http"),
                    ("x-forwarded-host", "drive.example.com"),
                ],
            },
            "http://lan.example.com",
        ),
    ];
    let pick = |origin: &RequestOrigin| {
        let origins: PublicSiteOrigins =
            r#"["http://lan.example.com", "https://drive.example.com"]"#
                .parse()
                .unwrap();
        origins
            .for_request(origin)
            .map(|origin| origin.as_str().to_owned())
            .unwrap_or_default()
    };
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                trusted(),
            ))
            .default_service(web::to(
                move |origin: web::ReqData<RequestOrigin>| async move {
                    HttpResponse::Ok().body(pick(&origin))
                },
            )),
    )
    .await;
    let axum = Router::new()
        .fallback(move |Extension(origin): Extension<RequestOrigin>| async move { pick(&origin) })
        .layer(middleware::from_fn_with_state(
            client_address_config(Scheme::Http),
            crate::client_ip::axum::client_address,
        ));
    for (parts, expected) in cases {
        let left = actix_test::call_service(&actix, actix_request(parts).to_request()).await;
        let right = axum.clone().oneshot(axum_request(parts)).await.unwrap();
        let left = actix_test::read_body(left).await;
        let right = axum::body::to_bytes(right.into_body(), 1024).await.unwrap();
        assert_eq!(left, expected.as_bytes(), "actix {parts:?}");
        assert_eq!(right, expected.as_bytes(), "axum {parts:?}");
    }
}

/// The target authority wins over `Host` (RFC 9112 §3.2.2), and two `Host` header lines are
/// refused with 400 (RFC 9112 §3.2) on both stacks, absolute-form included.
#[actix_web::test]
async fn the_origin_prefers_the_target_authority_and_refuses_two_host_headers_alike() {
    let origins: PublicSiteOrigins =
        r#"["http://lan.example.com", "http://target.example", "http://evil.example"]"#
            .parse()
            .unwrap();
    let pick = move |origin: &RequestOrigin| {
        origins
            .for_request(origin)
            .map(|origin| origin.as_str().to_owned())
            .unwrap_or_default()
    };
    let (actix_pick, axum_pick) = (pick.clone(), pick);
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                trusted(),
            ))
            .default_service(web::to(move |origin: web::ReqData<RequestOrigin>| {
                let picked = actix_pick(&origin);
                async move { HttpResponse::Ok().body(picked) }
            })),
    )
    .await;
    let axum = Router::new()
        .fallback(
            move |Extension(origin): Extension<RequestOrigin>| async move { axum_pick(&origin) },
        )
        .layer(middleware::from_fn_with_state(
            client_address_config(Scheme::Http),
            crate::client_ip::axum::client_address,
        ));
    let client = Some("203.0.113.9:4000");

    // An absolute-form target whose Host names another origin: the target's authority wins.
    let parts = Parts {
        peer: client,
        headers: &[("host", "evil.example")],
    };
    let left = actix_test::call_service(
        &actix,
        actix_request(parts)
            .uri("http://target.example/")
            .to_request(),
    )
    .await;
    assert_eq!(left.status().as_u16(), 200);
    assert_eq!(
        actix_test::read_body(left).await,
        b"http://target.example".as_slice()
    );
    let mut absolute = axum_request(parts);
    *absolute.uri_mut() = "http://target.example/".parse().unwrap();
    let right = axum.clone().oneshot(absolute).await.unwrap();
    assert_eq!(right.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(right.into_body(), 1024).await.unwrap(),
        b"http://target.example".as_slice()
    );

    // An absolute-form target with no Host header still names its own authority.
    let parts = Parts {
        peer: client,
        headers: &[],
    };
    let left = actix_test::call_service(
        &actix,
        actix_request(parts)
            .uri("http://target.example/")
            .to_request(),
    )
    .await;
    assert_eq!(left.status().as_u16(), 200);
    assert_eq!(
        actix_test::read_body(left).await,
        b"http://target.example".as_slice()
    );
    let mut absolute = axum_request(parts);
    *absolute.uri_mut() = "http://target.example/".parse().unwrap();
    let right = axum.clone().oneshot(absolute).await.unwrap();
    assert_eq!(right.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(right.into_body(), 1024).await.unwrap(),
        b"http://target.example".as_slice()
    );

    // Two Host header lines are refused with 400, in origin-form and absolute-form alike.
    for target in [None, Some("http://target.example/")] {
        let parts = Parts {
            peer: client,
            headers: &[("host", "lan.example.com"), ("host", "evil.example")],
        };
        let mut request = actix_request(parts);
        if let Some(target) = target {
            request = request.uri(target);
        }
        let left = actix_test::try_call_service(&actix, request.to_request())
            .await
            .expect_err("actix refuses two Host header lines");
        assert_eq!(
            left.as_response_error().status_code().as_u16(),
            400,
            "actix {target:?}"
        );
        let mut absolute = axum_request(parts);
        if let Some(target) = target {
            *absolute.uri_mut() = target.parse().unwrap();
        }
        let right = axum.clone().oneshot(absolute).await.unwrap();
        assert_eq!(right.status(), StatusCode::BAD_REQUEST, "axum {target:?}");
    }
}

/// The listener's scheme names the origin on both stacks: on a TLS listener (actix: an app
/// config that is secure, as `bind_rustls` builds it; axum: `Scheme::Https` in the
/// configuration) the same origin-form request picks the `https` origin, and an absolute-form
/// `http://` URI does not change it.
#[actix_web::test]
async fn the_listeners_scheme_names_the_origin_alike() {
    use actix_service::IntoServiceFactory as _;
    use actix_web::dev::{AppConfig, ServiceFactory as _};
    let origins: PublicSiteOrigins = r#"["http://drive.example.com", "https://drive.example.com"]"#
        .parse()
        .unwrap();
    let pick = move |origin: &RequestOrigin| {
        origins
            .for_request(origin)
            .map(|origin| origin.as_str().to_owned())
            .unwrap_or_default()
    };
    let (actix_pick, axum_pick) = (pick.clone(), pick);
    // The app config a TLS listener gives the app (actix-web's own test constructor, which
    // `actix-test` uses; there is no other way to build a secure one).
    let secure = AppConfig::__priv_test_new(
        true,
        "drive.example.com".to_owned(),
        "127.0.0.1:443".parse().unwrap(),
    );
    let actix = App::new()
        .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
            trusted(),
        ))
        .default_service(web::to(move |origin: web::ReqData<RequestOrigin>| {
            let picked = actix_pick(&origin);
            async move { HttpResponse::Ok().body(picked) }
        }))
        .into_factory()
        .new_service(secure)
        .await
        .unwrap();
    let axum = Router::new()
        .fallback(
            move |Extension(origin): Extension<RequestOrigin>| async move { axum_pick(&origin) },
        )
        .layer(middleware::from_fn_with_state(
            client_address_config(Scheme::Https),
            crate::client_ip::axum::client_address,
        ));
    let parts = Parts {
        peer: Some("203.0.113.9:4000"),
        headers: &[("host", "drive.example.com")],
    };
    for request in [
        actix_request(parts).to_request(),
        actix_request(parts)
            .uri("http://drive.example.com/")
            .to_request(),
    ] {
        let left = actix_test::call_service(&actix, request).await;
        assert_eq!(
            actix_test::read_body(left).await,
            "https://drive.example.com"
        );
    }
    let mut absolute = axum_request(parts);
    *absolute.uri_mut() = "http://drive.example.com/".parse().unwrap();
    for request in [axum_request(parts), absolute] {
        let right = axum.clone().oneshot(request).await.unwrap();
        assert_eq!(
            axum::body::to_bytes(right.into_body(), 1024).await.unwrap(),
            "https://drive.example.com"
        );
    }
}

/// A forwarded field that is not visible ASCII (here `0xff`) makes the chain untrustworthy on
/// both stacks: the client is the trusted peer.
#[actix_web::test]
async fn a_non_ascii_forwarded_field_falls_back_to_the_peer_alike() {
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::client_ip::actix::ClientAddressMiddleware::new(
                trusted(),
            ))
            .default_service(web::to(|client: web::ReqData<ClientAddress>| async move {
                HttpResponse::Ok().body(client.ip().to_string())
            })),
    )
    .await;
    let axum = Router::new()
        .fallback(
            |Extension(client): Extension<ClientAddress>| async move { client.ip().to_string() },
        )
        .layer(middleware::from_fn_with_state(
            client_address_config(Scheme::Http),
            crate::client_ip::axum::client_address,
        ));
    let raw = actix_web::http::header::HeaderValue::from_bytes(b"203.0.113.10, \xff").unwrap();
    let left = actix_test::call_and_read_body(
        &actix,
        actix_test::TestRequest::get()
            .peer_addr("10.0.0.5:1".parse().unwrap())
            .append_header(("x-forwarded-for", raw))
            .to_request(),
    )
    .await;
    let mut request = Request::builder()
        .header(
            "x-forwarded-for",
            http::HeaderValue::from_bytes(b"203.0.113.10, \xff").unwrap(),
        )
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("10.0.0.5:1".parse::<SocketAddr>().unwrap()));
    let right = axum.oneshot(request).await.unwrap();
    let right = axum::body::to_bytes(right.into_body(), 1024).await.unwrap();
    assert_eq!(left, "10.0.0.5".as_bytes());
    assert_eq!(right, "10.0.0.5".as_bytes());
}

/// An enforced IP limit without the client-address middleware refuses with a 500 and one ERROR
/// naming the missing middleware, on both stacks.
#[actix_web::test]
async fn ip_limits_without_the_middleware_refuse_alike() {
    let actix_config = crate::rate_limit::actix::build_ip_rate_limit_config_with_rejection_response(
        &crate::rate_limit::fixtures::memory_limiter(),
        one_per_minute(),
        |_rejection, mut response| response.finish(),
    );
    let actix = actix_test::init_service(
        App::new()
            .wrap(crate::rate_limit::actix::RateLimit::new(&actix_config))
            .route("/", web::post().to(HttpResponse::Ok)),
    )
    .await;
    let axum_config = crate::rate_limit::axum::IpRateLimitConfig::new(
        crate::rate_limit::RateLimitEnforcement::Enforced,
        &crate::rate_limit::fixtures::memory_limiter(),
        one_per_minute(),
        |_rejection| StatusCode::TOO_MANY_REQUESTS.into_response(),
    );
    let axum = Router::new()
        .route("/", axum::routing::post(|| async { "called" }))
        .layer(middleware::from_fn_with_state(
            axum_config,
            crate::rate_limit::axum::ip_rate_limit,
        ));
    let parts = Parts {
        peer: Some("198.51.100.2:1"),
        headers: &[],
    };
    let logs = CapturedLogs::new();
    let left = logs
        .capture_future(actix_test::try_call_service(
            &actix,
            actix_request(parts).to_request(),
        ))
        .await
        .expect_err("actix refuses without a client address");
    let right = logs
        .capture_future(axum.oneshot(axum_request(parts)))
        .await
        .unwrap();
    assert_eq!(left.as_response_error().status_code(), 500);
    assert_eq!(right.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let errors: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.level == Level::Error)
        .collect();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|event| event.message.contains("no client address")),
        "{errors:?}"
    );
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

fn one_per_minute() -> crate::rate_limit::RateLimitTier {
    crate::rate_limit::fixtures::tier(
        GcraLimitConfig::new(NonZeroU64::new(60).unwrap(), NonZeroU32::new(1).unwrap()).unwrap(),
    )
}

/// The IP limiters key alike and hand their mappers the same [`RateLimitRejection`]: the first
/// request of a key passes, the second is refused with a one-minute wait and `QuotaExhausted`.
/// An untrusted peer is one bucket on both stacks, whatever its forwarded headers say; a trusted
/// proxy's clients each have their own.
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
            client_address_config(Scheme::Http),
            crate::client_ip::axum::client_address,
        ));
    for (parts, expected) in [
        // An untrusted peer is the client whatever it forwards: one bucket.
        (
            Parts {
                peer: Some("198.51.100.9:1"),
                headers: &[("x-forwarded-for", "203.0.113.1")],
            },
            200,
        ),
        (
            Parts {
                peer: Some("198.51.100.9:2"),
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
