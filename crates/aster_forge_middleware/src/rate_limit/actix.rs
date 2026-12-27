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
//! - [`RateLimits`] and [`RateLimitTierHandle`], a product's set of distinct tier ids built on
//!   its one [`GcraLimiter`];
//! - an IP key extractor keyed by the request's client address ([`ClientAddressKeyExtractor`]);
//! - [`build_ip_rate_limit_config`], the IP config builder;
//! - a keyed string limiter for protocol endpoints that rate-limit by usernames,
//!   emails, or other normalized business keys (see [`NormalizedStringRateLimiter`](crate::rate_limit::NormalizedStringRateLimiter)).

use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

use actix_web::body::EitherBody;
use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready};
use actix_web::error::InternalError;
use actix_web::middleware::Condition;
use actix_web::{Error, HttpMessage, HttpResponse, HttpResponseBuilder};
use aster_forge_cache::GcraLimiter;
use aster_forge_utils::net::ClientAddress;
use aster_forge_utils::reverse_dns::ReverseDns;
use futures::future::{LocalBoxFuture, Ready, err, ok};
use governor::clock::{Clock, DefaultClock};

use crate::rate_limit::{RateLimitEnforcement, RateLimitKey, RateLimitRejection, RateLimitTier};
use crate::rate_limit::{RateLimitRefusal, TierLimiter};

/// Product-neutral contract for deriving a rate-limit key from a request and
/// rendering the rejection response when a key exceeds its quota.
///
/// Extraction errors abort the request with the returned error untouched, so
/// implementations can map failures to any response they need; [`ClientAddressKeyExtractor`]
/// renders the product's missing-address response when the client-address middleware is not
/// installed.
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
    /// `Retry-After`; implementations may override the status. Forge fills no body: the
    /// implementation writes it, so the product's language and error envelope decide the text
    /// (the same contract as the Axum rejection closure).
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
type MissingAddressResponseFactory =
    dyn Fn(HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static;

/// IP key extractor: the request's [`ClientAddress`], which the client-address middleware
/// ([`crate::client_ip::actix::ClientAddressMiddleware`]) resolved from the trusted proxies.
/// Install that middleware outside the limiter; without it every request is refused, never keyed
/// by an unresolved address, with the product's missing-address response (an internal error, not
/// a rate-limit rejection).
///
/// Both responses are the product's, required at construction
/// ([`ClientAddressKeyExtractor::new`]), the same contract as the Axum
/// `IpRateLimitConfig` rejection closure: Forge presets the status (`429 Too Many Requests` with
/// `Retry-After`, or `500 Internal Server Error`), the product writes the body.
#[derive(Clone)]
pub struct ClientAddressKeyExtractor {
    rejection_response: Arc<RejectionResponseFactory>,
    missing_address_response: Arc<MissingAddressResponseFactory>,
}

impl fmt::Debug for ClientAddressKeyExtractor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientAddressKeyExtractor")
            .finish_non_exhaustive()
    }
}

