//! Transport-neutral `WebDAV` response model and download response planning.

use aster_forge_logging::FailureEdge;
use aster_forge_utils::http_range::HttpByteRange;
use bytes::Bytes;
use http::header::{ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_RANGE, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::wire::multistatus::DavMultiStatusStream;
use crate::{
    discovery::capability::{DavCapabilityPlanError, DavCapabilitySnapshot, DavMethodGateError},
    methods::conditional::DavConditionalPlanError,
    ports::backend::{DavBackendError, DavBackendErrorKind, DavContentStream},
    wire::headers::{DavIfEvaluationError, DavProtocolError, DavProtocolErrorKind},
    wire::request::DavMethod,
    wire::xml::response::{DavErrorCondition, dav_error_element},
    wire::xml::{DavXmlElement, DavXmlError},
};

mod download;
mod multipart;

pub use download::{
    DavDownloadMethod, plan_download_response, plan_download_response_with_multi_range,
};

/// Failure while enforcing a request body policy in the transport adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavBodyError {
    /// The request body stream failed before completion.
    #[error("failed to read WebDAV request body")]
    ReadFailed,
    /// The body exceeded the limit configured by the body policy.
    #[error("WebDAV request body is too large")]
    BodyTooLarge,
    /// The selected method contract does not accept a request body.
    #[error("WebDAV method does not accept a request body")]
    BodyNotAllowed,
}

/// Whether a successful GET/HEAD response needs content from the product backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavDownloadBody {
    /// The response has no body because it is a HEAD, 304, or 416 response.
    Empty,
    /// Stream the complete representation with its planned output length.
    Full {
        /// Exact `Content-Length` the transport must emit for the representation.
        expected_length: u64,
    },
    /// Stream only the selected representation range.
    Range(HttpByteRange),
    /// Stream the selected ranges with RFC 9110 `multipart/byteranges` framing.
    Multipart(DavMultipartDownloadPlan),
}

/// Hard bounds applied before any multi-range backend stream is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavMultiRangeLimits {
    /// Maximum serialized size accepted for the raw `Range` header before parsing.
    pub maximum_header_bytes: usize,
    /// Maximum raw range specs accepted before coalescing allocates its result.
    ///
    /// Coalescing preserves request order and has superlinear worst-case CPU cost. Products must
    /// choose this bound explicitly; raising it can significantly increase per-request work and
    /// there is no implicit fallback limit.
    pub maximum_raw_ranges: usize,
    /// Maximum number of backend ranges kept after coalescing.
    pub maximum_segments: usize,
    /// Maximum total representation bytes the selected ranges may cover.
    pub maximum_aggregate_bytes: u64,
    /// Maximum backend range-open operations one multipart response may issue.
    pub maximum_backend_opens: usize,
}

impl DavMultiRangeLimits {
    /// Creates limits from product-configured values.
    ///
    #[must_use]
    pub const fn new(
        maximum_header_bytes: usize,
        maximum_raw_ranges: usize,
        maximum_segments: usize,
        maximum_aggregate_bytes: u64,
        maximum_backend_opens: usize,
    ) -> Self {
        Self {
            maximum_header_bytes,
            maximum_raw_ranges,
            maximum_segments,
            maximum_aggregate_bytes,
            maximum_backend_opens,
        }
    }
}

/// Stable response policy when an otherwise valid multi-range request exceeds a hard bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavRangeLimitBehavior {
    /// Ignore `Range` and serve the complete representation with `200 OK`.
    IgnoreRange,
    /// Reject the selected range-set with `416 Range Not Satisfiable`.
    RangeNotSatisfiable,
}

/// Explicit policy that enables bounded multi-range response planning for one resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavMultiRangePolicy {
    /// Hard bounds enforced before any backend stream is opened.
    pub limits: DavMultiRangeLimits,
    /// Merge overlap, adjacency, and gaps no larger than this number of representation bytes.
    pub coalesce_gap_bytes: u64,
    /// Response policy applied when a valid request exceeds a configured limit.
    pub limit_behavior: DavRangeLimitBehavior,
}

impl DavMultiRangePolicy {
    /// Creates a multi-range policy from product-configured limits and behavior.
    ///
    #[must_use]
    pub const fn new(
        limits: DavMultiRangeLimits,
        coalesce_gap_bytes: u64,
        limit_behavior: DavRangeLimitBehavior,
    ) -> Self {
        Self {
            limits,
            coalesce_gap_bytes,
            limit_behavior,
        }
    }
}

