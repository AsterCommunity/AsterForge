//! PUT ([RFC 9110 §9.3.4](https://www.rfc-editor.org/rfc/rfc9110#section-9.3.4),
//! [RFC 4918 §9.7](https://www.rfc-editor.org/rfc/rfc4918#section-9.7)): Forge runs the method,
//! the product implements [`DavWriteSystem`].

use aster_forge_utils::http_validators::Existence;
use std::time::SystemTime;

use bytes::Bytes;
use futures::{Stream, StreamExt};

use headers::{ContentLength, ContentRange, Header};
use http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_LOCATION, CONTENT_RANGE, IF_MATCH, IF_NONE_MATCH,
    IF_UNMODIFIED_SINCE,
};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::methods::lock::{enforce_parent_unlocked, enforce_unlocked, write_error_response};
use crate::methods::patch::{DavWritePreconditionError, enforce_write_precondition};
use crate::methods::resource::{
    created_or_replaced, enforce_parent_collection, parent_collection_error_response,
    resolve_parent,
};
use crate::ports::backend::{
    DavBackendError, DavBackendErrorKind, DavEntityTag, DavLockSystem, DavMetaData,
    DavRequestResource, DavTarget, DavWriteHandle, DavWriteOptions, DavWriteSystem,
};
use crate::ports::credential::{DavPrincipal, resolve_mutation_credentials, submitted_credentials};
use crate::wire::headers::DavTreeDepth;
use crate::wire::headers::{IfHeader, IfStateCondition};
use crate::wire::response::{
    DavBodyError, backend_error_response, body_error_response, if_evaluation_error_response,
    no_store_empty_response,
};
use crate::{
    discovery::capability::{DavCapabilitySnapshot, DavPartialPutCapability, DavWritePrecondition},
    methods::conditional::{
        DavConditionalOutcome, DavConditionalPlan, DavConditionalPlanError, DavConditionalResource,
        plan_http_conditionals,
    },
    methods::deltav::{
        DavVersioningPrecondition, plan_versioning_method, versioning_precondition_response,
    },
    path::{DavPath, href_for_dav_path},
    ports::backend::{DavWriteError, DavWriteMode},
    wire::headers::DavProtocolError,
    wire::request::DavMethod,
    wire::response::DavResponse,
};

