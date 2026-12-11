//! LOCK and UNLOCK ([RFC 4918 §9.10](https://www.rfc-editor.org/rfc/rfc4918#section-9.10),
//! [§9.11](https://www.rfc-editor.org/rfc/rfc4918#section-9.11)), and the lock checks every
//! other change runs.
//!
//! [`lock`] and [`unlock`] run the whole method: they parse the request, evaluate its `If` header,
//! decide who may use a lock, call the product's [`DavLockSystem`], and answer every outcome with
//! the status RFC 4918 gives it. The product implements the lock port and nothing else.

use aster_forge_utils::http_validators::Existence;
use std::time::{Duration, SystemTime};

use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderValue, StatusCode};

use crate::methods::resource::{DavParent, is_inside, resolve_parent};
use crate::ports::credential::{
    is_expired, resolve_mutation_credentials, submitted_credentials, submitted_lock_tokens,
};
use crate::wire::headers::{DavIfEvaluationError, DavProtocolErrorKind};
use crate::wire::multistatus::{DavMultiStatusLimits, dav_multistatus_bytes};
use crate::wire::response::{
    backend_error_response, if_evaluation_error_response, no_store_empty_response,
    protocol_error_response, xml_request_error_response,
};
use crate::wire::xml::response::DavMultiStatusItem;
use crate::{
    path::{DavPath, href_for_dav_path},
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavLock, DavLockAcquireRequest,
        DavLockError, DavLockRefusal, DavLockRemoval, DavLockRenewal, DavLockScope, DavLockSystem,
        DavRequestResource, DavTarget, DavWriteError,
    },
    ports::credential::{DavLockFacts, DavMutationCredentials, DavPrincipal},
    wire::headers::{
        DavProtocolError, DavTreeDepth, Depth, parse_depth_header, parse_lock_timeout,
        parse_lock_token_header,
    },
    wire::response::DavResponse,
    wire::xml::response::{
        DavErrorCondition, DavLockXml, dav_error_element, dav_lock_response_element,
    },
    wire::xml::{DavXmlError, DavXmlFragment, parse_lock_request},
};

