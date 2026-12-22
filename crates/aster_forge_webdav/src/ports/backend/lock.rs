//! Locking: the lock state the product persists and the port Forge drives for LOCK and UNLOCK
//! ([RFC 4918 §6](https://www.rfc-editor.org/rfc/rfc4918#section-6)).

use aster_forge_utils::http_validators::Existence;
use std::future::Future;
use std::hash::Hash;
use std::time::{Duration, SystemTime};

use super::{DavBackendError, DavBackendErrorKind, DavLockRefusal, DavTarget};
use crate::ports::credential::protects;
use crate::{
    path::DavPath,
    ports::credential::{DavMutationCredentials, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::xml::DavXmlFragment,
};

/// Protocol-visible lock state persisted by the product adapter.
#[derive(Debug, Clone)]
pub struct DavLock {
    /// Opaque lock token URI identifying this lock.
    pub token: String,
    /// Root path the lock directly covers.
    pub path: DavPath,
    /// Principal that created the lock through `WebDAV` (RFC 4918 §6.4).
    ///
    /// `None` for a lock that no `WebDAV` principal created, such as one of another protocol or of
    /// the product itself, and for a lock whose creator was not recorded. Such a lock is listed
    /// like any other, but no `WebDAV` request can use, refresh or remove it.
    pub creator: Option<DavPrincipalId>,
    /// Client-supplied `owner` XML.
    pub owner: Option<DavXmlFragment>,
    /// Absolute expiry time, or `None` for a lock that does not expire (`Infinite`). Forge
    /// renders the seconds remaining from it against [`DavLockSystem::now`]
    /// ([RFC 4918 §14.29](https://www.rfc-editor.org/rfc/rfc4918#section-14.29)).
    pub timeout_at: Option<SystemTime>,
    /// Exclusive or shared.
    pub scope: DavLockScope,
    /// The lock root alone, or the whole subtree below it.
    pub depth: DavTreeDepth,
}

/// The scope of a lock (RFC 4918 §6.1, §14.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavLockScope {
    /// Only its creator may change what the lock protects.
    Exclusive,
    /// Other principals may hold shared locks on the same resources (§6.2).
    Shared,
}

impl DavLock {
    /// Reports whether this lock covers the resource at `path`.
    ///
    /// RFC 4918 §6.1 and §7.4: a lock covers its own root, and a depth-infinity lock also covers
    /// every descendant of that root. Collection trailing slashes do not change the answer.
    #[must_use]
    pub fn covers(&self, path: &DavPath) -> bool {
        let root = self.path.segments().collect::<Vec<_>>();
        let path = path.segments().collect::<Vec<_>>();
        protects(&root, self.depth, &path)
    }
}

