//! Shared Actix rate-limit building blocks.
//!
//! This module keeps product-neutral rate-limit mechanics in Forge while leaving
//! product response envelopes and protocol-specific error bodies in application
//! crates. Each config is one [`RateLimitTier`] on the product's [`GcraLimiter`]:
//! the [`governor`] crate's keyed rate limiter in process on a memory cache, or
//! the cache's GCRA once across the deployment on a shared cache (Redis). It
//! provides:
//!
//! - [`RateLimitKeyExtractor`], the key-extraction and rejection-response
//!   contract used by the middleware;
//! - [`RateLimiterConfig`], a cloneable configuration that shares one quota
//!   state across Actix workers (and, on a shared cache, across instances);
//! - [`RateLimit`], the Actix middleware installed via [`actix_web::dev::Transform`];
//! - a trusted-proxy-aware IP key extractor ([`TrustedProxyIpKeyExtractor`]);
//! - small helpers for building IP configs from non-zero
//!   `(seconds_per_request, burst_size)` pairs;
//! - a keyed string limiter for protocol endpoints that rate-limit by usernames,
//!   emails, or other normalized business keys (see [`NormalizedStringRateLimiter`](crate::rate_limit::NormalizedStringRateLimiter)).

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

use actix_web::body::EitherBody;
use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready};
use actix_web::http::header::ContentType;
use actix_web::{Error, HttpResponse, HttpResponseBuilder};
use aster_forge_cache::GcraLimiter;
use aster_forge_utils::net::TrustedProxies;
use futures::future::{LocalBoxFuture, Ready, err, ok};
use governor::clock::{Clock, DefaultClock};

use crate::rate_limit::{RateLimitKey, RateLimitRejection, RateLimitTier};
use crate::rate_limit::{RateLimitRefusal, TierLimiter};

/// Product-neutral contract for deriving a rate-limit key from a request and
/// rendering the rejection response when a key exceeds its quota.
///
/// Extraction errors abort the request with the returned error untouched, so
/// implementations can map failures to any response they need. Extractors that
/// can always derive a key (e.g. [`TrustedProxyIpKeyExtractor`], which falls
/// back to the peer address or loopback) simply never return `Err`.
pub trait RateLimitKeyExtractor: Send + Sync + 'static {
    /// The bucket key. Distinct keys never share quota state; on a shared cache a key is its
    /// [`RateLimitKey::identity`], hashed before it reaches the cache.
    type Key: RateLimitKey;

    /// Derives the bucket key for a request.
    ///
    /// # Errors
    ///
    /// Returns the extraction error untouched; it aborts the request with the
    /// error's own response rendering.
    fn extract_key(&self, req: &ServiceRequest) -> Result<Self::Key, Error>;

    /// Builds the response returned when the request is refused: the same
    /// [`RateLimitRejection`] the Axum mapper receives, with its rounded-up wait
    /// ([`RateLimitRejection::retry_after_seconds`], at least 1) and its reason (the quota is
    /// spent, or there was no decision: [`RateLimitRejection::reason`]).
    /// The provided builder is already initialized with `429 Too Many Requests` and
    /// `Retry-After`; implementations may override the status.
    fn exceed_rate_limit_response(
        &self,
        rejection: RateLimitRejection,
        response: HttpResponseBuilder,
    ) -> HttpResponse;
}

/// Cloneable rate-limit configuration holding one tier's quota state.
///
/// Clones share the same limiter, so counters survive Actix worker forks; wrap
/// the config in [`RateLimit::new`] per worker app. On a memory cache the
/// in-process buckets are swept automatically on the request path once per
/// [`crate::rate_limit::sweep_interval`], so attacker-controlled keys
/// cannot grow memory without bound and no maintenance task is needed; on a
/// shared cache every instance shares the tier's buckets.
pub struct RateLimiterConfig<K: RateLimitKeyExtractor, C: Clock = DefaultClock> {
    limiter: Arc<TierLimiter<K::Key, C>>,
    extractor: Arc<K>,
}

impl<K: RateLimitKeyExtractor, C: Clock> Clone for RateLimiterConfig<K, C> {
    fn clone(&self) -> Self {
        Self {
            limiter: Arc::clone(&self.limiter),
            extractor: Arc::clone(&self.extractor),
        }
    }
}

