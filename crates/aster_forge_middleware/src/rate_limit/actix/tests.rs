#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
mod limits;
use super::{ClientAddressKeyExtractor, RateLimit, RateLimitKeyExtractor, RateLimiterConfig};
use crate::client_ip::actix::ClientAddressMiddleware;
use crate::rate_limit::RateLimitRejection;
use crate::rate_limit::RateLimitTier;
use crate::rate_limit::fixtures::{memory_limiter, tier as test_tier};
use crate::rate_limit::sweep_probe::SweepProbe;
use actix_web::HttpMessage;
use actix_web::dev::ServiceRequest;
use actix_web::{
    App, HttpResponse, HttpResponseBuilder, http::StatusCode, test as actix_test, web,
};
use aster_forge_utils::net::TrustedProxies;
use std::net::IpAddr;
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

struct StringKeyExtractor;

impl RateLimitKeyExtractor for StringKeyExtractor {
    type Key = String;

    fn extract_key(&self, _req: &ServiceRequest) -> Result<Self::Key, actix_web::Error> {
        Ok("test-key".to_string())
    }

    fn exceed_rate_limit_response(
        &self,
        rejection: RateLimitRejection,
        response: HttpResponseBuilder,
    ) -> HttpResponse {
        let retry_after = rejection.retry_after_seconds();
        let mut response = response;
        response.body(format!("limited, retry in {retry_after}s"))
    }
}

/// A key extractor whose extraction always fails with a 400.
struct FailingKeyExtractor;

impl RateLimitKeyExtractor for FailingKeyExtractor {
    type Key = String;

    fn extract_key(&self, _req: &ServiceRequest) -> Result<Self::Key, actix_web::Error> {
        Err(actix_web::error::ErrorBadRequest("bad key"))
    }

    fn exceed_rate_limit_response(
        &self,
        _rejection: RateLimitRejection,
        _response: HttpResponseBuilder,
    ) -> HttpResponse {
        HttpResponse::TooManyRequests().finish()
    }
}

/// A key extractor that fails only on its first extraction.
///
/// Requests rejected by extraction must not consume quota, so the second
/// request sees a full bucket even with a burst of one.
struct FailOnceExtractor {
    failed: std::sync::atomic::AtomicBool,
}

impl RateLimitKeyExtractor for FailOnceExtractor {
    type Key = String;

    fn extract_key(&self, _req: &ServiceRequest) -> Result<Self::Key, actix_web::Error> {
        if self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            Ok("counted".to_string())
        } else {
            Err(actix_web::error::ErrorBadRequest("transient failure"))
        }
    }

    fn exceed_rate_limit_response(
        &self,
        _rejection: RateLimitRejection,
        mut response: HttpResponseBuilder,
    ) -> HttpResponse {
        response.finish()
    }
}

fn string_config(quota: &RateLimitTier) -> RateLimiterConfig<StringKeyExtractor> {
    RateLimiterConfig::new(&memory_limiter(), quota.clone(), StringKeyExtractor)
}

#[actix_web::test]
async fn allows_requests_within_burst_and_rejects_the_next_one() {
    use governor::clock::FakeRelativeClock;

    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(3).unwrap(),
        )
        .unwrap(),
    );
    let config = RateLimiterConfig::with_clock(
        &memory_limiter(),
        quota,
        StringKeyExtractor,
        FakeRelativeClock::default(),
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    for _ in 0..3 {
        let request = actix_test::TestRequest::get().uri("/").to_request();
        assert_eq!(
            actix_test::call_service(&app, request).await.status(),
            StatusCode::OK,
            "requests within the burst must pass"
        );
    }

    let rejected =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = rejected
        .headers()
        .get("Retry-After")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    assert_eq!(
        retry_after,
        Some(60),
        "the fake clock keeps retry delay deterministic"
    );
}

#[actix_web::test]
async fn burst_of_one_rejects_every_request_after_the_first() {
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&string_config(&quota)))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let first =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(first.status(), StatusCode::OK);

    for _ in 0..2 {
        let rejected =
            actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request())
                .await;
        assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}

#[actix_web::test]
async fn distinct_keys_never_share_quota_state() {
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&string_config(&quota)))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    // One limiter, one default key: exhausting the key must not affect a
    // different extractor instance with its own state store.
    let exhausted =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(exhausted.status(), StatusCode::OK);

    let rejected =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);

    let other_config = string_config(&quota);
    let other_app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&other_config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let other = actix_test::call_service(
        &other_app,
        actix_test::TestRequest::get().uri("/").to_request(),
    )
    .await;
    assert_eq!(other.status(), StatusCode::OK);
}