/// Runs a LOCK request ([RFC 4918 §9.10](https://www.rfc-editor.org/rfc/rfc4918#section-9.10))
/// on the request's resolved resource and returns its response.
///
/// A LOCK with a body creates a lock (§9.10.1); one without a body refreshes the lock whose token
/// its `If` header submits (§9.10.2). In order:
///
/// 1. An anonymous `principal` is refused with 403. "There is no requirement for servers to
///    accept LOCK requests from all users or from anonymous users"
///    ([§6.4](https://www.rfc-editor.org/rfc/rfc4918#section-6.4)), and nobody could use a lock
///    without a creator. A server that can authenticate the client answers 401 with its own
///    challenge before calling this ([RFC 9110 §15.5.2](https://www.rfc-editor.org/rfc/rfc9110#section-15.5.2)).
/// 2. The `Timeout` header is negotiated down to `maximum_timeout`
///    ([§10.7](https://www.rfc-editor.org/rfc/rfc4918#section-10.7): the server "is not required to
///    honor or even consider" it). The RFC leaves open what a value the server cannot read gets:
///    ignoring it or refusing the request. **Chosen: 400.** Ignoring it would grant a lifetime the
///    client did not ask for.
/// 3. The body is the `DAV:lockinfo` of §14.11. A refresh "MUST NOT have a body" and names
///    exactly one lock token in `If` (§9.10.2); §9.10.2 gives no status for a refresh that names
///    none or several, and **Forge chooses 400**, the status of a malformed request
///    ([RFC 9110 §15.5.1](https://www.rfc-editor.org/rfc/rfc9110#section-15.5.1)). A new lock
///    reads `Depth`: 0 or infinity, infinity when absent (§9.10.3). "Values other than 0 or
///    infinity MUST NOT be used" says what a client must not send, not what a server answers;
///    **Forge chooses 400** for it, as for any malformed header. A refresh ignores `Depth`, as it
///    MUST.
/// 4. A new lock on an unmapped URL checks the parent's locks first (step 6): RFC 9110 §13.2.1
///    puts a failure detectable before the method acts ahead of the preconditions. Then the `If`
///    header is evaluated once ([§10.4](https://www.rfc-editor.org/rfc/rfc4918#section-10.4)); a
///    false one is 412. For a refresh whose token names no active lock that covers the resource
///    (it expired, was removed, or is rooted elsewhere), the 412 carries
///    `DAV:lock-token-matches-request-uri`, which §9.10.6 names for exactly that case, whether
///    the `If` list that submitted the token was tagged or not.
/// 5. A refresh needs a visible lock with the token that covers the resource (else 412 with
///    `DAV:lock-token-matches-request-uri`, §9.10.6), created by the principal (else 403), and
///    answers 200 with the lock's `DAV:lockdiscovery` and no `Lock-Token` header (§9.10.2).
/// 6. A new lock on an unmapped URL creates a resource ([§7.3](https://www.rfc-editor.org/rfc/rfc4918#section-7.3)),
///    which adds a member to the parent: the parent's locks must allow that
///    ([§7.4](https://www.rfc-editor.org/rfc/rfc4918#section-7.4)), else 423 with
///    `DAV:lock-token-submitted`. The backend checks them again in its transaction.
/// 7. [`DavLockSystem::lock`] acquires the lock atomically. Success is 200, or 201 when the lock
///    created the resource (§9.10.6, §7.3), with the lock in `DAV:lockdiscovery` and its token in
///    `Lock-Token` (§9.10.1). A conflicting lock on the resource or above it is 423 with
///    `DAV:no-conflicting-lock` naming its root (§9.10.6). A conflicting lock on a member of a
///    depth-infinity lock is a 207 Multi-Status: the member with 423 and
///    `DAV:no-conflicting-lock`, and the Request-URI with 424
///    ([§9.10.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.3)). A missing parent is
///    409 (§9.10.6). A backend's limit on locks is 507: the RFC names no status for it, and
///    **Forge chooses** "unable to store the representation needed to successfully complete the
///    request" ([§11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5)), since a lock is
///    state the server stores, over 503, which promises the request may succeed later.
///
/// Every response carries `Cache-Control: no-store`: "Responses to this method MUST NOT be
/// cached" (§9.10).
pub async fn lock<F, L>(
    filesystem: &F,
    lock_system: &L,
    request: &DavRequestResource<'_, F::Target>,
    principal: DavPrincipal,
    body: &[u8],
    maximum_timeout: Duration,
    prefix: &str,
) -> DavResponse
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    let plan = match plan_lock_request(request, &principal, body, maximum_timeout) {
        Ok(plan) => plan,
        Err(error) => return lock_plan_error_response(error),
    };
    let target = request.target();
    let acquire = match plan {
        DavLockPlan::Refresh { token, timeout } => {
            let credentials = match resolve_mutation_credentials(
                principal,
                filesystem,
                lock_system,
                request,
                prefix,
            )
            .await
            {
                Ok(credentials) => credentials,
                Err(error) => {
                    // §9.10.6 names the condition for a token whose lock is gone or elsewhere,
                    // also when that made an untagged `If` false already.
                    if is_precondition_failed(&error)
                        && matches!(
                            covering_lock(lock_system, target, &token).await,
                            Err(DavLockError::TokenMismatch)
                        )
                    {
                        return lock_condition_response(
                            StatusCode::PRECONDITION_FAILED,
                            &DavErrorCondition::LockTokenMatchesRequestUri,
                        );
                    }
                    return if_evaluation_error_response(&error);
                }
            };
            // The response's remaining time is measured from a clock read before the refresh
            // commits, so nothing can fail once it has.
            let now = match lock_system.now() {
                Ok(now) => now,
                Err(error) => return backend_error_response(&error),
            };
            return match refresh_lock(lock_system, target, &token, timeout, &credentials).await {
                Ok(lock) => {
                    lock_success_response(&lock, now, StatusCode::OK, prefix, LockGrant::Refresh)
                }
                Err(DavLockError::TokenMismatch) => lock_condition_response(
                    StatusCode::PRECONDITION_FAILED,
                    &DavErrorCondition::LockTokenMatchesRequestUri,
                ),
                Err(error) => lock_error_response(prefix, &error),
            };
        }
        DavLockPlan::Acquire {
            owner,
            timeout,
            scope,
            depth,
        } => (owner, timeout, scope, depth),
    };
    let (owner, timeout, scope, depth) = acquire;
    // RFC 9110 §13.2.1: a refusal detectable before the method acts (the parent's locks, 423)
    // precedes the `If` header's 412; the tokens count as submitted either way (§10.4.1).
    let submitted = submitted_credentials(principal.clone(), request.head());
    if let Err(error) = check_parent_of_new_lock(filesystem, lock_system, target, &submitted).await
    {
        return match error {
            AcquireError::Parent(error) => write_error_response(prefix, &error),
            AcquireError::Lock(error) => lock_error_response(prefix, &error),
        };
    }
    let credentials =
        match resolve_mutation_credentials(principal, filesystem, lock_system, request, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return if_evaluation_error_response(&error),
        };
    let Some(lock_request) =
        DavLockAcquireRequest::new(target, owner.as_ref(), timeout, scope, depth, &credentials)
    else {
        return lock_error_response(prefix, &DavLockError::Forbidden);
    };
    // As for a refresh: read the clock before the lock commits, so a clock failure leaves no lock
    // behind a 500 that carries no token.
    let now = match lock_system.now() {
        Ok(now) => now,
        Err(error) => return backend_error_response(&error),
    };
    match lock_system.lock(lock_request).await {
        Ok(result) => lock_success_response(
            &result.lock,
            now,
            match result.resource_before {
                Existence::Exists => StatusCode::OK,
                Existence::Missing => StatusCode::CREATED,
            },
            prefix,
            LockGrant::New,
        ),
        Err(DavLockError::Conflict { lock_root })
            if is_inside(target.path().as_str(), lock_root.as_str()) =>
        {
            member_conflict_response(prefix, target.path(), &lock_root)
        }
        Err(error) => lock_error_response(prefix, &error),
    }
}

