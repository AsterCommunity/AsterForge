//! Who makes a request, and which locks that request may use (RFC 4918 §6.4 and §7.5).
//!
//! A locked resource may be changed only if the request's `If` header evaluates to true, the
//! lock's token was submitted, and the requesting principal created the lock. Products supply the
//! facts: the [`DavPrincipal`] of the request and the creator of each lock. The decision is made
//! here, and there is no other way to obtain credentials that satisfy a lock.

use std::time::SystemTime;

use crate::wire::request::DavRequestHead;
use crate::{
    path::DavPath,
    ports::backend::{
        DavFileSystem, DavLock, DavLockRefusal, DavLockScope, DavLockSystem, DavRequestResource,
    },
    wire::headers::{
        DavIfEvaluationError, DavTreeDepth, IfHeader, IfStateCondition,
        enforce_if_header_with_backends,
    },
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
/// the value and calls [`Self::blocking_lock`] again in the transaction that writes.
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

    /// Credentials that submitted `submitted_lock_tokens`, sorted and each once. Only
    /// [`resolve_mutation_credentials`] and the `testing` constructors make them.
    pub(crate) fn with_tokens(
        principal: DavPrincipal,
        mut submitted_lock_tokens: Vec<String>,
    ) -> Self {
        submitted_lock_tokens.sort();
        submitted_lock_tokens.dedup();
        Self {
            principal,
            submitted_lock_tokens,
        }
    }

    /// Returns the principal that makes the request.
    #[must_use]
    pub const fn principal(&self) -> &DavPrincipal {
        &self.principal
    }

    /// Returns the authenticated principal, to store it as the creator of a new lock.
    #[must_use]
    pub const fn principal_id(&self) -> Option<&DavPrincipalId> {
        match &self.principal {
            DavPrincipal::Authenticated(id) => Some(id),
            DavPrincipal::Anonymous => None,
        }
    }

    /// Decides whether the locks on one target allow this request.
    ///
    /// The check in the writing transaction and the one before execution, through
    /// [`enforce_unlocked`](crate::methods::lock::enforce_unlocked), both use this function, because the answer
    /// depends on the whole set of locks:
    ///
    /// 1. An expired lock counts for nothing (RFC 4918 §6.6). In a transaction, read `now` after
    ///    the row locks, or a lock can expire while the transaction waits and still count.
    /// 2. A lock without a creator blocks every request. No `WebDAV` principal made it, so §6.2,
    ///    which describes locks that principals create with LOCK, does not apply to it.
    /// 3. A lock is satisfied when the principal created it (§6.4) and its token was submitted
    ///    (§7.5).
    /// 4. An unsatisfied exclusive lock blocks.
    /// 5. An unsatisfied shared lock blocks unless a satisfied shared lock protects everything it
    ///    protects within this target. By §6.2 a principal with a valid shared lock may use the
    ///    locked resource although others share it, but only what its own lock covers (§7.4).
    ///
    /// # One call for each target
    ///
    /// `locks` holds every lock that protects `target` or, at [`DavTreeDepth::Infinity`], anything
    /// below it. `depth` is `Infinity` only for an existing collection whose members the operation
    /// changes too. **Each target gets its own call with its own locks.** In one merged set, a lock
    /// on a member would clear another principal's lock on the collection, although removing the
    /// member changes both.
    ///
    /// These are the targets in the writing transaction:
    ///
    /// | Operation | Targets |
    /// |---|---|
    /// | PUT, PATCH or PROPPATCH of an existing resource | the resource |
    /// | PUT, MKCOL or LOCK that creates a resource | its parent |
    /// | DELETE | the resource, `Infinity` for a collection; its parent |
    /// | COPY | an existing destination, `Infinity` for a collection; the destination's parent |
    /// | MOVE | source as for DELETE; destination as for COPY |
    ///
    /// A parent is always `Zero`. An unmapped URL is no target: creating it changes only its parent.
    /// [`DavMutationStepKind`](crate::methods::mutation::DavMutationStepKind) lists the targets of each step.
    ///
    /// The check before execution has the same targets, but a COPY or MOVE checks them all at
    /// `Zero` there. A locked member must not stop it before it starts: the 207 names that member,
    /// and the rest is still transferred (RFC 4918 §9.8.3, §9.9.2). A DELETE may check the
    /// collection at `Infinity` and answer 423 for the whole request.
    ///
    /// # Conservative refusals
    ///
    /// Two requests are refused although each resource may have a satisfied lock. In the first,
    /// only several satisfied locks together cover the other lock. In the second, an `Infinity` target
    /// has another principal's depth-infinity lock and the request's own depth-0 lock on the same
    /// collection or member, which happens to have no members. A lock does not say whether there
    /// are any.
    #[must_use]
    pub fn blocking_lock<N: PartialEq>(
        &self,
        target: &[N],
        depth: DavTreeDepth,
        locks: &[DavLockFacts<'_, N>],
        now: SystemTime,
    ) -> Option<DavBlockingLock> {
        let active = || {
            locks
                .iter()
                .enumerate()
                .filter(move |(_, lock)| !is_expired(lock.timeout_at, now))
        };
        active()
            .find(|(_, lock)| {
                if self.satisfies(lock.token, lock.creator) {
                    return false;
                }
                if lock.creator.is_none() || lock.scope == DavLockScope::Exclusive {
                    return true;
                }
                // What the lock protects within this operation. A backend may report a lock whose
                // root is not related to `target` by name, such as a case-insensitive alias. Then
                // all of it counts.
                let (root, whole_tree) = if protects(lock.root, lock.depth, target) {
                    (
                        target,
                        lock.depth == DavTreeDepth::Infinity && depth == DavTreeDepth::Infinity,
                    )
                } else {
                    (lock.root, lock.depth == DavTreeDepth::Infinity)
                };
                !active().any(|(_, own)| {
                    own.scope == DavLockScope::Shared
                        && (own.depth == DavTreeDepth::Infinity || !whole_tree)
                        && protects(own.root, own.depth, root)
                        && self.satisfies(own.token, own.creator)
                })
            })
            .map(|(index, lock)| DavBlockingLock {
                index,
                submitted: self.submitted(lock.token),
            })
    }

    /// Reports whether the requesting principal created the lock and submitted its token.
    ///
    /// RFC 4918 §6.4: "a server MUST check that the authenticated principal matches the lock
    /// creator (in addition to checking for valid lock token submission)".
    pub(crate) fn satisfies(&self, token: &str, creator: Option<&DavPrincipalId>) -> bool {
        self.created(creator) && self.submitted(token)
    }

    /// Reports whether the requesting principal is `creator`.
    pub(crate) fn created(&self, creator: Option<&DavPrincipalId>) -> bool {
        creator.is_some() && creator == self.principal_id()
    }

    fn submitted(&self, token: &str) -> bool {
        self.submitted_lock_tokens.iter().any(|submitted| {
            aster_forge_crypto::constant_time_eq(submitted.as_bytes(), token.as_bytes())
        })
    }
}

/// What a lock decision needs to know about one lock.
///
/// `root` names the lock root as the nodes from the top of a hierarchy down to it; the top itself
/// is the empty slice. Any hierarchy works as long as the operation's target uses the same one: the
/// segments of URL paths ([`DavPath::segments`](crate::path::DavPath::segments)), or a product's own
/// resource ids. A node must differ from all its siblings, so ids of different kinds need a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavLockFacts<'a, N> {
    /// Nodes from the top of the hierarchy to the lock root.
    pub root: &'a [N],
    /// The lock root alone, or everything below it too.
    pub depth: DavTreeDepth,
    /// Exclusive or shared.
    pub scope: DavLockScope,
    /// Lock token.
    pub token: &'a str,
    /// Principal that created the lock, as in [`DavLock::creator`].
    pub creator: Option<&'a DavPrincipalId>,
    /// Absolute expiry time, as in [`DavLock::timeout_at`].
    pub timeout_at: Option<SystemTime>,
}

