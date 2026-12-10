//! Constructors for a product's tests of its own ports (feature `test-support`).
//!
//! Forge builds the values the lock port takes only while it runs a request: a
//! [`DavLockAcquireRequest`] inside [`lock`](crate::methods::lock::lock), a [`DavLockRemoval`]
//! inside [`unlock`](crate::methods::lock::unlock), and credentials with lock tokens only from an
//! `If` header that held. A test that calls a product's [`DavLockSystem`](crate::ports::backend::DavLockSystem)
//! directly builds them here, from a target it resolved itself, without a request head. Enable
//! the feature in `[dev-dependencies]` only: production code never makes these values.

use std::time::Duration;

use crate::{
    ports::backend::{DavLockAcquireRequest, DavLockRemoval, DavLockRenewal, DavLockScope},
    ports::credential::{DavMutationCredentials, DavPrincipal},
    wire::headers::DavTreeDepth,
    wire::xml::DavXmlFragment,
};

/// A lock acquisition on `target`, or `None` for anonymous `credentials`, which hold no lock.
#[must_use]
pub fn lock_acquire_request<'a, T>(
    target: &'a T,
    owner: Option<&'a DavXmlFragment>,
    timeout: Duration,
    scope: DavLockScope,
    depth: DavTreeDepth,
    credentials: &'a DavMutationCredentials,
) -> Option<DavLockAcquireRequest<'a, T>> {
    DavLockAcquireRequest::new(target, owner, timeout, scope, depth, credentials)
}

/// Permission to remove the lock with `token` from `target`.
#[must_use]
pub const fn lock_removal<'a, T>(target: &'a T, token: &'a str) -> DavLockRemoval<'a, T> {
    DavLockRemoval { target, token }
}

/// Permission to refresh the lock with `token` on `target` for `timeout`.
#[must_use]
pub const fn lock_renewal<'a, T>(
    target: &'a T,
    token: &'a str,
    timeout: Duration,
) -> DavLockRenewal<'a, T> {
    DavLockRenewal {
        target,
        token,
        timeout,
    }
}

/// Credentials of `principal` that submitted `lock_tokens`, as if an `If` header naming them held.
#[must_use]
pub fn mutation_credentials(
    principal: DavPrincipal,
    lock_tokens: impl IntoIterator<Item = String>,
) -> DavMutationCredentials {
    DavMutationCredentials::with_tokens(principal, lock_tokens.into_iter().collect())
}
