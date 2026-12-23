#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::*;
use crate::client_ip::axum::{ClientAddressConfig, client_address};
use crate::rate_limit::sweep_probe::SweepProbe;
use aster_forge_utils::net::{Scheme, TrustedProxies};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    middleware,
    response::IntoResponse,
    routing::get,
};
use governor::clock::FakeRelativeClock;
use http::{Request as HttpRequest, StatusCode};
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;
use tower::ServiceExt;

fn reject(rejection: RateLimitRejection) -> Response {
    let wait = rejection.retry_after_seconds();
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(serde_json::json!({"code": "product_limit", "retry_after": wait})),
    )
        .into_response();
    response
        .headers_mut()
        .insert("retry-after", wait.to_string().parse().unwrap());
    response
}
fn ip_app(enforcement: RateLimitEnforcement, burst: u32, trusted: &[&str]) -> Router {
    let config = IpRateLimitConfig::new(
        enforcement,
        &crate::rate_limit::fixtures::memory_limiter(),
        crate::rate_limit::fixtures::tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(burst).unwrap(),
            )
            .unwrap(),
        ),
        reject,
    );
    Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, ip_rate_limit))
        .layer(middleware::from_fn_with_state(
            ClientAddressConfig::new(TrustedProxies::parse(trusted).unwrap(), Scheme::Http),
            client_address,
        ))
}
fn request(peer: Option<&str>, forwarded: &str) -> HttpRequest<Body> {
    let mut request = HttpRequest::builder()
        .header("host", "api.example")
        .header("x-forwarded-for", forwarded)
        .body(Body::empty())
        .unwrap();
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    }
    request
}