impl<'a, N> DavLockFacts<'a, N> {
    /// Takes the facts of `lock`, whose root is given as `root`.
    #[must_use]
    pub fn new(lock: &'a DavLock, root: &'a [N]) -> Self {
        Self {
            root,
            depth: lock.depth,
            scope: lock.scope,
            token: &lock.token,
            creator: lock.creator.as_ref(),
            timeout_at: lock.timeout_at,
        }
    }
}

/// The lock that forbids an operation, from [`DavMutationCredentials::blocking_lock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavBlockingLock {
    index: usize,
    /// Whether the request submitted the lock's token.
    submitted: bool,
}

impl DavBlockingLock {
    /// Returns the position of the lock in the locks that were passed in.
    #[must_use]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Returns the refusal to report for this lock, whose root is `lock_root`, found when
    /// checking `checked`: the path of the target passed to
    /// [`DavMutationCredentials::blocking_lock`], also for a product whose hierarchy is its own
    /// ids. A COPY or MOVE step reports it under the side `checked` belongs to (RFC 4918 §9.8.5,
    /// §9.9.4); nothing else reads it.
    ///
    /// If the request submitted the token, the principal may not use the lock, and asking the
    /// client for the token (`DAV:lock-token-submitted`) would mislead it.
    #[must_use]
    pub fn refusal(&self, lock_root: &DavPath, checked: &DavPath) -> DavLockRefusal {
        let (lock_root, checked) = (lock_root.clone(), checked.clone());
        if self.submitted {
            DavLockRefusal::NotUsable { lock_root, checked }
        } else {
            DavLockRefusal::TokenNotSubmitted { lock_root, checked }
        }
    }
}

