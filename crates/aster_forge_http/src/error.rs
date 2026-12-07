//! Forge-owned errors over reqwest's (#389).
//!
//! The crate's request and response types are reqwest's and `http`'s on purpose: it wraps reqwest.
//! Its *error* types are its own, so a reqwest major upgrade is not a Forge breaking change. Each
//! keeps reqwest's error private, without the request URL (which can carry a credential), and
//! reachable only as its `source()`, typed `&dyn Error`; `Display` and `Debug` are fixed text
//! with at most the kind.

use std::fmt;

/// What kind of transport failure an [`HttpTransportError`] is, from reqwest's own flags (never
/// its text). The crate's one classification: an observer's
/// [`HttpOutcome::Failed`](crate::HttpOutcome::Failed) carries it too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpTransportKind {
    /// A deadline elapsed: the connect, read or total timeout.
    Timeout,
    /// Connecting failed (DNS, TCP, TLS or proxy handshake) before the request was sent.
    Connect,
    /// The request could not be built from its parts. Nothing was sent.
    Request,
    /// Any other failure reqwest reports: the connection broke or closed before the response
    /// completed, the response body stream failed, or another error after connecting.
    Exchange,
}

impl HttpTransportKind {
    /// Classifies reqwest's error by its flags; a timeout wins over a connect failure.
    pub(crate) fn of(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else if error.is_connect() {
            Self::Connect
        } else if error.is_builder() {
            Self::Request
        } else {
            Self::Exchange
        }
    }
}

/// A transport failure: its [`HttpTransportKind`], with reqwest's error (its URL removed) as the
/// `source()`.
pub struct HttpTransportError {
    kind: HttpTransportKind,
    raw: reqwest::Error,
}

/// Classifies reqwest's error with the crate's one classifier and drops its URL. Use it on the
/// `reqwest::Error` that [`HttpClient::execute`](crate::HttpClient::execute) and
/// [`HttpRequestBuilder::send`](crate::HttpRequestBuilder::send) return, to branch on
/// [`HttpTransportError::kind`] instead of reqwest's own flags.
impl From<reqwest::Error> for HttpTransportError {
    fn from(error: reqwest::Error) -> Self {
        let raw = error.without_url();
        Self {
            kind: HttpTransportKind::of(&raw),
            raw,
        }
    }
}

impl HttpTransportError {
    /// The kind of failure.
    #[must_use]
    pub const fn kind(&self) -> HttpTransportKind {
        self.kind
    }
}

impl fmt::Display for HttpTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self.kind {
            HttpTransportKind::Timeout => "the HTTP request timed out",
            HttpTransportKind::Connect => "the HTTP connection failed",
            HttpTransportKind::Request => "the HTTP request could not be built",
            HttpTransportKind::Exchange => "the HTTP exchange failed",
        })
    }
}

impl fmt::Debug for HttpTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpTransportError")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for HttpTransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.raw)
    }
}

/// Why [`HttpClientBuilder::build`](crate::HttpClientBuilder::build) or `build_blocking` made no
/// client: reqwest refused the configuration (its error is the `source()`). No request was sent.
pub struct HttpClientBuildError {
    raw: reqwest::Error,
}

impl HttpClientBuildError {
    pub(crate) fn new(error: reqwest::Error) -> Self {
        Self {
            raw: error.without_url(),
        }
    }
}

impl fmt::Display for HttpClientBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the HTTP client could not be configured")
    }
}

impl fmt::Debug for HttpClientBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpClientBuildError")
            .finish_non_exhaustive()
    }
}

impl std::error::Error for HttpClientBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.raw)
    }
}

#[cfg(test)]
mod tests;