/// Runs an UNLOCK request ([RFC 4918 §9.11](https://www.rfc-editor.org/rfc/rfc4918#section-9.11))
/// on the request's resolved resource and returns its response.
///
/// The token comes from the `Lock-Token` header, not from `If` (§9.11); a request without one is
/// 400 ([§9.11.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.11.1)). The `If` header "has its
/// normal meaning as a conditional header" and is evaluated first. The creator may remove the
/// lock, and so may a principal that [`DavLockSystem::may_remove_lock`] accepts
/// ([§6.4](https://www.rfc-editor.org/rfc/rfc4918#section-6.4)); anyone else gets 403. A token
/// that no visible lock covering the resource has is 409 with
/// `DAV:lock-token-matches-request-uri`. Success is 204. A lock without a creator ends by timeout
/// or through the product, never by UNLOCK.
pub async fn unlock<F, L>(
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
    let token = match parse_lock_token_header(request.head().method_headers()) {
        Ok(token) => token,
        Err(error) => return protocol_error_response(&error),
    };
    let credentials =
        match resolve_mutation_credentials(principal, filesystem, lock_system, request, prefix)
            .await
        {
            Ok(credentials) => credentials,
            Err(error) => return if_evaluation_error_response(&error),
        };
    match remove_lock(lock_system, request.target(), &token, &credentials).await {
        Ok(()) => no_store_empty_response(StatusCode::NO_CONTENT),
        Err(DavLockError::TokenMismatch) => lock_condition_response(
            StatusCode::CONFLICT,
            &DavErrorCondition::LockTokenMatchesRequestUri,
        ),
        Err(error) => lock_error_response(prefix, &error),
    }
}

