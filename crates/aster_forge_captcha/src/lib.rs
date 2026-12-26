//! Feature-gated captcha provider drivers for Aster services.
//!
//! This crate holds the protocol and driving only: the two provider shapes a captcha kernel
//! drives, the renderer and verifier that implement them, their options and configuration, and
//! the errors they return. It owns no cache, no clock, no tables and no policy: the challenge
//! kernel (issuing, state, answer comparison, attempt budgets, public policy, preview) lives in
//! `aster_forge_auth`'s `captcha` feature, over these drivers.
//!
//! - [`CaptchaProvider`] is the shape the kernel drives: [`ImageChallengeProvider`] (a
//!   server-rendered challenge; built-in driver behind feature `image`) or [`TokenVerifier`]
//!   (a client-side widget token; built-in driver behind feature `turnstile`).
//! - [`CaptchaPresentation`] is what the browser renders for a kind: an image fetched from the
//!   product's endpoint, or a widget with its public site key.
//! - [`ImageOptions`] and its bounded settings ([`CaptchaRenderPreset`], [`CaptchaLength`]) are
//!   the image driver's knobs; `TurnstileConfig` (feature `turnstile`) is the Turnstile driver's.
//!
//! Feature-gated driver modules: `image` (`image::ImageProvider`) and `turnstile`
//! (`turnstile::TurnstileProvider`). The crate names no TLS backend: a product selects one on
//! `aster_forge_http`.
#![deny(missing_docs)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

mod error;
mod kind;
mod options;
mod provider;

#[cfg(feature = "image")]
pub mod image;
#[cfg(feature = "turnstile")]
pub mod turnstile;

pub use error::{
    CaptchaFieldProblem, CaptchaPresentation, CaptchaProviderError, ImageRenderError, IssuedImage,
    Result, Verdict,
};
#[cfg(feature = "turnstile")]
pub use error::{CaptchaRefusalReason, CaptchaTransportError};
pub use kind::CaptchaKind;
pub use options::{
    CaptchaLength, CaptchaLengthBounds, CaptchaRenderParams, CaptchaRenderPreset, ImageOptions,
};
pub use provider::{CaptchaProvider, ImageChallengeProvider, TokenVerifier};

#[cfg(all(test, feature = "image"))]
mod tests;