/// Runs a PUT on the request's resolved resource, writing `body`, and returns its response.
///
/// `body` is the request content as the transport reads it; Forge reads it only after every check
/// passed, and never buffers it whole. The order is
/// [RFC 9110 §13.2.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.2.1)'s: "failures that can
/// be detected before significant processing occurs take precedence over the evaluation of
/// preconditions", and preconditions are evaluated "just before" the method acts:
///
/// 1. PUT must be declared for the resource, else 405 with the declared `Allow`
///    ([RFC 9110 §15.5.6](https://www.rfc-editor.org/rfc/rfc9110#section-15.5.6)), before any
///    backend read.
/// 2. An unmapped target needs a parent collection: "A PUT that would result in the creation of a
///    resource without an appropriately scoped parent collection MUST fail with a 409 (Conflict)"
///    ([RFC 4918 §9.7.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.7.1)).
/// 3. A collection is 405 ([§9.7.2](https://www.rfc-editor.org/rfc/rfc4918#section-9.7.2): "A PUT
///    request to an existing collection MAY be treated as an error (405 Method Not Allowed)", which
///    Forge chooses, since a collection has no representation to replace), and the request's
///    headers must form a valid write (400, and the versioning rules of
///    [RFC 3253](https://www.rfc-editor.org/rfc/rfc3253)).
/// 4. The locks ([§7.4](https://www.rfc-editor.org/rfc/rfc4918#section-7.4)) of an existing
///    resource, or of the parent of a new one: 423. This is a failure detectable before the
///    method acts, so it precedes the preconditions; the tokens it reads count as submitted
///    whether or not the `If` header holds
///    ([§10.4.1](https://www.rfc-editor.org/rfc/rfc4918#section-10.4.1)).
/// 5. The preconditions: the `If` header ([§10.4](https://www.rfc-editor.org/rfc/rfc4918#section-10.4)),
///    then `If-Match`, `If-None-Match` and `If-Unmodified-Since`
///    ([RFC 9110 §13.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.1)): 412.
/// 6. [`DavWriteSystem::open_write`] opens the write with the [`DavWriteMode`] the preconditions
///    were evaluated against, so a change in between is refused at the commit (412, §13.1.1).
///    Every chunk of `body` is written and `finish` commits. A body that fails to read is 400 and
///    the write is abandoned.
/// 7. 201 with `Content-Location` for a new resource, 204 for a replaced one
///    ([RFC 9110 §9.3.4](https://www.rfc-editor.org/rfc/rfc9110#section-9.3.4)).
///
/// A partial PUT ([RFC 9110 §14.5](https://www.rfc-editor.org/rfc/rfc9110#section-14.5)) is a PUT
/// with `Content-Range` ([§14.4](https://www.rfc-editor.org/rfc/rfc9110#section-14.4)), accepted
/// only when the product declares it, "since such support is inconsistent and depends on private
/// agreements with user agents"; otherwise "An origin server SHOULD respond with a 400 (Bad
/// Request)", which Forge does. It writes the content at the named offset of the existing
/// representation through [`DavWriteSystem::open_range_write`], after the same checks, and answers
/// 204. A missing target is 409: a range of nothing cannot be replaced. `X-Update-Range` is no PUT
/// header: it is the sabre/dav PATCH convention ([`crate::methods::patch::patch`]), and a PUT
/// carrying it is 400, rather than a full replacement the client did not mean.
#[expect(
    clippy::too_many_lines,
    reason = "one PUT in the order of RFC 9110 §13.2.1; splitting it would hide the order"
)]
pub async fn put<W, L, B>(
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
    if !snapshot.allows(DavMethod::Put) {
        return crate::wire::response::method_not_allowed_response(snapshot);
    }
    let target = request.target();
    let metadata = match filesystem.metadata(target).await {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind == DavBackendErrorKind::NotFound => None,
        Err(error) => return backend_error_response(&error),
    };
    let last_modified = metadata
        .as_ref()
        .filter(|metadata| !metadata.is_dir())
        .and_then(DavMetaData::modified);
    let etag = metadata.as_ref().and_then(DavMetaData::etag);
    let state = match &metadata {
        None => DavPutResourceState::Missing,
        Some(metadata) if metadata.is_dir() => DavPutResourceState::Collection,
        Some(_) => DavPutResourceState::File {
            etag: etag.as_ref(),
            last_modified,
        },
    };
    let parent = if metadata.is_none() {
        let parent = match resolve_parent(filesystem, target).await {
            Ok(parent) => parent,
            Err(error) => return backend_error_response(&error.into()),
        };
        if let Err(error) = enforce_parent_collection(filesystem, &parent).await {
            return parent_collection_error_response(&error);
        }
        Some(parent)
    } else {
        None
    };
    let head = request.head();
    let headers = head.method_headers();
    // Every failure but the preconditions' answers now; the preconditions answer after the locks.
    let plan = match plan_put_request(snapshot, headers, state) {
        Ok(plan) => Ok(plan),
        Err(DavPutPlanError::PreconditionFailed(conditional)) => Err(conditional),
        Err(error) => return put_plan_error_response(snapshot, &error),
    };
    let submitted = submitted_credentials(principal.clone(), head);
    let checked = match &parent {
        Some(parent) => enforce_parent_unlocked(lock_system, parent, &submitted).await,
        None => enforce_unlocked(lock_system, target, DavTreeDepth::Zero, &submitted).await,
    };
    if let Err(error) = checked {
        return write_error_response(prefix, &error);
    }
    let credentials =
        match resolve_mutation_credentials(principal, filesystem, lock_system, request, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return if_evaluation_error_response(&error),
        };
    let plan = match plan {
        Ok(plan) => plan,
        Err(conditional) => {
            return put_plan_error_response(
                snapshot,
                &DavPutPlanError::PreconditionFailed(conditional),
            );
        }
    };
    if let DavPutWritePlan::Partial(partial) = plan.write {
        // RFC 9110 §14.5: the content replaces the range at the offset Content-Range names, in
        // the existing representation; it never creates one (a missing target was 409 above).
        let write_target = if last_modified.is_some() {
            WriteTarget::Dated
        } else {
            WriteTarget::Undated
        };
        let mode = match (
            write_condition(headers, head.if_header.as_ref(), write_target),
            &metadata,
        ) {
            (WriteCondition::ReplaceUnchanged, Some(metadata)) => {
                match filesystem.version(metadata) {
                    Some(version) => DavWriteMode::ReplaceUnchanged(version),
                    None => {
                        return write_error_response(prefix, &DavWriteError::PreconditionFailed);
                    }
                }
            }
            _ => DavWriteMode::ReplaceOnly,
        };
        let options = DavWriteOptions {
            expected_length: partial.complete_length,
            credentials,
        };
        return write_range(
            filesystem,
            target,
            mode,
            options,
            DavRangeStart::At(partial.offset),
            partial.length,
            body,
            prefix,
        )
        .await;
    }
    let write_target = match &metadata {
        None => WriteTarget::Missing,
        Some(_) if last_modified.is_some() => WriteTarget::Dated,
        Some(_) => WriteTarget::Undated,
    };
    let mode = match write_condition(headers, head.if_header.as_ref(), write_target) {
        WriteCondition::CreateOrReplace => DavWriteMode::CreateOrReplace,
        WriteCondition::CreateOnly => DavWriteMode::CreateOnly,
        WriteCondition::ReplaceOnly => DavWriteMode::ReplaceOnly,
        WriteCondition::ReplaceUnchanged => match &metadata {
            Some(metadata) => match filesystem.version(metadata) {
                Some(version) => DavWriteMode::ReplaceUnchanged(version),
                None => return write_error_response(prefix, &DavWriteError::PreconditionFailed),
            },
            None => DavWriteMode::CreateOnly,
        },
    };
    let options = DavWriteOptions {
        expected_length: plan.content_length_hint,
        credentials,
    };
    let mut handle = match filesystem.open_write(target, mode, options).await {
        Ok(handle) => handle,
        Err(error) => return write_error_response(prefix, &error),
    };
    let mut body = std::pin::pin!(body);
    while let Some(chunk) = body.next().await {
        let written = match chunk {
            Ok(chunk) => handle.write_bytes(chunk).await.map_err(Err),
            Err(error) => Err(Ok(error)),
        };
        if let Err(failure) = written {
            abandon(handle.abort()).await;
            return match failure {
                Ok(error) => body_error_response(error),
                Err(error) => backend_error_response(&error),
            };
        }
    }
    if let Err(error) = handle.finish().await {
        return write_error_response(prefix, &error);
    }
    put_success_response(&plan, prefix, target.path())
        .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

/// Which [`DavWriteMode`] a complete write gets, before the evaluated metadata is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteCondition {
    CreateOrReplace,
    CreateOnly,
    ReplaceOnly,
    ReplaceUnchanged,
}

