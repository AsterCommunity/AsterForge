//! `WebDAV` header parsing and protocol precondition rules.

use std::time::Duration;

use http::header::{HeaderMap, HeaderValue};
use http::{StatusCode, Uri};

use crate::methods::lock::active_locks;
use crate::{
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavIfResourceState,
        DavIfStateResolver, DavLockSystem, DavMetaData, DavRequestResource, DavResolve,
        DavResolveError, DavTarget,
    },
    wire::request::DavRequestOrigin,
};
use aster_forge_utils::http_validators::{self, EtagMatch, Existence};
use std::future::Future;

/// `WebDAV` `Depth` header value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// The request target only.
    Zero,
    /// The target and its immediate children.
    One,
    /// The complete descendant tree.
    Infinity,
}

impl Depth {
    /// Returns whether this depth traverses all descendants.
    #[must_use]
    pub fn is_infinity(self) -> bool {
        matches!(self, Self::Infinity)
    }
}

/// A parsed `Destination` header restricted to the current origin and mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// Canonical path relative to the `WebDAV` mount.
    pub path: DavPath,
    /// Decoded relative path retained for product adapters.
    pub relative: String,
}

/// A parsed `WebDAV` `If` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfHeader {
    /// Resource-tagged or untagged condition groups.
    pub groups: Vec<IfResourceGroup>,
}

/// Conditions associated with one tagged resource or the request target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfResourceGroup {
    /// Tagged resource URI, or `None` for the request target.
    pub tagged_path: Option<String>,
    /// OR-connected state lists for this resource.
    pub lists: Vec<IfStateList>,
}

/// AND-connected conditions inside one parenthesized state list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfStateList {
    /// State token and entity-tag conditions.
    pub conditions: Vec<IfStateCondition>,
}

/// One `WebDAV` `If` condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IfStateCondition {
    /// A lock state token condition.
    Token {
        /// Submitted lock token value.
        value: String,
        /// Whether the condition holds on a match or, with `Not`, on no match.
        sense: IfConditionSense,
    },
    /// An entity-tag condition.
    Etag {
        /// Submitted entity-tag value.
        value: String,
        /// Whether the condition holds on a match or, with `Not`, on no match.
        sense: IfConditionSense,
    },
}

/// Whether an `If` condition holds when its state matches, or is negated with `Not`
/// (RFC 4918 §10.4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfConditionSense {
    /// The condition holds when the resource's state matches it.
    Matches,
    /// `Not`: the condition holds when the resource's state does not match it.
    Not,
}

/// Failure while resolving and evaluating a `WebDAV` `If` request precondition.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavIfEvaluationError {
    /// The `If` header was malformed or no submitted state list matched.
    #[error(transparent)]
    Protocol(#[from] DavProtocolError),
    /// Resource state lookup failed.
    #[error(transparent)]
    Backend(#[from] DavBackendError),
}

/// Stable protocol error classification for transport adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavProtocolErrorKind {
    /// Malformed header or body grammar; maps to `400 Bad Request`.
    BadRequest,
    /// A failed precondition; maps to `412 Precondition Failed`.
    PreconditionFailed,
    /// `PROPFIND Depth: infinity` refused by a finite-only server: maps to `403 Forbidden` with
    /// the `DAV:propfind-finite-depth` precondition error ([RFC 4918 §9.1.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.1.1)).
    PropfindFiniteDepth,
}

/// A product-neutral `WebDAV` protocol error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct DavProtocolError {
    kind: DavProtocolErrorKind,
    status: StatusCode,
    message: &'static str,
}

impl DavProtocolError {
    /// Returns the stable error category.
    #[must_use]
    pub fn kind(&self) -> DavProtocolErrorKind {
        self.kind
    }

    /// Returns the HTTP status required by the protocol boundary.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Returns a protocol-level response message.
    #[must_use]
    pub fn message(&self) -> &'static str {
        self.message
    }

    pub(crate) fn bad_request(message: &'static str) -> Self {
        Self {
            kind: DavProtocolErrorKind::BadRequest,
            status: StatusCode::BAD_REQUEST,
            message,
        }
    }

    fn precondition_failed() -> Self {
        Self {
            kind: DavProtocolErrorKind::PreconditionFailed,
            status: StatusCode::PRECONDITION_FAILED,
            message: "Precondition failed",
        }
    }

    pub(crate) fn propfind_finite_depth() -> Self {
        Self {
            kind: DavProtocolErrorKind::PropfindFiniteDepth,
            status: StatusCode::FORBIDDEN,
            message: "PROPFIND Depth: infinity is not supported",
        }
    }
}