#[tokio::test]
async fn ip_limits_isolate_clients_and_preserve_custom_429_retry_after() {
    let router = ip_app(RateLimitEnforcement::Enforced, 1, &["10.0.0.0/8"]);
    assert_eq!(
        router
            .clone()
            .oneshot(request(Some("10.0.0.5:1234"), "203.0.113.1"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        router
            .clone()
            .oneshot(request(Some("10.0.0.5:1234"), "203.0.113.2"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let response = router
        .oneshot(request(Some("10.0.0.5:1234"), "203.0.113.1"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let delay: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&delay));
    let value: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value["code"], "product_limit");
    assert_eq!(value["retry_after"], delay);
}

#[tokio::test]
async fn untrusted_peers_cannot_rotate_forwarded_headers_and_missing_peers_fail_closed() {
    // Without a peer nothing is keyed: every request is refused, whatever it forwards.
    let router = ip_app(RateLimitEnforcement::Enforced, 1, &["127.0.0.1"]);
    for forwarded in ["203.0.113.1", "203.0.113.2"] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(None, forwarded))
                .await
                .unwrap()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
    // An untrusted peer is the client whatever it forwards: one bucket.
    let peer = Some("198.51.100.1:1234");
    let router = ip_app(RateLimitEnforcement::Enforced, 1, &["127.0.0.1"]);
    assert_eq!(
        router
            .clone()
            .oneshot(request(peer, "203.0.113.1"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        router
            .oneshot(request(peer, "203.0.113.2"))
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

/// A product's static configuration section holding the trusted proxy list.
#[derive(serde::Deserialize)]
struct NetworkTrustConfig {
    trusted_proxies: TrustedProxies,
}

#[tokio::test]
async fn the_trusted_proxy_list_is_validated_when_the_configuration_loads() {
    let error = serde_json::from_str::<NetworkTrustConfig>(
        r#"{"trusted_proxies": ["10.0.0.0/8", "not-a-proxy"]}"#,
    )
    .err()
    .unwrap();
    // The refusal names the position, never the entry (#307 R1).
    let text = error.to_string();
    assert!(
        text.contains("trusted proxy entry 2 is not an IP address"),
        "{text}"
    );
    assert!(!text.contains("not-a-proxy"), "{text}");

    let loaded = serde_json::from_str::<NetworkTrustConfig>(
        r#"{"trusted_proxies": ["10.0.0.0/8", "192.168.1.1"]}"#,
    )
    .unwrap();
    let config = IpRateLimitConfig::new(
        RateLimitEnforcement::Enforced,
        &crate::rate_limit::fixtures::memory_limiter(),
        crate::rate_limit::fixtures::tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
        reject,
    );
    let router = Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, ip_rate_limit))
        .layer(middleware::from_fn_with_state(
            ClientAddressConfig::new(loaded.trusted_proxies, Scheme::Http),
            client_address,
        ));
    // Two clients behind the configured proxies get their own buckets; the second request of
    // the first client through the other proxy is limited.
    for (peer, forwarded, expected) in [
        ("192.168.1.1:1000", "203.0.113.10", StatusCode::OK),
        ("192.168.1.1:1000", "198.51.100.2", StatusCode::OK),
        (
            "10.0.0.5:1000",
            "203.0.113.10",
            StatusCode::TOO_MANY_REQUESTS,
        ),
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(Some(peer), forwarded))
                .await
                .unwrap()
                .status(),
            expected,
            "peer={peer}, forwarded={forwarded}"
        );
    }
}

#[tokio::test]
async fn disabled_ip_limit_never_reads_the_client_address() {
    let config = IpRateLimitConfig::new(
        RateLimitEnforcement::Disabled,
        &crate::rate_limit::fixtures::memory_limiter(),
        crate::rate_limit::fixtures::tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
        reject,
    );
    // No client-address middleware: a disabled limiter never asks for the address.
    let router = Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, ip_rate_limit));
    for _ in 0..3 {
        assert_eq!(
            router
                .clone()
                .oneshot(request(None, "anything"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_share_exactly_one_burst_across_router_clones() {
    let router = ip_app(RateLimitEnforcement::Enforced, 4, &[]);
    let mut jobs = Vec::new();
    for _ in 0..32 {
        let router = router.clone();
        jobs.push(tokio::spawn(async move {
            router
                .oneshot(request(Some("203.0.113.1:1234"), ""))
                .await
                .unwrap()
                .status()
        }));
    }
    let mut allowed = 0;
    for job in jobs {
        match job.await.unwrap() {
            StatusCode::OK => allowed += 1,
            StatusCode::TOO_MANY_REQUESTS => (),
            status => panic!("unexpected status {status}"),
        }
    }
    assert_eq!(allowed, 4);
}

fn keyed_app(enforcement: RateLimitEnforcement) -> Router {
    let limiter = NormalizedStringRateLimiter::new(
        enforcement,
        &crate::rate_limit::fixtures::memory_limiter(),
        crate::rate_limit::fixtures::tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
    );
    let config = KeyedRateLimitConfig::new(
        limiter,
        |request| {
            request
                .headers()
                .get("x-key")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| {
                    (StatusCode::UNPROCESSABLE_ENTITY, "missing product key").into_response()
                })
        },
        reject,
    );
    Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, keyed_rate_limit))
}
#[tokio::test]
async fn string_keys_are_normalized_isolated_and_product_extraction_errors_are_retained() {
    let router = keyed_app(RateLimitEnforcement::Enforced);
    let logs = aster_forge_logging::test_support::CapturedLogs::new();
    for (key, expected) in [
        ("User@Example.com", StatusCode::OK),
        ("other@example.com", StatusCode::OK),
        (" user@example.com ", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let request = HttpRequest::builder()
            .header("x-key", key)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            logs.capture_future(router.clone().oneshot(request))
                .await
                .unwrap()
                .status(),
            expected
        );
    }
    let response = logs
        .capture_future(router.oneshot(HttpRequest::new(Body::empty())))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // One DEBUG event per refusal: the reason and the wait, never the key.
    let events = logs.events();
    let refusals: Vec<_> = events
        .iter()
        .filter(|event| event.message == "rate limit refused the request")
        .collect();
    assert_eq!(refusals.len(), 2);
    assert_eq!(refusals[0].field("reason"), Some("quota_exhausted"));
    let wait_ms: u64 = refusals[0]
        .field("retry_after_ms")
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60_000).contains(&wait_ms));
    assert_eq!(refusals[1].field("reason"), Some("key_unavailable"));
    assert!(
        refusals
            .iter()
            .all(|event| event.level == aster_forge_logging::Level::Debug)
    );
    assert!(!logs.text().to_ascii_lowercase().contains("example.com"));
    assert_eq!(
        to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
        b"missing product key"
    );
}
#[tokio::test]
async fn disabled_keyed_limit_bypasses_product_key_extraction() {
    let router = keyed_app(RateLimitEnforcement::Disabled);
    for _ in 0..3 {
        assert_eq!(
            router
                .clone()
                .oneshot(HttpRequest::new(Body::empty()))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
}

fn fake_ip_config(
    seconds_per_request: u64,
    burst: u32,
) -> (FakeRelativeClock, IpRateLimitConfig<FakeRelativeClock>) {
    let clock = FakeRelativeClock::default();
    let config = IpRateLimitConfig::with_clock(
        RateLimitEnforcement::Enforced,
        &crate::rate_limit::fixtures::memory_limiter(),
        crate::rate_limit::fixtures::tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(seconds_per_request).unwrap(),
                NonZeroU32::new(burst).unwrap(),
            )
            .unwrap(),
        ),
        reject,
        clock.clone(),
    );
    (clock, config)
}
fn fake_ip_app(config: &IpRateLimitConfig<FakeRelativeClock>) -> Router {
    Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(
            config.clone(),
            ip_rate_limit,
        ))
        .layer(middleware::from_fn_with_state(
            ClientAddressConfig::new(TrustedProxies::default(), Scheme::Http),
            client_address,
        ))
}
fn peer_request(index: u32) -> HttpRequest<Body> {
    let peer = SocketAddr::from((std::net::Ipv6Addr::from(u128::from(index) + 1), 443));
    HttpRequest::builder()
        .header("host", "api.example")
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap()
}
async fn status(router: &Router, request: HttpRequest<Body>) -> StatusCode {
    router.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn ip_limit_sweeps_expired_peers_without_a_product_call() {
    let (clock, config) = fake_ip_config(60, 1);
    let router = fake_ip_app(&config);
    for peer in 0..100 {
        assert_eq!(status(&router, peer_request(peer)).await, StatusCode::OK);
    }
    let probe = SweepProbe::new();
    clock.advance(Duration::from_mins(2));
    assert_eq!(
        probe.run(status(&router, peer_request(1_000))).await,
        StatusCode::OK
    );
    assert_eq!(probe.sweeps(), 1);
    assert_eq!(probe.tracked_keys(), 0, "the 100 expired peers were swept");
}

#[tokio::test]
async fn ip_limit_sweeps_exactly_at_the_interval_boundary() {
    let (clock, config) = fake_ip_config(30, 1);
    let router = fake_ip_app(&config);
    let tick = Duration::from_nanos(1);
    let probe = SweepProbe::new();
    clock.advance(Duration::from_secs(30).saturating_sub(tick));
    probe.run(status(&router, peer_request(1))).await;
    assert_eq!(probe.sweeps(), 0);
    clock.advance(tick);
    probe.run(status(&router, peer_request(2))).await;
    assert_eq!(probe.sweeps(), 1);
}

#[tokio::test]
async fn ip_limit_sweep_keeps_the_remaining_quota_of_live_peers() {
    let (clock, config) = fake_ip_config(60, 2);
    let router = fake_ip_app(&config);
    for expected in [
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        assert_eq!(status(&router, peer_request(1)).await, expected);
    }
    clock.advance(Duration::from_mins(1));
    let probe = SweepProbe::new();
    probe.run(status(&router, peer_request(2))).await;
    assert_eq!(probe.sweeps(), 1);
    assert_eq!(status(&router, peer_request(1)).await, StatusCode::OK);
    let response = router.clone().oneshot(peer_request(1)).await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "60");
}