/// Failure while acquiring, refreshing or removing a lock.
///
/// [`crate::methods::lock::lock`] and [`crate::methods::lock::unlock`] answer each with the status
/// RFC 4918 gives it; a backend never builds a response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavLockError {
    /// An existing lock conflicts with the requested one
    /// ([RFC 4918 §9.10.5](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.5)): 423 with
    /// `DAV:no-conflicting-lock` naming its root
    /// ([§9.10.6](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.6)). A lock rooted at a
    /// member of a depth-infinity LOCK is a 207 naming that member
    /// ([§9.10.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.3)).
    #[error("a lock on `{lock_root:?}` conflicts with the requested lock")]
    Conflict {
        /// Root of the conflicting lock.
        lock_root: DavPath,
    },
    /// The lock would create a resource ([RFC 4918 §7.3](https://www.rfc-editor.org/rfc/rfc4918#section-7.3)),
    /// and the request does not satisfy a lock on its parent, which protects "any request that
    /// would create a new resource in a write locked collection"
    /// ([§7.4](https://www.rfc-editor.org/rfc/rfc4918#section-7.4)). The client lacks a token
    /// here, not a compatible lock, so the response is the one for any refused write.
    #[error(transparent)]
    ParentLocked(DavLockRefusal),
    /// The lock would create a resource whose parent collection does not exist: 409
    /// ([RFC 4918 §9.10.6](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.6)).
    #[error("the parent collection of the lock target does not exist")]
    ParentMissing,
    /// No visible lock with the submitted token covers the request's resource: 412 for a refresh
    /// ([§9.10.6](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.6)), 409 for UNLOCK
    /// ([§9.11.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.11.1)).
    #[error("no lock with the submitted token covers the resource")]
    TokenMismatch,
    /// The principal may not hold, refresh or remove the lock: 403
    /// ([§9.11.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.11.1)). This is the one
    /// representation of a refusal: Forge's own (the principal did not create the lock) and a
    /// backend's alike. A [`DavBackendError`] of kind [`DavBackendErrorKind::Forbidden`] converts to
    /// this variant, never to [`Self::Backend`].
    #[error("the principal may not use this lock")]
    Forbidden,
    /// The backend's lock store is at a limit (the number of locks, a metadata budget): a plain
    /// 507 ([RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5)). This is the
    /// one representation of that refusal: a [`DavBackendError`] of kind
    /// [`DavBackendErrorKind::StorageLimit`] converts to this variant, never to [`Self::Backend`].
    #[error("the lock limit is reached")]
    LimitExceeded,
    /// Any other backend failure, answered by its kind; never [`DavBackendErrorKind::Forbidden`]
    /// or [`DavBackendErrorKind::StorageLimit`], which are [`Self::Forbidden`] and
    /// [`Self::LimitExceeded`].
    #[error(transparent)]
    Backend(DavBackendError),
}

impl From<DavBackendError> for DavLockError {
    /// A backend's refusal is [`Self::Forbidden`], its storage limit [`Self::LimitExceeded`];
    /// every other failure is [`Self::Backend`].
    fn from(error: DavBackendError) -> Self {
        match error.kind {
            DavBackendErrorKind::Forbidden => Self::Forbidden,
            DavBackendErrorKind::StorageLimit => Self::LimitExceeded,
            DavBackendErrorKind::NotFound
            | DavBackendErrorKind::Conflict
            | DavBackendErrorKind::AlreadyExists
            | DavBackendErrorKind::QuotaExceeded
            | DavBackendErrorKind::PayloadTooLarge
            | DavBackendErrorKind::InvalidInput
            | DavBackendErrorKind::Unsupported
            | DavBackendErrorKind::Internal => Self::Backend(error),
        }
    }
}

/// Outcome of a successful lock acquisition.
#[derive(Debug, Clone)]
pub struct DavLockAcquireResult {
    /// Persisted lock state as created.
    pub lock: DavLock,
    /// Whether the locked resource already existed before the request.
    pub resource_before: Existence,
}

/// A new lock on the request's own resource, which only [`crate::methods::lock::lock`] builds.
///
/// A LOCK always locks the request's resource. The target read before the transaction only saves
/// work: in its transaction the backend resolves `target().path()` again, because since the
/// pre-read the resource may have appeared, gone, or moved (a concurrent MOVE leaves an id-keyed
/// resource at another path), and the lock is always recorded for the path.
/// [`DavLockAcquireResult::resource_before`] and a lock-null resource's parent come from that
/// in-transaction resolution, never from the pre-read target.
#[derive(Debug)]
pub struct DavLockAcquireRequest<'a, T> {
    target: &'a T,
    owner: Option<&'a DavXmlFragment>,
    timeout: Duration,
    scope: DavLockScope,
    depth: DavTreeDepth,
    creator: &'a DavPrincipalId,
    credentials: &'a DavMutationCredentials,
}

impl<'a, T> DavLockAcquireRequest<'a, T> {
    /// Asks for a lock on `target` in the name of the principal in `credentials`, or `None` for an
    /// anonymous principal: no lock is stored without a creator
    /// ([RFC 4918 §6.4](https://www.rfc-editor.org/rfc/rfc4918#section-6.4)).
    pub(crate) fn new(
        target: &'a T,
        owner: Option<&'a DavXmlFragment>,
        timeout: Duration,
        scope: DavLockScope,
        depth: DavTreeDepth,
        credentials: &'a DavMutationCredentials,
    ) -> Option<Self> {
        Some(Self {
            target,
            owner,
            timeout,
            scope,
            depth,
            creator: credentials.principal_id()?,
            credentials,
        })
    }

