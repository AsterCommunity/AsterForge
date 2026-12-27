//! Shared rate-limit tiers against a real Redis (requires Docker): two instances on one Redis
//! enforce one limit, keys reach Redis hashed, and an outage applies each tier's fallback.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use actix_web::{App, HttpResponse, test as actix_test, web};
use aster_forge_cache::{
    CacheBackend, GcraFallback, GcraLimitConfig, GcraLimiter, RedisEvictionPolicy,
};
use aster_forge_logging::Level;
use aster_forge_logging::test_support::CapturedLogs;
use aster_forge_middleware::client_ip::actix::ClientAddressMiddleware;
use aster_forge_middleware::client_ip::axum::{ClientAddressConfig, client_address};
use aster_forge_middleware::rate_limit::axum::{IpRateLimitConfig, ip_rate_limit};
use aster_forge_middleware::rate_limit::{
    RateLimitEvent, RateLimitMetrics, RateLimitMetricsRecorder, RateLimitRejection,
    RateLimitSource, RateLimitTier,
};
use aster_forge_test::{redis::RedisTestContainer, suite::TestContainerSuite};
use aster_forge_utils::net::{Scheme, TrustedProxies};
use aster_forge_utils::reverse_dns::ReverseDns;
use axum::{Router, body::Body, extract::ConnectInfo, middleware, routing::get};
use http::{Request, StatusCode};
use tower::ServiceExt;

/// The Redis cache [`create_cache`](aster_forge_cache::create_cache) builds for `url`: the one
/// constructor (#614).
async fn connect_redis(
    url: &str,
    default_ttl: u64,
) -> Result<std::sync::Arc<dyn aster_forge_cache::CacheBackend>, aster_forge_cache::CacheError> {
    aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            backend: "redis".to_owned(),
            endpoint: url.into(),
            default_ttl,
        },
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
}

fn test_suite() -> &'static TestContainerSuite {
    static SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    SUITE.get_or_init(|| TestContainerSuite::new("asterforge-middleware"))
}

/// The container is reused across runs, so each test's tier id is unique per process and call.
fn unique_tier() -> ReverseDns {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    ReverseDns::parse(&format!(
        "com.astercosm.forge.test.p{}-{}-{}",
        std::process::id(),
        aster_forge_utils::id::new_uuid(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ))
    .unwrap()
}

fn limit(seconds_per_request: u64, burst: u32) -> GcraLimitConfig {
    GcraLimitConfig::new(
        NonZeroU64::new(seconds_per_request).unwrap(),
        NonZeroU32::new(burst).unwrap(),
    )
    .unwrap()
}

/// One instance: its own Redis connection and its own GCRA limiter, as a separate process has.
async fn instance(url: &str) -> GcraLimiter {
    let cache: Arc<dyn CacheBackend> = connect_redis(url, 60)
        .await
        .expect("Redis cache should connect to the test container");
    GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("the test container passes the GCRA startup checks")
}

fn reject(rejection: RateLimitRejection) -> axum::response::Response {
    let mut response = axum::response::IntoResponse::into_response(StatusCode::TOO_MANY_REQUESTS);
    response.headers_mut().insert(
        "retry-after",
        rejection.retry_after_seconds().to_string().parse().unwrap(),
    );
    response
}

fn router(limiter: &GcraLimiter, tier: RateLimitTier) -> Router {
    let config = IpRateLimitConfig::new(
        aster_forge_middleware::rate_limit::RateLimitEnforcement::Enforced,
        limiter,
        tier,
        reject,
    );
    Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn_with_state(config, ip_rate_limit))
        .layer(middleware::from_fn_with_state(
            ClientAddressConfig::new(TrustedProxies::default(), Scheme::Http),
            client_address,
        ))
}

fn from(peer: IpAddr) -> Request<Body> {
    Request::builder()
        .header("host", "api.example")
        .extension(ConnectInfo(SocketAddr::new(peer, 443)))
        .body(Body::empty())
        .unwrap()
}

/// Records where each decision came from.
#[derive(Default)]
struct Sources(Mutex<Vec<RateLimitSource>>);

impl RateLimitMetricsRecorder for Sources {
    fn record(&self, event: RateLimitEvent<'_>) {
        self.0.lock().unwrap().push(event.source());
    }
}

