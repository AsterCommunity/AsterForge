//! Resource mutation path rules and response composition.

use aster_forge_utils::http_validators::Existence;
use http::header::{CACHE_CONTROL, CONTENT_LOCATION, CONTENT_TYPE};
use http::{HeaderValue, StatusCode};

use crate::methods::conditional::{
    DavConditionalOutcome, DavConditionalResource, plan_http_conditionals,
};
use crate::methods::lock::{enforce_parent_unlocked, write_error_response};
use crate::ports::credential::{DavPrincipal, resolve_mutation_credentials, submitted_credentials};
use crate::wire::request::DavMethod;
use crate::wire::response::{
    backend_error_response, conditional_plan_error_response, if_evaluation_error_response,
    no_store_empty_response,
};
use crate::{
    path::{DavPath, href_for_dav_path},
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavLockSystem, DavMetaData,
        DavRequestResource, DavResolveError, DavResourceKind, DavTarget, DavWriteError,
    },
    wire::headers::{DavOverwrite, DavTreeDepth, Depth},
    wire::multistatus::{DavMultiStatusError, DavMultiStatusLimits, dav_multistatus_bytes},
    wire::response::DavResponse,
    wire::xml::response::{DavErrorCondition, DavMultiStatusItem},
};

/// COPY or MOVE operation selected by the request method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavCopyMoveMethod {
    /// Duplicate the source under the destination; the source remains intact.
    Copy,
    /// Relocate the source to the destination and remove the original.
    Move,
}

/// Resource-shape decisions needed by the Drive mutation adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavCopyMovePlan {
    /// `Infinity` when the source is a collection whose members the operation transfers too;
    /// pass it on as [`DavMutationRequest::depth`](crate::methods::mutation::DavMutationRequest::depth).
    pub depth: DavTreeDepth,
}

/// Protocol failure selected after source/destination metadata is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavMutationPlanError {
    /// A `Depth` or `Overwrite` header is malformed for this mutation.
    #[error("invalid mutation Depth")]
    BadRequest,
    /// The target does not support this mutation.
    #[error("resource mutation is not supported for this target")]
    MethodNotAllowed,
    /// Source or destination relations conflict, such as moving a parent into its own subtree.
    #[error("resource mutation conflicts with the current hierarchy")]
    Conflict,
    /// The requested source/destination relation is forbidden.
    #[error("forbidden mutation path relation")]
    Forbidden,
    /// The destination exists while `Overwrite: F` was requested.
    #[error("destination exists while Overwrite is disabled")]
    PreconditionFailed,
}

/// Failure while checking the canonical parent collection of a mutation target.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavParentCollectionError {
    /// The target is the mount root and therefore has no mutable parent.
    #[error("resource mutation is not supported for this target")]
    MethodNotAllowed,
    /// The canonical parent is missing or is not a collection.
    #[error("resource mutation conflicts with the current hierarchy")]
    Conflict,
    /// The filesystem backend could not resolve the parent.
    #[error(transparent)]
    Backend(#[from] DavBackendError),
}

/// Rejects collection creation for the DAV root resource.
///
/// # Errors
///
/// Returns [`DavMutationPlanError`] when the collection target or parent state is invalid.
pub(crate) fn validate_collection_create_target(path: &str) -> Result<(), DavMutationPlanError> {
    if resource_identity_path(path) == "/" {
        Err(DavMutationPlanError::MethodNotAllowed)
    } else {
        Ok(())
    }
}

/// The canonical parent of a mutation target, resolved once by [`resolve_parent`].
///
/// A mutation checks its parent twice: as a collection ([`enforce_parent_collection`]) and for
/// locks ([`enforce_parent_unlocked`]). Both take
/// this value, which only [`resolve_parent`] builds, so neither can be given another resource.
#[derive(Debug)]
pub struct DavParent<T> {
    /// `None` for the mount root, which has no parent.
    parent: Option<T>,
}

impl<T> DavParent<T> {
    /// The resolved parent; `None` when the target is the mount root.
    #[must_use]
    pub const fn target(&self) -> Option<&T> {
        self.parent.as_ref()
    }
}