    /// Returns the request's resolved resource. Its path is the lock root ([`DavTarget::path`]).
    #[must_use]
    pub const fn target(&self) -> &'a T {
        self.target
    }

    /// Returns the client's `DAV:owner` XML, which the backend stores unchanged
    /// ([RFC 4918 §9.10.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.1)).
    #[must_use]
    pub const fn owner(&self) -> Option<&'a DavXmlFragment> {
        self.owner
    }

    /// Returns the lifetime Forge negotiated from the `Timeout` header
    /// ([RFC 4918 §10.7](https://www.rfc-editor.org/rfc/rfc4918#section-10.7)).
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Returns the requested scope.
    #[must_use]
    pub const fn scope(&self) -> DavLockScope {
        self.scope
    }

    /// Returns the requested depth: 0 or infinity
    /// ([RFC 4918 §9.10.3](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.3)).
    #[must_use]
    pub const fn depth(&self) -> DavTreeDepth {
        self.depth
    }

    /// Returns the creator to store with the lock: the principal of [`Self::credentials`].
    #[must_use]
    pub const fn creator(&self) -> &'a DavPrincipalId {
        self.creator
    }

    /// Returns the request's credentials, for the parent's locks when the lock creates a resource.
    #[must_use]
    pub const fn credentials(&self) -> &'a DavMutationCredentials {
        self.credentials
    }
}

/// Permission to remove one lock, issued by [`crate::methods::lock::unlock`].
#[derive(Debug)]
pub struct DavLockRemoval<'a, T> {
    pub(crate) target: &'a T,
    pub(crate) token: &'a str,
}

impl<T> Clone for DavLockRemoval<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for DavLockRemoval<'_, T> {}

impl<'a, T> DavLockRemoval<'a, T> {
    /// Returns the request's target, which the lock covers.
    #[must_use]
    pub const fn target(&self) -> &'a T {
        self.target
    }

    /// Returns the token of the lock to remove.
    #[must_use]
    pub const fn token(&self) -> &'a str {
        self.token
    }
}

/// Permission to refresh one lock, issued by [`crate::methods::lock::lock`].
#[derive(Debug)]
pub struct DavLockRenewal<'a, T> {
    pub(crate) target: &'a T,
    pub(crate) token: &'a str,
    pub(crate) timeout: Duration,
}

impl<T> Clone for DavLockRenewal<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for DavLockRenewal<'_, T> {}

impl<'a, T> DavLockRenewal<'a, T> {
    /// Returns the request's target, which the lock covers.
    #[must_use]
    pub const fn target(&self) -> &'a T {
        self.target
    }

    /// Returns the token of the lock to refresh.
    #[must_use]
    pub const fn token(&self) -> &'a str {
        self.token
    }

    /// Returns the new lifetime Forge negotiated from the `Timeout` header
    /// ([RFC 4918 §9.10.2](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.2)).
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// Canonical lock persistence and conflict backend port.
///
/// The methods that list locks may include expired ones, which Forge drops by [`Self::now`]. In
/// their own transactions, `lock` and `refresh` check expiry themselves.
pub trait DavLockSystem: Send + Sync {
    /// The resolved resource the lock reads take: the request's [`DavResolve::Target`](super::DavResolve::Target).
    type Target: DavTarget;

    /// Reads the clock that lock timeouts are measured with.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the time is unknown. No lock decision is made then.
    fn now(&self) -> Result<SystemTime, DavBackendError>;

