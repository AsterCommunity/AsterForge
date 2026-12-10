//! `WebDAV` header parsing and protocol precondition rules.

use std::time::Duration;

use http::header::HeaderMap;
use http::uri::Authority;
use http::{StatusCode, Uri};

use crate::methods::lock::active_locks;
use crate::{
    path::DavPath,
    ports::backend::{
        DavBackendError, DavBackendErrorKind, DavFileSystem, DavIfResourceState,
        DavIfStateResolver, DavLockSystem, DavMetaData, DavRequestResource, DavResolve,
        DavResolveError, DavTarget,
    },
};
use aster_forge_utils::http_validators;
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
        /// Whether the condition is negated with `Not`.
        negated: bool,
    },
    /// An entity-tag condition.
    Etag {
        /// Submitted entity-tag value.
        value: String,
        /// Whether the condition is negated with `Not`.
        negated: bool,
    },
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
}

/// Parses the `Depth` semantics used by `PROPFIND`.
///
/// # Errors
///
/// Returns an error when the `WebDAV` header is malformed or its condition fails.
pub fn parse_propfind_depth(headers: &HeaderMap) -> Result<Depth, DavProtocolError> {
    match parse_depth_header(headers)? {
        Some(Depth::Zero) => Ok(Depth::Zero),
        Some(Depth::One) => Ok(Depth::One),
        Some(Depth::Infinity) | None => Ok(Depth::Infinity),
    }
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
/// Returns an error when the `WebDAV` header is malformed or its condition fails.
pub fn parse_delete_depth(headers: &HeaderMap) -> Result<Depth, DavProtocolError> {
    Ok(parse_depth_header(headers)?.unwrap_or(Depth::Infinity))
}

/// Parses the `Depth` header (RFC 4918 §10.2), `None` when it is absent. Each method decides what
/// an absent or a disallowed value means.
pub(crate) fn parse_depth_header(headers: &HeaderMap) -> Result<Option<Depth>, DavProtocolError> {
    let Some(value) = headers.get("Depth") else {
        return Ok(None);
    };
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
    let Some(value) = headers.get("Overwrite") else {
        return Ok(DavOverwrite::Allowed);
    };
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
    request_scheme: &str,
    request_host: &str,
) -> Result<Destination, DavProtocolError> {
    let raw = headers
        .get("Destination")
        .ok_or_else(|| DavProtocolError::bad_request("Missing Destination header"))?
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid Destination header"))?
        .trim();
    let uri: Uri = raw
        .parse()
        .map_err(|_| DavProtocolError::bad_request("Invalid Destination header"))?;
    match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(authority)) => {
            if !origin_authority_matches(scheme, authority, request_scheme, request_host) {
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
    let Some(value) = headers.get("If") else {
        return Ok(None);
    };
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
    let (request_scheme, request_host) = (head.origin.scheme.as_str(), head.origin.host.as_str());

    let unmapped = DavIfResourceState::default();
    let request_resource = request_target.path().segments().collect::<Vec<_>>();
    let mut states: Vec<(Vec<String>, DavIfResourceState)> = Vec::new();
    for group in &if_header.groups {
        let path = match group.tagged_path.as_deref() {
            Some(tagged_path) => {
                tagged_dav_path(prefix, tagged_path, request_scheme, request_host)?
            }
            None => Some(request_target.path().clone()),
        };
        let state = match path {
            Some(path) => {
                let resource = path.segments().map(str::to_owned).collect::<Vec<_>>();
                let known = states.iter().position(|(known, _)| *known == resource);
                let index = if let Some(index) = known {
                    index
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
                    states.push((resource, state));
                    states.len() - 1
                };
                &states[index].1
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
        IfStateCondition::Token { value, negated } => {
            state.lock_tokens.iter().any(|token| token == value) ^ *negated
        }
        IfStateCondition::Etag { value, negated } => {
            state.etag.as_ref().is_some_and(|etag| {
                http_validators::if_none_match_header_matches(value, true, Some(etag.as_str()))
                    .unwrap_or(false)
            }) ^ *negated
        }
    })
}

fn tagged_dav_path(
    prefix: &str,
    tagged_path: &str,
    request_scheme: &str,
    request_host: &str,
) -> Result<Option<DavPath>, DavProtocolError> {
    let uri: Uri = tagged_path
        .parse()
        .map_err(|_| DavProtocolError::bad_request("Invalid If header"))?;
    let path = match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(authority)) => {
            if !origin_authority_matches(scheme, authority, request_scheme, request_host) {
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
    DavPath::new(relative)
        .map(Some)
        .map_err(|_| DavProtocolError::bad_request("Invalid If header"))
}

/// Negotiates the lock lifetime from the `Timeout` header
/// ([RFC 4918 §10.7](https://www.rfc-editor.org/rfc/rfc4918#section-10.7)): the first value
/// Forge understands, at most `maximum`. An absent header and `Infinite` get `maximum`.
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
    let Some(value) = headers.get("Timeout") else {
        return Ok(maximum);
    };
    let raw = value
        .to_str()
        .map_err(|_| DavProtocolError::bad_request("Invalid Timeout header"))?;
    for candidate in raw
        .split(',')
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
    let raw = headers
        .get("Lock-Token")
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

fn origin_authority_matches(
    uri_scheme: &str,
    uri_authority: &Authority,
    request_scheme: &str,
    request_host: &str,
) -> bool {
    if !uri_scheme.eq_ignore_ascii_case(request_scheme) {
        return false;
    }
    let Ok(request_authority) = request_host.parse::<Authority>() else {
        return false;
    };
    if uri_authority.as_str().contains('@') || request_authority.as_str().contains('@') {
        return false;
    }
    uri_authority
        .host()
        .eq_ignore_ascii_case(request_authority.host())
        && effective_port(uri_scheme, uri_authority)
            == effective_port(request_scheme, &request_authority)
}

fn effective_port(scheme: &str, authority: &Authority) -> Option<u16> {
    authority.port_u16().or_else(|| {
        if scheme.eq_ignore_ascii_case("http") {
            Some(80)
        } else if scheme.eq_ignore_ascii_case("https") {
            Some(443)
        } else {
            None
        }
    })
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

struct IfHeaderParser<'a> {
    input: &'a str,
    position: usize,
}

impl<'a> IfHeaderParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, position: 0 }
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
            if self.peek_char() == Some(')') {
                self.position += 1;
                break;
            }
            if self.is_eof() {
                return Err(DavProtocolError::bad_request("Invalid If header"));
            }

            let negated = self.consume_not();
            self.skip_linear_whitespace();
            let condition = match self.peek_char() {
                Some('<') => IfStateCondition::Token {
                    value: normalize_lock_token(&self.parse_angle_value()?),
                    negated,
                },
                Some('[') => IfStateCondition::Etag {
                    value: self.parse_bracket_value()?,
                    negated,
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

    fn parse_angle_value(&mut self) -> Result<String, DavProtocolError> {
        self.parse_delimited('<', '>')
    }

    fn parse_bracket_value(&mut self) -> Result<String, DavProtocolError> {
        self.parse_delimited('[', ']')
    }

    fn parse_delimited(
        &mut self,
        opening: char,
        closing: char,
    ) -> Result<String, DavProtocolError> {
        self.expect_char(opening)?;
        let start = self.position;
        while let Some(character) = self.peek_char() {
            if character == closing {
                let value = self.input[start..self.position].trim();
                self.position += closing.len_utf8();
                if value.is_empty() {
                    return Err(DavProtocolError::bad_request("Invalid If header"));
                }
                return Ok(value.to_string());
            }
            self.position += character.len_utf8();
        }
        Err(DavProtocolError::bad_request("Invalid If header"))
    }

    fn consume_not(&mut self) -> bool {
        let rest = &self.input[self.position..];
        let Some(candidate) = rest.get(..3) else {
            return false;
        };
        if !candidate.eq_ignore_ascii_case("not") {
            return false;
        }
        let after_not = &rest[3..];
        if after_not.chars().next().is_some_and(|character| {
            !character.is_ascii_whitespace() && character != '<' && character != '['
        }) {
            return false;
        }
        self.position += 3;
        true
    }

    fn expect_char(&mut self, expected: char) -> Result<(), DavProtocolError> {
        if self.peek_char() == Some(expected) {
            self.position += expected.len_utf8();
            Ok(())
        } else {
            Err(DavProtocolError::bad_request("Invalid If header"))
        }
    }

    fn skip_linear_whitespace(&mut self) {
        while self
            .peek_char()
            .is_some_and(|character| matches!(character, ' ' | '\t' | '\r' | '\n'))
        {
            self.position += 1;
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.input[self.position..].chars().next()
    }

    fn is_eof(&self) -> bool {
        self.position >= self.input.len()
    }
}