/// How a server treats a `PROPFIND` with `Depth: infinity` (or without a `Depth` header, which
/// servers SHOULD treat as `Depth: infinity`, [RFC 4918 §9.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.1)).
/// A server MAY refuse infinite-depth PROPFIND with `403 Forbidden` and the
/// `DAV:propfind-finite-depth` precondition ([§9.1.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.1.1)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavPropfindDepthPolicy {
    /// Refuse `Depth: infinity` and an absent `Depth` with `403` `DAV:propfind-finite-depth`.
    /// The recommended default: infinite-depth PROPFIND is disabled.
    FiniteOnly,
    /// Serve `Depth: infinity` and an absent `Depth` as infinite.
    AllowInfinity,
}

/// Returns the one field line of `name`, or `None` when it is absent.
///
/// [RFC 9110 §5.3](https://www.rfc-editor.org/rfc/rfc9110#section-5.3) lets a sender generate
/// several field lines with one name only when the field's definition is a comma-separated list.
/// A DAV method header that is not one (`Depth`, `Overwrite`, `Destination`, `If`, `Lock-Token`)
/// is refused with the fixed 400 of a malformed value when it repeats, instead of silently
/// dropping every line after the first.
fn single_header<'a>(
    headers: &'a HeaderMap,
    name: &'static str,
    invalid: &'static str,
) -> Result<Option<&'a HeaderValue>, DavProtocolError> {
    let mut lines = headers.get_all(name).iter();
    let Some(value) = lines.next() else {
        return Ok(None);
    };
    if lines.next().is_some() {
        return Err(DavProtocolError::bad_request(invalid));
    }
    Ok(Some(value))
}

/// Parses the `Depth` semantics used by `PROPFIND` under `policy`.
///
/// # Errors
///
/// Returns an error when the `WebDAV` header is malformed or its condition fails, including
/// [`DavProtocolErrorKind::PropfindFiniteDepth`] (`403`) when `policy` is
/// [`DavPropfindDepthPolicy::FiniteOnly`] and the request asks for `Depth: infinity` (or omits
/// `Depth`).
pub fn parse_propfind_depth(
    headers: &HeaderMap,
    policy: DavPropfindDepthPolicy,
) -> Result<Depth, DavProtocolError> {
    let depth = match parse_depth_header(headers)? {
        Some(Depth::Zero) => Depth::Zero,
        Some(Depth::One) => Depth::One,
        Some(Depth::Infinity) | None => Depth::Infinity,
    };
    if depth == Depth::Infinity && policy == DavPropfindDepthPolicy::FiniteOnly {
        return Err(DavProtocolError::propfind_finite_depth());
    }
    Ok(depth)
}

/// Parses the `Depth` semantics used by `COPY`.
///
/// # Errors
///
/// Returns an error when the `WebDAV` header is malformed or its condition fails.
pub fn parse_copy_depth(headers: &HeaderMap) -> Result<Depth, DavProtocolError> {
    match parse_depth_header(headers)? {
        Some(Depth::Zero) => Ok(Depth::Zero),
        Some(Depth::Infinity) | None => Ok(Depth::Infinity),
        Some(Depth::One) => Err(DavProtocolError::bad_request("Invalid Depth header")),
    }
}

/// Parses the `Depth` semantics used by `MOVE`.
///
/// # Errors
///
/// Returns an error when the `WebDAV` header is malformed or its condition fails.
pub fn parse_move_depth(headers: &HeaderMap) -> Result<Depth, DavProtocolError> {
    Ok(parse_depth_header(headers)?.unwrap_or(Depth::Infinity))
}

/// Parses the `Depth` semantics used by `DELETE`.
///
/// # Errors
///
/// Returns an error when the `WebDAV` header is malformed or its condition fails. `Depth: 1` is
/// refused with 400 like `COPY`: DELETE has no recursive-one-level meaning.
pub fn parse_delete_depth(headers: &HeaderMap) -> Result<Depth, DavProtocolError> {
    match parse_depth_header(headers)? {
        Some(Depth::Zero) => Ok(Depth::Zero),
        Some(Depth::Infinity) | None => Ok(Depth::Infinity),
        Some(Depth::One) => Err(DavProtocolError::bad_request("Invalid Depth header")),
    }
}