impl Sources {
    fn last(&self) -> Option<RateLimitSource> {
        self.0.lock().unwrap().last().copied()
    }
}

/// Two instances, each with its own connection and limiter, share one Redis: a concurrent burst
/// spread over both admits exactly `burst`, and the tier logs its shared mode at startup.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_instances_on_one_redis_admit_exactly_one_burst() {
    let container = RedisTestContainer::start(test_suite()).await;
    let id = unique_tier();
    let logs = CapturedLogs::new();
    let mut routers = Vec::new();
    for _ in 0..2 {
        let limiter = instance(container.url()).await;
        let tier = RateLimitTier::new(
            id.clone(),
            limit(60, 5),
            GcraFallback::Refuse,
            RateLimitMetrics::disabled(),
        );
        routers.push(logs.capture(|| router(&limiter, tier)));
    }
    let ready: Vec<_> = logs
        .events()
        .into_iter()
        .filter(|event| event.message == "rate limit tier ready")
        .collect();
    assert_eq!(ready.len(), 2);
    for event in &ready {
        assert_eq!(event.level, Level::Info);
        assert_eq!(event.field("backend"), Some("redis"));
        assert_eq!(event.field("scope"), Some("shared"));
        assert_eq!(event.field("rate_limit_tier"), Some(id.as_str()));
    }

    let client = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 77));
    let barrier = Arc::new(tokio::sync::Barrier::new(40));
    let mut jobs = Vec::new();
    for attempt in 0..40 {
        let router = routers[attempt % 2].clone();
        let barrier = Arc::clone(&barrier);
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            router.oneshot(from(client)).await.unwrap().status()
        }));
    }
    let mut admitted = 0;
    for job in jobs {
        match job.await.unwrap() {
            StatusCode::OK => admitted += 1,
            StatusCode::TOO_MANY_REQUESTS => {}
            status => panic!("unexpected status {status}"),
        }
    }
    assert_eq!(admitted, 5);
}

/// The Actix middleware enforces the same deployment-wide limit: what one instance admitted is
/// spent for the other.
#[actix_web::test]
async fn actix_instances_share_one_limit_on_redis() {
    let container = RedisTestContainer::start(test_suite()).await;
    let id = unique_tier();
    let mut apps = Vec::new();
    for _ in 0..2 {
        let limiter = instance(container.url()).await;
        let config = aster_forge_middleware::rate_limit::actix::RateLimiterConfig::new(
            &limiter,
            RateLimitTier::new(
                id.clone(),
                limit(120, 2),
                GcraFallback::Local,
                RateLimitMetrics::disabled(),
            ),
            aster_forge_middleware::rate_limit::actix::ClientAddressKeyExtractor::new(
                |_rejection, mut response| response.finish(),
                |mut response| response.finish(),
            ),
        );
        apps.push(
            actix_test::init_service(
                App::new()
                    .wrap(aster_forge_middleware::rate_limit::actix::RateLimit::new(
                        &config,
                    ))
                    .wrap(ClientAddressMiddleware::new(TrustedProxies::default()))
                    .route("/", web::get().to(HttpResponse::Ok)),
            )
            .await,
        );
    }
    let request = || {
        actix_test::TestRequest::get()
            .uri("/")
            .insert_header(("host", "api.example"))
            .peer_addr("198.51.100.40:1000".parse().unwrap())
            .to_request()
    };
    for app in &apps {
        assert_eq!(
            actix_test::call_service(app, request()).await.status(),
            actix_web::http::StatusCode::OK
        );
    }
    for app in &apps {
        let limited = actix_test::call_service(app, request()).await;
        assert_eq!(
            limited.status(),
            actix_web::http::StatusCode::TOO_MANY_REQUESTS
        );
        let wait: u64 = limited
            .headers()
            .get("retry-after")
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=120).contains(&wait), "{wait}");
    }
}