#[actix_web::test]
async fn quota_refills_after_the_period_elapses() {
    use governor::clock::FakeRelativeClock;

    let clock = FakeRelativeClock::default();
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(1).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let config =
        RateLimiterConfig::with_clock(&memory_limiter(), quota, StringKeyExtractor, clock.clone());
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let first =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(first.status(), StatusCode::OK);

    let rejected =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);

    clock.advance(Duration::from_secs(1));

    let refilled =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(refilled.status(), StatusCode::OK);
}

/// The rejection response is the product's: `ClientAddressKeyExtractor::new` requires the
/// factories, Forge presets only the status (`429 Too Many Requests` with `Retry-After`, or
/// `500 Internal Server Error`), and never writes a body.
#[actix_web::test]
async fn the_rejection_response_factory_receives_the_preset_builder() {
    use governor::clock::FakeRelativeClock;

    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(30).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let config = RateLimiterConfig::with_clock(
        &memory_limiter(),
        quota,
        ClientAddressKeyExtractor::new(
            |_rejection, mut response| {
                // A factory that only finishes the builder: the preset status and Retry-After
                // stay, and the body is the product's (here, empty).
                response.finish()
            },
            |mut response| response.finish(),
        ),
        FakeRelativeClock::default(),
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let exhausted = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "api.example"))
            .peer_addr("127.0.0.1:1".parse().unwrap())
            .to_request(),
    )
    .await;
    assert_eq!(exhausted.status(), StatusCode::OK);

    let rejected = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "api.example"))
            .peer_addr("127.0.0.1:1".parse().unwrap())
            .to_request(),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(rejected.headers().get("Retry-After").unwrap(), "30");
    let body = actix_test::read_body(rejected).await;
    assert!(
        body.is_empty(),
        "Forge fills no rejection body: the factory did not write one"
    );
}

#[actix_web::test]
async fn failed_extraction_does_not_consume_quota() {
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(3600).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let config: RateLimiterConfig<FailOnceExtractor> = RateLimiterConfig::new(
        &memory_limiter(),
        quota,
        FailOnceExtractor {
            failed: std::sync::atomic::AtomicBool::new(false),
        },
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    // First request fails extraction and must leave the full bucket intact.
    let failed =
        actix_test::try_call_service(&app, actix_test::TestRequest::get().uri("/").to_request())
            .await;
    assert!(failed.is_err());

    // Second request passes: the extraction failure consumed nothing.
    let passed =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(passed.status(), StatusCode::OK);

    // Third request is the one that exhausts the bucket.
    let exhausted =
        actix_test::call_service(&app, actix_test::TestRequest::get().uri("/").to_request()).await;
    assert_eq!(exhausted.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[actix_web::test]
async fn key_extraction_errors_are_propagated_untouched() {
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let config: RateLimiterConfig<FailingKeyExtractor> =
        RateLimiterConfig::new(&memory_limiter(), quota, FailingKeyExtractor);
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let response =
        actix_test::try_call_service(&app, actix_test::TestRequest::get().uri("/").to_request())
            .await;
    // The middleware must surface the extractor error untouched; the test
    // harness renders it via the error's own ResponseError impl.
    assert!(response.is_err());
    let response = response.unwrap_err();
    assert_eq!(
        response.as_response_error().status_code(),
        StatusCode::BAD_REQUEST
    );
}

#[actix_web::test]
async fn cloned_configs_consume_the_same_allowance_across_worker_apps() {
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(3600).unwrap(),
            NonZeroU32::new(1).unwrap(),
        )
        .unwrap(),
    );
    let shared = string_config(&quota);
    let worker_one = shared.clone();
    let worker_two = shared.clone();
    let app_one = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&worker_one))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let app_two = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&worker_two))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let first = actix_test::call_service(
        &app_one,
        actix_test::TestRequest::get().uri("/").to_request(),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);

    let second = actix_test::call_service(
        &app_two,
        actix_test::TestRequest::get().uri("/").to_request(),
    )
    .await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[actix_web::test]