/// Parses the `Depth` header (RFC 4918 §10.2), `None` when it is absent. Each method decides what
/// an absent or a disallowed value means.
pub(crate) fn parse_depth_header(headers: &HeaderMap) -> Result<Option<Depth>, DavProtocolError> {
    let Some(value) = single_header(headers, "Depth", "Invalid Depth header")? else {
        return Ok(None);
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let value = value
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid Depth header"))?;

    match value {
        value if value.eq_ignore_ascii_case("0") => Ok(Some(Depth::Zero)),
        value if value.eq_ignore_ascii_case("1") => Ok(Some(Depth::One)),
        value if value.eq_ignore_ascii_case("infinity") => Ok(Some(Depth::Infinity)),
        _ => Err(DavProtocolError::bad_request("Invalid Depth header")),
    }
}

/// The `Overwrite` header of a COPY or MOVE (RFC 4918 §10.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavOverwrite {
    /// `Overwrite: T`, also when the header is absent: an existing destination is deleted first
    /// (§9.8.4, §9.9.3).
    Allowed,
    /// `Overwrite: F`: an existing destination makes the request fail with 412.
    Forbidden,
}

/// How much of a resource tree something covers or changes: the resource alone, or the resource
/// and everything below it.
///
/// These are the two depths a lock can have (RFC 4918 §9.10.3) and the two a COPY, MOVE or
/// DELETE can act on (§9.6.1, §9.8.3, §9.9.2). In a lock check, an operation is `Infinity` when it
/// changes the members of an existing collection too, so that the locks below it count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavTreeDepth {
    /// The resource itself.
    Zero,
    /// The resource and everything below it.
    Infinity,
}

impl TryFrom<Depth> for DavTreeDepth {
    type Error = DavProtocolError;

    /// `Depth: 1` names no tree depth; methods that accept it handle it before converting.
    fn try_from(depth: Depth) -> Result<Self, Self::Error> {
        match depth {
            Depth::Zero => Ok(Self::Zero),
            Depth::Infinity => Ok(Self::Infinity),
            Depth::One => Err(DavProtocolError::bad_request("Invalid Depth header")),
        }
    }
}

/// Parses `Overwrite`, defaulting to [`DavOverwrite::Allowed`] when the header is absent
/// (RFC 4918 §10.6).
///
/// # Errors
///
/// Returns an error when the `WebDAV` header is malformed or its condition fails.
pub fn parse_overwrite(headers: &HeaderMap) -> Result<DavOverwrite, DavProtocolError> {
    let Some(value) = single_header(headers, "Overwrite", "Invalid Overwrite header")? else {
        return Ok(DavOverwrite::Allowed);
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let value = value
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid Overwrite header"))?
        .trim();
    if value.eq_ignore_ascii_case("T") {
        Ok(DavOverwrite::Allowed)
    } else if value.eq_ignore_ascii_case("F") {
        Ok(DavOverwrite::Forbidden)
    } else {
        Err(DavProtocolError::bad_request("Invalid Overwrite header"))
    }
}

/// Parses and constrains `Destination` to the current origin and `WebDAV` mount.
///
/// # Errors
///
/// Returns [`DavProtocolError`] when `Destination` is absent, malformed, or cross-origin.
pub fn destination_relative_path(
    headers: &HeaderMap,
    prefix: &str,
    origin: &DavRequestOrigin,
) -> Result<Destination, DavProtocolError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let raw = single_header(headers, "Destination", "Invalid Destination header")?
        .ok_or_else(|| DavProtocolError::bad_request("Missing Destination header"))?
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid Destination header"))?
        .trim();
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let uri: Uri = raw
        .parse()
        .map_err(|_| DavProtocolError::bad_request("Invalid Destination header"))?;
    match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(authority)) => {
            if !origin.names(scheme, authority) {
                return Err(DavProtocolError::bad_request(
                    "Destination must stay on this WebDAV server",
                ));
            }
        }
        (None, None) => {
            if !raw.starts_with('/') {
                return Err(DavProtocolError::bad_request("Invalid Destination header"));
            }
        }
        _ => return Err(DavProtocolError::bad_request("Invalid Destination header")),
    }

    let path = uri.path();
    let relative = strip_mount_prefix(path, prefix).ok_or_else(|| {
        DavProtocolError::bad_request("Destination must stay under WebDAV prefix")
    })?;
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let path = DavPath::new(relative)
        .map_err(|_| DavProtocolError::bad_request("Invalid Destination header"))?;
    let relative = path.as_str().to_string();
    Ok(Destination { path, relative })
}