impl<K: RateLimitKeyExtractor> RateLimiterConfig<K, DefaultClock> {
    /// Builds the config of `tier` on the product's GCRA `limiter`, in the mode its cache
    /// selects (see [`RateLimitTier`]), with a key extractor.
    #[must_use]
    pub fn new(limiter: &GcraLimiter, tier: RateLimitTier, extractor: K) -> Self {
        Self::with_clock(limiter, tier, extractor, DefaultClock::default())
    }
}

impl<K: RateLimitKeyExtractor, C: Clock> RateLimiterConfig<K, C> {
    /// Builds a config whose in-process mode uses an explicitly supplied clock.
    ///
    /// This supports deterministic tests and products with a deliberate custom clock source.
    #[must_use]
    pub fn with_clock(limiter: &GcraLimiter, tier: RateLimitTier, extractor: K, clock: C) -> Self {
        Self {
            limiter: Arc::new(TierLimiter::new(limiter, tier, clock)),
            extractor: Arc::new(extractor),
        }
    }

    /// Removes expired in-process key buckets immediately (nothing on a shared cache, which
    /// expires its buckets itself).
    ///
    /// Products do not need to call this: request checks already sweep expired
    /// buckets once per [`crate::rate_limit::sweep_interval`]. It
    /// remains for explicit control, such as trimming memory after a known burst
    /// of one-off keys.
    pub fn retain_recent(&self) {
        self.limiter.retain_recent();
    }
}

/// Actix middleware that rate-limits requests by [`RateLimitKeyExtractor`] keys.
///
/// Clone one [`RateLimiterConfig`], then install one [`RateLimit::new`] per
/// worker app; all installed wrappers consume the same quota state. Every
/// request takes exactly one attempt (on a shared cache, one cache round trip).
pub struct RateLimit<K: RateLimitKeyExtractor, C: Clock = DefaultClock> {
    config: RateLimiterConfig<K, C>,
}

impl<K: RateLimitKeyExtractor, C: Clock> RateLimit<K, C> {
    /// Wraps a config clone for installation on one worker app.
    #[must_use]
    pub fn new(config: &RateLimiterConfig<K, C>) -> Self {
        Self {
            config: config.clone(),
        }
    }
}

impl<S, B, K, C> Transform<S, ServiceRequest> for RateLimit<K, C>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
    K: RateLimitKeyExtractor + 'static,
    C: Clock + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = RateLimitService<S, K, C>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(RateLimitService {
            service: std::rc::Rc::new(service),
            config: self.config.clone(),
        })
    }
}

/// Service wrapper installed by [`RateLimit`].
pub struct RateLimitService<S, K: RateLimitKeyExtractor, C: Clock = DefaultClock> {
    service: std::rc::Rc<S>,
    config: RateLimiterConfig<K, C>,
}

impl<S, B, K, C> Service<ServiceRequest> for RateLimitService<S, K, C>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
    K: RateLimitKeyExtractor + 'static,
    C: Clock + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let service = std::rc::Rc::clone(&self.service);
        let extractor = Arc::clone(&self.config.extractor);

        let key = match extractor.extract_key(&req) {
            Ok(key) => key,
            Err(error) => {
                aster_forge_logging::debug!(
                    reason = RateLimitRefusal::KeyUnavailable.as_str(),
                    "rate limit refused the request"
                );
                return Box::pin(err(error));
            }
        };

        let limiter = Arc::clone(&self.config.limiter);
        Box::pin(async move {
            if let Err(rejection) = limiter.check(&key).await {
                let mut response = HttpResponse::TooManyRequests();
                response
                    .insert_header(("Retry-After", rejection.retry_after_seconds().to_string()));
                let response = extractor.exceed_rate_limit_response(rejection, response);
                let (http_req, _) = req.into_parts();
                return Ok(ServiceResponse::new(http_req, response).map_into_right_body());
            }
            service
                .call(req)
                .await
                .map(ServiceResponse::map_into_left_body)
        })
    }
}

