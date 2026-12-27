//! PATCH ([RFC 5789](https://www.rfc-editor.org/rfc/rfc5789)): the one patch document format Forge
//! runs, the sabre/dav partial update.
//!
//! Product-declared RFC 5789 formats need a port that applies a patch document; until it exists
//! (tracked for beta.2), no declaration names one, so no PATCH is left for a product to run itself.

use aster_forge_utils::http_validators::{self, Existence, IfMatchStrength};
use bytes::Bytes;
use futures::Stream;
use headers::{ContentType, Header, Mime};
use http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::discovery::capability::{
    DavCapabilitySnapshot, DavPrivateUpdateRangeCapability, DavWritePrecondition,
};
use crate::methods::conditional::{
    DavConditionalOutcome, DavConditionalResource, plan_http_conditionals,
};
use crate::methods::deltav::{plan_versioning_method, versioning_precondition_response};
use crate::methods::lock::{enforce_unlocked, write_error_response};
use crate::methods::put::{
    DavRangeStart, WriteCondition, WriteTarget, write_condition, write_range,
};
use crate::ports::backend::{
    DavBackendErrorKind, DavLockSystem, DavMetaData, DavRequestResource, DavWriteError,
    DavWriteMode, DavWriteOptions, DavWriteSystem,
};
use crate::ports::credential::{DavPrincipal, resolve_mutation_credentials, submitted_credentials};
use crate::wire::headers::{DavProtocolError, DavTreeDepth};
use crate::wire::request::DavMethod;
use crate::wire::response::{
    DavBodyError, DavResponse, backend_error_response, conditional_plan_error_response,
    if_evaluation_error_response, method_not_allowed_response, no_store_empty_response,
    protocol_error_response,
};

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
    match http_validators::if_match_headers_strength(headers) {
        Ok(Some(IfMatchStrength::StrongTag)) => Ok(()),
        Ok(Some(IfMatchStrength::NoStrongTag) | None) => Err(DavWritePreconditionError::Required),
        Err(_) => Err(DavWritePreconditionError::Protocol(
            DavProtocolError::bad_request("Invalid If-Match header"),
        )),
    }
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
///   listing the formats the resource accepts (RFC 5789 §2.2), success 204.
///
/// The product declares it with [`DavPrivateUpdateRangeCapability::XUpdateRange`];
/// the snapshot then allows PATCH, lists the media type in `Accept-Patch` (RFC 5789 §3.1) and
/// `sabredav-partialupdate` in `DAV` (the compliance token sabre/dav asks for). Otherwise the
/// order is PUT's ([`crate::methods::put::put`], RFC 9110 §13.2.1): 405, 411/415/400/416, 404
/// for an unmapped target ([RFC 5789 §2.2](https://www.rfc-editor.org/rfc/rfc5789#section-2.2),
/// "Resource not found": "the client attempted to apply a patch document to a non-existent
/// resource"; sabre/dav answers 404 too) and 405 for a collection, 428 when the product requires a strong `If-Match`, 423 for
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
        DavPrivateUpdateRangeCapability::XUpdateRange { .. }
        | DavPrivateUpdateRangeCapability::Disabled => {
            return method_not_allowed_response(snapshot);
        }
    };
    let head = request.head();
    let headers = head.method_headers();
    let range = match parse_update_range(headers, snapshot) {
        Ok(range) => range,
        Err(response) => return response,
    };
    let target = request.target();
    let metadata = match filesystem.metadata(target).await {
        Ok(metadata) if metadata.is_dir() => return method_not_allowed_response(snapshot),
        Ok(metadata) => metadata,
        Err(error) if error.kind == DavBackendErrorKind::NotFound => {
            return no_store_empty_response(StatusCode::NOT_FOUND);
        }
        Err(error) => return backend_error_response(&error),
    };
    if let Err(error) = plan_versioning_method(snapshot, DavMethod::Patch) {
        return versioning_precondition_response(snapshot, error)
            .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR));
    }
    match enforce_write_precondition(precondition, headers) {
        Ok(()) => {}
        Err(DavWritePreconditionError::Required) => {
            return no_store_empty_response(StatusCode::PRECONDITION_REQUIRED);
        }
        Err(DavWritePreconditionError::Protocol(error)) => {
            return protocol_error_response(&error);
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
    let last_modified = metadata.modified();
    let etag = metadata.etag();
    let resource = DavConditionalResource {
        existence: Existence::Exists,
        etag: etag.as_ref(),
        last_modified,
    };
    match plan_http_conditionals(DavMethod::Patch, headers, resource) {
        Ok(plan) if plan.outcome == DavConditionalOutcome::Proceed => {}
        Ok(plan) => {
            let mut response = no_store_empty_response(StatusCode::PRECONDITION_FAILED);
            plan.apply_response_headers(response.status, &mut response.headers);
            return response;
        }
        Err(error) => return conditional_plan_error_response(&error),
    }
    let write_target = if last_modified.is_some() {
        WriteTarget::Dated
    } else {
        WriteTarget::Undated
    };
    let mode = match write_condition(headers, head.if_header.as_ref(), write_target) {
        WriteCondition::ReplaceUnchanged => match filesystem.version(&metadata) {
            Some(version) => DavWriteMode::ReplaceUnchanged(version),
            None => return write_error_response(prefix, &DavWriteError::PreconditionFailed),
        },
        WriteCondition::CreateOrReplace
        | WriteCondition::CreateOnly
        | WriteCondition::ReplaceOnly => DavWriteMode::ReplaceOnly,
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
fn parse_update_range(
    headers: &HeaderMap,
    snapshot: &DavCapabilitySnapshot,
) -> Result<UpdateRange, DavResponse> {
    // The media type is compared whole, parameters included, as sabre/dav compares it: a
    // `charset` makes it another type.
    let media_type_matches = parse_content_type(headers).is_some_and(|content_type| {
        SABREDAV_PARTIAL_UPDATE
            .parse::<Mime>()
            .is_ok_and(|expected| expected == content_type)
    });
    if !media_type_matches {
        // RFC 5789 §2.2: the 415 "SHOULD include an Accept-Patch response header" with the
        // formats the resource supports: the snapshot's whole set.
        let mut response = no_store_empty_response(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        if let Some(accept_patch) = snapshot.accept_patch_header() {
            response
                .headers
                .insert("Accept-Patch", accept_patch.clone());
        }
        return Err(response);
    }
    let length = match headers.get(CONTENT_LENGTH).map(HeaderValue::to_str) {
        None => return Err(no_store_empty_response(StatusCode::LENGTH_REQUIRED)),
        #[expect(
            clippy::map_err_ignore,
            reason = "a malformed header is a fixed 400 message; `ParseIntError` and `ToStrError` \
                      only say the value is malformed"
        )]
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
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is a fixed 400 message; `ParseIntError` and `ToStrError` only \
                  say the value is malformed"
    )]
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
        #[expect(
            clippy::map_err_ignore,
            reason = "a malformed header is a fixed 400 message; `ParseIntError` and `ToStrError` \
                      only say the value is malformed"
        )]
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
            if length == 0 || last.checked_sub(first) != length.checked_sub(1) {
                return Err(unsatisfiable());
            }
            DavRangeStart::At(first)
        }
        None => return Err(bad_update_range("Invalid X-Update-Range header")),
    };
    Ok(UpdateRange { start, length })
}

fn bad_update_range(message: &'static str) -> DavResponse {
    protocol_error_response(&DavProtocolError::bad_request(message))
}

/// The single `Content-Type` of the request, or `None` for none, several or a malformed one.
fn parse_content_type(headers: &HeaderMap) -> Option<Mime> {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    ContentType::decode(&mut std::iter::once(value))
        .ok()
        .map(Into::into)
}