async fn custom_rejection_response_preserves_product_envelope() {
    use governor::clock::FakeRelativeClock;

    let extractor = ClientAddressKeyExtractor::new(
        |rejection, mut response| {
            response.json(serde_json::json!({
                "code": "rate_limited",
                "retry_after": rejection.retry_after_seconds(),
            }))
        },
        |mut response| response.finish(),
    );
    let config = RateLimiterConfig::with_clock(
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
        extractor,
        FakeRelativeClock::default(),
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let first = actix_test::TestRequest::get()
        .uri("/")
        .insert_header(("host", "api.example"))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    assert_eq!(
        actix_test::call_service(&app, first).await.status(),
        StatusCode::OK
    );

    let second = actix_test::call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "api.example"))
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .to_request(),
    )
    .await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second.headers().get("Retry-After").unwrap(), "60");
    let body: serde_json::Value = actix_test::read_body_json(second).await;
    assert_eq!(body["code"], "rate_limited");
    assert!(body["retry_after"].as_u64().is_some_and(|value| value > 0));
}

#[actix_web::test]
async fn the_limiter_keys_by_the_client_behind_a_trusted_proxy() {
    // Two clients behind one trusted proxy must get independent buckets.
    let config = RateLimiterConfig::new(
        &memory_limiter(),
        test_tier(
            aster_forge_cache::GcraLimitConfig::new(
                NonZeroU64::new(60).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
        ),
        ClientAddressKeyExtractor::new(
            |_rejection, mut response| response.finish(),
            |mut response| response.finish(),
        ),
    );
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .wrap(ClientAddressMiddleware::new(
                TrustedProxies::parse(&["10.0.0.0/8"]).unwrap(),
            ))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;

    let client_a = actix_test::TestRequest::get()
        .uri("/")
        .insert_header(("host", "api.example"))
        .peer_addr("10.0.0.5:12345".parse().unwrap())
        .insert_header(("X-Forwarded-For", "203.0.113.10"))
        .to_request();
    assert_eq!(
        actix_test::call_service(&app, client_a).await.status(),
        StatusCode::OK
    );

    // Same client IP again: rejected.
    let client_a_again = actix_test::TestRequest::get()
        .uri("/")
        .insert_header(("host", "api.example"))
        .peer_addr("10.0.0.5:12345".parse().unwrap())
        .insert_header(("X-Forwarded-For", "203.0.113.10"))
        .to_request();
    assert_eq!(
        actix_test::call_service(&app, client_a_again)
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // Different client behind the same proxy: independent bucket.
    let client_b = actix_test::TestRequest::get()
        .uri("/")
        .insert_header(("host", "api.example"))
        .peer_addr("10.0.0.5:54321".parse().unwrap())
        .insert_header(("X-Forwarded-For", "198.51.100.2"))
        .to_request();
    assert_eq!(
        actix_test::call_service(&app, client_b).await.status(),
        StatusCode::OK
    );
}

/// A product's static configuration section holding the trusted proxy list.
#[derive(serde::Deserialize)]
struct NetworkTrustConfig {
    trusted_proxies: TrustedProxies,
}

fn build_from_config(
    json: &str,
) -> serde_json::Result<(RateLimiterConfig<ClientAddressKeyExtractor>, TrustedProxies)> {
    let config = serde_json::from_str::<NetworkTrustConfig>(json)?;
    let limit = aster_forge_cache::GcraLimitConfig::new(
        NonZeroU64::new(60).unwrap(),
        NonZeroU32::new(1).unwrap(),
    )
    .unwrap();
    Ok((
        RateLimiterConfig::new(
            &memory_limiter(),
            test_tier(limit),
            ClientAddressKeyExtractor::new(
                |_rejection, mut response| response.finish(),
                |mut response| response.finish(),
            ),
        ),
        config.trusted_proxies,
    ))
}

#[test]
fn an_invalid_trusted_proxy_entry_refuses_startup_before_a_limiter_exists() {
    let Err(error) = build_from_config(r#"{"trusted_proxies": ["10.0.0.0/8", "10.0.0.0/33"]}"#)
    else {
        panic!("an invalid trusted proxy entry must refuse the configuration");
    };
    // The refusal names the position, never the entry (#307 R1).
    let text = error.to_string();
    assert!(
        text.contains("trusted proxy entry 2 is not a CIDR network"),
        "{text}"
    );
    assert!(!text.contains("10.0.0.0/33"), "{text}");
}

#[actix_web::test]
async fn a_valid_trusted_proxy_list_from_config_keys_by_the_forwarded_client() {
    let (config, trusted) =
        build_from_config(r#"{"trusted_proxies": ["10.0.0.0/8", "192.168.1.1"]}"#).unwrap();
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .wrap(ClientAddressMiddleware::new(trusted))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let request = |peer: &str, forwarded: &str| {
        actix_test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "api.example"))
            .peer_addr(peer.parse().unwrap())
            .insert_header(("X-Forwarded-For", forwarded))
            .to_request()
    };

    // Two clients behind the same configured proxy get their own buckets.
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
            actix_test::call_service(&app, request(peer, forwarded))
                .await
                .status(),
            expected,
            "peer={peer}, forwarded={forwarded}"
        );
    }
}

