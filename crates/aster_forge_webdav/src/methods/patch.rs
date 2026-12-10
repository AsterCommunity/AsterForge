//! RFC 5789 PATCH format dispatch and request planning.

use aster_forge_utils::http_validators;
use bytes::Bytes;
use futures::Stream;
use headers::{ContentType, Header, Mime};
use http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::methods::lock::{enforce_unlocked, write_error_response};
use crate::methods::put::{DavRangeStart, WriteCondition, write_condition, write_range};
use crate::ports::backend::{
    DavBackendErrorKind, DavLockSystem, DavMetaData, DavRequestResource, DavWriteMode,
    DavWriteOptions, DavWriteSystem,
};
use crate::ports::credential::{DavPrincipal, resolve_mutation_credentials, submitted_credentials};
use crate::wire::headers::DavTreeDepth;
use crate::wire::response::{DavBodyError, if_evaluation_error_response, no_store_empty_response};
use crate::{
    discovery::capability::{
        DavCapabilitySnapshot, DavPatchBodyPolicy, DavPatchFormat, DavPrivateUpdateRangeCapability,
        DavWritePrecondition,
    },
    methods::conditional::{
        DavConditionalOutcome, DavConditionalPlan, DavConditionalPlanError, DavConditionalResource,
        plan_http_conditionals,
    },
    wire::headers::DavProtocolError,
    wire::request::{DavBodyPolicy, DavMethod},
    wire::response::{DavResponse, method_not_allowed_response},
};

/// Selected patch format and transport policy after capability and precondition validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavPatchPlan {
    /// Declared patch document format selected by the request's Content-Type.
    pub format: &'static DavPatchFormat,
    /// Bounded body policy the transport must enforce while collecting the patch document.
    pub body_policy: DavBodyPolicy,
    /// Whether the patched resource has a stored representation before this request.
    pub resource_existed: bool,
    /// Product must apply this versioning action atomically with the patch.
    pub versioning: crate::methods::deltav::DavVersioningMethodPlan,
}

