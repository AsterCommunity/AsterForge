//! Request ids: a UUID v4 per request, kept in the request and echoed in the response.
//!
//! Both adapters generate the id the same way ([`RequestId::generate`]), store the one
//! [`RequestId`] type in the request's extensions, and echo it in `X-Request-ID`.

#[cfg(feature = "actix")]
pub mod actix;
#[cfg(feature = "axum")]
pub mod axum;

/// The response header that echoes the request id.
pub(crate) const REQUEST_ID_HEADER: &str = "x-request-id";

/// The server-generated id of one request: a UUID v4, never taken from the client. Both
/// adapters store it in the request's extensions; read it with [`Self::as_str`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestId(String);

impl RequestId {
    /// A new random id.
    #[must_use]
    pub(crate) fn generate() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// The id as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