/// Backend operation selected from a LOCK request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DavLockPlan {
    /// Create a new lock from a LOCK request with a body.
    Acquire {
        owner: Option<DavXmlFragment>,
        timeout: Duration,
        scope: DavLockScope,
        depth: DavTreeDepth,
    },
    /// Refresh the lock whose token the `If` header submits.
    Refresh { token: String, timeout: Duration },
}

/// Failure while parsing and selecting a LOCK operation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DavLockPlanError {
    AnonymousPrincipal,
    Protocol(DavProtocolError),
    Xml(DavXmlError),
}

impl From<DavProtocolError> for DavLockPlanError {
    fn from(error: DavProtocolError) -> Self {
        Self::Protocol(error)
    }
}

/// Selects lock acquisition or refresh and validates all protocol-owned inputs.
fn plan_lock_request<T: DavTarget>(
    request: &DavRequestResource<'_, T>,
    principal: &DavPrincipal,
    body: &[u8],
    maximum_timeout: Duration,
) -> Result<DavLockPlan, DavLockPlanError> {
    if *principal == DavPrincipal::Anonymous {
        return Err(DavLockPlanError::AnonymousPrincipal);
    }
    let head = request.head();
    let timeout = parse_lock_timeout(head.method_headers(), maximum_timeout)?;
    if body.is_empty() {
        let tokens = head
            .if_header
            .as_ref()
            .map_or_else(Vec::new, submitted_lock_tokens);
        #[expect(
            clippy::map_err_ignore,
            reason = "the error hands back the submitted tokens, and the 400 says only that there \
                      was not exactly one"
        )]
        let [token] = <[String; 1]>::try_from(tokens)
            .map_err(|_| DavProtocolError::bad_request("Invalid LOCK refresh token"))?;
        return Ok(DavLockPlan::Refresh { token, timeout });
    }
    let lockinfo = parse_lock_request(body).map_err(DavLockPlanError::Xml)?;
    let depth = match parse_depth_header(head.method_headers())? {
        None | Some(Depth::Infinity) => DavTreeDepth::Infinity,
        Some(Depth::Zero) => DavTreeDepth::Zero,
        Some(Depth::One) => {
            return Err(DavProtocolError::bad_request("Invalid Depth header").into());
        }
    };
    Ok(DavLockPlan::Acquire {
        owner: lockinfo.owner,
        timeout,
        scope: lockinfo.scope,
        depth,
    })
}

