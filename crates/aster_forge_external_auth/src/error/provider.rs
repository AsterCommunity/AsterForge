//! [`ProviderFailure`]: a failed exchange with an identity provider, safe to log.

use std::fmt;

/// A failed exchange with an identity provider: the step, what went wrong, and the HTTP status
/// or `OAuth2` error code when the provider sent one.
///
/// `Display` and `Debug` show only those, never the provider's reply text or the underlying HTTP,
/// JSON or `OpenID` Connect error (whose text can echo URLs, tokens and claim values), and the
/// failure has no `source()`. [`Self::reply`] and [`Self::raw`] return them; never log either.
pub struct ProviderFailure {
    step: ProviderStep,
    problem: ProviderProblem,
    reply: Option<ProviderReply>,
    raw: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl ProviderFailure {
    /// A failure of `step`; a driver outside this crate builds its failures with it.
    #[must_use]
    pub const fn new(step: ProviderStep, problem: ProviderProblem) -> Self {
        Self {
            step,
            problem,
            reply: None,
            raw: None,
        }
    }

    /// Keeps the underlying error for [`Self::raw`].
    #[must_use]
    pub fn with_raw(mut self, raw: impl std::error::Error + Send + Sync + 'static) -> Self {
        self.raw = Some(Box::new(raw));
        self
    }

    /// Keeps the provider's reply text for [`Self::reply`] (when it has any).
    #[must_use]
    pub fn with_reply(mut self, reply: ProviderReply) -> Self {
        self.reply = (!reply.is_empty()).then_some(reply);
        self
    }

    /// The step that failed.
    #[must_use]
    pub const fn step(&self) -> ProviderStep {
        self.step
    }

    /// What went wrong.
    #[must_use]
    pub const fn problem(&self) -> ProviderProblem {
        self.problem
    }

    /// Who has to act on the failure; products map their HTTP status and error code from it.
    ///
    /// The provider's `OAuth2` error code decides before the HTTP status, because some providers
    /// refuse a used code with a 5xx, and others report an outage with a 400.
    #[must_use]
    pub const fn class(&self) -> ProviderFailureClass {
        if self.problem.is_unavailable() {
            ProviderFailureClass::Unavailable
        } else if !self.step.is_discovery() && self.problem.refuses_sign_in() {
            ProviderFailureClass::Refused
        } else {
            ProviderFailureClass::Invalid
        }
    }

    /// The provider's error reply (`error`, `error_description`, `WWW-Authenticate`), sanitized
    /// of control characters and cut to 128 characters per part.
    ///
    /// **Never log it**, and show it only to the administrator who configures the provider: it
    /// is the provider's free text and can quote the request.
    #[must_use]
    pub const fn reply(&self) -> Option<&ProviderReply> {
        self.reply.as_ref()
    }

    /// The underlying HTTP, JSON or `OpenID` Connect error.
    ///
    /// **Never log it**: its text can contain URLs with tokens, claim values and reply bodies.
    /// Use it only to inspect structured details this type does not expose.
    #[must_use]
    pub fn raw(&self) -> Option<&(dyn std::error::Error + Send + Sync + 'static)> {
        self.raw.as_deref()
    }
}

impl fmt::Display for ProviderFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the external auth provider {} failed: {}",
            self.step, self.problem
        )
    }
}

impl fmt::Debug for ProviderFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderFailure")
            .field("step", &self.step)
            .field("problem", &self.problem)
            .field("has_reply", &self.reply.is_some())
            .field("has_raw", &self.raw.is_some())
            .finish()
    }
}

impl std::error::Error for ProviderFailure {}

