//! Errors of the shared captcha drivers (#307).

use crate::CaptchaKind;

/// Result type returned by captcha driver helpers.
pub type Result<T> = std::result::Result<T, CaptchaProviderError>;

/// Why a provider setting or a submitted value is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CaptchaFieldProblem {
    /// The value is empty, or only whitespace.
    #[error("must not be empty")]
    Empty,
    /// The value contains whitespace.
    #[error("must not contain whitespace")]
    ContainsWhitespace,
}

/// A captcha driver failed, in a form safe to log and to map into a product's error type.
///
/// `Display` is fixed text with code-chosen field names, kinds and HTTP status codes only: never
/// a token, a secret, the provider's reply text or a URL. Products map the variants into their
/// own error type; the kernel reports any provider failure to its caller as unavailable.
#[derive(Debug, thiserror::Error)]
pub enum CaptchaProviderError {
    /// A provider setting is refused.
    #[error("{field} {problem}")]
    InvalidInput {
        /// The setting, as the API names it (`site_key`, `secret_key`).
        field: &'static str,
        /// Why it was refused.
        problem: CaptchaFieldProblem,
    },
    /// The provider configuration needs an `https` endpoint, but `aster_forge_http` was built
    /// without a TLS backend; the source names the feature to enable.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider requires TLS, which this build lacks")]
    Tls(#[source] aster_forge_tls::TlsNotCompiled),
    /// The provider's fallback HTTP client could not be built.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider HTTP client could not be built")]
    HttpClient(#[source] aster_forge_http::HttpClientBuildError),
    /// The image renderer could not encode a challenge.
    #[error("the captcha image could not be rendered")]
    Render(#[source] ImageRenderError),
    /// The verification endpoint answered with a non-success HTTP status.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider answered HTTP {status}")]
    HttpStatus {
        /// The HTTP status code.
        status: u16,
    },
    /// The verification reply was longer than the driver reads.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider reply exceeds {limit} bytes")]
    ResponseTooLarge {
        /// The limit in bytes.
        limit: usize,
    },
    /// The verification reply is not the expected JSON document.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider reply is not a valid verification document")]
    InvalidResponse,
    /// The verification request did not complete: transport, timeout, or response body.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider request failed")]
    Transport(#[source] CaptchaTransportError),
    /// The provider reported its own failure (an internal error, a rejected or missing secret, a
    /// malformed request), not an invalid token.
    #[cfg(feature = "turnstile")]
    #[error("the captcha provider refused the verification: {reason}")]
    ProviderRefused {
        /// What the provider reported.
        reason: CaptchaRefusalReason,
    },
}

/// Why a provider refused a verification for provider-side reasons (Turnstile `error-codes`).
#[cfg(feature = "turnstile")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CaptchaRefusalReason {
    /// The provider had an internal error; retry later.
    #[error("provider internal error")]
    InternalError,
    /// The configured secret key is invalid or expired.
    #[error("configured secret key is invalid or expired")]
    InvalidSecret,
    /// The request omitted the secret key.
    #[error("secret key is missing")]
    MissingSecret,
    /// The request was malformed.
    #[error("request is malformed")]
    BadRequest,
    /// The configured site key and secret key do not match.
    #[error("site key and secret key do not match")]
    SecretMismatch,
    /// A provider code this driver does not know.
    #[error("unknown provider error")]
    Unknown,
}

impl CaptchaProviderError {
    /// The variant as a static `snake_case` name, for DEBUG events.
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "invalid_input",
            #[cfg(feature = "turnstile")]
            Self::Tls(_) => "tls",
            #[cfg(feature = "turnstile")]
            Self::HttpClient(_) => "http_client",
            Self::Render(_) => "render",
            #[cfg(feature = "turnstile")]
            Self::HttpStatus { .. } => "http_status",
            #[cfg(feature = "turnstile")]
            Self::ResponseTooLarge { .. } => "response_too_large",
            #[cfg(feature = "turnstile")]
            Self::InvalidResponse => "invalid_response",
            #[cfg(feature = "turnstile")]
            Self::Transport(_) => "transport",
            #[cfg(feature = "turnstile")]
            Self::ProviderRefused { .. } => "provider_refused",
        }
    }
}

/// The image renderer's failure: captcha-rs's classification, without its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImageRenderError {
    /// The renderer's font data or parameters were refused.
    #[error("the captcha renderer refused its parameters")]
    InvalidParameter,
    /// Encoding the JPEG data URI failed.
    #[error("the captcha image could not be encoded")]
    Encoding,
    /// The renderer reported another failure (I/O or the system clock).
    #[error("the captcha renderer failed")]
    Other,
}

/// A transport failure of a verification request, flattened so the public error names no
/// third-party type.
#[cfg(feature = "turnstile")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CaptchaTransportError {
    /// The request timed out.
    #[error("the captcha provider request timed out")]
    Timeout,
    /// Connecting to the provider failed.
    #[error("the captcha provider connection failed")]
    Connect,
    /// The request could not be built.
    #[error("the captcha provider request could not be built")]
    Request,
    /// The exchange broke or the response body could not be read.
    #[error("the captcha provider exchange failed")]
    Exchange,
}

#[cfg(feature = "turnstile")]
impl From<aster_forge_http::HttpTransportError> for CaptchaTransportError {
    fn from(error: aster_forge_http::HttpTransportError) -> Self {
        use aster_forge_http::HttpTransportKind;
        match error.kind() {
            HttpTransportKind::Timeout => Self::Timeout,
            HttpTransportKind::Connect => Self::Connect,
            HttpTransportKind::Request => Self::Request,
            HttpTransportKind::Exchange => Self::Exchange,
        }
    }
}

/// What a provider's verification answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The answer or token is accepted.
    Accepted,
    /// The answer or token is refused.
    Rejected,
}

/// One rendered image challenge and its answer: the answer is secret.
#[derive(Clone)]
pub struct IssuedImage {
    answer: String,
    data_uri: String,
}

impl IssuedImage {
    /// An image with its answer and data URI.
    #[must_use]
    pub fn new(answer: impl Into<String>, data_uri: impl Into<String>) -> Self {
        Self {
            answer: answer.into(),
            data_uri: data_uri.into(),
        }
    }

    /// The expected answer, as the renderer generated it.
    #[must_use]
    pub fn answer(&self) -> &str {
        &self.answer
    }

    /// The image as a `data:image/jpeg;base64,...` URI.
    #[must_use]
    pub fn data_uri(&self) -> &str {
        &self.data_uri
    }

    /// The MIME type of [`Self::data_uri`]: `image/jpeg`.
    #[must_use]
    pub const fn mime(&self) -> &'static str {
        "image/jpeg"
    }
}

impl std::fmt::Debug for IssuedImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedImage")
            .field("mime", &self.mime())
            .field("data_uri_len", &self.data_uri.len())
            .finish_non_exhaustive()
    }
}

/// What the browser must render for a captcha kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptchaPresentation {
    /// The product's challenge endpoint returns an image.
    Image,
    /// The browser mounts the kind's widget with this public site key.
    Widget {
        /// The captcha kind.
        kind: CaptchaKind,
        /// The public site key.
        site_key: String,
    },
}