    /// Acquires a new lock atomically. Called through [`crate::methods::lock::lock`], which has
    /// evaluated the request's `If` header and checked the parent's locks of a lock that creates a
    /// resource.
    ///
    /// Re-resolve `request.target().path()` in the transaction: the pre-read target only saves
    /// work, and the resource may have appeared, gone or moved since (see
    /// [`DavLockAcquireRequest`]). Whether the resource existed, and a lock-null resource's parent,
    /// come from that resolution.
    ///
    /// In its transaction the backend ignores expired locks, whose time it compares after the row
    /// locks ([RFC 4918 §6.6](https://www.rfc-editor.org/rfc/rfc4918#section-6.6)), and enforces
    /// its own limits on the lock store, the number of locks or a metadata budget
    /// ([`DavLockError::LimitExceeded`], which a [`DavBackendErrorKind::StorageLimit`] converts
    /// to).
    ///
    /// The lock compatibility of [RFC 4918 §9.10.5](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.5)
    /// applies to locks with a creator. A lock without one is somebody else's whatever its scope,
    /// so it conflicts with every new lock, shared or exclusive, that would protect a resource it
    /// protects.
    ///
    /// # Errors
    ///
    /// Returns a typed lock failure such as a conflicting lock or a missing parent. A lock that
    /// creates a resource checks the parent's locks with [`DavLockAcquireRequest::credentials`] in
    /// the same transaction, and returns [`DavLockError::ParentLocked`] if one blocks.
    fn lock<'a>(
        &'a self,
        request: DavLockAcquireRequest<'a, Self::Target>,
    ) -> impl Future<Output = Result<DavLockAcquireResult, DavLockError>> + Send + 'a;

    /// Removes one lock. Called through [`crate::methods::lock::unlock`], which decides whether it
    /// may go.
    fn unlock<'a>(
        &'a self,
        removal: DavLockRemoval<'a, Self::Target>,
    ) -> impl Future<Output = Result<(), DavLockError>> + Send + 'a;

    /// Refreshes one lock with the timeout in `renewal`. Called through
    /// [`crate::methods::lock::lock`], which decides whether the request may refresh it.
    ///
    /// The lock can expire between that decision and the transaction, and another principal may
    /// have changed the resource since. In its transaction, after the row locks, the backend
    /// therefore checks again that the lock has not expired and covers the target, and returns
    /// [`DavLockError::TokenMismatch`] if not. An expired lock never comes back. Product tests
    /// check this with `testing::assert_refresh_refuses_expired_lock` (feature `test-support`).
    fn refresh<'a>(
        &'a self,
        renewal: DavLockRenewal<'a, Self::Target>,
    ) -> impl Future<Output = Result<DavLock, DavLockError>> + Send + 'a;

    /// Reports whether `principal`, which did not create `lock`, may remove it with UNLOCK.
    ///
    /// [RFC 4918 §6.4](https://www.rfc-editor.org/rfc/rfc4918#section-6.4) allows this for
    /// privileged users such as the resource owner or an administrator. The privilege covers
    /// UNLOCK only, never a change of the locked resource or a refresh, and Forge never asks about
    /// a lock without a creator. Nobody has it by default.
    fn may_remove_lock<'a>(
        &'a self,
        _principal: &'a DavPrincipalId,
        _lock: &'a DavLock,
    ) -> impl Future<Output = Result<bool, DavBackendError>> + Send + 'a {
        async { Ok(false) }
    }

    /// Returns all locks directly or deeply covering `target`.
    fn discover<'a>(
        &'a self,
        target: &'a Self::Target,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send + 'a;

    /// Returns every visible lock that covers `collection` or any of its direct members, each
    /// lock once.
    ///
    /// Called through [`crate::methods::lock::member_locks`]. An implementation reads the locks in
    /// a fixed number of queries, never one per member.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the lock state cannot be read; never an empty set instead.
    fn discover_members<'a>(
        &'a self,
        collection: &'a Self::Target,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send + 'a;

    /// Returns the locks that protect `target` and, at [`DavTreeDepth::Infinity`], anything below
    /// it.
    ///
    /// A target that maps to nothing is protected by the depth-infinity locks of its ancestors.
    fn conflicting_locks<'a>(
        &'a self,
        target: &'a Self::Target,
        depth: DavTreeDepth,
    ) -> impl Future<Output = Result<Vec<DavLock>, DavBackendError>> + Send + 'a;
}
