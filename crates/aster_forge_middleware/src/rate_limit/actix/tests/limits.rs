//! Tests for the multi-tier [`RateLimits`] set and the product responses of its handles.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use crate::client_ip::actix::ClientAddressMiddleware;
use crate::rate_limit::actix::{ClientAddressKeyExtractor, RateLimits};
use crate::rate_limit::fixtures::memory_limiter;
use crate::rate_limit::{RateLimitEnforcement, RateLimitMetrics, RateLimitTier};
use actix_web::{App, HttpResponse, http::StatusCode, test as actix_test, web};
use aster_forge_cache::{GcraFallback, GcraLimitConfig};
use aster_forge_utils::net::TrustedProxies;
use aster_forge_utils::reverse_dns::ReverseDns;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const TIER_A: ReverseDns = ReverseDns::new("com.astercosm.forge.test.limits.a");
const TIER_B: ReverseDns = ReverseDns::new("com.astercosm.forge.test.limits.b");

fn tier(id: ReverseDns, burst: u32) -> RateLimitTier {
    RateLimitTier::new(
        id,
        GcraLimitConfig::new(
            NonZeroU64::new(60).unwrap(),
            NonZeroU32::new(burst).unwrap(),
        )
        .unwrap(),
        GcraFallback::Local,
        RateLimitMetrics::disabled(),
    )
}

fn plain_ip_extractor() -> ClientAddressKeyExtractor {
    ClientAddressKeyExtractor::new(
        |_rejection, mut response| response.finish(),
        |mut response| response.finish(),
    )
}

fn request_from(peer: &str) -> actix_test::TestRequest {
    actix_test::TestRequest::get()
        .uri("/")
        .insert_header(("host", "api.example"))
        .peer_addr(peer.parse().expect("test peer address"))
}

/// A second tier with an id already in the set is refused, named in the error, and does not
/// replace the first tier's quota.
#[actix_web::test]
async fn a_repeated_tier_id_is_refused_and_keeps_the_first_tier() {
    let limiter = memory_limiter();
    let mut limits = RateLimits::new(&limiter);
    let first = limits
        .add(
            tier(TIER_A, 1),
            RateLimitEnforcement::Enforced,
            plain_ip_extractor(),
        )
        .expect("the first tier id is free");
    let Err(error) = limits.add(
        tier(TIER_A, 5),
        RateLimitEnforcement::Enforced,
        plain_ip_extractor(),
    ) else {
        panic!("a repeated tier id must be refused");
    };
    assert_eq!(error.id(), &TIER_A);
    assert_eq!(
        error.to_string(),
        "rate-limit tier com.astercosm.forge.test.limits.a is declared twice"
    );

    let app = actix_test::init_service(
        App::new()
            .wrap(first.middleware())
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let request = || request_from("198.51.100.50:12345").to_request();
    assert_eq!(
        actix_test::call_service(&app, request()).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        actix_test::call_service(&app, request()).await.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the refused second tier did not replace the first tier's burst of one"
    );
}

/// Tiers added to one set keep separate buckets, and a cloned handle shares its tier's quota
/// across worker apps.
#[actix_web::test]
async fn set_handles_have_their_own_buckets_and_clones_share_quota() {
    let limiter = memory_limiter();
    let mut limits = RateLimits::new(&limiter);
    let a = limits
        .add(
            tier(TIER_A, 1),
            RateLimitEnforcement::Enforced,
            plain_ip_extractor(),
        )
        .expect("the first tier id is free");
    let b = limits
        .add(
            tier(TIER_B, 1),
            RateLimitEnforcement::Enforced,
            plain_ip_extractor(),
        )
        .expect("the second tier id is free");
    let a_clone = a.clone();
    let app = actix_test::init_service(
        App::new()
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .service(
                web::resource("/a")
                    .wrap(a.middleware())
                    .route(web::get().to(HttpResponse::Ok)),
            )
            .service(
                web::resource("/b")
                    .wrap(b.middleware())
                    .route(web::get().to(HttpResponse::Ok)),
            ),
    )
    .await;
    let to_a = || request_from("198.51.100.51:12345").uri("/a").to_request();
    let to_b = || request_from("198.51.100.51:12345").uri("/b").to_request();
    assert_eq!(
        actix_test::call_service(&app, to_a()).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        actix_test::call_service(&app, to_a()).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        actix_test::call_service(&app, to_b()).await.status(),
        StatusCode::OK,
        "tier b has its own bucket for the same client"
    );

    let clone_app = actix_test::init_service(
        App::new()
            .wrap(a_clone.middleware())
            .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    assert_eq!(
        actix_test::call_service(&clone_app, request_from("198.51.100.51:12345").to_request())
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS,
        "a cloned handle consumes the same quota"
    );
}

/// A disabled tier passes every request through without running the extractor, so a missing
/// client address never reaches its response factory.
#[actix_web::test]
async fn a_disabled_tier_never_extracts_a_key() {
    let called = Arc::new(AtomicBool::new(false));
    let record = Arc::clone(&called);
    let extractor = ClientAddressKeyExtractor::new(
        |_rejection, mut response| response.finish(),
        move |mut response| {
            record.store(true, Ordering::SeqCst);
            response.finish()
        },
    );
    let limiter = memory_limiter();
    let mut limits = RateLimits::new(&limiter);
    let disabled = limits
        .add(tier(TIER_A, 1), RateLimitEnforcement::Disabled, extractor)
        .expect("the first tier id is free");
    let app = actix_test::init_service(
        App::new()
            .wrap(disabled.middleware())
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    for _ in 0..3 {
        let response = actix_test::try_call_service(
            &app,
            actix_test::TestRequest::get().uri("/").to_request(),
        )
        .await;
        assert!(
            response.is_ok(),
            "a disabled tier must pass the request without extracting a key"
        );
        assert_eq!(response.unwrap().status(), StatusCode::OK);
    }
    assert!(
        !called.load(Ordering::SeqCst),
        "a disabled tier must not extract a key"
    );
}

/// An enabled tier without the client-address middleware short-circuits with the product's
/// missing-address response, not a Forge body.
#[actix_web::test]
async fn an_enabled_tier_without_a_client_address_renders_the_product_response() {
    let extractor = ClientAddressKeyExtractor::new(
        |_rejection, mut response| response.finish(),
        |mut response| {
            response.json(serde_json::json!({
                "code": "internal_error",
                "source": "product",
            }))
        },
    );
    let limiter = memory_limiter();
    let mut limits = RateLimits::new(&limiter);
    let enabled = limits
        .add(tier(TIER_A, 1), RateLimitEnforcement::Enforced, extractor)
        .expect("the first tier id is free");
    let app = actix_test::init_service(
        App::new()
            .wrap(enabled.middleware())
            .route("/", web::get().to(HttpResponse::Ok)),
    )
    .await;
    let error = actix_test::try_call_service(
        &app,
        actix_test::TestRequest::get()
            .uri("/")
            .peer_addr("198.51.100.52:12345".parse().unwrap())
            .to_request(),
    )
    .await
    .expect_err("a missing client address refuses the request");
    let response = error.as_response_error().error_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = actix_web::body::to_bytes(response.into_body())
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(body["code"], "internal_error");
    assert_eq!(body["source"], "product");
}
