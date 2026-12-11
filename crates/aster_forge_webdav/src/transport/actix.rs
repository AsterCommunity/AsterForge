//! Optional Actix transport adapter for the `WebDAV` protocol model.

use actix_web::http::{StatusCode as ActixStatusCode, header as actix_header};
use actix_web::{HttpRequest, HttpResponse};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, Uri};

use crate::wire::headers::DavProtocolError;
use crate::{
    discovery::capability::DavCapabilitySnapshot,
    methods::conditional::{DavConditionalPlan, DavConditionalResource},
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

/// Parses an Actix request into the transport-neutral request head, as
/// [`crate::transport::axum::request_head`] does for Axum.
///
/// `origin` is the product's configured origin, if it has one; without it the request's own
/// target authority or `Host` gives it. `Forwarded` and `X-Forwarded-*` are never read
/// ([`DavRequestOrigin`]).
///
/// # Errors
///
/// Returns [`DavProtocolError`] when the URI, the `Host`, the mount path or the headers are
/// invalid.
pub fn request_head(
    request: &HttpRequest,
    mount_path: &str,
    origin: Option<&DavRequestOrigin>,
) -> Result<Option<DavRequestHead>, DavProtocolError> {
    let request_target = request_target(request, mount_path, origin)?;
    let Some(method) = DavMethod::from_name(request.method().as_str()) else {
        return Ok(None);
    };
    let headers = convert_header_map(request.headers())?;
    DavRequestHead::parse_known_method(method, &request_target, &headers).map(Some)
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
    request: &HttpRequest,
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
    let origin = crate::wire::request::request_origin(
        origin,
        &uri,
        request
            .headers()
            .get_all(actix_web::http::header::HOST)
            .map(actix_header::HeaderValue::as_bytes),
        if request.app_config().secure() {
            http::uri::Scheme::HTTPS
        } else {
            http::uri::Scheme::HTTP
        },
    )?;
    DavRequestHead::parse_target(&uri, mount_path, &origin)
}

/// Applies the resource-aware dispatch gate to an Actix request method.
///
/// # Errors
///
/// Returns [`crate::discovery::capability::DavMethodGateError`] when the snapshot does not dispatch the request method.
pub fn gate_request_method(
    request: &HttpRequest,
    snapshot: &DavCapabilitySnapshot,
) -> Result<DavMethod, crate::discovery::capability::DavMethodGateError> {
    crate::wire::response::gate_method(DavMethod::from_name(request.method().as_str()), snapshot)
}

/// Converts a transport-neutral response into an Actix response.
pub fn into_response(response: DavResponse) -> HttpResponse {
    let status = ActixStatusCode::from_u16(response.status.as_u16())
        .unwrap_or(ActixStatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = HttpResponse::build(status);
    for (name, value) in &response.headers {
        let name = actix_header::HeaderName::from_bytes(name.as_str().as_bytes());
        let value = actix_header::HeaderValue::from_bytes(value.as_bytes());
        let (Ok(name), Ok(value)) = (name, value) else {
            // A header the framework cannot carry is a server error, as in the Axum adapter:
            // dropping it (a `Lock-Token`, an `ETag`) would change what the response means.
            return HttpResponse::InternalServerError().finish();
        };
        builder.append_header((name, value));
    }
    match response.body {
        DavResponseBody::Empty => builder.finish(),
        DavResponseBody::Bytes(body) => builder.body(body),
        DavResponseBody::Stream(stream) => streaming_response(&mut builder, stream),
        DavResponseBody::MultiStatus(stream) => streaming_response(&mut builder, stream),
    }
}

fn streaming_response<S, E>(builder: &mut actix_web::HttpResponseBuilder, stream: S) -> HttpResponse
where
    S: Stream<Item = Result<Bytes, E>> + 'static,
    E: std::error::Error + 'static,
{
    let stream = stream.map(|item| item.map_err(actix_web::error::ErrorInternalServerError));
    builder.streaming(stream)
}

/// Maps a transport-neutral protocol error into its Actix response.
#[must_use]
#[expect(
    clippy::needless_pass_by_value,
    reason = "The owned error signature composes directly with Result::map_err at the Actix \
              boundary."
)]
pub fn protocol_error_response(error: DavProtocolError) -> HttpResponse {
    into_response(crate::wire::response::protocol_error_response(&error))
}

/// Copies Actix headers into the transport-neutral map.
///
/// # Errors
///
/// Returns [`DavProtocolError`] when an Actix header cannot be represented by `http` 1.x.
pub fn converted_headers(source: &actix_header::HeaderMap) -> Result<HeaderMap, DavProtocolError> {
    convert_header_map(source)
}

/// Converts Actix headers and runs the method-aware conditional request planner.
///
/// # Errors
///
/// Returns a compact typed failure when header conversion or conditional planning fails.
pub fn plan_http_conditionals(
    headers: &actix_header::HeaderMap,
    method: DavMethod,
    resource: DavConditionalResource<'_>,
) -> Result<DavConditionalPlan, crate::methods::conditional::DavConditionalPlanError> {
    let headers = converted_headers(headers)?;
    crate::methods::conditional::plan_http_conditionals(method, &headers, resource)
}

/// Maps a refused capability declaration to Actix at the handler boundary.
#[must_use]
pub fn capability_error_response(
    error: &crate::discovery::capability::DavCapabilityPlanError,
) -> HttpResponse {
    into_response(crate::wire::response::capability_plan_error_response(error))
}

