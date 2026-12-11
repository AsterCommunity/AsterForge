//! Errors of the shared external authentication drivers (#307).

use std::fmt;

use crate::provider::{ExternalAuthProtocol, ExternalAuthProviderKind, ProviderEndpoint};

mod provider;

pub use provider::{
    OAuth2ErrorCode, ProviderFailure, ProviderFailureClass, ProviderProblem, ProviderReply,
    ProviderStep,
};

/// Result type returned by external authentication helpers.
pub type Result<T> = std::result::Result<T, ExternalAuthError>;

/// Error returned by shared external authentication providers, the registry and the
/// normalization helpers.
///
/// Every variant says where a failure belongs without prescribing an application's HTTP status
/// code or response body, and `Display` is fixed text with code-chosen field names, provider
/// kinds, protocols and HTTP status codes only: never a submitted value, a URL or the provider's
/// reply. Products map the variants into their own error type:
///
/// - [`ExternalAuthError::InvalidInput`]: a provider setting or a submitted value is refused.
///   While an administrator saves or tests a provider this is a validation failure; during a
///   sign-in it means the stored provider row is unusable (a configuration failure).
/// - [`ExternalAuthError::DriverNotRegistered`] and
///   [`ExternalAuthError::DriverDescriptorMismatch`] and
///   [`ExternalAuthError::DriverRequiresUnsupportedEndpoint`]: the product's registry setup.
/// - [`ExternalAuthError::ProtocolMismatch`]: the stored provider row names the wrong protocol.
/// - [`ExternalAuthError::Provider`]: the identity provider failed or refused; branch on
///   [`ProviderFailure::class`] (unavailable, refused sign-in, or a wrong reply or
///   configuration).
/// - [`ExternalAuthError::InvalidStored`]: the product's stored flow state or provider value is
///   missing or malformed.
/// - `ExternalAuthError::HttpClient` and `ExternalAuthError::Tls` (with `oauth2` or `oidc`): the
///   build or the HTTP client setup.
#[derive(Debug, thiserror::Error)]
pub enum ExternalAuthError {
    /// A provider setting or a submitted value (`return_path`, `flow_token`) is refused.
    #[error("{field} {problem}")]
    InvalidInput {
        /// The setting or value, as the API names it (`client_id`, `issuer_url`).
        field: &'static str,
        /// Why it was refused.
        problem: ExternalAuthFieldProblem,
    },
    /// No driver is registered for the provider kind.
    #[error("no external auth provider driver is registered for {kind}")]
    DriverNotRegistered {
        /// The provider kind.
        kind: ExternalAuthProviderKind,
    },
    /// A driver registered for one provider kind describes another.
    #[error("the external auth provider driver for {kind} describes {described}")]
    DriverDescriptorMismatch {
        /// The kind the driver reports.
        kind: ExternalAuthProviderKind,
        /// The kind its descriptor names.
        described: ExternalAuthProviderKind,
    },
    /// A driver's descriptor requires a manual endpoint but takes no manual endpoints
    /// (`manual_endpoint_configuration_supported` is false): no administrator could save the
    /// provider.
    #[error(
        "the external auth provider driver for {kind} requires {} but takes no manual endpoints",
        endpoint.field()
    )]
    DriverRequiresUnsupportedEndpoint {
        /// The kind the driver reports.
        kind: ExternalAuthProviderKind,
        /// The endpoint it requires.
        endpoint: ProviderEndpoint,
    },
    /// A provider is configured with a protocol its driver does not use.
    #[error(
        "external auth provider {kind} is configured with protocol {} but its driver uses {}",
        configured.as_str(),
        expected.as_str()
    )]
    ProtocolMismatch {
        /// The provider kind.
        kind: ExternalAuthProviderKind,
        /// The protocol of the provider configuration.
        configured: ExternalAuthProtocol,
        /// The protocol the driver uses.
        expected: ExternalAuthProtocol,
    },
    /// The identity provider failed, refused, or returned data the driver cannot use.
    #[error(transparent)]
    Provider(ProviderFailure),
    /// A value the product stored (sign-in flow state, provider options, allowed domains) is
    /// missing or malformed.
    #[error("stored {field} {problem}")]
    InvalidStored {
        /// The stored value (`nonce`, `pkce_verifier`, `redirect_uri`, `options`).
        field: &'static str,
        /// What is wrong with it.
        problem: ExternalAuthFieldProblem,
    },
    /// The provider's fallback HTTP client could not be built (features `oauth2` and `oidc`).
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    #[error("the external auth HTTP client could not be built")]
    HttpClient(#[source] aster_forge_http::HttpClientBuildError),
    /// The provider configuration has an `https` endpoint, but `aster_forge_http` was built
    /// without a TLS backend; the source names the feature to enable.
    #[error("the external auth provider requires TLS, which this build lacks")]
    Tls(#[source] aster_forge_tls::TlsNotCompiled),
}

impl ExternalAuthError {
    /// The variant as a static `snake_case` name, for DEBUG events.
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    pub(crate) const fn kind_str(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "invalid_input",
            Self::DriverNotRegistered { .. } => "driver_not_registered",
            Self::DriverDescriptorMismatch { .. } => "driver_descriptor_mismatch",
            Self::DriverRequiresUnsupportedEndpoint { .. } => {
                "driver_requires_unsupported_endpoint"
            }
            Self::ProtocolMismatch { .. } => "protocol_mismatch",
            Self::Provider(_) => "provider",
            Self::InvalidStored { .. } => "invalid_stored",
            Self::HttpClient(_) => "http_client",
            Self::Tls(_) => "tls",
        }
    }

    /// A refused setting or submitted value.
    pub(crate) const fn invalid(field: &'static str, problem: ExternalAuthFieldProblem) -> Self {
        Self::InvalidInput { field, problem }
    }

    /// A missing or malformed stored value.
    pub(crate) const fn stored(field: &'static str, problem: ExternalAuthFieldProblem) -> Self {
        Self::InvalidStored { field, problem }
    }

    /// A provider failure without a raw cause.
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    pub(crate) const fn provider(step: ProviderStep, problem: ProviderProblem) -> Self {
        Self::Provider(ProviderFailure::new(step, problem))
    }
}