/// Parses a `WebDAV` `If` header.
///
/// # Errors
///
/// Returns [`DavProtocolError`] when a DAV `If` field has invalid syntax or target paths.
pub fn parse_if_header(headers: &HeaderMap) -> Result<Option<IfHeader>, DavProtocolError> {
    let Some(value) = single_header(headers, "If", "Invalid If header")? else {
        return Ok(None);
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let raw = value
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid If header"))?;
    IfHeaderParser::new(raw).parse().map(Some)
}

/// Resolves referenced resources and enforces the complete `WebDAV` `If` state-list precondition.
///
/// Conditions inside one list are AND-connected. Lists for one resource and tagged resource
/// productions across the complete header are OR-connected.
///
/// Untagged lists, and tagged lists naming the request's own resource, read `request_target`,
/// which the request resolved already. Every other resource the header names is resolved once and
/// read once, however many lists name it. Two spellings of one collection, with and without the
/// trailing slash, name the same resource.
///
/// # Errors
///
/// Returns an error when resource state lookup fails or no submitted state list matches.
pub async fn enforce_if_header<R: DavIfStateResolver>(
    resolver: &R,
    request: &DavRequestResource<'_, R::Target>,
    prefix: &str,
) -> Result<(), DavIfEvaluationError> {
    let head = request.head();
    let Some(if_header) = head.if_header.as_ref() else {
        return Ok(());
    };
    let request_target = request.target();

    let unmapped = DavIfResourceState::default();
    let request_resource = request_target.path().segments().collect::<Vec<_>>();
    let mut states: Vec<(Vec<String>, DavIfResourceState)> = Vec::new();
    for group in &if_header.groups {
        let path = match group.tagged_path.as_deref() {
            Some(tagged_path) => tagged_dav_path(prefix, tagged_path, &head.origin)?,
            None => Some(request_target.path().clone()),
        };
        let state = match path {
            Some(path) => {
                let resource = path.segments().map(str::to_owned).collect::<Vec<_>>();
                let known = states.iter().position(|(known, _)| *known == resource);
                let entry = if let Some(index) = known {
                    // `position` found `index` in this vector, so `get` returns the entry.
                    states.get(index)
                } else {
                    let state = if resource == request_resource {
                        resolver.resolve_if_state(request_target).await?
                    } else {
                        let target = resolver
                            .resolve(&path)
                            .await
                            .map_err(DavBackendError::from)?;
                        resolver.resolve_if_state(&target).await?
                    };
                    Some(&*states.push_mut((resource, state)))
                };
                // `None` is impossible (see above); were it to happen, it is an internal
                // failure, never a resource without state.
                let (_, state) =
                    entry.ok_or(DavBackendError::new(DavBackendErrorKind::Internal))?;
                state
            }
            None => &unmapped,
        };
        if group
            .lists
            .iter()
            .any(|list| evaluate_if_state_list(list, state))
        {
            return Ok(());
        }
    }
    Err(DavProtocolError::precondition_failed().into())
}

/// Resolves `If` state from the canonical filesystem and lock backend ports.
///
/// Products normally use this entrypoint instead of implementing a transport-local resolver.
/// A missing resource contributes no `ETag`, while all other filesystem failures preserve the
/// backend error boundary.
///
/// # Errors
///
/// Returns an error when filesystem or lock state lookup fails, or conditions do not match.
pub async fn enforce_if_header_with_backends<F, L>(
    filesystem: &F,
    lock_system: &L,
    request: &DavRequestResource<'_, F::Target>,
    prefix: &str,
) -> Result<(), DavIfEvaluationError>
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    let resolver = BackendIfStateResolver {
        filesystem,
        lock_system,
    };
    enforce_if_header(&resolver, request, prefix).await
}

