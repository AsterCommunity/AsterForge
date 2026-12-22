//! Optional Axum transport adapter for the `WebDAV` protocol model.

use axum::{
    body::Body,
    extract::Request,
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use http_body_util::LengthLimitError;

use crate::{
    wire::headers::{DavPropfindDepthPolicy, DavProtocolError},
    wire::request::{DavBodyPolicy, DavMethod, DavRequestHead, DavRequestOrigin, DavRequestTarget},
    wire::response::{DavBodyError, DavResponse, DavResponseBody},
};

/// Request body prepared according to the selected `WebDAV` method contract.
pub enum DavPreparedBody {
    /// The method contract requires no request body; nothing was read.
    None,
    /// XML bytes collected and validated under the method's body policy.
    Xml(Vec<u8>),
    /// Opaque bytes collected under a bounded body policy.
    Bytes(Vec<u8>),
}

impl DavPreparedBody {
    /// Returns the collected XML bytes, or an empty slice for bodyless methods.
    #[must_use]
    pub fn xml(&self) -> &[u8] {
        match self {
            Self::None | Self::Bytes(_) => &[],
            Self::Xml(body) => body,
        }
    }

    /// Returns collected opaque bytes, or an empty slice for other body policies.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(body) => body,
            Self::None | Self::Xml(_) => &[],
        }
    }
}

/// Parses an Axum request into the transport-neutral request head, as
/// [`crate::transport::actix::request_head`] does for Actix.
///
/// `origin` is the product's configured origin, if it has one; without it the request's own
/// target authority or `Host` gives it. `Forwarded` and `X-Forwarded-*` are never read
/// ([`DavRequestOrigin`]). `propfind_depth` is the product's choice for `PROPFIND Depth:
/// infinity`; [`DavPropfindDepthPolicy::FiniteOnly`] refuses it with `403
/// DAV:propfind-finite-depth`.
///
/// # Errors
///
/// Returns [`DavProtocolError`] when the URI, the `Host`, the mount path or the headers are
/// invalid, or when `PROPFIND Depth: infinity` is refused.
pub fn request_head(
    request: &Request,
    mount_path: &str,
    origin: Option<&DavRequestOrigin>,
    propfind_depth: DavPropfindDepthPolicy,
) -> Result<Option<DavRequestHead>, DavProtocolError> {
    let target = request_target(request, mount_path, origin)?;
    let Some(method) = DavMethod::from_name(request.method().as_str()) else {
        return Ok(None);
    };
    let headers = convert_header_map(request.headers())?;
    DavRequestHead::parse_known_method(method, &target, &headers, propfind_depth).map(Some)
}

/// Parses the request target before resolving whether the HTTP method is known to Forge.
///
/// `origin` is the product's configured origin, if it has one; without it the request's own
/// target authority or `Host` gives it. `Forwarded` and `X-Forwarded-*` are never read
/// ([`DavRequestOrigin`]).
///
/// # Errors
///
/// Returns [`DavProtocolError`] when the URI, the `Host` or the mount-relative target is invalid.
pub fn request_target<'a>(
    request: &Request,
    mount_path: &'a str,
    origin: Option<&DavRequestOrigin>,
) -> Result<DavRequestTarget<'a>, DavProtocolError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "an unparsable target is the fixed 400 message; `InvalidUri` only says the URI is \
                  invalid"
    )]
    let uri: Uri = request
        .uri()
        .to_string()
        .parse()
        .map_err(|_| DavProtocolError::bad_request("Invalid request URI"))?;
    // Axum does not report whether the listener is TLS: an HTTP/2 target carries its scheme,
    // and an HTTP/1.1 origin-form target without a configured origin is `http`.
    let origin = crate::wire::request::request_origin(
        origin,
        &uri,
        request
            .headers()
            .get_all(http::header::HOST)
            .iter()
            .map(HeaderValue::as_bytes),
        http::uri::Scheme::HTTP,
    )?;
    DavRequestHead::parse_target(&uri, mount_path, &origin)
}

/// Converts a transport-neutral `WebDAV` response into an Axum response, streaming
/// bytes and multistatus bodies through the Axum body writer.
pub fn into_response(response: DavResponse) -> Response {
    let mut builder = Response::builder().status(response.status);
    for (name, value) in &response.headers {
        builder = builder.header(name, value);
    }
    let body = match response.body {
        DavResponseBody::Empty => Body::empty(),
        DavResponseBody::Bytes(body) => Body::from(body),
        DavResponseBody::Stream(stream) => {
            Body::from_stream(stream.map(|item| item.map_err(std::io::Error::other)))
        }
        DavResponseBody::MultiStatus(stream) => {
            Body::from_stream(stream.map(|item| item.map_err(std::io::Error::other)))
        }
    };
    builder.body(body).unwrap_or_else(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "invalid WebDAV response").into_response()
    })
}

#[must_use]
/// Maps a protocol error into an Axum response.
pub fn protocol_error_response(error: &DavProtocolError) -> Response {
    into_response(crate::wire::response::protocol_error_response(error))
}