/// Resolves the canonical parent of `target`. A missing parent resolves too, unmapped
/// ([`DavResolve::resolve`](crate::ports::backend::DavResolve::resolve)), and [`enforce_parent_collection`] answers it with 409.
///
/// # Errors
///
/// Returns the backend's failure when it cannot resolve the parent path.
pub async fn resolve_parent<F: DavFileSystem>(
    filesystem: &F,
    target: &F::Target,
) -> Result<DavParent<F::Target>, DavResolveError> {
    let parent = match target.path().parent() {
        Some(parent) => Some(filesystem.resolve(&parent).await?),
        None => None,
    };
    Ok(DavParent { parent })
}

/// Requires the canonical parent of a mutation target to exist as a collection.
///
/// The DAV mount root is an implicit collection and does not require a metadata lookup. A target
/// without a parent identifies the mount root itself and is rejected for mutation.
///
/// # Errors
///
/// Returns a typed failure when parent metadata lookup fails or the parent is unsuitable.
pub async fn enforce_parent_collection<F: DavFileSystem>(
    filesystem: &F,
    parent: &DavParent<F::Target>,
) -> Result<(), DavParentCollectionError> {
    let Some(parent) = parent.target() else {
        return Err(DavParentCollectionError::MethodNotAllowed);
    };
    if *parent.path() == DavPath::root() {
        return Ok(());
    }
    match filesystem.metadata(parent).await {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(DavParentCollectionError::Conflict),
        Err(error) if error.kind == DavBackendErrorKind::NotFound => {
            Err(DavParentCollectionError::Conflict)
        }
        Err(error) => Err(DavParentCollectionError::Backend(error)),
    }
}

/// The response to a parent that is no collection or cannot be read: 405 for the mount root,
/// which has no parent, 409 for a missing parent
/// ([RFC 4918 §9.3.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.3.1),
/// [§9.7.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.7.1)), and the backend's status
/// otherwise.
#[must_use]
pub fn parent_collection_error_response(error: &DavParentCollectionError) -> DavResponse {
    match error {
        DavParentCollectionError::MethodNotAllowed => {
            mutation_plan_error_response(DavMutationPlanError::MethodNotAllowed)
        }
        DavParentCollectionError::Conflict => {
            mutation_plan_error_response(DavMutationPlanError::Conflict)
        }
        DavParentCollectionError::Backend(error) => backend_error_response(error),
    }
}

/// Runs a MKCOL request ([RFC 4918 §9.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.3)) on
/// the request's resolved resource and returns its response.
///
/// A body never reaches this function: MKCOL's body policy is empty, and the transport answers a
/// body with 415, as §9.3 requires for a body type the server does not support. Then, in the
/// order of [RFC 9110 §13.2.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.2.1), which
/// evaluates preconditions only for a request that would otherwise succeed:
///
/// 1. The mount root, and any URL already mapped to a resource, is 405: "MKCOL can only be
///    executed on an unmapped URL" (§9.3.1).
/// 2. A missing parent, or one that is no collection, is 409: "all ancestors MUST already
///    exist" and the server "MUST NOT create those intermediate collections" (§9.3, §9.3.1).
/// 3. The new collection becomes a member of its parent, so the parent's locks must allow it
///    ([§7.4](https://www.rfc-editor.org/rfc/rfc4918#section-7.4)): 423 otherwise. A refusal
///    detectable before the method acts precedes the preconditions (RFC 9110 §13.2.1); the tokens
///    count as submitted whether or not the `If` header holds
///    ([§10.4.1](https://www.rfc-editor.org/rfc/rfc4918#section-10.4.1)).
/// 4. The preconditions: the `If` header ([§10.4](https://www.rfc-editor.org/rfc/rfc4918#section-10.4)),
///    then `If-Match`, `If-None-Match` and `If-Unmodified-Since` against an unmapped target
///    ([RFC 9110 §13.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.1)): any `If-Match` is
///    false there, and an origin server "MUST NOT perform the requested method if a received
///    If-Match condition evaluates to false" (§13.1.1): 412.
/// 5. [`DavFileSystem::create_dir`] creates it: 201 with `Content-Location`. A resource that
///    appeared meanwhile is 405, a parent that went away 409, a full store 507 (§9.3.1).
///
/// "Responses to this method MUST NOT be cached" (§9.3): every response is `no-store`.
pub async fn mkcol<F, L>(
    filesystem: &F,
    lock_system: &L,
    request: &DavRequestResource<'_, F::Target>,
    principal: DavPrincipal,
    prefix: &str,
) -> DavResponse
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    let target = request.target();
    if validate_collection_create_target(target.path().as_str()).is_err() {
        return mutation_plan_error_response(DavMutationPlanError::MethodNotAllowed);
    }
    match filesystem.metadata(target).await {
        Ok(_) => return mutation_plan_error_response(DavMutationPlanError::MethodNotAllowed),
        Err(error) if error.kind == DavBackendErrorKind::NotFound => {}
        Err(error) => return backend_error_response(&error),
    }
    let parent = match resolve_parent(filesystem, target).await {
        Ok(parent) => parent,
        Err(error) => return backend_error_response(&error.into()),
    };
    if let Err(error) = enforce_parent_collection(filesystem, &parent).await {
        return parent_collection_error_response(&error);
    }
    let submitted = submitted_credentials(principal.clone(), request.head());
    if let Err(error) = enforce_parent_unlocked(lock_system, &parent, &submitted).await {
        return write_error_response(prefix, &error);
    }
    let credentials =
        match resolve_mutation_credentials(principal, filesystem, lock_system, request, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return if_evaluation_error_response(&error),
        };
    match plan_http_conditionals(
        DavMethod::Mkcol,
        request.head().method_headers(),
        DavConditionalResource::missing(),
    ) {
        Ok(plan) if plan.outcome == DavConditionalOutcome::Proceed => {}
        Ok(plan) => {
            let mut response = no_store_empty_response(StatusCode::PRECONDITION_FAILED);
            plan.apply_response_headers(response.status, &mut response.headers);
            return response;
        }
        Err(error) => return conditional_plan_error_response(&error),
    }
    match filesystem.create_dir(target, credentials).await {
        Ok(()) => collection_created_response(prefix, target.path())
            .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)),
        Err(DavWriteError::Backend(DavBackendError {
            kind: DavBackendErrorKind::AlreadyExists,
        })) => mutation_plan_error_response(DavMutationPlanError::MethodNotAllowed),
        Err(DavWriteError::Backend(DavBackendError {
            kind: DavBackendErrorKind::NotFound,
        })) => mutation_plan_error_response(DavMutationPlanError::Conflict),
        Err(error) => write_error_response(prefix, &error),
    }
}

