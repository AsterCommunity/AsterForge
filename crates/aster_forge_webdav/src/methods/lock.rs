//! LOCK/UNLOCK protocol request planning and response composition.

use std::time::Duration;

use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::methods::resource::DavParent;
use crate::ports::credential::{is_expired, submitted_lock_tokens};
use crate::wire::response::{
    backend_error_response, no_store_empty_response, xml_request_error_response,
};
use crate::{
    path::{DavPath, href_for_dav_path},
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavLock, DavLockError, DavLockRefusal,
        DavLockRemoval, DavLockRenewal, DavLockScope, DavLockSystem, DavTarget, DavWriteError,
    },
    ports::credential::{DavLockFacts, DavMutationCredentials, DavPrincipal},
    wire::headers::{DavProtocolError, DavTreeDepth, parse_lock_timeout},
    wire::request::DavRequestHead,
    wire::response::DavResponse,
    wire::xml::response::{
        DavErrorCondition, DavLockXml, dav_error_element, dav_lock_discovery_element,
        dav_lock_response_element,
    },
    wire::xml::{DavXmlElement, DavXmlError, DavXmlFragment, parse_lock_request},
};

/// Backend operation selected from a LOCK request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavLockPlan {
    /// Create a new lock from a LOCK request without a submitted lock token.
    Acquire {
        /// Client-supplied `DAV:owner` XML.
        owner: Option<DavXmlFragment>,
        /// Negotiated lock lifetime after clamping the `Timeout` header.
        timeout: Duration,
        /// Requested scope.
        scope: DavLockScope,
        /// Requested depth: `Depth: 0` or `infinity`, which is also the default (§9.10.3).
        depth: DavTreeDepth,
    },
    /// Refresh an existing lock submitted through an `If` header token.
    Refresh {
        /// Lock token identifying the refreshed lock.
        token: String,
        /// Renewed lock lifetime after clamping the `Timeout` header.
        timeout: Duration,
    },
}

/// Failure while parsing and selecting a LOCK operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavLockPlanError {
    /// An anonymous request asked for a lock or a refresh. RFC 4918 §6.4 does not require servers
    /// to accept that, and nobody could use the lock.
    ///
    /// [`lock_forbidden_response`] answers 403. A server that can authenticate the client sends a
    /// 401 instead, which needs the server's own `WWW-Authenticate` challenge (RFC 9110 §15.5.2).
    #[error("an anonymous principal cannot hold a lock")]
    AnonymousPrincipal,
    /// A LOCK header was malformed or a precondition failed.
    #[error(transparent)]
    Protocol(#[from] DavProtocolError),
    /// The LOCK request body XML was invalid.
    #[error(transparent)]
    Xml(#[from] DavXmlError),
}

/// Rejects a mutation unless `credentials` satisfy every lock that conflicts with it.
///
/// A mutation also changes the parent of what it creates, moves or removes: check that with
/// [`enforce_parent_unlocked`].
///
/// # Errors
///
/// Returns a typed failure when lock lookup fails or a conflicting lock is not satisfied.
pub async fn enforce_unlocked<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    target: &T,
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
        Some(blocking) => Err(blocking.refusal(&conflicts[blocking.index()].path).into()),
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
pub async fn enforce_parent_unlocked<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    parent: &DavParent<T>,
    credentials: &DavMutationCredentials,
) -> Result<(), DavWriteError> {
    match parent.target() {
        Some(parent) => {
            enforce_unlocked(lock_system, parent, DavTreeDepth::Zero, credentials).await
        }
        None => Ok(()),
    }
}

/// Removes the lock with `token` for an UNLOCK request to `target`.
///
/// RFC 4918 §9.11 takes the token from the `Lock-Token` header, not from `If`. The creator may
/// remove the lock, and so may a principal that [`DavLockSystem::may_remove_lock`] accepts. A lock
/// without a creator ends by timeout or through the product, never by UNLOCK.
///
/// # Errors
///
/// Returns [`DavLockError::TokenMismatch`] when no visible lock with this token covers `target`
/// (409), [`DavLockError::Forbidden`] when the principal may not remove it (403, §9.11.1), and the
/// backend's error otherwise.
pub async fn unlock<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    target: &T,
    token: &str,
    credentials: &DavMutationCredentials,
) -> Result<(), DavLockError> {
    let lock = covering_lock(lock_system, target, token).await?;
    let allowed = credentials.created(lock.creator.as_ref())
        || match (credentials.principal(), &lock.creator) {
            (DavPrincipal::Authenticated(principal), Some(_)) => lock_system
                .may_remove_lock(principal, &lock)
                .await
                .map_err(|error| lookup_error(&error))?,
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
///
/// # Errors
///
/// Returns [`DavLockError::TokenMismatch`] when no visible lock with this token covers `target`
/// (412, §9.10.6), [`DavLockError::Forbidden`] when the request does not satisfy the lock (403),
/// and the backend's error otherwise.
pub async fn refresh_lock<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    target: &T,
    token: &str,
    timeout: Option<Duration>,
    credentials: &DavMutationCredentials,
) -> Result<DavLock, DavLockError> {
    let lock = covering_lock(lock_system, target, token).await?;
    if !credentials.satisfies(&lock.token, lock.creator.as_ref()) {
        return Err(DavLockError::Forbidden);
    }
    lock_system
        .refresh(DavLockRenewal { target, token }, timeout)
        .await
}

/// Finds the visible lock with `token` that covers `target`.
///
/// A token names one lock for all time (RFC 4918 §6.5) and a lock's creator never changes, so a
/// decision about the creator made here still holds when the backend acts on the token.
async fn covering_lock<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    target: &T,
    token: &str,
) -> Result<DavLock, DavLockError> {
    let locks = lock_system
        .discover(target)
        .await
        .and_then(|locks| active_locks(lock_system, locks))
        .map_err(|error| lookup_error(&error))?;
    locks
        .into_iter()
        .find(|lock| lock.token == token)
        .ok_or(DavLockError::TokenMismatch)
}

