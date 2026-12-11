//! Axum rate limits with explicit peer/key and rejection-response boundaries.
//!
//! Each limiter is one [`RateLimitTier`] on the product's [`GcraLimiter`], in the mode the
//! cache selects: in process on a memory cache, where both limiters sweep their own expired
//! buckets on the request path once per [`crate::rate_limit::sweep_interval`] (products
//! do not schedule cleanup), or once across the deployment on a shared cache (Redis).
use crate::rate_limit::{NormalizedStringRateLimiter, RateLimitRejection, RateLimitTier};
use crate::rate_limit::{RateLimitRefusal, TierLimiter};
use aster_forge_cache::GcraLimiter;
use aster_forge_utils::net::TrustedProxies;
use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use governor::clock::{Clock, DefaultClock};
use std::{net::IpAddr, sync::Arc};

type PeerResolver = dyn Fn(&Request) -> Option<IpAddr> + Send + Sync;
type RejectionMapper = dyn Fn(RateLimitRejection) -> Response + Send + Sync;
type KeyResolver = dyn Fn(&Request) -> Result<String, Response> + Send + Sync;

/// State for `from_fn_with_state(config, ip_rate_limit)`. Clones share the same quota buckets.
pub struct IpRateLimitConfig<C: Clock = DefaultClock> {
    enabled: bool,
    trusted: TrustedProxies,
    limiter: Arc<TierLimiter<IpAddr, C>>,
    peer: Arc<PeerResolver>,
    rejection: Arc<RejectionMapper>,
}

impl<C: Clock> Clone for IpRateLimitConfig<C> {
    fn clone(&self) -> Self {
        Self {
            enabled: self.enabled,
            trusted: self.trusted.clone(),
            limiter: Arc::clone(&self.limiter),
            peer: Arc::clone(&self.peer),
            rejection: Arc::clone(&self.rejection),
        }
    }
}

impl IpRateLimitConfig<DefaultClock> {
    /// Builds the IP limiter of `tier` on the product's GCRA `limiter`, in the mode its cache
    /// selects (see [`RateLimitTier`]); the product supplies its 429 envelope and Retry-After
    /// policy.
    ///
    /// `trusted` is validated when it is parsed ([`TrustedProxies::parse`] or the configuration's
    /// deserialization), so an invalid entry refuses startup before any limiter exists.
    pub fn new<F>(
        enabled: bool,
        limiter: &GcraLimiter,
        tier: RateLimitTier,
        trusted: TrustedProxies,
        rejection: F,
    ) -> Self
    where
        F: Fn(RateLimitRejection) -> Response + Send + Sync + 'static,
    {
        Self::with_clock(
            enabled,
            limiter,
            tier,
            trusted,
            rejection,
            DefaultClock::default(),
        )
    }
}

impl<C: Clock> IpRateLimitConfig<C> {
    /// Builds the IP limiter with the in-process mode on an explicitly supplied clock, for
    /// deterministic tests or products with a deliberate custom clock source.
    pub fn with_clock<F>(
        enabled: bool,
        limiter: &GcraLimiter,
        tier: RateLimitTier,
        trusted: TrustedProxies,
        rejection: F,
        clock: C,
    ) -> Self
    where
        F: Fn(RateLimitRejection) -> Response + Send + Sync + 'static,
    {
        Self {
            enabled,
            trusted,
            limiter: Arc::new(TierLimiter::new(limiter, tier, clock)),
            peer: Arc::new(crate::client_ip::axum::direct_peer),
            rejection: Arc::new(rejection),
        }
    }
    /// Overrides direct-peer extraction for an alternate trusted transport extension.
    /// This resolver must never infer a peer from unverified request headers.
    ///
    /// Axum only: Axum reads the peer from a `ConnectInfo` extension the server may or may not
    /// install, while Actix always reads it from the connection (`HttpRequest::peer_addr`), so the
    /// Actix extractor has no counterpart.
    #[must_use]
    pub fn peer_resolver<P>(mut self, peer: P) -> Self
    where
        P: Fn(&Request) -> Option<IpAddr> + Send + Sync + 'static,
    {
        self.peer = Arc::new(peer);
        self
    }
    /// Removes expired in-process buckets immediately (nothing on a shared cache).
    ///
    /// Products do not need to call this: requests already sweep expired
    /// buckets once per [`crate::rate_limit::sweep_interval`].
    pub fn retain_recent(&self) {
        self.limiter.retain_recent();
    }
}

/// Applies trusted-proxy IP limits. Missing peers/UDS share a localhost bucket and ignore headers.
/// Products should disable IP limits or use keyed limits on UDS deployments.
#[expect(
    clippy::future_not_send,
    reason = "generic over the clock `C`: the future is `Send` exactly when `C` is `Send + Sync`, \
              as every real clock is"
)]
pub async fn ip_rate_limit<C: Clock>(
    State(config): State<IpRateLimitConfig<C>>,
    request: Request,
    next: Next,
) -> Response {
    if config.enabled {
        // A missing-peer key is a bucket key, never proof that a proxy sent these headers.
        let key = crate::client_ip::client_ip(
            (config.peer)(&request),
            request
                .headers()
                .get_all("x-forwarded-for")
                .iter()
                .map(|value| value.to_str().ok()),
            &config.trusted,
        )
        .unwrap_or(crate::client_ip::MISSING_PEER_KEY);
        if let Err(rejection) = config.limiter.check(&key).await {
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
#[expect(
    clippy::future_not_send,
    reason = "generic over the clock `C`: the future is `Send` exactly when `C` is `Send + Sync`, \
              as every real clock is"
)]
pub async fn keyed_rate_limit<C: Clock>(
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
