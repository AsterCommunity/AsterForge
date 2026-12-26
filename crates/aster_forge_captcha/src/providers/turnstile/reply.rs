//! Cloudflare's siteverify reply: the subset read here and how it becomes a verdict.

use crate::Result;
use crate::error::{CaptchaProviderError, CaptchaRefusalReason, Verdict};

/// The subset of Cloudflare's siteverify reply the driver reads. No `Debug`: the reply is the
/// provider's own JSON.
#[derive(serde::Deserialize)]
pub(super) struct SiteVerifyReply {
    pub(super) success: bool,
    #[serde(default, rename = "error-codes")]
    pub(super) error_codes: Vec<String>,
}

/// Turns the reply into a verdict: a token Cloudflare judged invalid is `Rejected`, while a
/// provider-side failure (its own error, a bad or missing secret, a malformed request) is a
/// `CaptchaProviderError`, so the kernel answers `Unavailable` instead of blaming the user.
pub(super) fn classify(reply: &SiteVerifyReply) -> Result<Verdict> {
    if let Some(reason) = reply
        .error_codes
        .iter()
        .find_map(|code| provider_refusal(code))
    {
        return Err(CaptchaProviderError::ProviderRefused { reason });
    }
    Ok(if reply.success {
        Verdict::Accepted
    } else {
        Verdict::Rejected
    })
}

fn provider_refusal(code: &str) -> Option<CaptchaRefusalReason> {
    match code {
        "internal-error" => Some(CaptchaRefusalReason::InternalError),
        "invalid-input-secret" => Some(CaptchaRefusalReason::InvalidSecret),
        "missing-input-secret" => Some(CaptchaRefusalReason::MissingSecret),
        "bad-request" => Some(CaptchaRefusalReason::BadRequest),
        "sitekey-secret-mismatch" => Some(CaptchaRefusalReason::SecretMismatch),
        "missing-input-response" | "invalid-input-response" | "timeout-or-duplicate" => None,
        _ => Some(CaptchaRefusalReason::Unknown),
    }
}
