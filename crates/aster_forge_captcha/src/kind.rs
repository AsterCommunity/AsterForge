//! The captcha kinds the built-in drivers implement.

use aster_forge_macros::str_enum;

str_enum! {
    /// A captcha provider kind.
    pub enum CaptchaKind {
        /// Server-rendered image challenge (`captcha-rs`).
        Image => "image",
        /// Cloudflare Turnstile widget token.
        Turnstile => "turnstile",
    }
}
