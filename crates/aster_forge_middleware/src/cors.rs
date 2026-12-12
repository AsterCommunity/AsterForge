//! Shared runtime CORS policy, preflight validation and response headers.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// Origin list accepted by a runtime CORS policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorsAllowedOrigins {
    /// No active CORS policy: requests pass through without adding CORS headers.
    None,
    /// Every origin is accepted.
    Any,
    /// Only the listed normalized origins are accepted.
    List(Vec<String>),
}

/// A cross-origin request denied by the configured policy.
///
/// Products map these reasons to their own response bodies. Request parsing and response
/// construction failures remain [`CorsMiddlewareError`] values rather than policy rejections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorsRejection {
    /// The normalized request origin is not allowed.
    OriginNotAllowed,
    /// The preflight request method is not allowed.
    MethodNotAllowed,
    /// A preflight request header is not allowed.
    HeadersNotAllowed,
}

impl CorsRejection {
    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OriginNotAllowed => "origin_not_allowed",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::HeadersNotAllowed => "headers_not_allowed",
        }
    }
}

/// Product-neutral runtime CORS policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCorsPolicy {
    /// Whether CORS processing is enabled.
    pub enabled: bool,
    /// Origins accepted when CORS processing is enabled.
    pub allowed_origins: CorsAllowedOrigins,
    /// Whether credentials are allowed.
    pub allow_credentials: bool,
    /// Browser preflight cache duration.
    pub max_age_secs: u64,
    /// The product's configured public origins (the pages it serves itself): a request whose
    /// `Origin` is one of them passes without a policy match. The request's own `Host` never
    /// counts (a DNS-rebinding page sends a matching `Origin` and `Host`), so with none configured
    /// the policy decides every request.
    pub public_origins: aster_forge_utils::url::PublicSiteOrigins,
}

impl RuntimeCorsPolicy {
    /// Returns whether requests should be actively checked.
    #[must_use]
    pub fn enforces_requests(&self) -> bool {
        self.enabled && !matches!(self.allowed_origins, CorsAllowedOrigins::None)
    }

    /// Returns whether a normalized origin is allowed.
    #[must_use]
    pub fn allows_origin(&self, origin: &str) -> bool {
        match &self.allowed_origins {
            CorsAllowedOrigins::None => false,
            CorsAllowedOrigins::Any => true,
            CorsAllowedOrigins::List(origins) => origins.iter().any(|allowed| allowed == origin),
        }
    }

    /// Returns whether responses should use `Access-Control-Allow-Origin: *`.
    #[must_use]
    pub fn sends_wildcard_origin(&self) -> bool {
        matches!(self.allowed_origins, CorsAllowedOrigins::Any) && !self.allow_credentials
    }
}

/// CORS middleware failure category for product error mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorsMiddlewareErrorKind {
    /// The incoming request contains an invalid origin or preflight header.
    InvalidRequest,
    /// A response header produced or inherited by the middleware is invalid.
    InvalidResponse,
}

/// Product-neutral CORS middleware error. `Display` is the fixed [`Self::message`], never a
/// header value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CorsMiddlewareError {
    kind: CorsMiddlewareErrorKind,
    message: &'static str,
}

impl CorsMiddlewareError {
    #[cfg(any(feature = "actix", feature = "axum"))]
    pub(crate) const fn new(kind: CorsMiddlewareErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }

    /// Returns the failure category.
    #[must_use]
    pub const fn kind(&self) -> CorsMiddlewareErrorKind {
        self.kind
    }

    /// Returns the fixed diagnostic message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.message
    }
}

#[cfg(any(feature = "actix", feature = "axum"))]
mod engine;

#[cfg(any(feature = "actix", feature = "axum"))]
pub(crate) use engine::{
    CorsDecision, CorsSettings, apply_actual_headers, apply_origin_headers,
    apply_rejection_headers, evaluate,
};

#[cfg(all(test, any(feature = "actix", feature = "axum")))]
mod inherited_credentials_regression {
    use super::*;
    #[test]
    fn active_policy_removes_inherited_credentials_when_disabled() {
        let policy = RuntimeCorsPolicy {
            enabled: true,
            allowed_origins: CorsAllowedOrigins::List(vec!["https://allowed.test".into()]),
            allow_credentials: false,
            max_age_secs: 60,
            public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
        };
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            "true".parse().unwrap(),
        );
        headers.append(
            http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            "true".parse().unwrap(),
        );
        engine::apply_origin_headers(&mut headers, &policy, "https://allowed.test").unwrap();
        assert!(!headers.contains_key(http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
    }
}