/// Keeps a backend's refusal apart from its failures: 403, not 500.
fn lookup_error(error: &DavBackendError) -> DavLockError {
    match error.kind {
        DavBackendErrorKind::Forbidden => DavLockError::Forbidden,
        _ => DavLockError::Backend,
    }
}

/// Returns the active locks that cover `collection` or any of its direct members, each once.
///
/// One call serves a whole `Depth: 1` PROPFIND, however many pages the listing has:
/// [`DavLock::covers`] selects the locks of each member.
///
/// # Errors
///
/// Returns a backend error when the lock state or the time cannot be read.
pub async fn member_locks<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    collection: &T,
) -> Result<Vec<DavLock>, DavBackendError> {
    let locks = lock_system.discover_members(collection).await?;
    active_locks(lock_system, locks)
}

/// Drops expired locks (RFC 4918 §6.6), so that no backend has to.
pub(crate) fn active_locks<T: DavTarget>(
    lock_system: &dyn DavLockSystem<Target = T>,
    mut locks: Vec<DavLock>,
) -> Result<Vec<DavLock>, DavBackendError> {
    let now = lock_system.now()?;
    locks.retain(|lock| !is_expired(lock.timeout_at, now));
    Ok(locks)
}

/// Selects lock acquisition or refresh and validates all protocol-owned inputs.
///
/// # Errors
///
/// Returns [`DavLockPlanError`] when LOCK headers, body, target state, or timeout is invalid.
pub fn plan_lock_request(
    headers: &HeaderMap,
    body: &[u8],
    request_head: &DavRequestHead,
    principal: &DavPrincipal,
    maximum_timeout: Duration,
) -> Result<DavLockPlan, DavLockPlanError> {
    // RFC 4918 §8.1: authorization errors come before errors in the request.
    if *principal == DavPrincipal::Anonymous {
        return Err(DavLockPlanError::AnonymousPrincipal);
    }
    let timeout = parse_lock_timeout(headers, maximum_timeout)?;
    if body.is_empty() {
        let tokens = request_head
            .if_header
            .as_ref()
            .map_or_else(Vec::new, submitted_lock_tokens);
        if tokens.len() != 1 {
            return Err(DavProtocolError::bad_request("Invalid LOCK refresh token").into());
        }
        return Ok(DavLockPlan::Refresh {
            token: tokens[0].clone(),
            timeout,
        });
    }

    let request = parse_lock_request(body)?;
    // RFC 4918 §9.10.3: a LOCK has depth 0 or infinity.
    let depth: DavTreeDepth = request_head
        .depth
        .ok_or_else(|| DavProtocolError::bad_request("LOCK Depth was not parsed"))?
        .try_into()?;
    Ok(DavLockPlan::Acquire {
        owner: request.owner,
        timeout,
        scope: request.scope,
        depth,
    })
}

fn lock_success_response(
    lock: &DavLock,
    status: StatusCode,
    prefix: &str,
    include_lock_token_header: bool,
) -> Result<DavResponse, DavXmlError> {
    let body = dav_lock_response_element(&[DavLockXml {
        token: lock.token.clone(),
        owner: lock.owner.clone(),
        timeout: lock.timeout,
        scope: lock.scope,
        depth: lock.depth,
        root_href: href_for_dav_path(prefix, &lock.path),
    }])
    .to_bytes()?;
    let mut response = DavResponse::bytes(status, body);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    if include_lock_token_header {
        let value = HeaderValue::from_str(&format!("<{}>", lock.token))
            .map_err(|_| DavXmlError::Malformed)?;
        response.headers.insert("Lock-Token", value);
    }
    Ok(response)
}

/// Builds the successful response for a LOCK refresh.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the refreshed lock response cannot be encoded.
pub fn lock_refresh_success_response(
    lock: &DavLock,
    prefix: &str,
) -> Result<DavResponse, DavXmlError> {
    lock_success_response(lock, StatusCode::OK, prefix, false)
}