#[tokio::test]
async fn rotating_ipv6_peers_keep_tracked_buckets_bounded() {
    let (clock, config) = fake_ip_config(1, 1);
    let router = fake_ip_app(&config);
    let per_interval = 200;
    let probe = SweepProbe::new();
    let mut peak = 0;
    for interval in 0..20 {
        for peer in 0..per_interval {
            let request = peer_request(interval * per_interval + peer);
            assert_eq!(probe.run(status(&router, request)).await, StatusCode::OK);
        }
        if interval > 0 {
            peak = peak.max(probe.tracked_keys());
        }
        clock.advance(Duration::from_secs(1));
    }
    // Each sweep keeps only the previous interval's peers.
    assert_eq!(peak, per_interval as usize);
}

#[tokio::test]
async fn explicit_retain_recent_on_the_ip_config_still_sweeps_and_keeps_live_peers() {
    let (clock, config) = fake_ip_config(60, 1);
    let router = fake_ip_app(&config);
    status(&router, peer_request(1)).await;
    clock.advance(Duration::from_secs(90));
    status(&router, peer_request(2)).await;
    let probe = SweepProbe::new();
    assert_eq!(probe.retained_keys(|| config.retain_recent()), 2);
    clock.advance(Duration::from_secs(30));
    assert_eq!(probe.retained_keys(|| config.retain_recent()), 1);
    assert_eq!(
        status(&router, peer_request(2)).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_run_at_most_one_sweep_per_interval() {
    let (clock, config) = fake_ip_config(10, 1);
    let router = fake_ip_app(&config);
    let probe = SweepProbe::new();
    for round in 1..=3_u32 {
        clock.advance(Duration::from_secs(10));
        let mut jobs = Vec::new();
        for peer in 0..64 {
            let router = router.clone();
            let probe = probe.clone();
            jobs.push(tokio::spawn(async move {
                probe
                    .run(router.oneshot(peer_request(round * 1_000 + peer)))
                    .await
                    .unwrap()
                    .status()
            }));
        }
        for job in jobs {
            assert_eq!(job.await.unwrap(), StatusCode::OK);
        }
        assert_eq!(probe.sweeps(), u64::from(round));
    }
}

#[tokio::test]
async fn keyed_limit_sweeps_expired_keys_without_a_product_call() {
    let clock = FakeRelativeClock::default();
    let limiter = NormalizedStringRateLimiter::with_clock(
        RateLimitEnforcement::Enforced,
        &crate::rate_limit::fixtures::memory_limiter(),
        crate::rate_limit::fixtures::tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
        clock.clone(),
    );
    let config = KeyedRateLimitConfig::new(
        limiter.clone(),
        |request| {
            Ok(request
                .headers()
                .get("x-key")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string())
        },
        reject,
    );
    let router = Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, keyed_rate_limit));
    let keyed = |key: &str| {
        HttpRequest::builder()
            .header("x-key", key)
            .body(Body::empty())
            .unwrap()
    };
    for user in 0..50 {
        assert_eq!(
            status(&router, keyed(&format!("user{user}"))).await,
            StatusCode::OK
        );
    }
    let probe = SweepProbe::new();
    clock.advance(Duration::from_mins(2));
    assert_eq!(
        probe.run(status(&router, keyed("Fresh"))).await,
        StatusCode::OK
    );
    assert_eq!(probe.sweeps(), 1);
    assert_eq!(probe.tracked_keys(), 0, "the 50 expired keys were swept");
    assert_eq!(
        status(&router, keyed(" fresh ")).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

/// An enforced IP limit without the client-address middleware refuses with a 500 instead of
/// keying by an unresolved address.
#[tokio::test]
async fn an_enforced_ip_limit_without_the_middleware_is_a_server_error() {
    let (_clock, config) = fake_ip_config(60, 5);
    let router = Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, ip_rate_limit));
    assert_eq!(
        status(&router, peer_request(1)).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}
