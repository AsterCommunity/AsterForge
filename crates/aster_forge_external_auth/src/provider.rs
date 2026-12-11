//! Providers: their kinds, protocols and options, the driver trait a provider implements, the
//! registry of drivers a product uses, the normalization of provider settings, and the built-in
//! drivers.
//!
//! The built-in drivers are feature-gated submodules, so a backend compiles only the connectors it
//! supports. The default crate features expose generic OIDC (`oidc`) and `OAuth2` (`oauth2`).
//! Dedicated providers (`github`, `google`, `microsoft`, `qq`) reuse those generic
//! implementations but remain opt-in at compile time.

mod driver;
mod kind;
pub mod normalize;
mod registry;

pub use driver::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
    ExternalAuthProviderTestCheck, ExternalAuthProviderTestResult, ProviderEndpoint,
};
pub use kind::{
    EXTERNAL_AUTH_TYPE_STORAGE_LEN, ExternalAuthProtocol, ExternalAuthProviderKind,
    ExternalAuthProviderOptions, MicrosoftExternalAuthProviderOptions, MicrosoftTenantId,
    parse_external_auth_provider_options, serialize_external_auth_provider_options,
};
#[cfg(all(test, any(feature = "oauth2", feature = "oidc")))]
pub(crate) use registry::tests_for_transport_config;
pub use registry::{ExternalAuthProviderRegistry, default_registry};

#[cfg(feature = "github")]
pub mod github;
#[cfg(feature = "google")]
pub mod google;
#[cfg(feature = "microsoft")]
pub mod microsoft;
#[cfg(feature = "oauth2")]
pub mod oauth2;
#[cfg(feature = "oidc")]
pub mod oidc;
#[cfg(feature = "qq")]
pub mod qq;

#[cfg(any(feature = "oauth2", feature = "oidc"))]
mod endpoint;
#[cfg(all(test, any(feature = "oauth2", feature = "oidc")))]
mod test_support;
#[cfg(all(test, feature = "oauth2", feature = "oidc"))]
mod token_reply_tests;

#[cfg(any(feature = "oauth2", feature = "oidc"))]
use crate::{ExternalAuthError, ProviderStep, Result};

/// Logs one provider step at DEBUG and passes its result through (#294): the provider kind, the
/// step, the outcome and, on failure, the structured classification only (the problem, the HTTP
/// status, the `OAuth2` error code and a provider's own code from its driver's fixed set). Never
/// a URL, a token, a code, a claim or the provider's reply text:
/// [`ProviderFailure::raw`](crate::ProviderFailure::raw) and
/// [`ProviderFailure::reply`](crate::ProviderFailure::reply) are never read here.
#[cfg(any(feature = "oauth2", feature = "oidc"))]
pub(crate) fn logged_step<T>(
    provider_kind: ExternalAuthProviderKind,
    step: ProviderStep,
    result: Result<T>,
) -> Result<T> {
    match &result {
        Ok(_) => aster_forge_logging::debug!(
            provider_kind = provider_kind.as_str(),
            step = step.as_str(),
            outcome = "succeeded",
            "external auth provider step finished"
        ),
        Err(ExternalAuthError::Provider(failure)) => {
            let problem = failure.problem();
            aster_forge_logging::debug!(
                provider_kind = provider_kind.as_str(),
                step = failure.step().as_str(),
                outcome = "failed",
                error_kind = problem.as_str(),
                status = problem.status(),
                oauth2_error = problem
                    .oauth2_error_code()
                    .map(crate::OAuth2ErrorCode::as_str),
                provider_code = problem.provider_code(),
                "external auth provider step finished"
            );
        }
        Err(error) => aster_forge_logging::debug!(
            provider_kind = provider_kind.as_str(),
            step = step.as_str(),
            outcome = "failed",
            error_kind = error.kind_str(),
            "external auth provider step finished"
        ),
    }
    result
}