/// Builds the 200/201 response for a LOCK acquisition.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the acquired lock response cannot be encoded.
pub fn lock_acquire_success_response(
    lock: &DavLock,
    prefix: &str,
    resource_existed: bool,
) -> Result<DavResponse, DavXmlError> {
    lock_success_response(
        lock,
        if resource_existed {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        },
        prefix,
        true,
    )
}

/// Builds the `DAV:lockdiscovery` property from backend lock values.
#[must_use]
pub fn lock_discovery_element(locks: &[DavLock], prefix: &str) -> DavXmlElement {
    let locks = locks
        .iter()
        .map(|lock| DavLockXml {
            token: lock.token.clone(),
            owner: lock.owner.clone(),
            timeout: lock.timeout,
            scope: lock.scope,
            depth: lock.depth,
            root_href: href_for_dav_path(prefix, &lock.path),
        })
        .collect::<Vec<_>>();
    dav_lock_discovery_element(&locks)
}

/// Builds the response to a change of one resource that a lock, a precondition or the backend
/// refused.
///
/// A lock is 423 with `DAV:lock-token-submitted`, which names the lock root (RFC 4918 §16). If the
/// request did submit the token but may not use the lock, the 423 has no body: the element would
/// ask for that token again. A refused LOCK gets [`lock_acquire_conflict_response`] instead.
#[must_use]
pub fn write_error_response(prefix: &str, error: &DavWriteError) -> DavResponse {
    match error {
        DavWriteError::Locked(DavLockRefusal::TokenNotSubmitted { lock_root }) => {
            lock_condition_response(
                StatusCode::LOCKED,
                &DavErrorCondition::LockTokenSubmitted {
                    href: href_for_dav_path(prefix, lock_root),
                },
            )
            .unwrap_or_else(|_| no_store_empty_response(StatusCode::INTERNAL_SERVER_ERROR))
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

/// Builds the 423 response for a LOCK request that conflicts with the lock rooted at `lock_root`.
///
/// RFC 4918 §7.4: a depth-infinity LOCK on a collection with a conflicting lock on a member "MUST
/// fail with a 423 (Locked) status code, and the response SHOULD contain the 'no-conflicting-lock'
/// precondition". §9.10.3 asks for a Multi-Status when a lock cannot be granted to all resources.
/// §7.4 is the specific rule for a conflicting lock, and the condition names the same resource, so
/// 423 is the answer here. Members that cannot be locked for another reason, such as missing
/// permission, remain a case for §9.10.3.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the response cannot be encoded.
pub fn lock_acquire_conflict_response(
    prefix: &str,
    lock_root: &DavPath,
) -> Result<DavResponse, DavXmlError> {
    lock_condition_response(
        StatusCode::LOCKED,
        &DavErrorCondition::NoConflictingLock {
            href: href_for_dav_path(prefix, lock_root),
        },
    )
}

/// Builds the 412 response for a refresh whose lock does not exist or does not cover the request
/// (RFC 4918 §9.10.6).
///
/// A lock that expired or was removed usually shows up earlier, as a false `If` header of the
/// refresh request. This response fits there too.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the response cannot be encoded.
pub fn refresh_token_mismatch_response() -> Result<DavResponse, DavXmlError> {
    lock_condition_response(
        StatusCode::PRECONDITION_FAILED,
        &DavErrorCondition::LockTokenMatchesRequestUri,
    )
}

/// Builds the 409 response for an UNLOCK token that does not match the request URI.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the token-mismatch response cannot be encoded.
pub fn unlock_token_mismatch_response() -> Result<DavResponse, DavXmlError> {
    lock_condition_response(
        StatusCode::CONFLICT,
        &DavErrorCondition::LockTokenMatchesRequestUri,
    )
}

/// Builds the 403 response for a lock the principal may not create, refresh or remove.
#[must_use]
pub fn lock_forbidden_response() -> DavResponse {
    no_store_empty_response(StatusCode::FORBIDDEN)
}

/// Builds the successful cache-safe UNLOCK response.
#[must_use]
pub fn unlock_success_response() -> DavResponse {
    no_store_empty_response(StatusCode::NO_CONTENT)
}

/// Builds the active-lock capacity response.
#[must_use]
pub fn lock_limit_response() -> DavResponse {
    let mut response = DavResponse::bytes(
        StatusCode::INSUFFICIENT_STORAGE,
        "WebDAV active lock limit exceeded",
    );
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Maps LOCK XML failures to their protocol response.
///
/// # Errors
///
/// Returns [`DavXmlError`] when the lock XML error response cannot be encoded.
pub fn lock_xml_error_response(error: DavXmlError) -> Result<DavResponse, DavXmlError> {
    xml_request_error_response(error, "Invalid LOCK body")
}

fn lock_condition_response(
    status: StatusCode,
    condition: &DavErrorCondition,
) -> Result<DavResponse, DavXmlError> {
    let mut response = DavResponse::bytes(status, dav_error_element(condition).to_bytes()?);
    response.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}