impl From<ProviderFailure> for ExternalAuthError {
    fn from(failure: ProviderFailure) -> Self {
        Self::Provider(failure)
    }
}

/// Why a value was refused: a provider setting or submitted value
/// ([`ExternalAuthError::InvalidInput`]), a stored value ([`ExternalAuthError::InvalidStored`]),
/// or a store entry (`ExternalAuthStoreError::InvalidEntry`, feature `store`).
///
/// `Display` completes a sentence that starts with the field name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalAuthFieldProblem {
    /// The value is absent.
    Missing,
    /// The value is empty, or only whitespace.
    Empty,
    /// The value is longer than allowed.
    TooLong {
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value's length is outside its range.
    LengthOutOfRange {
        /// The minimum length in bytes.
        min_bytes: usize,
        /// The maximum length in bytes.
        max_bytes: usize,
    },
    /// The value contains a control character (NUL included, which `PostgreSQL` cannot store).
    ContainsControl,
    /// The value contains whitespace.
    ContainsWhitespace,
    /// A provider key contains something other than lowercase ASCII letters, digits and hyphens.
    NotKeyCharacters,
    /// A provider key starts or ends with a hyphen.
    EdgeHyphen,
    /// The number is zero.
    NotPositive,
    /// The value is not an absolute URL; the problem names the syntax rule, never the value.
    NotUrl(aster_forge_utils::url::UrlParseProblem),
    /// The URL's scheme is neither `http` nor `https`.
    NotHttpScheme,
    /// The URL is not `https`, nor `http` on a loopback host.
    NotHttps,
    /// The value is neither a root-relative path nor an `https` (or loopback `http`) URL.
    NotPathOrHttps,
    /// The URL has a query.
    HasQuery,
    /// The URL has a fragment.
    HasFragment,
    /// The URL cannot have path segments (`mailto:`, `data:`).
    NotHierarchical,
    /// The value is not a root-relative path (`/...`, not `//...`, without `\` or control
    /// characters).
    NotRootRelativePath,
    /// An entry is not a domain name (ASCII letters, digits, `-` and `.`, with a dot, at most 253
    /// bytes).
    NotDomain,
    /// The provider kind does not use this setting.
    NotSupported,
    /// A Microsoft issuer URL is not on `login.microsoftonline.com`.
    NotMicrosoftHost,
    /// A Microsoft issuer URL's path is not `/{tenant}/v2.0`.
    NotMicrosoftIssuerPath,
    /// A Microsoft tenant is not `common`, `organizations`, `consumers` or a tenant ID.
    NotMicrosoftTenant,
    /// A Microsoft tenant must be one tenant's ID, not `common`, `organizations` or `consumers`.
    NotSingleTenant,
    /// A Microsoft tenant ID differs from the tenant the provider is configured with (or the
    /// provider is configured for several tenants).
    NotConfiguredTenant,
    /// A stored JSON document does not decode. Only the position is kept: the decoder's message
    /// can quote the stored value.
    NotJson {
        /// The line of the failure, from 1 (0 when the decoder gives none).
        line: usize,
        /// The column of the failure, from 1 (0 when the decoder gives none).
        column: usize,
    },
}