/// One final backend range and its framing location in a multipart plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMultipartSegmentPlan {
    range: HttpByteRange,
    frame_start: usize,
    frame_end: usize,
}

impl DavMultipartSegmentPlan {
    /// Returns the backend range served by this segment.
    #[must_use]
    pub const fn range(&self) -> HttpByteRange {
        self.range
    }
}

/// Bounded multipart framing and final backend range-open plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMultipartDownloadPlan {
    requested_range_count: usize,
    selected_length: u64,
    expected_length: u64,
    segments: Vec<DavMultipartSegmentPlan>,
    framing: Bytes,
    closing_start: usize,
}

impl DavMultipartDownloadPlan {
    /// Returns the sender's non-empty raw range-spec count.
    #[must_use]
    pub const fn requested_range_count(&self) -> usize {
        self.requested_range_count
    }

    /// Returns the final coalesced range-open plans in response order.
    #[must_use]
    pub fn segments(&self) -> &[DavMultipartSegmentPlan] {
        &self.segments
    }

    /// Returns the total representation bytes selected across all final segments.
    #[must_use]
    pub const fn selected_length(&self) -> u64 {
        self.selected_length
    }

    /// Returns the exact multipart body length, including framing.
    #[must_use]
    pub const fn expected_length(&self) -> u64 {
        self.expected_length
    }
}

/// A complete response shell plus the read selected by the protocol layer.
pub struct DavDownloadPlan<R> {
    /// Transport-neutral response shell with status and headers ready to emit.
    pub response: DavResponse,
    /// The bytes that belong to the response.
    pub download: DavPlannedDownload<R>,
}

/// The read a response needs, bound to the representation its headers were planned from.
pub struct DavPlannedDownload<R> {
    representation: R,
    body: DavDownloadBody,
}

impl<R> DavPlannedDownload<R> {
    /// Returns the representation the response describes.
    #[must_use]
    pub const fn representation(&self) -> &R {
        &self.representation
    }

    /// Returns which bytes [`Self::open`] will open.
    #[must_use]
    pub const fn body(&self) -> &DavDownloadBody {
        &self.body
    }
}

/// Failure while building a product-neutral download response plan.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavDownloadPlanError {
    /// The request head violated a protocol contract while parsing download inputs.
    #[error(transparent)]
    Protocol(#[from] DavProtocolError),
    /// Representation metadata, such as content length, was structurally invalid.
    #[error("invalid WebDAV download representation metadata")]
    InvalidRepresentation,
}

/// `WebDAV` response body before transport adaptation.
pub enum DavResponseBody {
    /// No body, as produced for HEAD, 304, and other bodyless responses.
    Empty,
    /// A fully buffered body.
    Bytes(Bytes),
    /// A streaming representation body owned by the product adapter.
    Stream(DavContentStream),
    /// An incremental `207 Multi-Status` XML body.
    MultiStatus(DavMultiStatusStream),
}

/// Status, headers, and body produced by the protocol layer.
pub struct DavResponse {
    /// HTTP status the transport must emit unchanged.
    pub status: StatusCode,
    /// Headers the transport must emit in order, including content type and caching.
    pub headers: HeaderMap,
    /// Body form selected for this response.
    pub body: DavResponseBody,
}

impl DavResponse {
    /// Creates an empty response.
    #[must_use]
    pub fn empty(status: StatusCode) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: DavResponseBody::Empty,
        }
    }

    /// Creates a byte response.
    #[must_use]
    pub fn bytes(status: StatusCode, body: impl Into<Bytes>) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: DavResponseBody::Bytes(body.into()),
        }
    }
}