/// Copies headers into the transport-neutral `http` map.
///
/// # Errors
///
/// Returns a protocol error when a header cannot be represented.
pub fn convert_header_map(source: &HeaderMap) -> Result<HeaderMap, DavProtocolError> {
    let mut headers = HeaderMap::with_capacity(source.len());
    for (name, value) in source {
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            // The `http` crate's errors only say the name or value is invalid; the 400 is fixed.
            return Err(DavProtocolError::bad_request("Invalid request header"));
        };
        headers.append(name, value);
    }
    Ok(headers)
}

/// The request content of a method whose body policy is [`DavBodyPolicy::Stream`], as the
/// stream [`crate::methods::put::put`] writes. A body that fails to read ends it with
/// [`DavBodyError::ReadFailed`]; one over a length limit layer with
/// [`DavBodyError::BodyTooLarge`], as [`prepare_request_body`] reports it.
pub fn body_stream(body: Body) -> impl futures::Stream<Item = Result<bytes::Bytes, DavBodyError>> {
    body.into_data_stream().map(|chunk| {
        chunk.map_err(|error| {
            if is_length_limit_error(&error) {
                DavBodyError::BodyTooLarge
            } else {
                DavBodyError::ReadFailed
            }
        })
    })
}

/// Collects a request body according to the selected bounded body policy.
///
/// The limit is enforced while the body streams in: a body of exactly `maximum` bytes is
/// accepted, and the chunk that would take it past `maximum` ends the read with
/// [`DavBodyError::BodyTooLarge`] without buffering the rest. A forbidden body is rejected at
/// its first non-empty chunk.
///
/// A read error is classified by its type, never by its text. When a limit applied upstream of
/// this adapter cuts the body off first (an [`http_body_util::Limited`] body, as installed by
/// axum's `RequestExt::with_limited_body` under `DefaultBodyLimit` or by
/// `tower_http::limit::RequestBodyLimitLayer`), its [`LengthLimitError`] is found in the error's
/// source chain and reported as [`DavBodyError::BodyTooLarge`], or as
/// [`DavBodyError::BodyNotAllowed`] under the `Empty` policy, because that limit only trips on
/// body data. Every other read error is [`DavBodyError::ReadFailed`].
///
/// # Errors
///
/// Returns a body error when reading fails, the limit is exceeded, or a body is forbidden.
pub async fn prepare_request_body(
    policy: DavBodyPolicy,
    request: Request,
) -> Result<DavPreparedBody, DavBodyError> {
    match policy {
        DavBodyPolicy::Empty => ensure_empty_body(request.into_body())
            .await
            .map(|()| DavPreparedBody::None),
        DavBodyPolicy::BoundedXml { maximum } => collect_bounded_body(request.into_body(), maximum)
            .await
            .map(DavPreparedBody::Xml),
        DavBodyPolicy::Bounded { maximum } => collect_bounded_body(request.into_body(), maximum)
            .await
            .map(DavPreparedBody::Bytes),
        DavBodyPolicy::Stream | DavBodyPolicy::Unused => Ok(DavPreparedBody::None),
    }
}

/// Rejects the first non-empty body chunk without buffering the remaining body.
///
/// A body over a length limit layer is [`DavBodyError::BodyNotAllowed`]: that limit only trips
/// on body data, and the method takes none, as the Actix adapter reports it.
///
/// # Errors
///
/// Returns [`DavBodyError`] when reading fails or the body is not empty.
pub async fn ensure_empty_body(body: Body) -> Result<(), DavBodyError> {
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| {
            if is_length_limit_error(&error) {
                DavBodyError::BodyNotAllowed
            } else {
                DavBodyError::ReadFailed
            }
        })?;
        if !chunk.is_empty() {
            return Err(DavBodyError::BodyNotAllowed);
        }
    }
    Ok(())
}

/// Collects a bounded request body for parsing by the protocol or product layer.
///
/// The limit is enforced while the body streams in: a body of exactly `maximum` bytes is
/// accepted, and the chunk that would take it past `maximum` ends the read with
/// [`DavBodyError::BodyTooLarge`] without buffering the rest. A forbidden body is rejected at
/// its first non-empty chunk.
///
/// # Errors
///
/// Returns [`DavBodyError`] when reading fails or the configured maximum is exceeded.
pub async fn collect_bounded_body(body: Body, maximum: usize) -> Result<Vec<u8>, DavBodyError> {
    let mut chunks = body.into_data_stream();
    let mut collected = Vec::with_capacity(maximum.min(4096));
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| {
            if is_length_limit_error(&error) {
                DavBodyError::BodyTooLarge
            } else {
                DavBodyError::ReadFailed
            }
        })?;
        let next_len = collected
            .len()
            .checked_add(chunk.len())
            .ok_or(DavBodyError::BodyTooLarge)?;
        if next_len > maximum {
            return Err(DavBodyError::BodyTooLarge);
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(collected)
}

/// Whether an upstream [`http_body_util::Limited`] body ended the read, found by type anywhere in
/// the error's source chain (axum boxes the body error once per body wrapper).
fn is_length_limit_error(error: &axum::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        if error.is::<LengthLimitError>() {
            return true;
        }
        current = error.source();
    }
    false
}