/// Failure while composing a mutation success response header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid mutation Content-Location response header")]
pub struct DavMutationResponseError;

/// One resource-level failure from a recursive COPY, MOVE, or DELETE operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMutationFailure {
    path: DavPath,
    status: u16,
    condition: Option<FailureCondition>,
}

/// The precondition a failure names in its `DAV:error` body.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FailureCondition {
    /// `DAV:lock-token-submitted` with the lock root (RFC 4918 §16).
    LockTokenSubmitted(DavPath),
    /// `DAV:quota-not-exceeded` (RFC 4331 §6).
    QuotaNotExceeded,
}

impl DavMutationFailure {
    /// Creates a recursive mutation failure caused by an unsubmitted lock token.
    #[must_use]
    pub fn locked(path: DavPath, lock_path: DavPath) -> Self {
        Self {
            path,
            status: StatusCode::LOCKED.as_u16(),
            condition: Some(FailureCondition::LockTokenSubmitted(lock_path)),
        }
    }

    /// Creates a failure of a resource whose change would exceed the storage quota: 507 with
    /// `DAV:quota-not-exceeded` ([RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6)).
    #[must_use]
    pub fn quota_exceeded(path: DavPath) -> Self {
        Self {
            path,
            status: StatusCode::INSUFFICIENT_STORAGE.as_u16(),
            condition: Some(FailureCondition::QuotaNotExceeded),
        }
    }

    /// Creates a recursive mutation failure with an explicit protocol status.
    #[must_use]
    pub fn status(path: DavPath, status: u16) -> Self {
        Self {
            path,
            status,
            condition: None,
        }
    }

    /// Returns the resource whose mutation failed.
    #[must_use]
    pub fn path(&self) -> &DavPath {
        &self.path
    }