/// Who has to act on a [`ProviderFailure`]: see [`ProviderFailure::class`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderFailureClass {
    /// The provider cannot answer now; trying again later can work, and neither the user nor the
    /// configuration is at fault. The request did not complete, the provider sent `server_error`
    /// or `temporarily_unavailable`, it answered HTTP 408, 429 or 5xx without a known code that
    /// says otherwise, or its driver read the reply as a rate limit
    /// ([`ProviderProblem::RateLimited`]). A rate limit belongs here because the provider limits
    /// the application or the user's quota, and has not judged the sign-in.
    Unavailable,
    /// This sign-in is refused, and the user has to start again: the provider refused the grant
    /// (`invalid_grant`, `access_denied`, `invalid_request`, `invalid_token`, or
    /// [`OAuth2ErrorCode::Other`] without one of the statuses above), or the identity it returned
    /// failed a check. Never a discovery step.
    Refused,
    /// The provider's reply or the provider configuration is wrong, for every user until an
    /// administrator fixes it: any other discovery failure, `invalid_client`,
    /// `unauthorized_client`, `unsupported_grant_type`, `invalid_scope` or `insufficient_scope`,
    /// a provider's own code for a wrong setting ([`ProviderProblem::Misconfigured`]), any other
    /// HTTP status without an error code, or a reply that is not the expected document. Like
    /// [`Self::Unavailable`] it is not the user's fault, but trying again does not help: report
    /// and log it apart.
    Invalid,
}

/// The step of a sign-in or provider test that failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderStep {
    /// `OpenID` Connect discovery: loading and checking the provider metadata. A failure here is
    /// a configuration problem (issuer URL, network), not a refused sign-in.
    Discovery,
    /// Fetching the provider's signing keys (JWKS), part of discovery.
    Jwks,
    /// Exchanging the authorization code for tokens.
    TokenExchange,
    /// Verifying the ID token and reading its claims.
    IdToken,
    /// Fetching the user's profile from the userinfo endpoint.
    Userinfo,
    /// Fetching the user's email addresses (GitHub `/user/emails`).
    Emails,
    /// Looking up the user's `openid` (QQ Connect `/oauth2.0/me`).
    OpenId,
}

impl ProviderStep {
    /// Whether this step is part of discovery ([`Self::Discovery`] or [`Self::Jwks`]): the
    /// provider configuration, not the user's sign-in, is at fault.
    #[must_use]
    pub const fn is_discovery(self) -> bool {
        matches!(self, Self::Discovery | Self::Jwks)
    }

    /// A stable `snake_case` name for logs and metrics labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discovery => "discovery",
            Self::Jwks => "jwks",
            Self::TokenExchange => "token_exchange",
            Self::IdToken => "id_token",
            Self::Userinfo => "userinfo",
            Self::Emails => "emails",
            Self::OpenId => "openid",
        }
    }
}

impl fmt::Display for ProviderStep {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Discovery => "discovery",
            Self::Jwks => "JWKS fetch",
            Self::TokenExchange => "token exchange",
            Self::IdToken => "ID token check",
            Self::Userinfo => "userinfo request",
            Self::Emails => "user emails request",
            Self::OpenId => "openid request",
        })
    }
}

/// What went wrong in a [`ProviderFailure`].
///
/// Products map [`ProviderFailure::class`], not this type: it is for logs, metrics and the
/// administrator's diagnosis. A new variant is a breaking change (root `AGENTS.md`, R7).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderProblem {
    /// The request did not complete (connection, timeout, TLS).
    Request,
    /// The provider answered with a status other than 2xx.
    Status {
        /// The HTTP status code.
        status: u16,
        /// The `OAuth2` error code of the reply body, when it has one.
        error_code: Option<OAuth2ErrorCode>,
    },
    /// The provider answered with a 2xx status and an error document (an `OAuth2` error response,
    /// or QQ's `ret`/`error` fields) instead of a result.
    Refused {
        /// The `OAuth2` error code, when the reply has one.
        error_code: Option<OAuth2ErrorCode>,
    },
    /// The provider says, in its own code, that its configuration of this client is wrong (a
    /// wrong client secret or callback address, a deleted or unconfigured resource).
    Misconfigured {
        /// The HTTP status, or `None` for an error document sent with a 2xx status.
        status: Option<u16>,
        /// The provider's code, from the fixed set its driver matches (`redirect_uri_mismatch`,
        /// QQ's `100009`); `None` for a code outside that set. Safe to log.
        code: Option<&'static str>,
    },
    /// The provider refused the request under a rate limit it reports in its own way (GitHub's
    /// 403 with `x-ratelimit-remaining: 0` or `retry-after`).
    RateLimited {
        /// The HTTP status.
        status: u16,
    },
    /// The response is not the expected document, or larger than the driver reads.
    InvalidResponse,
    /// The response lacks a required field.
    MissingField {
        /// The field (`access_token`, `id_token`, `openid`, `token_endpoint`).
        field: &'static str,
    },
    /// The token response has a `token_type` other than `Bearer`.
    UnsupportedTokenType,
    /// A claim is absent, empty, too long, or not of the expected form.
    InvalidClaim {
        /// The claim (`subject`, `email`, `issuer`, `openid`).
        claim: &'static str,
    },
    /// The issuer is not the configured provider.
    IssuerMismatch,
    /// The issuer is outside the hosts the driver trusts.
    UntrustedIssuer,
    /// The reply names another client (QQ `client_id`).
    ClientIdMismatch,
    /// The ID token's signature, audience, expiry or nonce check failed.
    IdTokenRejected,
}