/// Failure while selecting and validating an RFC 5789 PATCH request.
#[derive(Debug, thiserror::Error)]
pub enum DavPatchPlanError {
    /// The resource is version-controlled and its versioning precondition rejected the patch.
    #[error(transparent)]
    Versioning(#[from] crate::methods::deltav::DavVersioningPrecondition),
    /// The resource exists but PATCH is not among its declared capabilities.
    #[error("PATCH is not allowed for this resource")]
    MethodNotAllowed,
    /// The request Content-Type matched no patch format declared for the resource.
    #[error("PATCH Content-Type is not supported for this resource")]
    UnsupportedMediaType,
    /// The resource contract demands a strong `If-Match` entity-tag that the request lacks.
    #[error("PATCH requires If-Match with a strong entity-tag")]
    PreconditionRequired,
    /// The request head violated a protocol contract while parsing PATCH inputs.
    #[error(transparent)]
    Protocol(#[from] DavProtocolError),
    /// An evaluated `If` or entity-tag conditional failed for the patched resource.
    #[error("PATCH request precondition failed")]
    PreconditionFailed(DavConditionalPlan),
    /// The patch representation metadata, such as position markers, was structurally invalid.
    #[error("invalid PATCH representation metadata")]
    InvalidRepresentation,
}

/// Selects a declared patch document format and applies its conditional request contract.
///
/// # Errors
///
/// Returns [`DavPatchPlanError`] when PATCH is unavailable or its media type is invalid.
pub fn plan_patch_request(
    snapshot: &DavCapabilitySnapshot,
    headers: &HeaderMap,
    resource: DavConditionalResource<'_>,
) -> Result<DavPatchPlan, DavPatchPlanError> {
    let Some(formats) = snapshot.patch_formats() else {
        return Err(DavPatchPlanError::MethodNotAllowed);
    };
    let content_type = parse_content_type(headers)?;
    let format = formats
        .iter()
        .find(|format| {
            format
                .media_type
                .parse::<Mime>()
                .is_ok_and(|supported| supported == content_type)
        })
        .ok_or(DavPatchPlanError::UnsupportedMediaType)?;

    enforce_write_precondition(format.precondition, headers).map_err(|error| match error {
        DavWritePreconditionError::Required => DavPatchPlanError::PreconditionRequired,
        DavWritePreconditionError::Protocol(error) => DavPatchPlanError::Protocol(error),
    })?;
    let conditional = plan_http_conditionals(DavMethod::Patch, headers, resource).map_err(
        |error| match error {
            DavConditionalPlanError::Protocol(error) => DavPatchPlanError::Protocol(error),
            DavConditionalPlanError::InvalidRepresentation => {
                DavPatchPlanError::InvalidRepresentation
            }
        },
    )?;
    if conditional.outcome != DavConditionalOutcome::Proceed {
        return Err(DavPatchPlanError::PreconditionFailed(conditional));
    }

    let versioning = crate::methods::deltav::plan_versioning_method(snapshot, DavMethod::Patch)?;
    let body_policy = match format.body_policy {
        DavPatchBodyPolicy::Bounded { maximum } => DavBodyPolicy::Bounded { maximum },
        DavPatchBodyPolicy::Stream => DavBodyPolicy::Stream,
    };
    Ok(DavPatchPlan {
        format,
        body_policy,
        resource_existed: resource.exists,
        versioning,
    })
}

/// Maps PATCH planning failures to the RFC 5789 response contract.
#[must_use]
pub fn patch_plan_error_response(
    error: &DavPatchPlanError,
    snapshot: &DavCapabilitySnapshot,
) -> DavResponse {
    match error {
        DavPatchPlanError::Versioning(error) => {
            crate::methods::deltav::versioning_precondition_response(snapshot, *error)
                .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        DavPatchPlanError::MethodNotAllowed => method_not_allowed_response(snapshot),
        DavPatchPlanError::UnsupportedMediaType => {
            let mut response = no_store_empty_response(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            if let Some(accept_patch) = snapshot.accept_patch_header() {
                response
                    .headers
                    .insert("Accept-Patch", accept_patch.clone());
            }
            response
        }
        DavPatchPlanError::PreconditionRequired => {
            no_store_empty_response(StatusCode::PRECONDITION_REQUIRED)
        }
        DavPatchPlanError::Protocol(error) => crate::wire::response::protocol_error_response(error),
        DavPatchPlanError::PreconditionFailed(plan) => {
            let mut response = DavResponse::empty(StatusCode::PRECONDITION_FAILED);
            response
                .headers
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            plan.apply_response_headers(response.status, &mut response.headers);
            response
        }
        DavPatchPlanError::InvalidRepresentation => {
            no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

pub(crate) enum DavWritePreconditionError {
    Required,
    Protocol(DavProtocolError),
}

pub(crate) fn enforce_write_precondition(
    policy: DavWritePrecondition,
    headers: &HeaderMap,
) -> Result<(), DavWritePreconditionError> {
    if policy == DavWritePrecondition::Optional {
        return Ok(());
    }
    match http_validators::if_match_headers_have_strong_tag(headers) {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false) | None) => Err(DavWritePreconditionError::Required),
        Err(_) => Err(DavWritePreconditionError::Protocol(
            DavProtocolError::bad_request("Invalid If-Match header"),
        )),
    }
}

fn parse_content_type(headers: &HeaderMap) -> Result<Mime, DavPatchPlanError> {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let Some(value) = values.next() else {
        return Err(DavPatchPlanError::UnsupportedMediaType);
    };
    if values.next().is_some() {
        return Err(DavPatchPlanError::UnsupportedMediaType);
    }
    let content_type = ContentType::decode(&mut std::iter::once(value))
        .map_err(|_| DavPatchPlanError::UnsupportedMediaType)?;
    Ok(content_type.into())
}

/// The media type of a sabre/dav partial update (<https://sabre.io/dav/http-patch/>).
pub const SABREDAV_PARTIAL_UPDATE: &str = "application/x-sabredav-partialupdate";

/// Runs a sabre/dav partial update: a PATCH ([RFC 5789](https://www.rfc-editor.org/rfc/rfc5789))
/// with `Content-Type: application/x-sabredav-partialupdate` and an `X-Update-Range` header, on
/// the request's resolved resource, writing `body` into the existing representation.
///
/// **This is not an RFC.** `X-Update-Range` and its media type are defined only by the sabre/dav
/// documentation, "HTTP PATCH support" (<https://sabre.io/dav/http-patch/>), which "can be used as
/// a spec for other implementors". Forge follows it as written:
///
/// - `X-Update-Range: bytes=S-E` replaces bytes S to E inclusive; both are non-negative and
///   E ≥ S, else 416; the range's length must equal `Content-Length`, else 416.
/// - `bytes=S-` writes `Content-Length` bytes from S; `bytes=-N` writes them from N bytes before
///   the end ("-1 will update the last byte"); `append` writes them at the end. A start beyond the
///   end leaves a gap that reads as zero bytes. Any other value is 400.
/// - A request without `Content-Length` is 411, another `Content-Type` 415 with `Accept-Patch`
///   (RFC 5789 §2.2), success 204.
///
/// The product declares it with [`DavPrivateUpdateRangeCapability::XUpdateRange`];
/// the snapshot then allows PATCH, lists the media type in `Accept-Patch` (RFC 5789 §3.1) and
/// `sabredav-partialupdate` in `DAV` (the compliance token sabre/dav asks for). Otherwise the
/// order is PUT's ([`crate::methods::put::put`], RFC 9110 §13.2.1): 405, 411/415/400/416, 409
/// for an unmapped target ("Conflicting state", RFC 5789 §2.2: there is no representation to
/// update) and 405 for a collection, 428 when the product requires a strong `If-Match`, 423 for
/// the resource's locks, 412 for `If` and the RFC 9110 preconditions, then
/// [`DavWriteSystem::open_range_write`] and the bytes. "Responses to this method MUST NOT be
/// cached" does not apply to PATCH, but every error is `no-store`, as for PUT.
pub async fn patch<W, L, B>(
    filesystem: &W,
    lock_system: &L,
    request: &DavRequestResource<'_, W::Target>,
    principal: DavPrincipal,
    snapshot: &DavCapabilitySnapshot,
    body: B,
    prefix: &str,
) -> DavResponse
where
    W: DavWriteSystem,
    L: DavLockSystem<Target = W::Target>,
    B: Stream<Item = Result<Bytes, DavBodyError>>,
{
    let precondition = match snapshot.writes().private_update_range {
        DavPrivateUpdateRangeCapability::XUpdateRange { precondition }
            if snapshot.allows(DavMethod::Patch) =>
        {
            precondition
        }
        _ => return method_not_allowed_response(snapshot),
    };
    let head = request.head();
    let headers = head.method_headers();
    let range = match parse_update_range(headers) {
        Ok(range) => range,
        Err(response) => return response,
    };
    let target = request.target();
    let metadata = match filesystem.metadata(target).await {
        Ok(metadata) if metadata.is_dir() => return method_not_allowed_response(snapshot),
        Ok(metadata) => metadata,
        Err(error) if error.kind == DavBackendErrorKind::NotFound => {
            return no_store_empty_response(StatusCode::CONFLICT);
        }
        Err(error) => return crate::wire::response::backend_error_response(&error),
    };
    if let Err(error) = crate::methods::deltav::plan_versioning_method(snapshot, DavMethod::Patch) {
        return patch_plan_error_response(&DavPatchPlanError::Versioning(error), snapshot);
    }
    match enforce_write_precondition(precondition, headers) {
        Ok(()) => {}
        Err(DavWritePreconditionError::Required) => {
            return no_store_empty_response(StatusCode::PRECONDITION_REQUIRED);
        }
        Err(DavWritePreconditionError::Protocol(error)) => {
            return crate::wire::response::protocol_error_response(&error);
        }
    }
    let submitted = submitted_credentials(principal.clone(), head);
    if let Err(error) = enforce_unlocked(lock_system, target, DavTreeDepth::Zero, &submitted).await
    {
        return write_error_response(prefix, &error);
    }
    let credentials =
        match resolve_mutation_credentials(principal, filesystem, lock_system, request, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return if_evaluation_error_response(&error),
        };
    let last_modified = match metadata.modified() {
        Ok(modified) => Some(modified),
        Err(error) => return crate::wire::response::backend_error_response(&error),
    };
    let etag = metadata.etag();
    let resource = DavConditionalResource {
        exists: true,
        etag: etag.as_deref(),
        last_modified,
    };
    match plan_http_conditionals(DavMethod::Patch, headers, resource) {
        Ok(plan) if plan.outcome == DavConditionalOutcome::Proceed => {}
        Ok(plan) => {
            return patch_plan_error_response(
                &DavPatchPlanError::PreconditionFailed(plan),
                snapshot,
            );
        }
        Err(error) => return crate::wire::response::conditional_plan_error_response(&error),
    }
    let mode = match write_condition(headers, head.if_header.as_ref(), true) {
        WriteCondition::ReplaceUnchanged => DavWriteMode::ReplaceUnchanged(&metadata),
        _ => DavWriteMode::ReplaceOnly,
    };
    let options = DavWriteOptions {
        expected_length: None,
        credentials,
    };
    write_range(
        filesystem,
        target,
        mode,
        options,
        range.start,
        range.length,
        body,
        prefix,
    )
    .await
}

/// A parsed `X-Update-Range` with the `Content-Length` it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UpdateRange {
    start: DavRangeStart,
    length: u64,
}

/// Parses `Content-Type`, `Content-Length` and `X-Update-Range` as sabre/dav defines them, or the
/// response for the first that fails.
fn parse_update_range(headers: &HeaderMap) -> Result<UpdateRange, DavResponse> {
    let media_type_matches = parse_content_type(headers).is_ok_and(|content_type| {
        SABREDAV_PARTIAL_UPDATE
            .parse::<Mime>()
            .is_ok_and(|expected| expected == content_type)
    });
    if !media_type_matches {
        let mut response = no_store_empty_response(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        response.headers.insert(
            "Accept-Patch",
            HeaderValue::from_static(SABREDAV_PARTIAL_UPDATE),
        );
        return Err(response);
    }
    let length = match headers.get(CONTENT_LENGTH).map(HeaderValue::to_str) {
        None => return Err(no_store_empty_response(StatusCode::LENGTH_REQUIRED)),
        Some(Ok(value)) => value
            .trim()
            .parse::<u64>()
            .map_err(|_| bad_update_range("Invalid Content-Length header"))?,
        Some(Err(_)) => return Err(bad_update_range("Invalid Content-Length header")),
    };
    let mut values = headers.get_all("X-Update-Range").iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(bad_update_range("Invalid X-Update-Range header"));
    };
    let value = value
        .to_str()
        .map_err(|_| bad_update_range("Invalid X-Update-Range header"))?
        .trim();
    if value.eq_ignore_ascii_case("append") {
        return Ok(UpdateRange {
            start: DavRangeStart::End,
            length,
        });
    }
    let range = value
        .get(..6)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes="))
        .and_then(|_| value.get(6..))
        .ok_or_else(|| bad_update_range("Invalid X-Update-Range header"))?;
    let unsatisfiable = || no_store_empty_response(StatusCode::RANGE_NOT_SATISFIABLE);
    let number = |digits: &str| {
        digits
            .parse::<u64>()
            .map_err(|_| bad_update_range("Invalid X-Update-Range header"))
    };
    let start = match range.split_once('-') {
        Some(("", back)) => {
            let back = number(back)?;
            if back == 0 {
                return Err(unsatisfiable());
            }
            DavRangeStart::FromEnd(back)
        }
        Some((first, "")) => DavRangeStart::At(number(first)?),
        Some((first, last)) => {
            let (first, last) = (number(first)?, number(last)?);
            // "the end offset must be greater or equal to the start offset" (checked_sub), and
            // the range's length is the content's.
            if length == 0 || last.checked_sub(first) != Some(length - 1) {
                return Err(unsatisfiable());
            }
            DavRangeStart::At(first)
        }
        None => return Err(bad_update_range("Invalid X-Update-Range header")),
    };
    Ok(UpdateRange { start, length })
}

fn bad_update_range(message: &'static str) -> DavResponse {
    crate::wire::response::protocol_error_response(&DavProtocolError::bad_request(message))
}