/// The target state a PUT's preconditions are chosen against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteTarget {
    /// No representation exists at the target.
    Missing,
    /// A representation exists and has a modification time, so `If-Unmodified-Since` applies.
    Dated,
    /// A representation exists without a modification time: `If-Unmodified-Since` is ignored
    /// (RFC 9110 §13.1.4) and binds nothing.
    Undated,
}

/// The write condition of a PUT whose preconditions held for `target`.
///
/// Any precondition binds the write to the state it was evaluated against, since that state can
/// change before the commit (RFC 9110 §13.1.1): an unmapped target must stay unmapped, an existing
/// representation unchanged. `If-Match: *` alone asks only that some representation exists
/// (§13.1.1), and `If-None-Match: *` that none does (§13.1.2). The preconditions are `If-Match`,
/// `If-None-Match`, `If-Unmodified-Since` (§13.1.4), and an entity tag in an untagged list of the
/// `If` header, which RFC 4918 §10.4 evaluates against the same resource; a tagged list names
/// another resource or the same one by URL, and binds nothing here. An `If-Unmodified-Since` on a
/// representative without a modification time (`WriteTarget::Undated`) is ignored by §13.1.4 and
/// binds nothing.
pub(crate) fn write_condition(
    headers: &HeaderMap,
    if_header: Option<&IfHeader>,
    target: WriteTarget,
) -> WriteCondition {
    let if_match_any = header_equals(headers, IF_MATCH, "*");
    let if_etag = if_header.is_some_and(|header| {
        header
            .groups
            .iter()
            .filter(|group| group.tagged_path.is_none())
            .flat_map(|group| &group.lists)
            .flat_map(|list| &list.conditions)
            .any(|condition| matches!(condition, IfStateCondition::Etag { .. }))
    });
    let if_unmodified_since_applies =
        matches!(target, WriteTarget::Dated) && headers.contains_key(IF_UNMODIFIED_SINCE);
    let other = (headers.contains_key(IF_MATCH) && !if_match_any)
        || headers.contains_key(IF_NONE_MATCH)
        || if_unmodified_since_applies
        || if_etag;
    match (target, if_match_any, other) {
        (_, false, false) => WriteCondition::CreateOrReplace,
        (WriteTarget::Missing, _, _) => WriteCondition::CreateOnly,
        (WriteTarget::Dated | WriteTarget::Undated, true, false) => WriteCondition::ReplaceOnly,
        (WriteTarget::Dated | WriteTarget::Undated, _, true) => WriteCondition::ReplaceUnchanged,
    }
}