impl ProviderProblem {
    /// A stable `snake_case` name for logs and metrics labels, without the status, the error
    /// code or the field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Status { .. } => "status",
            Self::Refused { .. } => "refused",
            Self::Misconfigured { .. } => "misconfigured",
            Self::RateLimited { .. } => "rate_limited",
            Self::InvalidResponse => "invalid_response",
            Self::MissingField { .. } => "missing_field",
            Self::UnsupportedTokenType => "unsupported_token_type",
            Self::InvalidClaim { .. } => "invalid_claim",
            Self::IssuerMismatch => "issuer_mismatch",
            Self::UntrustedIssuer => "untrusted_issuer",
            Self::ClientIdMismatch => "client_id_mismatch",
            Self::IdTokenRejected => "id_token_rejected",
        }
    }

    /// Whether the provider could not answer ([`ProviderFailureClass::Unavailable`]).
    const fn is_unavailable(self) -> bool {
        match self {
            Self::Request | Self::RateLimited { .. } => true,
            Self::Status { status, error_code } => match error_code {
                Some(OAuth2ErrorCode::ServerError | OAuth2ErrorCode::TemporarilyUnavailable) => {
                    true
                }
                None | Some(OAuth2ErrorCode::Other) => matches!(status, 408 | 429 | 500..),
                Some(_) => false,
            },
            Self::Refused { error_code } => matches!(
                error_code,
                Some(OAuth2ErrorCode::ServerError | OAuth2ErrorCode::TemporarilyUnavailable)
            ),
            Self::Misconfigured { .. }
            | Self::InvalidResponse
            | Self::MissingField { .. }
            | Self::UnsupportedTokenType
            | Self::InvalidClaim { .. }
            | Self::IssuerMismatch
            | Self::UntrustedIssuer
            | Self::ClientIdMismatch
            | Self::IdTokenRejected => false,
        }
    }

    /// Whether an available provider refused this one sign-in, or returned an identity that
    /// failed a check ([`ProviderFailureClass::Refused`]).
    const fn refuses_sign_in(self) -> bool {
        match self {
            Self::Status { error_code, .. } | Self::Refused { error_code } => match error_code {
                // Providers also answer a malformed code with `invalid_request`. A wrong setting
                // can cause it too, but nothing in the reply says which.
                Some(
                    OAuth2ErrorCode::InvalidGrant
                    | OAuth2ErrorCode::AccessDenied
                    | OAuth2ErrorCode::InvalidRequest
                    | OAuth2ErrorCode::InvalidToken
                    | OAuth2ErrorCode::Other,
                ) => true,
                Some(
                    OAuth2ErrorCode::InvalidClient
                    | OAuth2ErrorCode::UnauthorizedClient
                    | OAuth2ErrorCode::UnsupportedGrantType
                    | OAuth2ErrorCode::InvalidScope
                    | OAuth2ErrorCode::InsufficientScope
                    | OAuth2ErrorCode::ServerError
                    | OAuth2ErrorCode::TemporarilyUnavailable,
                ) => false,
                None => matches!(self, Self::Refused { .. }),
            },
            Self::InvalidClaim { .. }
            | Self::IssuerMismatch
            | Self::UntrustedIssuer
            | Self::ClientIdMismatch
            | Self::IdTokenRejected => true,
            Self::Request
            | Self::Misconfigured { .. }
            | Self::RateLimited { .. }
            | Self::InvalidResponse
            | Self::MissingField { .. }
            | Self::UnsupportedTokenType => false,
        }
    }

    /// The HTTP status of a [`Self::Status`], [`Self::Misconfigured`] or [`Self::RateLimited`]
    /// problem.
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    pub(crate) const fn status(self) -> Option<u16> {
        match self {
            Self::Status { status, .. } | Self::RateLimited { status } => Some(status),
            Self::Misconfigured { status, .. } => status,
            Self::Request
            | Self::Refused { .. }
            | Self::InvalidResponse
            | Self::MissingField { .. }
            | Self::UnsupportedTokenType
            | Self::InvalidClaim { .. }
            | Self::IssuerMismatch
            | Self::UntrustedIssuer
            | Self::ClientIdMismatch
            | Self::IdTokenRejected => None,
        }
    }

    /// The provider's own code of a [`Self::Misconfigured`] problem.
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    pub(crate) const fn provider_code(self) -> Option<&'static str> {
        match self {
            Self::Misconfigured { code, .. } => code,
            Self::Request
            | Self::Status { .. }
            | Self::Refused { .. }
            | Self::RateLimited { .. }
            | Self::InvalidResponse
            | Self::MissingField { .. }
            | Self::UnsupportedTokenType
            | Self::InvalidClaim { .. }
            | Self::IssuerMismatch
            | Self::UntrustedIssuer
            | Self::ClientIdMismatch
            | Self::IdTokenRejected => None,
        }
    }

    /// The `OAuth2` error code of a [`Self::Status`] or [`Self::Refused`] problem.
    #[cfg(any(feature = "oauth2", feature = "oidc"))]
    pub(crate) const fn oauth2_error_code(self) -> Option<OAuth2ErrorCode> {
        match self {
            Self::Status { error_code, .. } | Self::Refused { error_code } => error_code,
            Self::Request
            | Self::Misconfigured { .. }
            | Self::RateLimited { .. }
            | Self::InvalidResponse
            | Self::MissingField { .. }
            | Self::UnsupportedTokenType
            | Self::InvalidClaim { .. }
            | Self::IssuerMismatch
            | Self::UntrustedIssuer
            | Self::ClientIdMismatch
            | Self::IdTokenRejected => None,
        }
    }
}