/// The key is the request's client address as the middleware stored it; without one the
/// extraction renders the product's missing-address response, never a fallback to an unresolved
/// address or a bare Forge body.
#[actix_web::test]
async fn the_key_is_the_stored_client_address_and_none_is_the_product_server_error() {
    let extractor = ClientAddressKeyExtractor::new(
        |_rejection, mut response| response.finish(),
        |mut response| {
            response
                .insert_header(("x-product-envelope", "missing-address"))
                .json(serde_json::json!({ "code": "internal_error" }))
        },
    );
    let request = actix_test::TestRequest::default().to_srv_request();
    let client = TrustedProxies::default().client_address("203.0.113.7".parse().unwrap(), []);
    request.extensions_mut().insert(client);
    assert_eq!(
        extractor.extract_key(&request).unwrap(),
        "203.0.113.7".parse::<IpAddr>().unwrap()
    );

    let without = actix_test::TestRequest::default()
        .peer_addr("203.0.113.7:1".parse().unwrap())
        .to_srv_request();
    let error = extractor.extract_key(&without).unwrap_err();
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let response = error.as_response_error().error_response();
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "the factory received a builder preset to 500"
    );
    assert_eq!(
        response
            .headers()
            .get("x-product-envelope")
            .and_then(|value| value.to_str().ok()),
        Some("missing-address")
    );
    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(body["code"], "internal_error");
}

