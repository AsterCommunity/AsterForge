//! Who makes a request, and which locks that request may use (RFC 4918 §6.4 and §7.5).
//!
//! A locked resource may be changed only if the request's `If` header evaluates to true, the
//! lock's token was submitted, and the requesting principal created the lock. Products supply the
//! facts: the [`DavPrincipal`] of the request and the creator of each lock. The decision is made
//! here, and there is no other way to obtain credentials that satisfy a lock.

use crate::{
    DavFileSystem, DavIfEvaluationError, DavLock, DavLockSystem, DavRequestHead, IfHeader,
    IfStateCondition, enforce_if_header_with_backends,
};

/// Opaque, stable identity of one principal.
///
/// Forge only compares it. It is never shown to clients, so any value the product never reassigns
/// to another principal fits: a user id, a certificate subject, a token subject.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DavPrincipalId(String);

impl DavPrincipalId {
    /// Wraps a product identity. An empty value identifies nobody and gives `None`, so missing
    /// identities cannot match each other.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Option<Self> {
        let id = id.into();
        (!id.is_empty()).then_some(Self(id))
    }

    /// Returns the product identity, to store it as a lock's creator.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The principal that makes a request.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DavPrincipal {
    /// The server authenticated the request.
    Authenticated(DavPrincipalId),
    /// The server did not authenticate the request. RFC 4918 §6.4 compares *authenticated*
    /// principals, so an anonymous request creates no lock and satisfies none.
    Anonymous,
}

/// A request's principal and the lock tokens it submitted, after its `If` header held.
///
/// [`resolve_mutation_credentials`] is the only source of credentials with tokens. A backend keeps
/// the value and asks [`Self::satisfies`] again in the transaction that writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavMutationCredentials {
    principal: DavPrincipal,
    submitted_lock_tokens: Vec<String>,
}

impl DavMutationCredentials {
    /// Credentials of an operation that submits no lock token. They satisfy no lock.
    #[must_use]
    pub const fn without_tokens(principal: DavPrincipal) -> Self {
        Self {
            principal,
            submitted_lock_tokens: Vec::new(),
        }
    }

    /// Returns the principal that makes the request.
    #[must_use]
    pub const fn principal(&self) -> &DavPrincipal {
        &self.principal
    }

    /// Reports whether this request may change what the lock with `token` protects.
    ///
    /// RFC 4918 §6.4: "a server MUST check that the authenticated principal matches the lock
    /// creator (in addition to checking for valid lock token submission)". A lock without a
    /// `creator` was made by no `WebDAV` principal, or its creator was not recorded. No request
    /// satisfies it.
    #[must_use]
    pub fn satisfies(&self, token: &str, creator: Option<&DavPrincipalId>) -> bool {
        self.created(creator)
            && self
                .submitted_lock_tokens
                .iter()
                .any(|submitted| submitted == token)
    }

    /// Reports whether the requesting principal is `creator`.
    pub(crate) fn created(&self, creator: Option<&DavPrincipalId>) -> bool {
        matches!(&self.principal, DavPrincipal::Authenticated(id) if creator == Some(id))
    }

    /// Returns the first lock that forbids the request, if any.
    ///
    /// RFC 4918 §6.2: a principal that holds a shared lock may use the resource although others
    /// hold shared locks on it too. One satisfied shared lock therefore also clears the other
    /// shared locks with the same root. An exclusive lock is cleared only by itself.
    ///
    /// §6.2 describes locks that principals create with LOCK. A lock without a creator is not one
    /// of them, so it blocks every request, shared or not.
    pub(crate) fn first_unsatisfied<'l>(&self, locks: &'l [DavLock]) -> Option<&'l DavLock> {
        let satisfied = |lock: &DavLock| self.satisfies(&lock.token, lock.creator.as_ref());
        locks.iter().find(|lock| {
            !satisfied(lock)
                && !(lock.shared
                    && lock.creator.is_some()
                    && locks
                        .iter()
                        .any(|other| other.shared && other.path == lock.path && satisfied(other)))
        })
    }
}

/// Evaluates the request's `If` header and returns the credentials for its mutation.
///
/// Every method that changes a resource or a lock calls this once, before any lock check, and uses
/// the result for all of them.
///
/// # Errors
///
/// Returns an error when the header evaluates to false (412, RFC 4918 §10.4.3) or the state it
/// refers to cannot be read.
pub async fn resolve_mutation_credentials(
    request: &DavRequestHead,
    principal: DavPrincipal,
    filesystem: &dyn DavFileSystem,
    lock_system: &dyn DavLockSystem,
    prefix: &str,
) -> Result<DavMutationCredentials, DavIfEvaluationError> {
    enforce_if_header_with_backends(
        request.if_header.as_ref(),
        filesystem,
        lock_system,
        &request.target,
        prefix,
        &request.origin.scheme,
        &request.origin.host,
    )
    .await?;
    Ok(DavMutationCredentials {
        principal,
        submitted_lock_tokens: request
            .if_header
            .as_ref()
            .map_or_else(Vec::new, submitted_lock_tokens),
    })
}

/// Returns every lock token in an `If` header, once each.
///
/// RFC 4918 §10.4.1: "the mere fact that a state token appears in an If header means that it has
/// been 'submitted' with the request", "independently of whether or not the condition it expressed
/// was found to be true". §7.5.2: "for the purpose of submitting the lock token, the actual form
/// doesn't matter; what's relevant is that the lock token appears in the If header, and that the If
/// header itself evaluates to true". So neither a resource tag nor `Not` matters here. Lock tokens
/// never use the `DAV:` scheme (§10.4.8), which leaves out `DAV:no-lock`.
pub(crate) fn submitted_lock_tokens(if_header: &IfHeader) -> Vec<String> {
    let mut tokens = if_header
        .groups
        .iter()
        .flat_map(|group| &group.lists)
        .flat_map(|list| &list.conditions)
        .filter_map(|condition| match condition {
            IfStateCondition::Token { value, .. } => Some(value),
            IfStateCondition::Etag { .. } => None,
        })
        .filter(|token| {
            !token
                .get(..4)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("DAV:"))
        })
        .cloned()
        .collect::<Vec<_>>();
    tokens.sort();
    tokens.dedup();
    tokens
}