impl fmt::Display for ProviderProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request => formatter.write_str("the request did not complete"),
            Self::Status { status, error_code } => {
                write!(formatter, "the provider answered HTTP {status}")?;
                write_error_code(formatter, *error_code)
            }
            Self::Refused { error_code } => {
                formatter.write_str("the provider refused the request")?;
                write_error_code(formatter, *error_code)
            }
            Self::Misconfigured { status, code } => {
                formatter.write_str("the provider reports a wrong client configuration")?;
                if let Some(status) = status {
                    write!(formatter, " with HTTP {status}")?;
                }
                match code {
                    Some(code) => write!(formatter, " ({code})"),
                    None => Ok(()),
                }
            }
            Self::RateLimited { status } => {
                write!(
                    formatter,
                    "the provider rate-limited the request (HTTP {status})"
                )
            }
            Self::InvalidResponse => formatter.write_str("the response is malformed"),
            Self::MissingField { field } => write!(formatter, "the response has no {field}"),
            Self::UnsupportedTokenType => formatter.write_str("the token type is not Bearer"),
            Self::InvalidClaim { claim } => write!(formatter, "the {claim} claim is invalid"),
            Self::IssuerMismatch => {
                formatter.write_str("the issuer does not match the configured provider")
            }
            Self::UntrustedIssuer => formatter.write_str("the issuer is not trusted"),
            Self::ClientIdMismatch => {
                formatter.write_str("the client_id does not match the provider")
            }
            Self::IdTokenRejected => formatter.write_str("the ID token failed verification"),
        }
    }
}

fn write_error_code(
    formatter: &mut fmt::Formatter<'_>,
    error_code: Option<OAuth2ErrorCode>,
) -> fmt::Result {
    match error_code {
        Some(code) => write!(formatter, " ({code})"),
        None => Ok(()),
    }
}