/// A factory that only finishes the builder keeps the preset 500 status, exactly as the
/// rejection factory keeps the preset 429.
#[actix_web::test]
async fn the_missing_address_response_factory_receives_the_preset_builder() {
    let extractor = ClientAddressKeyExtractor::new(
        |_rejection, mut response| response.finish(),
        |mut response| response.finish(),
    );
    let without = actix_test::TestRequest::default()
        .peer_addr("203.0.113.7:1".parse().unwrap())
        .to_request();
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&RateLimiterConfig::new(
                &memory_limiter(),
                test_tier(
                    aster_forge_cache::GcraLimitConfig::new(
                        NonZeroU64::new(60).unwrap(),
                        NonZeroU32::new(1).unwrap(),
                    )
                    .unwrap(),
                ),
                extractor,
            )))
            .route("/", web::get().to(|| async { HttpResponse::Ok().finish() })),
    )
    .await;
    let error = actix_test::try_call_service(&app, without)
        .await
        .expect_err("a missing client address refuses the request");
    assert_eq!(
        error.as_response_error().status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

/// Keys requests by the `x-key` header so tests can rotate keys.
struct HeaderKeyExtractor;

impl RateLimitKeyExtractor for HeaderKeyExtractor {
    type Key = String;

    fn extract_key(&self, req: &ServiceRequest) -> Result<Self::Key, actix_web::Error> {
        Ok(req
            .headers()
            .get("x-key")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string())
    }

    fn exceed_rate_limit_response(
        &self,
        _rejection: RateLimitRejection,
        mut response: HttpResponseBuilder,
    ) -> HttpResponse {
        response.finish()
    }
}

fn header_config(
    seconds_per_request: u64,
    burst: u32,
) -> (
    governor::clock::FakeRelativeClock,
    RateLimiterConfig<HeaderKeyExtractor, governor::clock::FakeRelativeClock>,
) {
    let clock = governor::clock::FakeRelativeClock::default();
    let quota = test_tier(
        aster_forge_cache::GcraLimitConfig::new(
            NonZeroU64::new(seconds_per_request).unwrap(),
            NonZeroU32::new(burst).unwrap(),
        )
        .unwrap(),
    );
    (
        clock.clone(),
        RateLimiterConfig::with_clock(&memory_limiter(), quota, HeaderKeyExtractor, clock),
    )
}

fn keyed_request(key: &str) -> actix_test::TestRequest {
    actix_test::TestRequest::get()
        .uri("/")
        .insert_header(("x-key", key))
}

#[actix_web::test]
async fn requests_sweep_expired_buckets_without_a_product_call() {
    let (clock, config) = header_config(60, 1);
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    for client in 0..100 {
        let response = actix_test::call_service(
            &app,
            keyed_request(&format!("client-{client}")).to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let probe = SweepProbe::new();
    clock.advance(Duration::from_mins(2));
    let response = probe
        .run(actix_test::call_service(
            &app,
            keyed_request("fresh").to_request(),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(probe.sweeps(), 1);
    assert_eq!(
        probe.tracked_keys(),
        0,
        "the 100 expired clients were swept"
    );
}

#[actix_web::test]
async fn request_path_sweeps_exactly_at_the_interval_boundary() {
    let (clock, config) = header_config(30, 1);
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let tick = Duration::from_nanos(1);
    let probe = SweepProbe::new();
    clock.advance(Duration::from_secs(30).saturating_sub(tick));
    probe
        .run(actix_test::call_service(
            &app,
            keyed_request("a").to_request(),
        ))
        .await;
    assert_eq!(probe.sweeps(), 0);
    clock.advance(tick);
    probe
        .run(actix_test::call_service(
            &app,
            keyed_request("b").to_request(),
        ))
        .await;
    assert_eq!(probe.sweeps(), 1);
}

#[actix_web::test]
async fn sweep_keeps_the_remaining_quota_of_live_buckets() {
    let (clock, config) = header_config(60, 2);
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    for expected in [
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let response = actix_test::call_service(&app, keyed_request("busy").to_request()).await;
        assert_eq!(response.status(), expected);
    }
    clock.advance(Duration::from_mins(1));
    let probe = SweepProbe::new();
    probe
        .run(actix_test::call_service(
            &app,
            keyed_request("other").to_request(),
        ))
        .await;
    assert_eq!(probe.sweeps(), 1);
    for expected in [StatusCode::OK, StatusCode::TOO_MANY_REQUESTS] {
        let response = actix_test::call_service(&app, keyed_request("busy").to_request()).await;
        assert_eq!(
            response.status(),
            expected,
            "one replenished cell, not a fresh burst"
        );
    }
}

#[actix_web::test]
async fn rotating_keys_keep_tracked_buckets_bounded() {
    let (clock, config) = header_config(1, 1);
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let per_interval = 200;
    let probe = SweepProbe::new();
    let mut peak = 0;
    for interval in 0..20 {
        for client in 0..per_interval {
            let key = format!("{interval}-{client}");
            let response = probe
                .run(actix_test::call_service(
                    &app,
                    keyed_request(&key).to_request(),
                ))
                .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        if interval > 0 {
            peak = peak.max(probe.tracked_keys());
        }
        clock.advance(Duration::from_secs(1));
    }
    // Each sweep keeps only the previous interval's keys.
    assert_eq!(peak, per_interval);
}

#[actix_web::test]
async fn explicit_retain_recent_on_the_config_still_sweeps_and_keeps_live_keys() {
    let (clock, config) = header_config(60, 1);
    let app = actix_test::init_service(
        App::new()
            .wrap(RateLimit::new(&config))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    actix_test::call_service(&app, keyed_request("old").to_request()).await;
    clock.advance(Duration::from_secs(90));
    actix_test::call_service(&app, keyed_request("live").to_request()).await;
    let probe = SweepProbe::new();
    assert_eq!(probe.retained_keys(|| config.retain_recent()), 2);
    clock.advance(Duration::from_secs(30));
    assert_eq!(probe.retained_keys(|| config.retain_recent()), 1);
    let response = actix_test::call_service(&app, keyed_request("live").to_request()).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[test]
fn concurrent_worker_apps_share_one_sweep_per_interval() {
    let (clock, config) = header_config(10, 1);
    let workers = 4;
    let probe = SweepProbe::new();
    for round in 1..=3_u64 {
        clock.advance(Duration::from_secs(10));
        let barrier = std::sync::Barrier::new(workers);
        std::thread::scope(|scope| {
            for worker in 0..workers {
                let config = config.clone();
                let barrier = &barrier;
                let probe = probe.clone();
                scope.spawn(move || {
                    actix_web::rt::System::new().block_on(probe.clone().run(async move {
                        let app = actix_test::init_service(
                            App::new()
                                .wrap(RateLimit::new(&config))
                                .route("/", web::get().to(HttpResponse::Ok)),
                        )
                        .await;
                        barrier.wait();
                        for request in 0..50 {
                            let key = format!("{round}-{worker}-{request}");
                            actix_test::call_service(&app, keyed_request(&key).to_request()).await;
                        }
                    }));
                });
            }
        });
        assert_eq!(probe.sweeps(), round);
    }
}