fn lock_plan_error_response(error: DavLockPlanError) -> DavResponse {
    match error {
        DavLockPlanError::AnonymousPrincipal => no_store_empty_response(StatusCode::FORBIDDEN),
        DavLockPlanError::Protocol(error) => protocol_error_response(&error),
        DavLockPlanError::Xml(error) => xml_request_error_response(error, "Invalid LOCK body")
            .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

/// Why an acquisition failed: the parent's locks before the backend ran, or the backend.
enum AcquireError {
    Parent(DavWriteError),
    Lock(DavLockError),
}

/// Checks the parent's locks of a LOCK on an unmapped URL, which creates a resource
/// ([RFC 4918 §7.3](https://www.rfc-editor.org/rfc/rfc4918#section-7.3)) and so a member of the
/// parent ([§7.4](https://www.rfc-editor.org/rfc/rfc4918#section-7.4)). A LOCK of a mapped URL
/// changes no parent.
async fn check_parent_of_new_lock<F, L>(
    filesystem: &F,
    lock_system: &L,
    target: &F::Target,
    credentials: &DavMutationCredentials,
) -> Result<(), AcquireError>
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    match filesystem.metadata(target).await {
        Ok(_) => Ok(()),
        Err(error) if error.kind == DavBackendErrorKind::NotFound => {
            let parent = resolve_parent(filesystem, target)
                .await
                .map_err(|error| AcquireError::Lock(DavBackendError::from(error).into()))?;
            enforce_parent_unlocked(lock_system, &parent, credentials)
                .await
                .map_err(AcquireError::Parent)
        }
        Err(error) => Err(AcquireError::Lock(error.into())),
    }
}

/// Whether `If` evaluated to false, rather than failing to parse or to read state.
fn is_precondition_failed(error: &DavIfEvaluationError) -> bool {
    matches!(error, DavIfEvaluationError::Protocol(error) if error.kind() == DavProtocolErrorKind::PreconditionFailed)
}

/// The 207 for a depth-infinity LOCK that a lock on the member `lock_root` refuses.
///
/// [RFC 4918 §9.10.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.3): "If the lock cannot
/// be granted to all resources, the server MUST return a Multi-Status response with a 'response'
/// element for at least one resource that prevented the lock from being granted, along with a
/// suitable status code for that failure (e.g., 403 (Forbidden) or 423 (Locked)). Additionally,
/// if the resource causing the failure was not the resource requested, then the server SHOULD
/// include a 'response' element for the Request-URI as well, with a 'status' element containing
/// 424 Failed Dependency."
///
/// [§7.4](https://www.rfc-editor.org/rfc/rfc4918#section-7.4) says that the same LOCK "MUST fail
/// with a 423 (Locked) status code". The two contradict each other. §9.10.3 takes precedence: it
/// is the rule of the LOCK method itself, it names the resource that is in the way, which a
/// single 423 for the Request-URI cannot, and the member's response still carries the 423 and the
/// `no-conflicting-lock` condition that §7.4 asks for.
fn member_conflict_response(
    prefix: &str,
    request_uri: &DavPath,
    lock_root: &DavPath,
) -> DavResponse {
    let items = [
        DavMultiStatusItem::status(
            href_for_dav_path(prefix, lock_root),
            StatusCode::LOCKED.as_u16(),
        )
        .with_error(DavErrorCondition::NoConflictingLock {
            href: href_for_dav_path(prefix, lock_root),
        }),
        DavMultiStatusItem::status(
            href_for_dav_path(prefix, request_uri),
            StatusCode::FAILED_DEPENDENCY.as_u16(),
        ),
    ];
    let Ok(body) = dav_multistatus_bytes(items, DavMultiStatusLimits::default()) else {
        return no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut response = DavResponse::bytes(StatusCode::MULTI_STATUS, body);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The response to a lock failure whose status is the same for LOCK and UNLOCK.
fn lock_error_response(prefix: &str, error: &DavLockError) -> DavResponse {
    match error {
        DavLockError::Conflict { lock_root } => lock_condition_response(
            StatusCode::LOCKED,
            &DavErrorCondition::NoConflictingLock {
                href: href_for_dav_path(prefix, lock_root),
            },
        ),
        DavLockError::ParentLocked(refusal) => {
            write_error_response(prefix, &DavWriteError::Locked(refusal.clone()))
        }
        DavLockError::ParentMissing => no_store_empty_response(StatusCode::CONFLICT),
        DavLockError::Forbidden => no_store_empty_response(StatusCode::FORBIDDEN),
        DavLockError::LimitExceeded => no_store_empty_response(StatusCode::INSUFFICIENT_STORAGE),
        DavLockError::Backend(error) => backend_error_response(error),
        // A token names no lock in an acquisition; a backend that says so failed.
        DavLockError::TokenMismatch => no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// Rejects a mutation unless `credentials` satisfy every lock that conflicts with it.
///
/// A mutation also changes the parent of what it creates, moves or removes: check that with
/// [`enforce_parent_unlocked`].
///
/// # Errors
///
/// Returns a typed failure when lock lookup fails or a conflicting lock is not satisfied.
pub async fn enforce_unlocked<L: DavLockSystem>(
    lock_system: &L,
    target: &L::Target,
    depth: DavTreeDepth,
    credentials: &DavMutationCredentials,
) -> Result<(), DavWriteError> {
    let now = lock_system.now()?;
    let conflicts = lock_system.conflicting_locks(target, depth).await?;
    let roots = conflicts
        .iter()
        .map(|lock| lock.path.segments().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let facts = conflicts
        .iter()
        .zip(&roots)
        .map(|(lock, root)| DavLockFacts::new(lock, root))
        .collect::<Vec<_>>();
    let segments = target.path().segments().collect::<Vec<_>>();
    match credentials.blocking_lock(&segments, depth, &facts, now) {
        #[expect(
            clippy::indexing_slicing,
            reason = "`blocking_lock` returns an index into `facts`, which has one entry per \
                      conflict, in order"
        )]
        Some(blocking) => Err(blocking
            .refusal(&conflicts[blocking.index()].path, target.path())
            .into()),
        None => Ok(()),
    }
}

/// Applies [`enforce_unlocked`] at [`DavTreeDepth::Zero`] to the parent of a mutation target.
///
/// A lock on a collection protects adding and removing its members (RFC 4918 §7.4). The mount
/// root has no parent, and nothing to check.
///
/// # Errors
///
/// Returns a typed failure when the parent lock lookup fails or its lock is not satisfied.
pub async fn enforce_parent_unlocked<L: DavLockSystem>(
    lock_system: &L,
    parent: &DavParent<L::Target>,
    credentials: &DavMutationCredentials,
) -> Result<(), DavWriteError> {
    match parent.target() {
        Some(parent) => {
            enforce_unlocked(lock_system, parent, DavTreeDepth::Zero, credentials).await
        }
        None => Ok(()),
    }
}

/// Removes the lock with `token` for an UNLOCK request to `target`, if the principal may.
async fn remove_lock<L: DavLockSystem>(
    lock_system: &L,
    target: &L::Target,
    token: &str,
    credentials: &DavMutationCredentials,
) -> Result<(), DavLockError> {
    let lock = covering_lock(lock_system, target, token).await?;
    let allowed = credentials.created(lock.creator.as_ref())
        || match (credentials.principal(), &lock.creator) {
            (DavPrincipal::Authenticated(principal), Some(_)) => lock_system
                .may_remove_lock(principal, &lock)
                .await
                .map_err(DavLockError::from)?,
            _ => false,
        };
    if !allowed {
        return Err(DavLockError::Forbidden);
    }
    lock_system.unlock(DavLockRemoval { target, token }).await
}

/// Refreshes the lock with `token` for a LOCK request without a body to `target`.
///
/// Only the creator may refresh a lock, with the token submitted in `If` (RFC 4918 §9.10.2).
async fn refresh_lock<L: DavLockSystem>(
    lock_system: &L,
    target: &L::Target,
    token: &str,
    timeout: Duration,
    credentials: &DavMutationCredentials,
) -> Result<DavLock, DavLockError> {
    let lock = covering_lock(lock_system, target, token).await?;
    if !credentials.satisfies(&lock.token, lock.creator.as_ref()) {
        return Err(DavLockError::Forbidden);
    }
    lock_system
        .refresh(DavLockRenewal {
            target,
            token,
            timeout,
        })
        .await
}

/// Finds the visible lock with `token` that covers `target`.
///
/// A token names one lock for all time (RFC 4918 §6.5) and a lock's creator never changes, so a
/// decision about the creator made here still holds when the backend acts on the token.
async fn covering_lock<L: DavLockSystem>(
    lock_system: &L,
    target: &L::Target,
    token: &str,
) -> Result<DavLock, DavLockError> {
    let locks = lock_system
        .discover(target)
        .await
        .and_then(|locks| active_locks(lock_system, locks))
        .map_err(DavLockError::from)?;
    locks
        .into_iter()
        .find(|lock| lock.token == token)
        .ok_or(DavLockError::TokenMismatch)
}

/// Returns the active locks that cover `collection` or any of its direct members, each once.
///
/// One call serves a whole `Depth: 1` PROPFIND, however many pages the listing has:
/// [`DavLock::covers`] selects the locks of each member.
///
/// # Errors
///
/// Returns a backend error when the lock state or the time cannot be read.
pub async fn member_locks<L: DavLockSystem>(
    lock_system: &L,
    collection: &L::Target,
) -> Result<Vec<DavLock>, DavBackendError> {
    let locks = lock_system.discover_members(collection).await?;
    active_locks(lock_system, locks)
}

/// Drops expired locks (RFC 4918 §6.6), so that no backend has to.
pub(crate) fn active_locks<L: DavLockSystem>(
    lock_system: &L,
    mut locks: Vec<DavLock>,
) -> Result<Vec<DavLock>, DavBackendError> {
    let now = lock_system.now()?;
    locks.retain(|lock| !is_expired(lock.timeout_at, now));
    Ok(locks)
}

/// Renders one lock as a `DAV:activelock`.
///
/// Its `DAV:timeout` is "the number of seconds remaining before a lock expires"
/// ([RFC 4918 §14.29](https://www.rfc-editor.org/rfc/rfc4918#section-14.29)): the time from `now`
/// (the lock port's [`DavLockSystem::now`]) to [`DavLock::timeout_at`], zero once it has passed,
/// and `Infinite` for a lock without one.
pub(crate) fn active_lock(lock: &DavLock, now: SystemTime, prefix: &str) -> DavLockXml {
    DavLockXml {
        token: lock.token.clone(),
        owner: lock.owner.clone(),
        timeout: lock
            .timeout_at
            .map(|at| at.duration_since(now).unwrap_or(Duration::ZERO)),
        scope: lock.scope,
        depth: lock.depth,
        root_href: href_for_dav_path(prefix, &lock.path),
    }
}

/// Builds the response to a change of one resource that a lock, a precondition or the backend
/// refused.
///
/// A lock is 423 with `DAV:lock-token-submitted`, which names the lock root (RFC 4918 §16). If the
/// request did submit the token but may not use the lock, the 423 has no body: the element would
/// ask for that token again. A LOCK that conflicts with another lock gets `DAV:no-conflicting-lock` from [`lock`] instead.
#[must_use]
pub fn write_error_response(prefix: &str, error: &DavWriteError) -> DavResponse {
    match error {
        DavWriteError::Locked(DavLockRefusal::TokenNotSubmitted { lock_root, .. }) => {
            lock_condition_response(
                StatusCode::LOCKED,
                &DavErrorCondition::LockTokenSubmitted {
                    href: href_for_dav_path(prefix, lock_root),
                },
            )
        }
        DavWriteError::Locked(DavLockRefusal::NotUsable { .. }) => {
            no_store_empty_response(StatusCode::LOCKED)
        }
        DavWriteError::PreconditionFailed => {
            no_store_empty_response(StatusCode::PRECONDITION_FAILED)
        }
        DavWriteError::Backend(error) => backend_error_response(error),
    }
}

/// What a successful LOCK did: only a new lock answers with its token in `Lock-Token`
/// (RFC 4918 §9.10.1); a refresh names the lock in the `If` header it came with (§9.10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockGrant {
    New,
    Refresh,
}

fn lock_success_response(
    lock: &DavLock,
    now: SystemTime,
    status: StatusCode,
    prefix: &str,
    grant: LockGrant,
) -> DavResponse {
    let Ok(body) = dav_lock_response_element(&[active_lock(lock, now, prefix)]).to_bytes() else {
        return no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut response = DavResponse::bytes(status, body);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if grant == LockGrant::New {
        // RFC 4918 §10.5: `Lock-Token = "Lock-Token" ":" Coded-URL`.
        let Ok(value) = HeaderValue::from_str(&format!("<{}>", lock.token)) else {
            return no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        };
        response.headers.insert("Lock-Token", value);
    }
    response
}

/// An error response whose body names one RFC 4918 §16 condition, or 500 if it cannot be written.
fn lock_condition_response(status: StatusCode, condition: &DavErrorCondition) -> DavResponse {
    let Ok(body) = dav_error_element(condition).to_bytes() else {
        return no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut response = DavResponse::bytes(status, body);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests;