impl ExternalAuthFieldProblem {
    /// The position of a JSON decoding failure.
    pub(crate) fn json(error: &serde_json::Error) -> Self {
        Self::NotJson {
            line: error.line(),
            column: error.column(),
        }
    }
}

impl fmt::Display for ExternalAuthFieldProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => formatter.write_str("is missing"),
            Self::Empty => formatter.write_str("must not be empty"),
            Self::TooLong { max_bytes } => write!(formatter, "must be at most {max_bytes} bytes"),
            Self::LengthOutOfRange {
                min_bytes,
                max_bytes,
            } => write!(formatter, "must be {min_bytes} to {max_bytes} bytes"),
            Self::ContainsControl => formatter.write_str("must not contain control characters"),
            Self::ContainsWhitespace => formatter.write_str("must not contain whitespace"),
            Self::NotKeyCharacters => {
                formatter.write_str("may contain only lowercase letters, digits and hyphens")
            }
            Self::EdgeHyphen => formatter.write_str("must not start or end with a hyphen"),
            Self::NotPositive => formatter.write_str("must be positive"),
            Self::NotUrl(error) => write!(formatter, "must be an absolute URL ({error})"),
            Self::NotHttpScheme => formatter.write_str("must use http or https"),
            Self::NotHttps => formatter.write_str("must use https, except on localhost"),
            Self::NotPathOrHttps => formatter
                .write_str("must be a root-relative path or an https URL, except on localhost"),
            Self::HasQuery => formatter.write_str("must not include a query"),
            Self::HasFragment => formatter.write_str("must not include a fragment"),
            Self::NotHierarchical => formatter.write_str("must be a URL with a path"),
            Self::NotRootRelativePath => formatter.write_str("must be a root-relative path"),
            Self::NotDomain => formatter.write_str("must contain only domain names"),
            Self::NotSupported => formatter.write_str("is not used by this provider kind"),
            Self::NotMicrosoftHost => formatter.write_str("must use login.microsoftonline.com"),
            Self::NotMicrosoftIssuerPath => formatter.write_str("must end with /{tenant}/v2.0"),
            Self::NotMicrosoftTenant => {
                formatter.write_str("must be common, organizations, consumers or a tenant ID")
            }
            Self::NotSingleTenant => {
                formatter.write_str("must be a tenant ID, not common, organizations or consumers")
            }
            Self::NotConfiguredTenant => formatter.write_str(
                "must be the tenant ID the provider is configured with; configure the provider \
                 with that single tenant",
            ),
            Self::NotJson { line, column } => {
                write!(
                    formatter,
                    "is not valid JSON (line {line}, column {column})"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests;