/// Redis holds the tier id and the SHA-256 of the client's address, never the address.
#[tokio::test]
async fn client_addresses_reach_redis_only_hashed() {
    let container = RedisTestContainer::start(test_suite()).await;
    let id = unique_tier();
    let limiter = instance(container.url()).await;
    let app = router(
        &limiter,
        RateLimitTier::new(
            id.clone(),
            limit(60, 3),
            GcraFallback::Refuse,
            RateLimitMetrics::disabled(),
        ),
    );
    let client = Ipv4Addr::new(192, 0, 2, 201);
    assert_eq!(
        app.oneshot(from(IpAddr::V4(client)))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let raw = redis::Client::open(container.url()).unwrap();
    let mut connection = raw.get_multiplexed_async_connection().await.unwrap();
    let keys: Vec<Vec<u8>> = redis::cmd("KEYS")
        .arg("*")
        .query_async(&mut connection)
        .await
        .unwrap();
    let mut identity = vec![4];
    identity.extend_from_slice(&client.octets());
    let bucket = format!("{id}/{}", aster_forge_crypto::sha256_hex(&identity));
    let ours: Vec<_> = keys
        .iter()
        .filter(|key| {
            key.windows(id.as_str().len())
                .any(|part| part == id.as_str().as_bytes())
        })
        .collect();
    assert_eq!(ours.len(), 1, "one bucket for one client");
    assert!(ours[0].ends_with(bucket.as_bytes()));
    let address = client.to_string();
    assert!(
        keys.iter().all(|key| !key
            .windows(address.len())
            .any(|part| part == address.as_bytes())),
        "no key holds the address in clear text"
    );
}

/// While Redis is down a `Local` tier decides with this instance's bucket (one WARN) and a
/// `Refuse` tier answers 429 with one period as the delay; once Redis is back the shared bucket
/// decides again (one INFO). Uses a suite of its own, since it stops the container.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outage_applies_each_tiers_fallback_and_recovers() {
    static OUTAGE_SUITE: OnceLock<TestContainerSuite> = OnceLock::new();
    let suite =
        OUTAGE_SUITE.get_or_init(|| TestContainerSuite::new("asterforge-middleware-outage"));
    let container = RedisTestContainer::start(suite).await;
    let limiter = instance(container.url()).await;
    let sources = Arc::new(Sources::default());
    let local = router(
        &limiter,
        RateLimitTier::new(
            unique_tier(),
            limit(60, 100),
            GcraFallback::Local,
            RateLimitMetrics::new(sources.clone()),
        ),
    );
    let refuse = router(
        &limiter,
        RateLimitTier::new(
            unique_tier(),
            limit(45, 100),
            GcraFallback::Refuse,
            RateLimitMetrics::disabled(),
        ),
    );
    let client = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9));
    let logs = CapturedLogs::new();
    let status = |router: &Router| {
        let router = router.clone();
        let logs = logs.clone();
        async move {
            logs.capture_future(router.oneshot(from(client)))
                .await
                .unwrap()
        }
    };
    assert_eq!(status(&local).await.status(), StatusCode::OK);
    assert_eq!(sources.last(), Some(RateLimitSource::Shared));
    assert_eq!(status(&refuse).await.status(), StatusCode::OK);

    container.stop().await;
    for _ in 0..3 {
        assert_eq!(status(&local).await.status(), StatusCode::OK);
        assert_eq!(sources.last(), Some(RateLimitSource::LocalFallback));
        let refused = status(&refuse).await;
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers()["retry-after"], "45");
    }
    let warnings = |message: &str| {
        logs.events()
            .into_iter()
            .filter(|event| event.level == Level::Warn && event.message == message)
            .count()
    };
    assert_eq!(
        warnings(
            "shared rate limit store unavailable; the tier decides with this instance's local \
             bucket"
        ),
        1
    );
    assert_eq!(
        warnings("shared rate limit store gave no decision; the tier refuses requests"),
        1
    );

    container.restart().await;
    // The cache probes Redis again once its fallback cooldown has passed.
    let recovered = aster_forge_test::wait::wait_until(
        Duration::from_mins(1),
        Duration::from_millis(250),
        || async {
            status(&local).await;
            sources.last() == Some(RateLimitSource::Shared)
        },
    )
    .await;
    assert!(
        recovered,
        "the shared store decides again after Redis is back"
    );
    assert_eq!(status(&refuse).await.status(), StatusCode::OK);
    let recoveries = logs
        .events()
        .into_iter()
        .filter(|event| {
            event.level == Level::Info
                && event.message == "rate limit tier decides on the shared store again"
        })
        .count();
    assert_eq!(recoveries, 2, "one recovery per tier");
}