struct BackendIfStateResolver<'a, F, L> {
    filesystem: &'a F,
    lock_system: &'a L,
}

impl<F, L> DavResolve for BackendIfStateResolver<'_, F, L>
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    type Target = F::Target;

    fn resolve<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> impl Future<Output = Result<F::Target, DavResolveError>> + Send + 'a {
        self.filesystem.resolve(path)
    }
}

impl<F, L> DavIfStateResolver for BackendIfStateResolver<'_, F, L>
where
    F: DavFileSystem,
    L: DavLockSystem<Target = F::Target>,
{
    async fn resolve_if_state(
        &self,
        target: &F::Target,
    ) -> Result<DavIfResourceState, DavBackendError> {
        let etag = match self.filesystem.metadata(target).await {
            Ok(metadata) => metadata.etag(),
            Err(error) if error.kind == DavBackendErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let lock_tokens = active_locks(self.lock_system, self.lock_system.discover(target).await?)?
            .into_iter()
            .map(|lock| lock.token)
            .collect();
        Ok(DavIfResourceState { etag, lock_tokens })
    }
}

fn evaluate_if_state_list(list: &IfStateList, state: &DavIfResourceState) -> bool {
    list.conditions.iter().all(|condition| match condition {
        IfStateCondition::Token { value, sense } => {
            let matched = state.lock_tokens.iter().any(|token| token == value);
            match sense {
                IfConditionSense::Matches => matched,
                IfConditionSense::Not => !matched,
            }
        }
        IfStateCondition::Etag { value, sense } => {
            let matched = state.etag.as_ref().is_some_and(|etag| {
                http_validators::if_none_match_header_matches(
                    value,
                    Existence::Exists,
                    Some(etag.as_str()),
                ) == Ok(EtagMatch::Matched)
            });
            match sense {
                IfConditionSense::Matches => matched,
                IfConditionSense::Not => !matched,
            }
        }
    })
}

fn tagged_dav_path(
    prefix: &str,
    tagged_path: &str,
    origin: &DavRequestOrigin,
) -> Result<Option<DavPath>, DavProtocolError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let uri: Uri = tagged_path
        .parse()
        .map_err(|_| DavProtocolError::bad_request("Invalid If header"))?;
    let path = match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(authority)) => {
            if !origin.names(scheme, authority) {
                return Ok(None);
            }
            uri.path()
        }
        (None, None) => uri.path(),
        _ => return Err(DavProtocolError::bad_request("Invalid If header")),
    };
    if !path.starts_with('/') {
        return Err(DavProtocolError::bad_request("Invalid If header"));
    }
    let Some(relative) = strip_mount_prefix(path, prefix) else {
        return Ok(None);
    };
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    DavPath::new(relative)
        .map(Some)
        .map_err(|_| DavProtocolError::bad_request("Invalid If header"))
}