/// Resolved state of the PUT request target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DavPutResourceState<'a> {
    /// The target does not exist yet; PUT must create it.
    Missing,
    /// The target is an existing file with the validators reported by the backend.
    File {
        /// Current entity tag of the representation, strong or weak, if any.
        etag: Option<&'a DavEntityTag>,
        /// Last modification time of the representation, if the backend tracks it.
        last_modified: Option<SystemTime>,
    },
    /// The target is a collection, which PUT must never replace.
    Collection,
}

/// Byte range selected for a private-agreement partial PUT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DavPartialPutPlan {
    /// Start offset of the range relative to the beginning of the representation.
    pub offset: u64,
    /// Number of content bytes the request body contributes at `offset`.
    pub length: u64,
    /// Total representation length after this write, when the client declares it.
    pub complete_length: Option<u64>,
}

/// Product write operation selected from the declared PUT compatibility capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DavPutWritePlan {
    /// Replace the complete representation using ordinary PUT semantics, with
    /// [`DavWriteSystem::open_write`](crate::ports::backend::DavWriteSystem::open_write).
    Replace,
    /// Replace one byte range of the existing representation. A missing target is
    /// [`DavPutPlanError::PartialTargetMissing`].
    Partial(DavPartialPutPlan),
}

/// Product-side open/write settings selected from capabilities and HTTP preconditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DavPutPlan {
    /// Whether the target had a stored representation before this request.
    pub resource_before: Existence,
    /// Content-Length declared by the request, used only as a size hint.
    pub content_length_hint: Option<u64>,
    /// Write operation the product adapter must execute.
    pub write: DavPutWritePlan,
}

