//! Defaults only: product response headers take precedence; HTTPS termination owns HSTS.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// Default frame policy.
pub const X_FRAME_OPTIONS_VALUE: &str = "SAMEORIGIN";
/// Default Content-Security-Policy: the modern framing equivalent of `X-Frame-Options:
/// SAMEORIGIN`; script/style directives stay product-owned.
pub const CONTENT_SECURITY_POLICY_VALUE: &str = "frame-ancestors 'self'";
/// Default Content-Security-Policy when the product response already sets
/// `X-Frame-Options: DENY` and no CSP: keeps the `DENY` effect under the modern header.
pub const CONTENT_SECURITY_POLICY_DENY_VALUE: &str = "frame-ancestors 'none'";
/// Default referrer policy.
pub const REFERRER_POLICY_VALUE: &str = "strict-origin-when-cross-origin";
/// Default MIME-sniffing policy.
pub const X_CONTENT_TYPE_OPTIONS_VALUE: &str = "nosniff";