/// Negotiates the lock lifetime from the `Timeout` header
/// ([RFC 4918 §10.7](https://www.rfc-editor.org/rfc/rfc4918#section-10.7)): the first value
/// Forge understands, at most `maximum`. An absent header and `Infinite` get `maximum`.
///
/// `Timeout` is a list field (`1#TimeType`), so repeated field lines are combined in received
/// order, as if they were one comma-separated value ([RFC 9110 §5.3](https://www.rfc-editor.org/rfc/rfc9110#section-5.3)).
///
/// §10.7 says the server "is not required to honor or even consider" the header, so a value it
/// cannot read could be ignored or refused. **Chosen: refused, 400**: ignoring it would grant a
/// lifetime the client did not ask for.
///
/// `TimeType = ("Second-" DAVTimeOutVal | "Infinite")` is written in the augmented BNF of
/// [RFC 2616 §2.1](https://www.rfc-editor.org/rfc/rfc2616#section-2.1)
/// ([RFC 4918 §2](https://www.rfc-editor.org/rfc/rfc4918#section-2)), where quoted literal text
/// "is case-insensitive" unless stated otherwise: `second-60` and `INFINITE` are both valid.
pub(crate) fn parse_lock_timeout(
    headers: &HeaderMap,
    maximum: Duration,
) -> Result<Duration, DavProtocolError> {
    let values = headers.get_all("Timeout");
    if values.iter().next().is_none() {
        return Ok(maximum);
    }
    // Read every line as text first: a non-UTF-8 line is refused even when an earlier line
    // already had a readable candidate, as it would be for one line.
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let lines = values
        .iter()
        .map(|value| {
            value
                .to_str()
                .map_err(|_| DavProtocolError::bad_request("Invalid Timeout header"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    for candidate in lines
        .iter()
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if candidate.eq_ignore_ascii_case("Infinite") {
            return Ok(maximum);
        }
        if let Some(seconds) = candidate
            .get(..7)
            .zip(candidate.get(7..))
            .filter(|(prefix, _)| prefix.eq_ignore_ascii_case("Second-"))
            .and_then(|(_, seconds)| seconds.parse::<u64>().ok())
        {
            return Ok(Duration::from_secs(seconds).min(maximum));
        }
    }
    Err(DavProtocolError::bad_request("Invalid Timeout header"))
}

/// Parses the `Lock-Token` header of an UNLOCK, a Coded-URL
/// ([RFC 4918 §10.5](https://www.rfc-editor.org/rfc/rfc4918#section-10.5)).
pub(crate) fn parse_lock_token_header(headers: &HeaderMap) -> Result<String, DavProtocolError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "a malformed header is the fixed 400 message `DavProtocolError` holds; the parse \
                  errors only say the value is malformed"
    )]
    let raw = single_header(headers, "Lock-Token", "Invalid Lock-Token header")?
        .ok_or_else(|| DavProtocolError::bad_request("Missing Lock-Token header"))?
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid Lock-Token header"))?
        .trim();
    let token = raw
        .strip_prefix('<')
        .and_then(|value| value.strip_suffix('>'))
        .filter(|token| !token.is_empty() && !token.contains(['<', '>']))
        .ok_or_else(|| DavProtocolError::bad_request("Invalid Lock-Token header"))?;
    Ok(token.to_owned())
}

pub(crate) fn strip_mount_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix).filter(|_| {
        prefix == "/"
            || path == prefix
            || path
                .as_bytes()
                .get(prefix.len())
                .is_some_and(|byte| *byte == b'/')
    })
}

fn normalize_lock_token(value: &str) -> String {
    value
        .trim()
        .trim_matches(|character| character == '<' || character == '>')
        .to_string()
}

/// Maximum tagged resource groups accepted in one `If` header. Transport header limits already
/// bound the bytes; this bounds the group count before evaluation allocates a per-resource entry
/// for each group.
const MAX_IF_GROUPS: usize = 1_024;

struct IfHeaderParser<'a> {
    /// The input not consumed yet.
    rest: &'a str,
}

