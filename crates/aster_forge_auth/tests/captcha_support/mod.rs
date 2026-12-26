//! Shared fixtures for the captcha kernel tests: a memory cache, a manual clock, a GCRA limiter
//! and deterministic providers.
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aster_forge_auth::captcha::{Captcha, CaptchaPolicy};
use aster_forge_cache::{CacheBackend, GcraFallback, GcraLimiter, RedisEvictionPolicy};
use aster_forge_captcha::{
    CaptchaKind, CaptchaProvider, CaptchaRenderPreset, ImageChallengeProvider, ImageOptions,
    IssuedImage, Result as CaptchaResult, TokenVerifier, Verdict,
};
use aster_forge_utils::net::ClientAddress;
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_utils::time::{ManualClock, TimeSource};
use chrono::{DateTime, TimeDelta, Utc};

pub mod contract;

pub const START: i64 = 1_800_000_123;
pub const ANSWER: &str = "A2B3C";
pub fn test_clock() -> ManualClock {
    ManualClock::new(at(START))
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("in range")
}

pub fn advance(clock: &ManualClock, seconds: i64) {
    clock.advance(TimeDelta::seconds(seconds));
}

pub async fn test_limiter(cache: Arc<dyn CacheBackend>, clock: &ManualClock) -> GcraLimiter {
    GcraLimiter::new(
        cache,
        RedisEvictionPolicy::RequireNoEviction,
        Arc::new(clock.clone()) as Arc<dyn TimeSource>,
    )
    .await
    .expect("the limiter")
}

pub fn test_policy() -> CaptchaPolicy {
    CaptchaPolicy {
        enabled: true,
        login_required: true,
        register_required: true,
        invitation_accept_required: true,
        register_activation_resend_required: true,
        ttl: aster_forge_auth::captcha::CaptchaTtl::secs::<120>(),
        max_attempts: aster_forge_auth::captcha::CaptchaMaxAttempts::new::<3>(),
        image: ImageOptions {
            preset: CaptchaRenderPreset::Balanced,
            length: aster_forge_captcha::CaptchaLength::new::<5>(),
        },
        fallback: GcraFallback::Local,
    }
}

/// A deterministic image provider: always answers [`ANSWER`].
pub struct FixedImage;

#[async_trait::async_trait]
impl ImageChallengeProvider for FixedImage {
    async fn render(&self, _options: &ImageOptions) -> CaptchaResult<IssuedImage> {
        Ok(IssuedImage::new(ANSWER, "data:image/jpeg;base64,AAAA"))
    }
}

/// A token verifier driven by the token text: `ok` accepted, `no` rejected, anything else a
/// provider failure; counts its calls.
pub struct ScriptedVerifier {
    calls: AtomicUsize,
}

impl ScriptedVerifier {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
        })
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl TokenVerifier for ScriptedVerifier {
    fn kind(&self) -> CaptchaKind {
        CaptchaKind::Turnstile
    }

    fn site_key(&self) -> &'static str {
        "site-key"
    }

    async fn verify(&self, token: &str, _source: Option<ClientAddress>) -> CaptchaResult<Verdict> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match token {
            "ok" => Ok(Verdict::Accepted),
            "no" => Ok(Verdict::Rejected),
            _ => Err(aster_forge_captcha::CaptchaProviderError::Render(
                aster_forge_captcha::ImageRenderError::Other,
            )),
        }
    }
}

pub fn fixed_provider() -> CaptchaProvider {
    CaptchaProvider::Image(Arc::new(FixedImage))
}

pub fn token_provider(verifier: Arc<ScriptedVerifier>) -> CaptchaProvider {
    CaptchaProvider::Token(verifier)
}

pub async fn make_kernel_in(
    cache: Arc<dyn CacheBackend>,
    clock: &ManualClock,
    provider: CaptchaProvider,
    policy: CaptchaPolicy,
    namespace: ReverseDns,
) -> Captcha {
    let limiter = test_limiter(Arc::clone(&cache), clock).await;
    Captcha::new(
        cache,
        limiter,
        Arc::new(clock.clone()) as Arc<dyn TimeSource>,
        namespace,
        provider,
        policy,
    )
}
