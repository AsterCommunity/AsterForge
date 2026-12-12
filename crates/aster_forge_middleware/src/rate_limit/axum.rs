//! Axum rate limits with explicit peer/key and rejection-response boundaries.
//!
//! Each limiter is one [`RateLimitTier`] on the product's [`GcraLimiter`], in the mode the
//! cache selects: in process on a memory cache, where both limiters sweep their own expired
//! buckets on the request path once per [`crate::rate_limit::sweep_interval`] (products
//! do not schedule cleanup), or once across the deployment on a shared cache (Redis).
use crate::rate_limit::{
    NormalizedStringRateLimiter, RateLimitEnforcement, RateLimitRejection, RateLimitTier,
};
use crate::rate_limit::{RateLimitRefusal, TierLimiter};
use aster_forge_cache::GcraLimiter;
use aster_forge_utils::net::ClientAddress;
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use governor::clock::{Clock, DefaultClock};
use std::{net::IpAddr, sync::Arc};

type RejectionMapper = dyn Fn(RateLimitRejection) -> Response + Send + Sync;
type KeyResolver = dyn Fn(&Request) -> Result<String, Response> + Send + Sync;

/// State for `from_fn_with_state(config, ip_rate_limit)`. Clones share the same quota buckets.
pub struct IpRateLimitConfig<C: Clock = DefaultClock> {
    enforcement: RateLimitEnforcement,
    limiter: Arc<TierLimiter<IpAddr, C>>,
    rejection: Arc<RejectionMapper>,
}

impl<C: Clock> Clone for IpRateLimitConfig<C> {
    fn clone(&self) -> Self {
        Self {
            enforcement: self.enforcement,
            limiter: Arc::clone(&self.limiter),
            rejection: Arc::clone(&self.rejection),
        }
    }
}

impl IpRateLimitConfig<DefaultClock> {
    /// Builds the IP limiter of `tier` on the product's GCRA `limiter`, in the mode its cache
    /// selects (see [`RateLimitTier`]); the product supplies its 429 envelope and Retry-After
    /// policy. It keys by the request's [`ClientAddress`]: install
    /// [`client_address`](crate::client_ip::axum::client_address) outside it.
    pub fn new<F>(
        enforcement: RateLimitEnforcement,
        limiter: &GcraLimiter,
        tier: RateLimitTier,
        rejection: F,
    ) -> Self
    where
        F: Fn(RateLimitRejection) -> Response + Send + Sync + 'static,
    {
        Self::with_clock(
            enforcement,
            limiter,
            tier,
            rejection,
            DefaultClock::default(),
        )
    }
}

impl<C: Clock> IpRateLimitConfig<C> {
    /// Builds the IP limiter with the in-process mode on an explicitly supplied clock, for
    /// deterministic tests or products with a deliberate custom clock source.
    pub fn with_clock<F>(
        enforcement: RateLimitEnforcement,
        limiter: &GcraLimiter,
        tier: RateLimitTier,
        rejection: F,
        clock: C,
    ) -> Self
    where
        F: Fn(RateLimitRejection) -> Response + Send + Sync + 'static,
    {
        Self {
            enforcement,
            limiter: Arc::new(TierLimiter::new(limiter, tier, clock)),
            rejection: Arc::new(rejection),
        }
    }
    /// Removes expired in-process buckets immediately (nothing on a shared cache).
    ///
    /// Products do not need to call this: requests already sweep expired
    /// buckets once per [`crate::rate_limit::sweep_interval`].
    pub fn retain_recent(&self) {
        self.limiter.retain_recent();
    }
}

/// Applies IP limits keyed by the request's [`ClientAddress`]. Requests without a connection
/// peer (UDS) resolve to `127.0.0.1` and share one bucket: products disable IP limits or use keyed
/// limits on UDS deployments. Without the client-address middleware the request is refused with a
/// 500, never keyed by an unresolved address.
pub async fn ip_rate_limit<C: Clock + Send + Sync>(
    State(config): State<IpRateLimitConfig<C>>,
    request: Request,
    next: Next,
) -> Response {
    if config.enforcement == RateLimitEnforcement::Enforced {
        let Some(client) = request.extensions().get::<ClientAddress>().copied() else {
            aster_forge_logging::error!(
                "the IP rate limit has no client address: install client_address outside it"
            );
            return http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        if let Err(rejection) = config.limiter.check(&client.ip()).await {
            return (config.rejection)(rejection);
        }
    }
    next.run(request).await
}

/// State for keyed limits. Product code extracts the key; Forge trims and lowercases it.
pub struct KeyedRateLimitConfig<C: Clock = DefaultClock> {
    limiter: NormalizedStringRateLimiter<C>,
    key: Arc<KeyResolver>,
    rejection: Arc<RejectionMapper>,
}

impl<C: Clock> Clone for KeyedRateLimitConfig<C> {
    fn clone(&self) -> Self {
        Self {
            limiter: self.limiter.clone(),
            key: Arc::clone(&self.key),
            rejection: Arc::clone(&self.rejection),
        }
    }
}

impl<C: Clock> KeyedRateLimitConfig<C> {
    /// Supplies a shared limiter, product key extraction, and product rejection response.
    pub fn new<K, F>(limiter: NormalizedStringRateLimiter<C>, key: K, rejection: F) -> Self
    where
        K: Fn(&Request) -> Result<String, Response> + Send + Sync + 'static,
        F: Fn(RateLimitRejection) -> Response + Send + Sync + 'static,
    {
        Self {
            limiter,
            key: Arc::new(key),
            rejection: Arc::new(rejection),
        }
    }
}
/// Applies a normalized string quota, preserving product key-extraction errors.
pub async fn keyed_rate_limit<C: Clock + Send + Sync>(
    State(config): State<KeyedRateLimitConfig<C>>,
    request: Request,
    next: Next,
) -> Response {
    if config.limiter.enabled() {
        let key = match (config.key)(&request) {
            Ok(key) => key,
            Err(response) => {
                aster_forge_logging::debug!(
                    reason = RateLimitRefusal::KeyUnavailable.as_str(),
                    "rate limit refused the request"
                );
                return response;
            }
        };
        if let Some(rejection) = config.limiter.check(&key).await {
            return (config.rejection)(rejection);
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests;