/// Failure while planning a PUT request.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DavPutPlanError {
    /// PUT is not declared for the resource kind.
    #[error("PUT is not allowed for this resource")]
    MethodNotAllowed,
    /// The request head violated a protocol contract while parsing PUT inputs.
    #[error(transparent)]
    Protocol(#[from] DavProtocolError),
    /// An evaluated `If` or entity-tag conditional failed for the target.
    #[error("PUT request precondition failed")]
    PreconditionFailed(DavConditionalPlan),
    /// Content-Length or range metadata was structurally invalid.
    #[error("invalid PUT representation metadata")]
    InvalidRepresentation,
    /// A partial or range write lacks the required strong `If-Match` entity-tag.
    #[error("partial PUT requires If-Match with a strong entity-tag")]
    PreconditionRequired,
    /// A partial write targeted a representation that does not exist.
    #[error("partial PUT requires an existing representation")]
    PartialTargetMissing,
    /// PUT attempted to replace a collection instead of a file.
    #[error("PUT cannot replace a collection")]
    CollectionTarget,
    /// The target is version-controlled and its versioning precondition rejected the write.
    #[error(transparent)]
    Versioning(#[from] DavVersioningPrecondition),
}

/// Failure while composing the successful PUT response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid PUT Content-Location response header")]
pub(crate) struct DavPutResponseError;

/// Evaluates PUT preconditions and selects product-side create/open settings.
///
/// # Errors
///
/// Returns [`DavPutPlanError`] when capabilities, validators, or range headers reject the write.
pub(crate) fn plan_put_request(
    snapshot: &DavCapabilitySnapshot,
    headers: &HeaderMap,
    state: DavPutResourceState<'_>,
) -> Result<DavPutPlan, DavPutPlanError> {
    if !snapshot.allows(DavMethod::Put) {
        return Err(DavPutPlanError::MethodNotAllowed);
    }
    plan_versioning_method(snapshot, DavMethod::Put)?;
    let resource = match state {
        DavPutResourceState::Missing => DavConditionalResource::missing(),
        DavPutResourceState::File {
            etag,
            last_modified,
        } => DavConditionalResource {
            existence: Existence::Exists,
            etag,
            last_modified,
        },
        DavPutResourceState::Collection => return Err(DavPutPlanError::CollectionTarget),
    };
    let (write, precondition) = plan_put_write(snapshot, headers)?;
    if write != DavPutWritePlan::Replace && resource.existence == Existence::Missing {
        return Err(DavPutPlanError::PartialTargetMissing);
    }
    enforce_write_precondition(precondition, headers).map_err(|error| match error {
        DavWritePreconditionError::Required => DavPutPlanError::PreconditionRequired,
        DavWritePreconditionError::Protocol(error) => DavPutPlanError::Protocol(error),
    })?;
    let conditional =
        plan_http_conditionals(DavMethod::Put, headers, resource).map_err(|error| match error {
            DavConditionalPlanError::Protocol(error) => DavPutPlanError::Protocol(error),
            DavConditionalPlanError::InvalidRepresentation => {
                DavPutPlanError::InvalidRepresentation
            }
        })?;
    if conditional.outcome != DavConditionalOutcome::Proceed {
        return Err(DavPutPlanError::PreconditionFailed(conditional));
    }
    let content_length_hint = match &write {
        DavPutWritePlan::Partial(partial) => Some(partial.length),
        DavPutWritePlan::Replace => content_length_hint(headers),
    };
    Ok(DavPutPlan {
        resource_before: resource.existence,
        content_length_hint,
        write,
    })
}

/// Maps a PUT planning failure through the same snapshot used for method planning.
#[must_use]
pub(crate) fn put_plan_error_response(
    snapshot: &DavCapabilitySnapshot,
    error: &DavPutPlanError,
) -> DavResponse {
    match error {
        DavPutPlanError::MethodNotAllowed | DavPutPlanError::CollectionTarget => {
            crate::wire::response::method_not_allowed_response(snapshot)
        }
        DavPutPlanError::Protocol(error) => crate::wire::response::protocol_error_response(error),
        DavPutPlanError::PreconditionFailed(plan) => {
            let mut response = DavResponse::empty(StatusCode::PRECONDITION_FAILED);
            response
                .headers
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            plan.apply_response_headers(response.status, &mut response.headers);
            response
        }
        DavPutPlanError::InvalidRepresentation => {
            no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
        DavPutPlanError::PreconditionRequired => {
            no_store_empty_response(StatusCode::PRECONDITION_REQUIRED)
        }
        DavPutPlanError::PartialTargetMissing => no_store_empty_response(StatusCode::CONFLICT),
        DavPutPlanError::Versioning(error) => versioning_precondition_response(snapshot, *error)
            .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

fn plan_put_write(
    snapshot: &DavCapabilitySnapshot,
    headers: &HeaderMap,
) -> Result<(DavPutWritePlan, DavWritePrecondition), DavPutPlanError> {
    // `X-Update-Range` belongs to the sabre/dav PATCH (https://sabre.io/dav/http-patch/); on a PUT
    // a server that ignored it would replace the whole representation with a fragment.
    if headers.contains_key("X-Update-Range") {
        return Err(DavProtocolError::bad_request(
            "X-Update-Range is a PATCH header (application/x-sabredav-partialupdate)",
        )
        .into());
    }
    if headers.contains_key(CONTENT_RANGE) {
        let (plan, precondition) = plan_partial_put(snapshot, headers)?;
        return Ok((DavPutWritePlan::Partial(plan), precondition));
    }
    Ok((DavPutWritePlan::Replace, DavWritePrecondition::Optional))
}

fn plan_partial_put(
    snapshot: &DavCapabilitySnapshot,
    headers: &HeaderMap,
) -> Result<(DavPartialPutPlan, DavWritePrecondition), DavPutPlanError> {
    let precondition = match snapshot.writes().partial_put {
        DavPartialPutCapability::Disabled => {
            return Err(DavProtocolError::bad_request("Partial PUT is not supported").into());
        }
        DavPartialPutCapability::ContentRangeBytes { precondition } => precondition,
    };
    let mut values = headers.get_all(CONTENT_RANGE).iter();
    let value = values
        .next()
        .ok_or_else(|| DavProtocolError::bad_request("Invalid Content-Range header"))?;
    if values.next().is_some() {
        return Err(DavProtocolError::bad_request("Invalid Content-Range header").into());
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is a fixed 400 message; the `headers` decode error only says \
                  the value is malformed"
    )]
    let content_range = ContentRange::decode(&mut std::iter::once(value))
        .map_err(|_| DavProtocolError::bad_request("Invalid Content-Range header"))?;
    let (first, last) = content_range
        .bytes_range()
        .ok_or_else(|| DavProtocolError::bad_request("Invalid Content-Range header"))?;
    if content_range
        .bytes_len()
        .is_some_and(|complete_length| complete_length <= last)
    {
        return Err(DavProtocolError::bad_request("Invalid Content-Range header").into());
    }
    let length = last
        .checked_sub(first)
        .and_then(|length| length.checked_add(1))
        .ok_or_else(|| DavProtocolError::bad_request("Invalid Content-Range header"))?;
    if let Some(content_length) = request_content_length(headers)?
        && content_length != length
    {
        return Err(
            DavProtocolError::bad_request("Content-Length does not match Content-Range").into(),
        );
    }
    Ok((
        DavPartialPutPlan {
            offset: first,
            length,
            complete_length: content_range.bytes_len(),
        },
        precondition,
    ))
}

fn request_content_length(headers: &HeaderMap) -> Result<Option<u64>, DavPutPlanError> {
    if !headers.contains_key(CONTENT_LENGTH) {
        return Ok(None);
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is a fixed 400 message; the `headers` decode error only says \
                  the value is malformed"
    )]
    let content_length = ContentLength::decode(&mut headers.get_all(CONTENT_LENGTH).iter())
        .map_err(|_| DavProtocolError::bad_request("Invalid Content-Length header"))?;
    Ok(Some(content_length.0))
}

/// Builds the 201/204 response selected by the pre-write resource state.
///
/// # Errors
///
/// Returns [`DavPutResponseError`] when the success response headers cannot be encoded.
pub(crate) fn put_success_response(
    plan: &DavPutPlan,
    prefix: &str,
    path: &DavPath,
) -> Result<DavResponse, DavPutResponseError> {
    let status = created_or_replaced(plan.resource_before);
    let mut response = DavResponse::empty(status);
    if status != StatusCode::CREATED {
        return Ok(response);
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "`InvalidHeaderValue` only says the href is no header value, which the unit error \
                  states"
    )]
    let location =
        HeaderValue::from_str(&href_for_dav_path(prefix, path)).map_err(|_| DavPutResponseError)?;
    response.headers.insert(CONTENT_LOCATION, location);
    Ok(response)
}

fn content_length_hint(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("X-Expected-Entity-Length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .or_else(|| {
            headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
}

fn header_equals(headers: &HeaderMap, name: http::header::HeaderName, expected: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim() == expected)
}

mod range;

pub(crate) use range::{DavRangeStart, write_range};

/// Waits for the abort of a write that is abandoned whatever the abort reports: nothing was
/// committed, and a write handle's contract makes dropping it clean up what a failed abort left
/// (`DavWriteHandle`, `DavRandomWriteHandle`).
async fn abandon(abort: impl Future<Output = Result<(), DavBackendError>>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the write is abandoned whatever the abort reports; the handle's drop cleans up"
    )]
    let _ = abort.await;
}

#[cfg(test)]
mod tests;