impl ClientAddressKeyExtractor {
    /// Builds the extractor with the product's response factories for exhausted quotas and for a
    /// request without a [`ClientAddress`].
    ///
    /// `rejection_response` receives the [`RateLimitRejection`] (wait and reason, as the Axum
    /// mapper does) and the response builder initialized with `429 Too Many Requests` and
    /// `Retry-After`. `missing_address_response` receives the builder initialized with `500
    /// Internal Server Error`; it renders the wiring failure (no client-address middleware)
    /// because its status and body are part of the product's envelope. Forge fills no body: the
    /// product owns the status, body, content type and error envelope without reimplementing
    /// trusted-proxy extraction.
    #[must_use]
    pub fn new<F, M>(rejection_response: F, missing_address_response: M) -> Self
    where
        F: Fn(RateLimitRejection, HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static,
        M: Fn(HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static,
    {
        Self {
            rejection_response: Arc::new(rejection_response),
            missing_address_response: Arc::new(missing_address_response),
        }
    }
}

impl RateLimitKeyExtractor for ClientAddressKeyExtractor {
    type Key = IpAddr;

    fn extract_key(&self, req: &ServiceRequest) -> Result<Self::Key, Error> {
        req.extensions()
            .get::<ClientAddress>()
            .map(|client| client.ip())
            .ok_or_else(|| {
                aster_forge_logging::error!(
                    "the IP rate limit has no client address: install ClientAddressMiddleware \
                     outside it"
                );
                InternalError::from_response(
                    "missing client address",
                    (self.missing_address_response)(HttpResponse::InternalServerError()),
                )
                .into()
            })
    }

    fn exceed_rate_limit_response(
        &self,
        rejection: RateLimitRejection,
        response: HttpResponseBuilder,
    ) -> HttpResponse {
        (self.rejection_response)(rejection, response)
    }
}

/// Builds the IP rate-limit config of `tier` on the product's GCRA `limiter`, keyed by the
/// request's [`ClientAddress`], with the product's rejection and missing-address responses (its
/// envelope and error code).
///
/// The tier's limit is validated when the configuration loads, and `limiter` passed its startup
/// checks when it was built, so the construction is infallible.
#[must_use]
pub fn build_ip_rate_limit_config<F, M>(
    limiter: &GcraLimiter,
    tier: RateLimitTier,
    rejection_response: F,
    missing_address_response: M,
) -> RateLimiterConfig<ClientAddressKeyExtractor>
where
    F: Fn(RateLimitRejection, HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static,
    M: Fn(HttpResponseBuilder) -> HttpResponse + Send + Sync + 'static,
{
    RateLimiterConfig::new(
        limiter,
        tier,
        ClientAddressKeyExtractor::new(rejection_response, missing_address_response),
    )
}

/// A repeated tier id in one [`RateLimits`] set.
///
/// Two tiers with the same id share their buckets on a shared cache, so a set refuses the second
/// one. Map it to a product configuration error at startup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("rate-limit tier {id} is declared twice")]
pub struct DuplicateRateLimitTier {
    id: ReverseDns,
}

impl DuplicateRateLimitTier {
    /// The tier id that was already in the set.
    #[must_use]
    pub const fn id(&self) -> &ReverseDns {
        &self.id
    }
}

/// A product's rate-limit tiers built on its one [`GcraLimiter`].
///
/// Each tier is one [`RateLimitTier`]: its reverse-DNS id, limit, outage fallback and metrics.
/// [`Self::add`] refuses an id already in the set, because two tiers with one id share their
/// buckets on a shared cache; it returns a [`RateLimitTierHandle`] to install on routes. The
/// product keeps its own named fields (or accessors) for the handles; the per-tier fallback, id
/// and enable switch stay the product's.
pub struct RateLimits {
    limiter: GcraLimiter,
    ids: HashSet<ReverseDns>,
}

impl RateLimits {
    /// Creates an empty set on `limiter`. Every tier added shares its cache scope.
    #[must_use]
    pub fn new(limiter: &GcraLimiter) -> Self {
        Self {
            limiter: limiter.clone(),
            ids: HashSet::new(),
        }
    }

    /// Adds `tier` to the set and returns its installable handle.
    ///
    /// # Errors
    ///
    /// Returns [`DuplicateRateLimitTier`] when a tier with `tier`'s id is already in the set; the
    /// set is unchanged.
    pub fn add<K: RateLimitKeyExtractor>(
        &mut self,
        tier: RateLimitTier,
        enforcement: RateLimitEnforcement,
        extractor: K,
    ) -> Result<RateLimitTierHandle<K>, DuplicateRateLimitTier> {
        let id = tier.id().clone();
        if !self.ids.insert(id.clone()) {
            return Err(DuplicateRateLimitTier { id });
        }
        Ok(RateLimitTierHandle {
            enforcement,
            config: RateLimiterConfig::new(&self.limiter, tier, extractor),
        })
    }
}

/// One tier added to a [`RateLimits`] set.
///
/// Clones share the tier's quota state; call [`Self::middleware`] for every scope or worker app
/// that installs the tier. A [`RateLimitEnforcement::Disabled`] tier installs a middleware that
/// passes every request through without extracting a key.
pub struct RateLimitTierHandle<K: RateLimitKeyExtractor> {
    enforcement: RateLimitEnforcement,
    config: RateLimiterConfig<K>,
}

impl<K: RateLimitKeyExtractor> Clone for RateLimitTierHandle<K> {
    fn clone(&self) -> Self {
        Self {
            enforcement: self.enforcement,
            config: self.config.clone(),
        }
    }
}

impl<K: RateLimitKeyExtractor> RateLimitTierHandle<K> {
    /// The Actix middleware installing this tier on a route scope or worker app.
    #[must_use]
    pub fn middleware(&self) -> Condition<RateLimit<K>> {
        Condition::new(
            self.enforcement == RateLimitEnforcement::Enforced,
            RateLimit::new(&self.config),
        )
    }
}

#[cfg(test)]
mod tests;