impl<'a> IfHeaderParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { rest: input }
    }

    fn parse(&mut self) -> Result<IfHeader, DavProtocolError> {
        self.skip_linear_whitespace();
        if self.is_eof() {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        }

        let tagged = self.peek_char() == Some('<');
        let mut groups = Vec::new();
        if tagged {
            while !self.is_eof() {
                if groups.len() >= MAX_IF_GROUPS {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
                let tagged_path = self.parse_angle_value()?;
                let mut lists = Vec::new();
                loop {
                    self.skip_linear_whitespace();
                    if self.peek_char() != Some('(') {
                        break;
                    }
                    lists.push(self.parse_state_list()?);
                }
                if lists.is_empty() {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
                groups.push(IfResourceGroup {
                    tagged_path: Some(tagged_path),
                    lists,
                });
                self.skip_linear_whitespace();
                if self.is_eof() {
                    break;
                }
                if self.peek_char() != Some('<') {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
            }
        } else {
            let mut lists = Vec::new();
            while !self.is_eof() {
                lists.push(self.parse_state_list()?);
                self.skip_linear_whitespace();
                if self.peek_char() == Some('<') {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
            }
            groups.push(IfResourceGroup {
                tagged_path: None,
                lists,
            });
        }
        Ok(IfHeader { groups })
    }

    fn parse_state_list(&mut self) -> Result<IfStateList, DavProtocolError> {
        self.expect_char('(')?;
        let mut conditions = Vec::new();
        loop {
            self.skip_linear_whitespace();
            if let Some(after) = self.rest.strip_prefix(')') {
                self.rest = after;
                break;
            }
            if self.is_eof() {
                return Err(DavProtocolError::bad_request("Invalid If header"));
            }

            let sense = self.consume_not();
            self.skip_linear_whitespace();
            let condition = match self.peek_char() {
                Some('<') => IfStateCondition::Token {
                    value: normalize_lock_token(&self.parse_angle_value()?),
                    sense,
                },
                Some('[') => IfStateCondition::Etag {
                    value: self.parse_bracket_value()?,
                    sense,
                },
                _ => return Err(DavProtocolError::bad_request("Invalid If header")),
            };
            conditions.push(condition);
        }

        if conditions.is_empty() {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        }
        Ok(IfStateList { conditions })
    }

    /// A coded-URL token: `<` + URI + `>` (RFC 4918 §10.4.2). `>` is not a URI character, so
    /// the first `>` is the token's end and a plain split is exact.
    fn parse_angle_value(&mut self) -> Result<String, DavProtocolError> {
        self.expect_char('<')?;
        let (value, after) = self
            .rest
            .split_once('>')
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        self.rest = after;
        let value = value.trim();
        if value.is_empty() {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        }
        Ok(value.to_string())
    }

    /// An entity-tag condition: `[` entity-tag `]` (RFC 4918 §10.4.1). Linear whitespace
    /// between a bracket and the tag is accepted (the parser skips it), a deliberate relaxation
    /// of the grammar. The tag is `[ weak ] DQUOTE *etagc DQUOTE` (RFC 9110 §8.8.3), so a `]`
    /// inside the quotes is a value character: scanning to the closing DQUOTE is what keeps
    /// `["abc]def"]` one condition instead of a truncated, always-failing one (#907), and the
    /// weak `W/` prefix is accepted and kept (`%s"W/"`, case-sensitive). The value keeps the
    /// prefix and the quotes — that is the name the evaluation compares, through the weak
    /// comparison function (RFC 9110 §8.8.1), which is what RFC 4918 §10.4.4 leaves to the server
    /// (#917).
    fn parse_bracket_value(&mut self) -> Result<String, DavProtocolError> {
        self.expect_char('[')?;
        self.skip_linear_whitespace();
        let weak = self.rest.strip_prefix("W/").is_some();
        if weak && let Some((_, after_weak)) = self.rest.split_at_checked(2) {
            self.rest = after_weak;
        }
        let quoted = self.parse_quoted_etag()?;
        self.skip_linear_whitespace();
        self.expect_char(']')?;
        if weak {
            Ok(format!("W/{quoted}"))
        } else {
            Ok(quoted)
        }
    }

    /// A DQUOTE, the value up to the next DQUOTE, and the closing DQUOTE, returned with the
    /// quotes. Only an unterminated value is rejected here: the value is opaque, and an
    /// `etagc` violation can only ever fail to match, the same as any other name.
    fn parse_quoted_etag(&mut self) -> Result<String, DavProtocolError> {
        self.expect_char('"')?;
        let Some(end) = self.rest.find('"') else {
            return Err(DavProtocolError::bad_request("Invalid If header"));
        };
        let (value, after) = self
            .rest
            .split_at_checked(end)
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        let after = after
            .strip_prefix('"')
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        self.rest = after;
        Ok(format!("\"{value}\""))
    }

    fn consume_not(&mut self) -> IfConditionSense {
        let Some((candidate, after_not)) = self.rest.split_at_checked(3) else {
            return IfConditionSense::Matches;
        };
        if !candidate.eq_ignore_ascii_case("not") {
            return IfConditionSense::Matches;
        }
        if after_not.chars().next().is_some_and(|character| {
            !character.is_ascii_whitespace() && character != '<' && character != '['
        }) {
            return IfConditionSense::Matches;
        }
        self.rest = after_not;
        IfConditionSense::Not
    }

    fn expect_char(&mut self, expected: char) -> Result<(), DavProtocolError> {
        let after = self
            .rest
            .strip_prefix(expected)
            .ok_or_else(|| DavProtocolError::bad_request("Invalid If header"))?;
        self.rest = after;
        Ok(())
    }

    fn skip_linear_whitespace(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn peek_char(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn is_eof(&self) -> bool {
        self.rest.is_empty()
    }
}
