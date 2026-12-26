//! Shared runtime CORS policy, preflight validation and response headers.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// Origin list accepted by a runtime CORS policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorsAllowedOrigins {
    /// No origins are configured: a policy built from it is [`CorsGrant::Disabled`].
    None,
    /// Every origin is accepted (`*`), valid only without credentials.
    Any,
    /// Only the listed normalized origins are accepted.
    List(Vec<String>),
}

/// Whether a policy that admits origins grants credentials to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorsCredentials {
    /// Responses grant `Access-Control-Allow-Credentials: true`.
    Allowed,
    /// Responses omit `Access-Control-Allow-Credentials` and strip one inherited from the
    /// handler.
    Refused,
}

/// The cross-origin access a [`RuntimeCorsPolicy`] grants.
///
/// Each state is explicit, so a policy cannot hold a combination the middleware would refuse:
/// a wildcard never carries credentials, and a disabled policy is not an empty list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorsGrant {
    /// CORS is off: requests pass through untouched, with no CORS headers and no `Vary`.
    Disabled,
    /// Every origin is admitted without credentials: responses carry
    /// `Access-Control-Allow-Origin: *`.
    Wildcard,
    /// Only the listed normalized origins are admitted; each is reflected in
    /// `Access-Control-Allow-Origin`, with credentials only when allowed. An empty list admits
    /// no origin and refuses every cross-origin request.
    List {
        /// Normalized origins admitted.
        origins: Vec<String>,
        /// Whether responses grant credentials to the listed origins.
        credentials: CorsCredentials,
    },
}

impl CorsGrant {
    /// Builds the grant a product's settings give from its parsed origins and whether
    /// credentials are allowed. Call it where the product parses its runtime configuration (a
    /// `DerivedConfig` build function), so a refused combination fails the configuration change
    /// instead of waiting for the first request.
    ///
    /// [`CorsAllowedOrigins::None`] builds [`Self::Disabled`], whatever the credentials say.
    ///
    /// # Errors
    ///
    /// [`CorsMiddlewareError`] with [`CorsMiddlewareErrorKind::InvalidPolicy`] when credentials
    /// are allowed together with [`CorsAllowedOrigins::Any`]: the middleware would reflect every
    /// request origin with `Access-Control-Allow-Credentials: true`, which hands any page the
    /// victim's credentialed response. Serve such an origin list without credentials, or list
    /// the origins explicitly.
    pub fn new(
        origins: CorsAllowedOrigins,
        credentials: CorsCredentials,
    ) -> Result<Self, CorsMiddlewareError> {
        match (origins, credentials) {
            (CorsAllowedOrigins::None, _) => Ok(Self::Disabled),
            (CorsAllowedOrigins::Any, CorsCredentials::Refused) => Ok(Self::Wildcard),
            (CorsAllowedOrigins::Any, CorsCredentials::Allowed) => Err(CorsMiddlewareError::new(
                CorsMiddlewareErrorKind::InvalidPolicy,
                "the runtime CORS policy allows any origin with credentials",
            )),
            (CorsAllowedOrigins::List(origins), credentials) => Ok(Self::List {
                origins,
                credentials,
            }),
        }
    }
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
/// The [`Default`] is the disabled policy (`CorsGrant::Disabled`) with no preflight cache or
/// public origins, for a literal that only overrides the settings it has (#976).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCorsPolicy {
    /// What the policy grants cross-origin requests.
    pub grant: CorsGrant,
    /// Browser preflight cache duration.
    pub max_age_secs: u64,
    /// The product's configured public origins (the pages it serves itself): a request whose
    /// `Origin` is one of them passes without a policy match. The request's own `Host` never
    /// counts (a DNS-rebinding page sends a matching `Origin` and `Host`), so with none configured
    /// the policy decides every request.
    pub public_origins: aster_forge_utils::url::PublicSiteOrigins,
}

/// The disabled policy: CORS processing is off, no preflight cache or public origin is
/// configured.
impl Default for RuntimeCorsPolicy {
    fn default() -> Self {
        Self {
            grant: CorsGrant::Disabled,
            max_age_secs: 0,
            public_origins: aster_forge_utils::url::PublicSiteOrigins::default(),
        }
    }
}

impl RuntimeCorsPolicy {
    /// Returns whether requests should be actively checked.
    #[must_use]
    pub fn enforces_requests(&self) -> bool {
        !matches!(self.grant, CorsGrant::Disabled)
    }

    /// Returns whether a normalized origin is allowed.
    #[must_use]
    pub fn allows_origin(&self, origin: &str) -> bool {
        match &self.grant {
            CorsGrant::Disabled => false,
            CorsGrant::Wildcard => true,
            CorsGrant::List { origins, .. } => origins.iter().any(|allowed| allowed == origin),
        }
    }
}

/// CORS middleware failure category for product error mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorsMiddlewareErrorKind {
    /// The incoming request contains an invalid origin or preflight header.
    InvalidRequest,
    /// A response header produced or inherited by the middleware is invalid.
    InvalidResponse,
    /// The runtime CORS policy settings are invalid: [`CorsGrant::new`] refused the combination,
    /// so the policy was never built. A configuration problem, so a 5xx.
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
    fn active_policy_removes_inherited_credentials_when_refused() {
        let policy = RuntimeCorsPolicy {
            grant: CorsGrant::List {
                origins: vec!["https://allowed.test".into()],
                credentials: CorsCredentials::Refused,
            },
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
mod grant_construction {
    use super::*;

    #[test]
    fn any_origin_with_credentials_is_refused() {
        let error = CorsGrant::new(CorsAllowedOrigins::Any, CorsCredentials::Allowed)
            .expect_err("the wildcard-with-credentials grant is refused");
        assert_eq!(error.kind(), CorsMiddlewareErrorKind::InvalidPolicy);
        assert_eq!(
            error.to_string(),
            "the runtime CORS policy allows any origin with credentials"
        );
    }

    #[test]
    fn every_legal_combination_builds_its_grant() {
        assert_eq!(
            CorsGrant::new(CorsAllowedOrigins::Any, CorsCredentials::Refused).unwrap(),
            CorsGrant::Wildcard
        );
        assert_eq!(
            CorsGrant::new(
                CorsAllowedOrigins::List(vec!["https://panel.example.com".into()]),
                CorsCredentials::Allowed,
            )
            .unwrap(),
            CorsGrant::List {
                origins: vec!["https://panel.example.com".into()],
                credentials: CorsCredentials::Allowed,
            }
        );
        assert_eq!(
            CorsGrant::new(CorsAllowedOrigins::None, CorsCredentials::Allowed).unwrap(),
            CorsGrant::Disabled
        );
        assert_eq!(
            CorsGrant::new(CorsAllowedOrigins::None, CorsCredentials::Refused).unwrap(),
            CorsGrant::Disabled
        );
    }

    /// The default is the disabled policy: nothing is enforced, no origin is allowed, and no
    /// preflight cache or public origin is configured.
    #[test]
    fn the_default_policy_is_disabled_and_allows_nothing() {
        let default = RuntimeCorsPolicy::default();
        assert_eq!(default.grant, CorsGrant::Disabled);
        assert_eq!(default.max_age_secs, 0);
        assert_eq!(default.public_origins.as_slice(), &[] as &[String]);
        assert!(!default.enforces_requests());
        assert!(!default.allows_origin("https://panel.example.com"));
    }
}