/// An `OAuth2` error code (RFC 6749 sections 4.1.2.1 and 5.2, RFC 6750 section 3.1); the reply
/// text itself is in [`ProviderFailure::reply`]. A provider's own code for a wrong setting is not
/// an `OAuth2` code: its driver reports [`ProviderProblem::Misconfigured`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OAuth2ErrorCode {
    /// `invalid_request`.
    InvalidRequest,
    /// `invalid_client`: the client ID or secret is wrong.
    InvalidClient,
    /// `invalid_grant`: the code is invalid, expired, used, or issued to another client.
    InvalidGrant,
    /// `unauthorized_client`.
    UnauthorizedClient,
    /// `unsupported_grant_type`.
    UnsupportedGrantType,
    /// `invalid_scope`.
    InvalidScope,
    /// `access_denied`.
    AccessDenied,
    /// `server_error`.
    ServerError,
    /// `temporarily_unavailable`.
    TemporarilyUnavailable,
    /// `invalid_token` (RFC 6750 section 3.1): the access token is expired, revoked or malformed.
    InvalidToken,
    /// `insufficient_scope` (RFC 6750 section 3.1): the configured scopes do not cover the
    /// request.
    InsufficientScope,
    /// Any other code: the provider refused the request in its own words.
    Other,
}

impl OAuth2ErrorCode {
    /// Reads an `error` field by RFC 6749 and RFC 6750 alone; any other code is [`Self::Other`].
    #[must_use]
    pub fn parse(code: &str) -> Self {
        match code.trim() {
            "invalid_request" => Self::InvalidRequest,
            "invalid_client" => Self::InvalidClient,
            "invalid_grant" => Self::InvalidGrant,
            "unauthorized_client" => Self::UnauthorizedClient,
            "unsupported_grant_type" => Self::UnsupportedGrantType,
            "invalid_scope" => Self::InvalidScope,
            "access_denied" => Self::AccessDenied,
            "server_error" => Self::ServerError,
            "temporarily_unavailable" => Self::TemporarilyUnavailable,
            "invalid_token" => Self::InvalidToken,
            "insufficient_scope" => Self::InsufficientScope,
            _ => Self::Other,
        }
    }

    /// The RFC code, or `other`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidClient => "invalid_client",
            Self::InvalidGrant => "invalid_grant",
            Self::UnauthorizedClient => "unauthorized_client",
            Self::UnsupportedGrantType => "unsupported_grant_type",
            Self::InvalidScope => "invalid_scope",
            Self::AccessDenied => "access_denied",
            Self::ServerError => "server_error",
            Self::TemporarilyUnavailable => "temporarily_unavailable",
            Self::InvalidToken => "invalid_token",
            Self::InsufficientScope => "insufficient_scope",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for OAuth2ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The text of a provider's error reply, kept for the administrator's diagnosis only: see
/// [`ProviderFailure::reply`]. `Debug` shows only which parts are present.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct ProviderReply {
    error: Option<String>,
    description: Option<String>,
    www_authenticate: Option<String>,
}

impl ProviderReply {
    /// A reply from its parts; each is stripped of control characters, cut to 128 characters and
    /// dropped when empty.
    #[must_use]
    pub fn new(
        error: Option<&str>,
        description: Option<&str>,
        www_authenticate: Option<&str>,
    ) -> Self {
        Self {
            error: error.and_then(sanitize),
            description: description.and_then(sanitize),
            www_authenticate: www_authenticate.and_then(sanitize),
        }
    }

    /// Whether no part is present.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.error.is_none() && self.description.is_none() && self.www_authenticate.is_none()
    }

    /// The reply's `error` field (QQ: also its numeric `ret`). Never log it.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The reply's `error_description` (QQ: `msg`). Never log it.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// The response's `WWW-Authenticate` header. Never log it.
    #[must_use]
    pub fn www_authenticate(&self) -> Option<&str> {
        self.www_authenticate.as_deref()
    }
}

impl fmt::Debug for ProviderReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderReply")
            .field("has_error", &self.error.is_some())
            .field("has_description", &self.description.is_some())
            .field("has_www_authenticate", &self.www_authenticate.is_some())
            .finish()
    }
}

fn sanitize(value: &str) -> Option<String> {
    let value = value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(128)
        .collect::<String>();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}