    /// Returns the HTTP status associated with this resource failure.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        self.status
    }

    /// The `DAV:error` precondition of this failure, with hrefs under `prefix`.
    pub(crate) fn error_condition(&self, prefix: &str) -> Option<DavErrorCondition> {
        self.condition.as_ref().map(|condition| match condition {
            FailureCondition::LockTokenSubmitted(lock_path) => {
                DavErrorCondition::LockTokenSubmitted {
                    href: href_for_dav_path(prefix, lock_path),
                }
            }
            FailureCondition::QuotaNotExceeded => DavErrorCondition::QuotaNotExceeded,
        })
    }

    /// Converts this typed failure into the shared Multi-Status response grammar.
    #[must_use]
    pub fn to_multistatus_item(&self, prefix: &str) -> DavMultiStatusItem {
        let item = DavMultiStatusItem::status(href_for_dav_path(prefix, &self.path), self.status);
        match self.error_condition(prefix) {
            Some(condition) => item.with_error(condition),
            None => item,
        }
    }
}

/// Enforces collection DELETE Depth after product metadata resolution.
///
/// # Errors
///
/// Returns [`DavMutationPlanError`] when DELETE targets the mount root or has invalid state.
pub fn validate_delete_target(
    kind: DavResourceKind,
    depth: Depth,
) -> Result<(), DavMutationPlanError> {
    if kind == DavResourceKind::Collection && !depth.is_infinity() {
        Err(DavMutationPlanError::BadRequest)
    } else {
        Ok(())
    }
}

/// Plans COPY/MOVE resource-shape behavior after product metadata resolution.
///
/// A destination that contains the source is refused, whatever `Overwrite` says. RFC 4918 §9.9.3
/// makes a MOVE delete the destination with everything in it first, and §9.8.4 makes a COPY replace
/// its members. Both would destroy the source before it is transferred. §9.8.5 and §9.9.4 provide
/// 403 for an operation that cannot be allowed.
///
/// Equal paths are 403 too (§9.9.4). A backend that ignores case or Unicode form may also resolve a
/// *different* destination path to the source itself. Pass `None` as the `destination_kind` then,
/// and `Existence::Missing` as
/// [`destination_before`](crate::methods::mutation::DavMutationRequest::destination_before): apart
/// from the source, nothing is mapped there. That lets a MOVE rename the resource with either
/// `Overwrite` value, and answers 201, because the new URL becomes the resource's. 204 would say
/// that the URL was already mapped, which §10.6 does not let `Overwrite: F` replace. A COPY is
/// refused with 403 by [`DavMutationPort`](crate::methods::mutation::DavMutationPort).
///
/// # Errors
///
/// Returns [`DavMutationPlanError`] when source and destination relationships are invalid.
pub fn plan_copy_move_request(
    method: DavCopyMoveMethod,
    depth: Depth,
    source_kind: DavResourceKind,
    destination_kind: Option<DavResourceKind>,
    source_path: &str,
    destination_path: &str,
    overwrite: DavOverwrite,
) -> Result<DavCopyMovePlan, DavMutationPlanError> {
    if same_resource_path(source_path, destination_path) || is_inside(destination_path, source_path)
    {
        return Err(DavMutationPlanError::Forbidden);
    }
    if source_kind == DavResourceKind::Collection {
        match method {
            DavCopyMoveMethod::Move if !depth.is_infinity() => {
                return Err(DavMutationPlanError::BadRequest);
            }
            DavCopyMoveMethod::Copy if depth == Depth::One => {
                return Err(DavMutationPlanError::BadRequest);
            }
            DavCopyMoveMethod::Copy | DavCopyMoveMethod::Move => {}
        }
    }
    let recursive_collection = source_kind == DavResourceKind::Collection
        && (method == DavCopyMoveMethod::Move || depth != Depth::Zero);
    if recursive_collection && is_descendant_path(source_path, destination_path) {
        return Err(DavMutationPlanError::Forbidden);
    }
    if overwrite == DavOverwrite::Forbidden && destination_kind.is_some() {
        return Err(DavMutationPlanError::PreconditionFailed);
    }
    Ok(DavCopyMovePlan {
        depth: if recursive_collection {
            DavTreeDepth::Infinity
        } else {
            DavTreeDepth::Zero
        },
    })
}

/// Builds an empty response for resource-shape validation failure.
#[must_use]
pub fn mutation_plan_error_response(error: DavMutationPlanError) -> DavResponse {
    let status = match error {
        DavMutationPlanError::BadRequest => StatusCode::BAD_REQUEST,
        DavMutationPlanError::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
        DavMutationPlanError::Conflict => StatusCode::CONFLICT,
        DavMutationPlanError::Forbidden => StatusCode::FORBIDDEN,
        DavMutationPlanError::PreconditionFailed => StatusCode::PRECONDITION_FAILED,
    };
    no_store_empty_response(status)
}

