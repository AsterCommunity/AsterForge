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
///
/// The fields are the settings a product stores and builds into the policy at configuration time,
/// so a literal naming the ones it sets is the intended way to build an enabled policy. The
/// [`Default`] is the disabled policy with no origins, for a literal that only overrides the
/// settings it has.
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

/// The disabled policy with no origins: CORS processing is off, no origin is allowed, credentials
/// are refused and there is no preflight cache or public origin.
impl Default for RuntimeCorsPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_origins: CorsAllowedOrigins::None,
            allow_credentials: false,
            max_age_secs: 0,
            public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
        }
    }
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

    /// Validates the policy. Call it where the product parses its runtime configuration (a
    /// `DerivedConfig` build function), so an invalid one fails the configuration change
    /// instead of waiting for the first request.
    ///
    /// # Errors
    ///
    /// [`CorsMiddlewareError`] with [`CorsMiddlewareErrorKind::InvalidPolicy`] when credentials
    /// are allowed together with [`CorsAllowedOrigins::Any`]: the middleware would reflect every
    /// request origin with `Access-Control-Allow-Credentials: true`, which hands any page the
    /// victim's credentialed response. Serve such an origin list without credentials, or list
    /// the origins explicitly.
    pub fn validate(&self) -> Result<(), CorsMiddlewareError> {
        if matches!(self.allowed_origins, CorsAllowedOrigins::Any) && self.allow_credentials {
            return Err(CorsMiddlewareError::new(
                CorsMiddlewareErrorKind::InvalidPolicy,
                "the runtime CORS policy allows any origin with credentials",
            ));
        }
        Ok(())
    }
}

/// CORS middleware failure category for product error mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorsMiddlewareErrorKind {
    /// The incoming request contains an invalid origin or preflight header.
    InvalidRequest,
    /// A response header produced or inherited by the middleware is invalid.
    InvalidResponse,
    /// The runtime CORS policy itself is invalid: requests are served with no CORS grant, and
    /// the error goes to the product's mapper like [`Self::InvalidResponse`] (a configuration
    /// problem, so a 5xx).
    InvalidPolicy,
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
    CorsDecision, CorsSettings, apply_actual_headers, apply_origin_headers, apply_pass_headers,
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

#[cfg(test)]
mod policy_validation {
    use super::*;

    /// Whether the policy allows credentials. A two-variant enum instead of a bool, so the
    /// call sites read as the answer instead of an unnamed flag.
    #[derive(Clone, Copy)]
    enum Credentials {
        Allowed,
        Refused,
    }

    fn policy(origins: CorsAllowedOrigins, credentials: Credentials) -> RuntimeCorsPolicy {
        RuntimeCorsPolicy {
            enabled: true,
            allowed_origins: origins,
            allow_credentials: matches!(credentials, Credentials::Allowed),
            max_age_secs: 600,
            public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
        }
    }

    #[test]
    fn any_origin_with_credentials_is_refused() {
        let error = policy(CorsAllowedOrigins::Any, Credentials::Allowed)
            .validate()
            .expect_err("the wildcard-with-credentials policy is refused");
        assert_eq!(error.kind(), CorsMiddlewareErrorKind::InvalidPolicy);
        assert_eq!(
            error.to_string(),
            "the runtime CORS policy allows any origin with credentials"
        );
    }

    #[test]
    fn the_legal_combinations_validate() {
        policy(CorsAllowedOrigins::Any, Credentials::Refused)
            .validate()
            .expect("the wildcard without credentials is legal");
        policy(
            CorsAllowedOrigins::List(vec!["https://panel.example.com".into()]),
            Credentials::Allowed,
        )
        .validate()
        .expect("a listed origin with credentials is legal");
        policy(CorsAllowedOrigins::None, Credentials::Allowed)
            .validate()
            .expect("an inactive policy is legal");
    }

    /// The default is the disabled policy: nothing is enforced, no origin is allowed, credentials
    /// are refused, and no preflight cache or public origin is configured.
    #[test]
    fn the_default_policy_is_disabled_and_allows_nothing() {
        let default = RuntimeCorsPolicy::default();
        assert!(!default.enabled);
        assert_eq!(default.allowed_origins, CorsAllowedOrigins::None);
        assert!(!default.allow_credentials);
        assert_eq!(default.max_age_secs, 0);
        assert_eq!(default.public_origins.as_slice(), &[] as &[String]);
        assert!(!default.enforces_requests());
        assert!(!default.allows_origin("https://panel.example.com"));
        assert!(!default.sends_wildcard_origin());
        default.validate().expect("a disabled policy is legal");
    }
}