/// Maps a rejected method gate to the canonical 405 Actix response.
#[must_use]
pub fn method_gate_error_response(snapshot: &DavCapabilitySnapshot) -> HttpResponse {
    into_response(crate::wire::response::method_not_allowed_response(snapshot))
}

/// Maps conditional planning failures to Actix at the handler boundary.
#[must_use]
pub fn conditional_plan_error_response(
    error: &crate::methods::conditional::DavConditionalPlanError,
) -> HttpResponse {
    into_response(crate::wire::response::conditional_plan_error_response(
        error,
    ))
}

/// Copies Actix header types into the transport-neutral `http` 1.x map.
///
/// # Errors
///
/// Returns [`DavProtocolError`] when a header name or value cannot be converted.
pub fn convert_header_map(source: &actix_header::HeaderMap) -> Result<HeaderMap, DavProtocolError> {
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

/// Rejects the first non-empty request body chunk without buffering the remaining payload.
///
/// A payload over the transport's limit is [`DavBodyError::BodyNotAllowed`]: that limit only
/// trips on body data, and the method takes none, as the Axum adapter reports it.
///
/// # Errors
///
/// Returns [`DavBodyError`] when payload reading fails or the body is not empty.
#[expect(
    clippy::future_not_send,
    reason = "actix-web's `Payload` is `!Send`: actix runs each worker's handlers on its own \
              single-threaded runtime"
)]
pub async fn ensure_empty_body(payload: &mut actix_web::web::Payload) -> Result<(), DavBodyError> {
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|error| body_read_error(&error, DavBodyError::BodyNotAllowed))?;
        if !chunk.is_empty() {
            return Err(DavBodyError::BodyNotAllowed);
        }
    }
    Ok(())
}

/// Collects a bounded request body for parsing by the protocol or product layer.
///
/// # Errors
///
/// Returns [`DavBodyError`] when reading fails or the configured maximum is exceeded.
#[expect(
    clippy::future_not_send,
    reason = "actix-web's `Payload` is `!Send`: actix runs each worker's handlers on its own \
              single-threaded runtime"
)]
pub async fn collect_bounded_body(
    payload: &mut actix_web::web::Payload,
    maximum: usize,
) -> Result<Vec<u8>, DavBodyError> {
    let mut body = Vec::with_capacity(maximum.min(4096));
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|error| body_read_error(&error, DavBodyError::BodyTooLarge))?;
        let next_len = body
            .len()
            .checked_add(chunk.len())
            .ok_or(DavBodyError::BodyTooLarge)?;
        if next_len > maximum {
            return Err(DavBodyError::BodyTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The request content of a method whose body policy is [`DavBodyPolicy::Stream`], as the
/// stream [`crate::methods::put::put`] writes. A payload that fails to read ends it with
/// [`DavBodyError::ReadFailed`]; one over the transport's payload limit with
/// [`DavBodyError::BodyTooLarge`].
pub fn body_stream(
    payload: &mut actix_web::web::Payload,
) -> impl futures::Stream<Item = Result<bytes::Bytes, DavBodyError>> + '_ {
    payload.map(|chunk| chunk.map_err(|error| body_read_error(&error, DavBodyError::BodyTooLarge)))
}

/// The body failure of a payload read: over the transport's payload limit is `over_limit`
/// (what the reader's policy makes of a body that is too long, as in the Axum adapter), and
/// every other failure is [`DavBodyError::ReadFailed`].
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "`PayloadError` is `#[non_exhaustive]`, and its `Http2Payload` variant exists only \
              with actix-http's `http2` feature, so no list compiles in every build"
)]
fn body_read_error(
    error: &actix_web::error::PayloadError,
    over_limit: DavBodyError,
) -> DavBodyError {
    match error {
        actix_web::error::PayloadError::Overflow => over_limit,
        _ => DavBodyError::ReadFailed,
    }
}

/// Applies an already planned body policy while leaving streaming bodies untouched.
///
/// A payload over the transport's limit is [`DavBodyError::BodyTooLarge`], or
/// [`DavBodyError::BodyNotAllowed`] under the `Empty` policy, because that limit only trips on
/// body data; every other read error is [`DavBodyError::ReadFailed`]. The Axum adapter reports
/// the same.
///
/// # Errors
///
/// Returns [`DavBodyError`] when the planned body policy cannot be satisfied.
#[expect(
    clippy::future_not_send,
    reason = "actix-web's `Payload` is `!Send`: actix runs each worker's handlers on its own \
              single-threaded runtime"
)]
pub async fn prepare_request_body(
    policy: DavBodyPolicy,
    payload: &mut actix_web::web::Payload,
) -> Result<DavPreparedBody, DavBodyError> {
    match policy {
        DavBodyPolicy::Empty => ensure_empty_body(payload)
            .await
            .map(|()| DavPreparedBody::None),
        DavBodyPolicy::BoundedXml { maximum } => collect_bounded_body(payload, maximum)
            .await
            .map(DavPreparedBody::Xml),
        DavBodyPolicy::Bounded { maximum } => collect_bounded_body(payload, maximum)
            .await
            .map(DavPreparedBody::Bytes),
        DavBodyPolicy::Stream | DavBodyPolicy::Unused => Ok(DavPreparedBody::None),
    }
}