/// Reports whether a lock on `root` protects the resource at `target` (RFC 4918 §6.1 and §7.4).
pub(crate) fn protects<N: PartialEq>(root: &[N], depth: DavTreeDepth, target: &[N]) -> bool {
    target.starts_with(root) && (depth == DavTreeDepth::Infinity || target.len() == root.len())
}

/// Reports whether a lock has expired. A lock without a timeout does not expire.
pub(crate) fn is_expired(timeout_at: Option<SystemTime>, now: SystemTime) -> bool {
    timeout_at.is_some_and(|timeout_at| timeout_at <= now)
}

/// Evaluates the request's `If` header and returns the credentials for its mutation.
///
/// Every method that changes a resource or a lock calls this once, before any lock check, and uses
/// the result for all of them. `request` is the request's own resource, resolved once from its
/// head ([`DavRequestResource::bind`]); the `If` header is the head's, and its untagged lists
/// apply to the resource.
///
/// # Errors
///
/// Returns an error when the header evaluates to false (412, RFC 4918 §10.4.3) or the state it
/// refers to cannot be read.
pub async fn resolve_mutation_credentials<F, L>(
    principal: DavPrincipal,
    filesystem: &F,
    lock_system: &L,
    request: &DavRequestResource<'_, F::Target>,
    prefix: &str,
) -> Result<DavMutationCredentials, DavIfEvaluationError>
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    enforce_if_header_with_backends(filesystem, lock_system, request, prefix).await?;
    Ok(DavMutationCredentials::with_tokens(
        principal,
        request
            .head()
            .if_header
            .as_ref()
            .map_or_else(Vec::new, submitted_lock_tokens),
    ))
}

/// The credentials of the tokens a request submits, before its `If` header is evaluated.
///
/// [RFC 9110 §13.2.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.2.1) puts "failures that
/// can be detected before significant processing occurs" ahead of preconditions, and a lock
/// refusal (423) is one. A token counts as submitted "independently of whether or not the
/// condition it expressed was found to be true"
/// ([RFC 4918 §10.4.1](https://www.rfc-editor.org/rfc/rfc4918#section-10.4.1)), so the method
/// runners check the locks with these first, then evaluate `If` with
/// [`resolve_mutation_credentials`], whose result is what a backend gets: a lock is satisfied only
/// when the `If` header holds too (§7.5).
pub(crate) fn submitted_credentials(
    principal: DavPrincipal,
    head: &DavRequestHead,
) -> DavMutationCredentials {
    DavMutationCredentials::with_tokens(
        principal,
        head.if_header
            .as_ref()
            .map_or_else(Vec::new, submitted_lock_tokens),
    )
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