type RejectionResponseFactory =
    dyn Fn(RateLimitRejection, HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static;

/// Trusted-proxy-aware IP key extractor.
///
/// The extractor uses the direct peer address by default. When the peer address
/// matches a trusted proxy, `X-Forwarded-For` is walked from right to left, skipping
/// trusted hops and using the first untrusted address as the client key. Malformed
/// hops encountered before that address, missing headers and entirely trusted
/// chains fall back to the direct peer address.
///
/// Deployments without a peer address (e.g. Unix domain sockets) fall back to
/// [`MISSING_PEER_KEY`](crate::client_ip::MISSING_PEER_KEY), as the Axum limiter does, so every
/// client shares one rate-limit bucket and a single
/// burst rejects all of them. Products serving over UDS should disable IP
/// rate limiting or use [`NormalizedStringRateLimiter`](crate::rate_limit::NormalizedStringRateLimiter) business keys instead.
#[derive(Clone)]
pub struct TrustedProxyIpKeyExtractor {
    trusted: TrustedProxies,
    rejection_response: Option<Arc<RejectionResponseFactory>>,
}

impl fmt::Debug for TrustedProxyIpKeyExtractor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TrustedProxyIpKeyExtractor")
            .field("trusted", &self.trusted)
            .field(
                "has_custom_rejection_response",
                &self.rejection_response.is_some(),
            )
            .finish()
    }
}

impl TrustedProxyIpKeyExtractor {
    /// Builds an extractor from the trusted proxy list.
    ///
    /// The list is validated when it is parsed ([`TrustedProxies::parse`] or the configuration's
    /// deserialization), so an invalid entry refuses startup before any extractor exists.
    #[must_use]
    pub fn new(trusted: TrustedProxies) -> Self {
        Self {
            trusted,
            rejection_response: None,
        }
    }

    /// Uses a product-provided response factory when the request exceeds its quota.
    ///
    /// The factory receives the [`RateLimitRejection`] (wait and reason, as the Axum mapper does)
    /// and the response builder initialized with `429 Too Many Requests` and `Retry-After`. Products can use this to preserve
    /// their response envelope and error code without reimplementing trusted-proxy
    /// extraction.
    #[must_use]
    pub fn with_rejection_response<F>(mut self, factory: F) -> Self
    where
        F: Fn(RateLimitRejection, HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static,
    {
        self.rejection_response = Some(Arc::new(factory));
        self
    }

    /// Returns whether the provided IP is trusted as a proxy.
    #[must_use]
    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        self.trusted.contains(ip)
    }

    /// Resolves the client IP for a request and direct peer IP.
    #[must_use]
    pub fn real_ip(&self, req: &ServiceRequest, peer: IpAddr) -> IpAddr {
        crate::client_ip::actix::real_ip_from_headers(req.headers(), peer, &self.trusted)
    }
}

impl RateLimitKeyExtractor for TrustedProxyIpKeyExtractor {
    type Key = IpAddr;

    fn extract_key(&self, req: &ServiceRequest) -> Result<Self::Key, Error> {
        // A missing-peer key is a bucket key, never proof that a proxy sent these headers.
        Ok(
            crate::client_ip::actix::client_ip(req.request(), &self.trusted)
                .unwrap_or(crate::client_ip::MISSING_PEER_KEY),
        )
    }

    fn exceed_rate_limit_response(
        &self,
        rejection: RateLimitRejection,
        mut response: HttpResponseBuilder,
    ) -> HttpResponse {
        if let Some(factory) = &self.rejection_response {
            return factory(rejection, response);
        }
        let retry_after = rejection.retry_after_seconds();
        response
            .content_type(ContentType::plaintext())
            .body(format!("Too many requests, retry in {retry_after}s"))
    }
}

/// Builds the rate-limit config of `tier` on the product's GCRA `limiter`, using the
/// trusted-proxy-aware IP extractor.
///
/// The tier's limit and `trusted` are validated when the configuration loads, and `limiter`
/// passed its startup checks when it was built, so the construction is infallible.
#[must_use]
pub fn build_ip_rate_limit_config(
    limiter: &GcraLimiter,
    tier: RateLimitTier,
    trusted: TrustedProxies,
) -> RateLimiterConfig<TrustedProxyIpKeyExtractor> {
    RateLimiterConfig::new(limiter, tier, TrustedProxyIpKeyExtractor::new(trusted))
}

/// Builds the rate-limit config of `tier` with a product-provided rejection response.
#[must_use]
pub fn build_ip_rate_limit_config_with_rejection_response<F>(
    limiter: &GcraLimiter,
    tier: RateLimitTier,
    trusted: TrustedProxies,
    rejection_response: F,
) -> RateLimiterConfig<TrustedProxyIpKeyExtractor>
where
    F: Fn(RateLimitRejection, HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static,
{
    RateLimiterConfig::new(
        limiter,
        tier,
        TrustedProxyIpKeyExtractor::new(trusted).with_rejection_response(rejection_response),
    )
}

#[cfg(test)]
mod tests;