pub(crate) fn xml_document_response(
    status: StatusCode,
    root: &DavXmlElement,
) -> Result<DavResponse, DavXmlError> {
    let mut response = DavResponse::bytes(status, root.to_bytes()?);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    if status.is_client_error() || status.is_server_error() {
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    Ok(response)
}

pub(crate) fn text_document_response(status: StatusCode, body: impl Into<String>) -> DavResponse {
    let mut response = DavResponse::bytes(status, body.into());
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if status.is_client_error() || status.is_server_error() {
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

pub(crate) fn xml_request_error_response(
    error: DavXmlError,
    invalid_grammar_message: &'static str,
) -> Result<DavResponse, DavXmlError> {
    match error {
        DavXmlError::ExternalEntity => xml_document_response(
            StatusCode::FORBIDDEN,
            &dav_error_element(&DavErrorCondition::NoExternalEntities),
        ),
        DavXmlError::TooLarge => Ok(text_document_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "WebDAV XML body too large",
        )),
        DavXmlError::TooDeep | DavXmlError::Malformed => Ok(text_document_response(
            StatusCode::BAD_REQUEST,
            "Invalid XML body",
        )),
        DavXmlError::InvalidGrammar => Ok(text_document_response(
            StatusCode::BAD_REQUEST,
            invalid_grammar_message,
        )),
    }
}

/// Maps a protocol parsing/precondition failure to its transport-neutral response.
#[must_use]
pub fn protocol_error_response(error: &DavProtocolError) -> DavResponse {
    match error.kind() {
        DavProtocolErrorKind::BadRequest => text_document_response(error.status(), error.message()),
        DavProtocolErrorKind::PreconditionFailed => no_store_empty_response(error.status()),
        DavProtocolErrorKind::PropfindFiniteDepth => propfind_finite_depth_xml_response()
            .unwrap_or_else(|_| text_document_response(error.status(), error.message())),
    }
}

/// Builds the RFC 4918 §9.1.1 finite-depth precondition response.
pub(crate) fn propfind_finite_depth_xml_response() -> Result<DavResponse, DavXmlError> {
    xml_document_response(
        StatusCode::FORBIDDEN,
        &dav_error_element(&DavErrorCondition::PropfindFiniteDepth),
    )
}

/// Maps a failed `If` header evaluation to its response: 412 for a header that evaluated to false
/// ([RFC 4918 §10.4.1](https://www.rfc-editor.org/rfc/rfc4918#section-10.4.1)), 400 for a malformed
/// one, and the backend's status when the state it names could not be read.
#[must_use]
pub fn if_evaluation_error_response(error: &DavIfEvaluationError) -> DavResponse {
    match error {
        DavIfEvaluationError::Protocol(error) => protocol_error_response(error),
        DavIfEvaluationError::Backend(error) => backend_error_response(error),
    }
}

/// Maps conditional request parsing or representation failures to a response.
#[must_use]
pub fn conditional_plan_error_response(error: &DavConditionalPlanError) -> DavResponse {
    match error {
        DavConditionalPlanError::Protocol(error) => protocol_error_response(error),
        DavConditionalPlanError::InvalidRepresentation => {
            no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Answers a declaration that [`plan_capabilities`](crate::discovery::capability::plan_capabilities)
/// refused: 500, since a product's declarations are static facts and a refused one is its bug.
///
/// The first refusal of a run is logged at ERROR with the rule it broke, later ones at DEBUG, so
/// a misconfigured resource kind does not flood the log. A product that calls
/// [`validate_capabilities`](crate::discovery::capability::validate_capabilities) at startup and
/// on reload never gets here.
#[must_use]
pub fn capability_plan_error_response(error: &DavCapabilityPlanError) -> DavResponse {
    static REFUSED: FailureEdge = FailureEdge::new();
    if REFUSED.failed() == aster_forge_logging::FailureRun::Started {
        aster_forge_logging::error!(
            error = error as &dyn std::error::Error,
            "a WebDAV capability declaration was refused; requests to this resource answer 500"
        );
    } else {
        aster_forge_logging::debug!(
            error = error as &dyn std::error::Error,
            "a WebDAV capability declaration was refused"
        );
    }
    no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
}

/// Maps a classified product backend failure to the `WebDAV` status contract.
#[must_use]
pub fn backend_error_response(error: &DavBackendError) -> DavResponse {
    let status = match error.kind {
        // RFC 4331 §6: a 507 for an exceeded quota "SHOULD include an XML error body ... with the
        // appropriate precondition tag", here `DAV:quota-not-exceeded`.
        DavBackendErrorKind::QuotaExceeded => {
            return quota_exceeded_response();
        }
        DavBackendErrorKind::NotFound => StatusCode::NOT_FOUND,
        DavBackendErrorKind::Forbidden => StatusCode::FORBIDDEN,
        DavBackendErrorKind::Conflict | DavBackendErrorKind::AlreadyExists => StatusCode::CONFLICT,
        // RFC 4918 §11.5 with no RFC 4331 precondition: a server limit, not quota or disk.
        DavBackendErrorKind::StorageLimit => StatusCode::INSUFFICIENT_STORAGE,
        DavBackendErrorKind::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        DavBackendErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
        DavBackendErrorKind::Unsupported => StatusCode::METHOD_NOT_ALLOWED,
        DavBackendErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    };
    no_store_empty_response(status)
}

/// 507 with `<D:error><D:quota-not-exceeded/></D:error>`
/// ([RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6)).
pub(crate) fn quota_exceeded_response() -> DavResponse {
    xml_document_response(
        StatusCode::INSUFFICIENT_STORAGE,
        &dav_error_element(&DavErrorCondition::QuotaNotExceeded),
    )
    .unwrap_or_else(|_| no_store_empty_response(StatusCode::INSUFFICIENT_STORAGE))
}

pub(crate) fn no_store_empty_response(status: StatusCode) -> DavResponse {
    let mut response = DavResponse::empty(status);
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Builds the response to a DAV `OPTIONS` request.
#[must_use]
pub fn options_response(snapshot: &DavCapabilitySnapshot) -> DavResponse {
    let mut response = DavResponse::empty(StatusCode::OK);
    response
        .headers
        .insert(ALLOW, snapshot.allow_header().clone());
    if let Some(dav) = snapshot.dav_header() {
        response.headers.insert("DAV", dav.clone());
    }
    if let Some(dasl) = snapshot.dasl_header() {
        response.headers.insert("DASL", dasl.clone());
    }
    if let Some(accept_patch) = snapshot.accept_patch_header() {
        response
            .headers
            .insert("Accept-Patch", accept_patch.clone());
    }
    if snapshot.has_ms_author_via() {
        response
            .headers
            .insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    }
    response
}

/// Builds the response for an unsupported HTTP/WebDAV method.
#[must_use]
pub fn method_not_allowed_response(snapshot: &DavCapabilitySnapshot) -> DavResponse {
    let mut response = DavResponse::empty(StatusCode::METHOD_NOT_ALLOWED);
    response
        .headers
        .insert(ALLOW, snapshot.allow_header().clone());
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Gates known and unknown methods through the snapshot's protocol dispatch projection.
///
/// # Errors
///
/// Returns [`DavMethodGateError`] when the method is unknown or disallowed by the snapshot.
pub fn gate_method(
    method: Option<DavMethod>,
    snapshot: &DavCapabilitySnapshot,
) -> Result<DavMethod, DavMethodGateError> {
    match method {
        Some(method) if snapshot.dispatches(method) => Ok(method),
        Some(_) | None => Err(DavMethodGateError::MethodNotAllowed),
    }
}

/// Builds the protocol response for a transport body-policy failure.
#[must_use]
pub fn body_error_response(error: DavBodyError) -> DavResponse {
    let (status, body) = match error {
        DavBodyError::ReadFailed => (StatusCode::BAD_REQUEST, Some("Failed to read request body")),
        DavBodyError::BodyTooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Some("WebDAV request body too large"),
        ),
        DavBodyError::BodyNotAllowed => (StatusCode::UNSUPPORTED_MEDIA_TYPE, None),
    };
    let mut response = match body {
        Some(body) => DavResponse::bytes(status, body),
        None => DavResponse::empty(status),
    };
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if body.is_some() {
        response.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
    }
    response
}

/// Builds the response required when a byte range cannot be served.
#[must_use]
pub fn range_not_satisfiable_response(content_length: u64) -> DavResponse {
    let mut response = DavResponse::empty(StatusCode::RANGE_NOT_SATISFIABLE);
    response.headers.insert(
        CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes */{content_length}"))
            .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
    );
    response
        .headers
        .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use http::StatusCode;
    use http::header::{CACHE_CONTROL, CONTENT_TYPE};

    use super::{DavResponseBody, text_document_response};

    #[test]
    fn text_document_response_has_explicit_success_and_server_error_cache_policy() {
        let response = text_document_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");

        assert_eq!(
            response.headers.get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert_eq!(
            response.headers.get(CONTENT_TYPE),
            Some(&HeaderValue::from_static("text/plain; charset=utf-8"))
        );
        assert!(matches!(
            response.body,
            DavResponseBody::Bytes(ref body) if body == "Internal error"
        ));

        let success = text_document_response(StatusCode::OK, "OK");
        assert!(success.headers.get(CACHE_CONTROL).is_none());
    }
}
