//! CAPTCHA challenges (feature `captcha`) over `aster_forge_captcha`'s provider drivers: the
//! policy, challenge issuing, the server challenge's cached state and GCRA attempt budget, the
//! provider abstraction for client-side widget tokens, the public policy and the admin preview.
//!
//! - [`Captcha`] is the kernel: build one at startup with the product's cache, its one
//!   [`GcraLimiter`](aster_forge_cache::GcraLimiter) and time source, a reverse-DNS namespace for
//!   its cache keys, a `aster_forge_captcha::CaptchaProvider` and a [`CaptchaPolicy`]. A configuration reload calls
//!   [`Captcha::set_policy`], like `AccountFlows::set_policy`: the next request uses the new
//!   policy, while a challenge already issued keeps the budget period it was issued with.
//! - [`Captcha::challenge`] issues a challenge (an image, or the widget descriptor for a token
//!   provider). [`Captcha::verify_if_required`] enforces the requirement at the product's route
//!   entry; a flow that does not require CAPTCHA is let through without reading the cache.
//! - The server challenge stores only the normalized answer's `TokenHash` (SHA-256) in the cache
//!   under `{namespace}:challenge:{id}`; its attempt budget is one GCRA bucket under
//!   `{namespace}:attempts:{id}`. Every answer (correct or wrong) takes one attempt before the
//!   comparison; a correct answer consumes the record atomically (`take`): of two racing correct
//!   answers exactly one is accepted and the other sees it expired. A spent budget never deletes
//!   the record (a racing request that got a slot may still consume it); the record expires by
//!   its TTL.
//! - The challenge lifecycle is the pure function [`lifecycle::next`]; the executor applies what
//!   it decides. The transition table in the crate's documentation page is generated from it.
//! - [`CaptchaError`] classifies every refusal: [`CaptchaError::Required`],
//!   [`CaptchaError::Invalid`], [`CaptchaError::Expired`] and [`CaptchaError::Unavailable`] (a
//!   provider failure; never a silent pass). Products map the variants into their own error
//!   type.
//!
//! The kernel keeps no table and needs no migration. It is additive: enabling it changes no
//! `AccountHooks` method or `FlowMail` variant.

mod kernel;
pub mod lifecycle;
mod policy;

pub use policy::{CaptchaPolicy, CaptchaRequirement};

pub use crate::shared::setting::{
    CaptchaMaxAttempts, CaptchaMaxAttemptsBounds, CaptchaTtl, CaptchaTtlBounds,
};
pub use kernel::{
    Captcha, CaptchaChallenge, CaptchaError, CaptchaPreview, CaptchaProof, MAX_CAPTCHA_TOKEN_BYTES,
    PublicCaptchaPolicy,
};