/// The 201 of a MKCOL, with the new collection in `Content-Location`.
fn collection_created_response(
    prefix: &str,
    path: &DavPath,
) -> Result<DavResponse, DavMutationResponseError> {
    let mut response = no_store_empty_response(StatusCode::CREATED);
    #[expect(
        clippy::map_err_ignore,
        reason = "`InvalidHeaderValue` only says the href is no header value, which the unit error \
                  states"
    )]
    let location = HeaderValue::from_str(&href_for_dav_path(prefix, path))
        .map_err(|_| DavMutationResponseError)?;
    response.headers.insert(CONTENT_LOCATION, location);
    Ok(response)
}

/// Builds the successful DELETE response.
#[must_use]
pub fn delete_success_response() -> DavResponse {
    DavResponse::empty(StatusCode::NO_CONTENT)
}

/// Compares DAV resource identity while ignoring collection trailing slashes.
#[must_use]
pub fn same_resource_path(left: &str, right: &str) -> bool {
    resource_identity_path(left) == resource_identity_path(right)
}

/// Returns whether `child` is strictly below `parent` on a DAV path-segment boundary.
#[must_use]
pub fn is_descendant_path(parent: &str, child: &str) -> bool {
    let parent = resource_identity_path(parent);
    let child = resource_identity_path(child);
    if parent == "/" || parent == child {
        return false;
    }
    child.starts_with(&format!("{parent}/"))
}

/// Returns whether `member` is strictly below `collection`, which may be the mount root.
pub(crate) fn is_inside(collection: &str, member: &str) -> bool {
    !same_resource_path(collection, member)
        && (resource_identity_path(collection) == "/" || is_descendant_path(collection, member))
}

/// Re-roots a canonical descendant path from one mutation tree to another.
///
/// Only a complete path-segment prefix is stripped. An unmatched path is attached to the
/// destination root unchanged so callers can preserve the original hierarchy in failure paths.
#[must_use]
pub fn replace_relative_prefix(
    path: &str,
    source_prefix: &str,
    destination_prefix: &str,
) -> String {
    let source_prefix = source_prefix.trim_end_matches('/');
    let destination_prefix = destination_prefix.trim_end_matches('/');
    let suffix = path
        .strip_prefix(source_prefix)
        .filter(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        .unwrap_or(path);
    if suffix.is_empty() {
        format!("{destination_prefix}/")
    } else {
        format!("{destination_prefix}{suffix}")
    }
}

/// Builds the cache-safe 201/204 response selected by whether the destination existed before.
#[must_use]
pub fn mutation_success_response(destination_before: Existence) -> DavResponse {
    no_store_empty_response(created_or_replaced(destination_before))
}

/// 201 for a resource a write created, 204 for one it replaced (RFC 9110 §9.3.4, RFC 4918 §9.8.5
/// and §9.9.4).
pub(crate) const fn created_or_replaced(before: Existence) -> StatusCode {
    match before {
        Existence::Exists => StatusCode::NO_CONTENT,
        Existence::Missing => StatusCode::CREATED,
    }
}

/// Builds a 207 response for typed recursive mutation failures.
///
/// # Errors
///
/// Returns [`DavMultiStatusError`] when the failure response exceeds default limits.
pub fn mutation_multistatus_response(
    prefix: &str,
    failures: &[DavMutationFailure],
) -> Result<DavResponse, DavMultiStatusError> {
    mutation_multistatus_response_with_limits(prefix, failures, DavMultiStatusLimits::default())
}

/// Builds a bounded 207 response for typed recursive mutation failures.
///
/// # Errors
///
/// Returns [`DavMultiStatusError`] when the failure response exceeds supplied limits.
pub fn mutation_multistatus_response_with_limits(
    prefix: &str,
    failures: &[DavMutationFailure],
    limits: DavMultiStatusLimits,
) -> Result<DavResponse, DavMultiStatusError> {
    let items = failures
        .iter()
        .map(|failure| failure.to_multistatus_item(prefix));
    let body = dav_multistatus_bytes(items, limits)?;
    let mut response = DavResponse::bytes(StatusCode::MULTI_STATUS, body);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// Normalizes a DAV resource identity by removing collection trailing slashes.
#[must_use]
pub fn resource_identity_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}
