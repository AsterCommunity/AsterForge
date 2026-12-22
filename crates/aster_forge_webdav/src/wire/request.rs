//! Transport-neutral `WebDAV` request head parsing.

use http::{HeaderMap, Method, Uri};

use crate::observe::DavOperation;
use crate::wire::headers::{
    DavPropfindDepthPolicy, DavProtocolError, Depth, Destination, IfHeader,
    destination_relative_path, parse_copy_depth, parse_delete_depth, parse_if_header,
    parse_move_depth, parse_overwrite, parse_propfind_depth, strip_mount_prefix,
};
use crate::{path::DavPath, wire::headers::DavOverwrite};

mod origin;

#[cfg(any(feature = "actix", feature = "axum"))]
pub(crate) use origin::request_origin;
pub use origin::{DavRequestOrigin, DavRequestOriginError};

/// `WebDAV` method recognized by the protocol layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavMethod {
    /// `OPTIONS` capability and method discovery.
    Options,
    /// `PROPFIND` property retrieval.
    Propfind,
    /// `PROPPATCH` property update.
    Proppatch,
    /// `GET` representation download.
    Get,
    /// `HEAD` representation metadata without a body.
    Head,
    /// `PUT` representation upload.
    Put,
    /// `PATCH` (RFC 5789) partial representation update.
    Patch,
    /// `MKCOL` collection creation.
    Mkcol,
    /// `DELETE` resource removal.
    Delete,
    /// `COPY` resource duplication.
    Copy,
    /// `MOVE` resource relocation.
    Move,
    /// `LOCK` lock creation or refresh.
    Lock,
    /// `UNLOCK` lock removal.
    Unlock,
    /// `ACL` (RFC 3744) access-control list update.
    Acl,
    /// `REPORT` structured report execution.
    Report,
    /// `VERSION-CONTROL` (RFC 3253) version-controlled resource creation.
    VersionControl,
    /// `CHECKOUT` (RFC 3253) working-resource creation.
    Checkout,
    /// `CHECKIN` (RFC 3253) version check-in.
    Checkin,
    /// `UNCHECKOUT` (RFC 3253) working-resource cancellation.
    Uncheckout,
    /// `MKWORKSPACE` (RFC 3253) workspace creation.
    Mkworkspace,
    /// `UPDATE` (RFC 3253) version-target update.
    Update,
    /// `LABEL` (RFC 3253) version label management.
    Label,
    /// `MERGE` (RFC 3253) version merge.
    Merge,
    /// `BASELINE-CONTROL` (RFC 3253) baseline-controlled collection creation.
    BaselineControl,
    /// `MKACTIVITY` (RFC 3253) activity creation.
    Mkactivity,
    /// `SEARCH` (RFC 5323) DASL search execution.
    Search,
    /// `ORDERPATCH` (RFC 3648) collection member ordering.
    Orderpatch,
    /// `MKREDIRECTREF` (RFC 4437) redirect reference creation.
    Mkredirectref,
    /// `UPDATEREDIRECTREF` (RFC 4437) redirect reference update.
    Updateredirectref,
    /// `BIND` (RFC 5842) additional binding creation.
    Bind,
    /// `UNBIND` (RFC 5842) binding removal.
    Unbind,
    /// `REBIND` (RFC 5842) binding relocation.
    Rebind,
    /// `POST` extension method accepted for custom product handlers.
    Post,
}

/// How the transport adapter must handle a request body before product code runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavBodyPolicy {
    /// Reject the first non-empty body chunk.
    Empty,
    /// Collect an XML body up to the supplied byte limit.
    BoundedXml {
        /// Maximum accepted body size in bytes.
        maximum: usize,
    },
    /// Collect an opaque body up to the patch format's byte limit.
    Bounded {
        /// Maximum accepted body size in bytes.
        maximum: usize,
    },
    /// Leave the body as a stream for the product storage adapter.
    Stream,
    /// Preserve the existing method behavior without consuming the body.
    Unused,
}

impl DavMethod {
    /// Methods in the canonical `Allow` rendering order.
    pub const ALL: [Self; 33] = [
        Self::Options,
        Self::Get,
        Self::Head,
        Self::Post,
        Self::Put,
        Self::Patch,
        Self::Delete,
        Self::Mkcol,
        Self::Copy,
        Self::Move,
        Self::Propfind,
        Self::Proppatch,
        Self::Lock,
        Self::Unlock,
        Self::Acl,
        Self::Report,
        Self::VersionControl,
        Self::Checkout,
        Self::Checkin,
        Self::Uncheckout,
        Self::Mkworkspace,
        Self::Update,
        Self::Label,
        Self::Merge,
        Self::BaselineControl,
        Self::Mkactivity,
        Self::Search,
        Self::Orderpatch,
        Self::Mkredirectref,
        Self::Updateredirectref,
        Self::Bind,
        Self::Unbind,
        Self::Rebind,
    ];

    /// Returns the stable bit index used by [`DavMethodSet`], matching [`DavMethod::ALL`] order.
    #[must_use]
    pub const fn index(self) -> u32 {
        match self {
            Self::Options => 0,
            Self::Get => 1,
            Self::Head => 2,
            Self::Post => 3,
            Self::Put => 4,
            Self::Patch => 5,
            Self::Delete => 6,
            Self::Mkcol => 7,
            Self::Copy => 8,
            Self::Move => 9,
            Self::Propfind => 10,
            Self::Proppatch => 11,
            Self::Lock => 12,
            Self::Unlock => 13,
            Self::Acl => 14,
            Self::Report => 15,
            Self::VersionControl => 16,
            Self::Checkout => 17,
            Self::Checkin => 18,
            Self::Uncheckout => 19,
            Self::Mkworkspace => 20,
            Self::Update => 21,
            Self::Label => 22,
            Self::Merge => 23,
            Self::BaselineControl => 24,
            Self::Mkactivity => 25,
            Self::Search => 26,
            Self::Orderpatch => 27,
            Self::Mkredirectref => 28,
            Self::Updateredirectref => 29,
            Self::Bind => 30,
            Self::Unbind => 31,
            Self::Rebind => 32,
        }
    }

    /// Returns the canonical uppercase method token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Options => "OPTIONS",
            Self::Propfind => "PROPFIND",
            Self::Proppatch => "PROPPATCH",
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Mkcol => "MKCOL",
            Self::Delete => "DELETE",
            Self::Copy => "COPY",
            Self::Move => "MOVE",
            Self::Lock => "LOCK",
            Self::Unlock => "UNLOCK",
            Self::Acl => "ACL",
            Self::Report => "REPORT",
            Self::VersionControl => "VERSION-CONTROL",
            Self::Checkout => "CHECKOUT",
            Self::Checkin => "CHECKIN",
            Self::Uncheckout => "UNCHECKOUT",
            Self::Mkworkspace => "MKWORKSPACE",
            Self::Update => "UPDATE",
            Self::Label => "LABEL",
            Self::Merge => "MERGE",
            Self::BaselineControl => "BASELINE-CONTROL",
            Self::Mkactivity => "MKACTIVITY",
            Self::Search => "SEARCH",
            Self::Orderpatch => "ORDERPATCH",
            Self::Mkredirectref => "MKREDIRECTREF",
            Self::Updateredirectref => "UPDATEREDIRECTREF",
            Self::Bind => "BIND",
            Self::Unbind => "UNBIND",
            Self::Rebind => "REBIND",
        }
    }

    /// Parses a supported HTTP/WebDAV method.
    #[must_use]
    pub fn from_method(method: &Method) -> Option<Self> {
        Self::from_name(method.as_str())
    }

    /// Parses a supported HTTP/WebDAV method name across transport implementations.
    #[must_use]
    pub fn from_name(method: &str) -> Option<Self> {
        match method {
            "OPTIONS" => Some(Self::Options),
            "PROPFIND" => Some(Self::Propfind),
            "PROPPATCH" => Some(Self::Proppatch),
            "GET" => Some(Self::Get),
            "HEAD" => Some(Self::Head),
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            "MKCOL" => Some(Self::Mkcol),
            "DELETE" => Some(Self::Delete),
            "COPY" => Some(Self::Copy),
            "MOVE" => Some(Self::Move),
            "LOCK" => Some(Self::Lock),
            "UNLOCK" => Some(Self::Unlock),
            "ACL" => Some(Self::Acl),
            "REPORT" => Some(Self::Report),
            "VERSION-CONTROL" => Some(Self::VersionControl),
            "CHECKOUT" => Some(Self::Checkout),
            "CHECKIN" => Some(Self::Checkin),
            "UNCHECKOUT" => Some(Self::Uncheckout),
            "MKWORKSPACE" => Some(Self::Mkworkspace),
            "UPDATE" => Some(Self::Update),
            "LABEL" => Some(Self::Label),
            "MERGE" => Some(Self::Merge),
            "BASELINE-CONTROL" => Some(Self::BaselineControl),
            "MKACTIVITY" => Some(Self::Mkactivity),
            "SEARCH" => Some(Self::Search),
            "ORDERPATCH" => Some(Self::Orderpatch),
            "MKREDIRECTREF" => Some(Self::Mkredirectref),
            "UPDATEREDIRECTREF" => Some(Self::Updateredirectref),
            "BIND" => Some(Self::Bind),
            "UNBIND" => Some(Self::Unbind),
            "REBIND" => Some(Self::Rebind),
            _ => None,
        }
    }

    /// Returns the corresponding observable operation.
    #[must_use]
    pub const fn operation(self) -> DavOperation {
        match self {
            Self::Options => DavOperation::Options,
            Self::Propfind => DavOperation::Propfind,
            Self::Proppatch => DavOperation::Proppatch,
            Self::Get => DavOperation::Get,
            Self::Head => DavOperation::Head,
            Self::Post => DavOperation::Post,
            Self::Put => DavOperation::Put,
            Self::Patch => DavOperation::Patch,
            Self::Mkcol => DavOperation::Mkcol,
            Self::Delete => DavOperation::Delete,
            Self::Copy => DavOperation::Copy,
            Self::Move => DavOperation::Move,
            Self::Lock => DavOperation::Lock,
            Self::Unlock => DavOperation::Unlock,
            Self::Acl => DavOperation::Acl,
            Self::Report => DavOperation::Report,
            Self::VersionControl => DavOperation::VersionControl,
            Self::Checkout => DavOperation::Checkout,
            Self::Checkin => DavOperation::Checkin,
            Self::Uncheckout => DavOperation::Uncheckout,
            Self::Mkworkspace => DavOperation::Mkworkspace,
            Self::Update => DavOperation::Update,
            Self::Label => DavOperation::Label,
            Self::Merge => DavOperation::Merge,
            Self::BaselineControl => DavOperation::BaselineControl,
            Self::Mkactivity => DavOperation::Mkactivity,
            Self::Search => DavOperation::Search,
            Self::Orderpatch => DavOperation::Orderpatch,
            Self::Mkredirectref => DavOperation::Mkredirectref,
            Self::Updateredirectref => DavOperation::Updateredirectref,
            Self::Bind => DavOperation::Bind,
            Self::Unbind => DavOperation::Unbind,
            Self::Rebind => DavOperation::Rebind,
        }
    }
}

/// Compact, duplicate-free set of methods in canonical protocol order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavMethodSet(u64);

impl DavMethodSet {
    /// Creates the empty method set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Creates a set containing exactly the supplied methods.
    #[must_use]
    pub const fn from_methods(methods: &[DavMethod]) -> Self {
        let mut set = Self::empty();
        let mut rest = methods;
        while let [method, tail @ ..] = rest {
            set = set.with(*method);
            rest = tail;
        }
        set
    }

    /// Returns the set with `method` added.
    #[must_use]
    pub const fn with(self, method: DavMethod) -> Self {
        Self(self.0 | (1u64 << method.index()))
    }

    /// Returns the set with `method` removed.
    #[must_use]
    pub const fn without(self, method: DavMethod) -> Self {
        Self(self.0 & !(1u64 << method.index()))
    }

    /// Returns the set containing methods present in either input set.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns whether `method` is a member of the set.
    #[must_use]
    pub const fn contains(self, method: DavMethod) -> bool {
        self.0 & (1u64 << method.index()) != 0
    }

    /// Returns whether every member of this set is also present in `other`.
    #[must_use]
    pub const fn is_subset_of(self, other: Self) -> bool {
        self.0 & !other.0 == 0
    }

    /// Returns whether the set contains no methods.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns an iterator over members in canonical protocol order.
    #[must_use]
    pub const fn iter(self) -> DavMethodSetIter {
        DavMethodSetIter {
            set: self,
            remaining: &DavMethod::ALL,
        }
    }

    /// Renders the members as a canonical `Allow` header value.
    #[must_use]
    pub fn render(self) -> String {
        let mut rendered = String::new();
        for method in self.iter() {
            if !rendered.is_empty() {
                rendered.push_str(", ");
            }
            rendered.push_str(method.as_str());
        }
        rendered
    }
}

/// Iterator over methods in canonical protocol order.
#[derive(Debug, Clone)]
pub struct DavMethodSetIter {
    set: DavMethodSet,
    /// The methods not visited yet, in [`DavMethod::ALL`] order.
    remaining: &'static [DavMethod],
}

impl Iterator for DavMethodSetIter {
    type Item = DavMethod;

    fn next(&mut self) -> Option<Self::Item> {
        while let [method, rest @ ..] = self.remaining {
            self.remaining = rest;
            if self.set.contains(*method) {
                return Some(*method);
            }
        }
        None
    }
}

/// Parsed request target shared by known and unknown method handling.
///
/// Only [`DavRequestHead::parse_target`] builds one, so its path is the request's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavRequestTarget<'a> {
    target: DavPath,
    /// The server's configured origin, for absolute `Destination` and `If` URIs.
    pub origin: DavRequestOrigin,
    /// Mount prefix the target was stripped of, for rebuilding external hrefs.
    pub mount_path: &'a str,
}

/// Parsed, body-independent `WebDAV` request data.
///
/// Only [`Self::parse_known_method`] builds one, so its target is the request's own path, which a
/// [`DavRequestResource`](crate::ports::backend::DavRequestResource) is resolved from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavRequestHead {
    /// Recognized method driving dispatch and body policy selection.
    pub method: DavMethod,
    target: DavPath,
    /// Origin used for same-origin validation.
    pub origin: DavRequestOrigin,
    /// Parsed `Depth` header of a PROPFIND, COPY, MOVE or DELETE. A LOCK reads its `Depth` only
    /// when it creates a lock: "A server MUST ignore the Depth header on a LOCK refresh"
    /// ([RFC 4918 §9.10.2](https://www.rfc-editor.org/rfc/rfc4918#section-9.10.2)), and whether a
    /// LOCK is a refresh depends on its body.
    pub depth: Option<Depth>,
    /// The `Overwrite` header of a COPY or MOVE, with its default `T` applied when it is absent
    /// (RFC 4918 §10.6), so no caller picks a default. Other methods ignore the header and carry
    /// [`DavOverwrite::Allowed`].
    pub overwrite: DavOverwrite,
    /// Parsed `Destination` header, when the method contract accepts one.
    pub destination: Option<Destination>,
    /// Parsed `If` header with tags and state tokens, when present.
    pub if_header: Option<IfHeader>,
    /// The headers the method runners read only when the request needs them
    /// ([`METHOD_HEADERS`]); never `Authorization`, `Cookie` or any other header, so the head can
    /// be logged.
    method_headers: HeaderMap,
}

/// The headers a method runner reads only when the request needs them: a LOCK's `Depth` and
/// `Timeout` (a refresh ignores `Depth`, RFC 4918 §9.10.2), an UNLOCK's `Lock-Token`, and the
/// representation and conditional headers of a write, among them a partial update's
/// `Content-Range`, `Content-Type` and `X-Update-Range`. The head keeps these and nothing else.
const METHOD_HEADERS: [http::header::HeaderName; 14] = [
    http::header::HeaderName::from_static("depth"),
    http::header::HeaderName::from_static("timeout"),
    http::header::HeaderName::from_static("lock-token"),
    http::header::IF_MATCH,
    http::header::IF_NONE_MATCH,
    http::header::IF_MODIFIED_SINCE,
    http::header::IF_UNMODIFIED_SINCE,
    http::header::IF_RANGE,
    http::header::RANGE,
    http::header::CONTENT_LENGTH,
    http::header::CONTENT_RANGE,
    http::header::CONTENT_TYPE,
    http::header::HeaderName::from_static("x-update-range"),
    http::header::HeaderName::from_static("x-expected-entity-length"),
];

impl DavRequestTarget<'_> {
    /// Mount-relative `WebDAV` path decoded from the request URI.
    #[must_use]
    pub const fn target(&self) -> &DavPath {
        &self.target
    }
}

impl DavRequestHead {
    /// Mount-relative request path.
    #[must_use]
    pub const fn target(&self) -> &DavPath {
        &self.target
    }

    /// The request's [`METHOD_HEADERS`], for the method runners.
    pub(crate) const fn method_headers(&self) -> &HeaderMap {
        &self.method_headers
    }

    /// Parses a mount-relative target before method dispatch or product code runs.
    ///
    /// # Errors
    ///
    /// Returns [`DavProtocolError`] when the URI, mount-relative path, or request origin is invalid.
    pub fn parse_target<'a>(
        uri: &Uri,
        mount_path: &'a str,
        origin: &DavRequestOrigin,
    ) -> Result<DavRequestTarget<'a>, DavProtocolError> {
        let relative = strip_mount_prefix(uri.path(), mount_path).ok_or_else(|| {
            DavProtocolError::bad_request("Request target must stay under WebDAV prefix")
        })?;
        #[expect(
            clippy::map_err_ignore,
            reason = "an invalid path is the fixed 400 message `DavProtocolError` holds; the \
                      `DavPathError` rule is not part of the response"
        )]
        let target = DavPath::new(relative)
            .map_err(|_| DavProtocolError::bad_request("Invalid request path"))?;
        Ok(DavRequestTarget {
            target,
            origin: origin.clone(),
            mount_path,
        })
    }

    /// Parses method-specific protocol headers after the target has been resolved.
    ///
    /// `propfind_depth` decides whether a `PROPFIND` may use `Depth: infinity` (or omit it, which
    /// means infinity): [`DavPropfindDepthPolicy::FiniteOnly`] refuses it with `403`
    /// `DAV:propfind-finite-depth`, [`DavPropfindDepthPolicy::AllowInfinity`] serves it.
    ///
    /// # Errors
    ///
    /// Returns [`DavProtocolError`] when the target, destination, or method headers are invalid,
    /// or when the server refuses `PROPFIND Depth: infinity`.
    pub fn parse_known_method(
        method: DavMethod,
        request_target: &DavRequestTarget<'_>,
        headers: &HeaderMap,
        propfind_depth: DavPropfindDepthPolicy,
    ) -> Result<Self, DavProtocolError> {
        let destination = || {
            destination_relative_path(headers, request_target.mount_path, &request_target.origin)
        };
        // Each header is parsed in the order `Depth`, `Overwrite`, `Destination`, so the first
        // invalid one is the one reported.
        let (depth, overwrite, destination) = match method {
            DavMethod::Propfind => (
                Some(parse_propfind_depth(headers, propfind_depth)?),
                DavOverwrite::Allowed,
                None,
            ),
            DavMethod::Copy => (
                Some(parse_copy_depth(headers)?),
                parse_overwrite(headers)?,
                Some(destination()?),
            ),
            DavMethod::Move => (
                Some(parse_move_depth(headers)?),
                parse_overwrite(headers)?,
                Some(destination()?),
            ),
            DavMethod::Delete => (
                Some(parse_delete_depth(headers)?),
                DavOverwrite::Allowed,
                None,
            ),
            DavMethod::Options
            | DavMethod::Proppatch
            | DavMethod::Get
            | DavMethod::Head
            | DavMethod::Put
            | DavMethod::Patch
            | DavMethod::Mkcol
            | DavMethod::Lock
            | DavMethod::Unlock
            | DavMethod::Acl
            | DavMethod::Report
            | DavMethod::VersionControl
            | DavMethod::Checkout
            | DavMethod::Checkin
            | DavMethod::Uncheckout
            | DavMethod::Mkworkspace
            | DavMethod::Update
            | DavMethod::Label
            | DavMethod::Merge
            | DavMethod::BaselineControl
            | DavMethod::Mkactivity
            | DavMethod::Search
            | DavMethod::Orderpatch
            | DavMethod::Mkredirectref
            | DavMethod::Updateredirectref
            | DavMethod::Bind
            | DavMethod::Unbind
            | DavMethod::Rebind
            | DavMethod::Post => (None, DavOverwrite::Allowed, None),
        };

        Ok(Self {
            method,
            target: request_target.target.clone(),
            origin: request_target.origin.clone(),
            depth,
            overwrite,
            destination,
            if_header: parse_if_header(headers)?,
            method_headers: method_headers(headers),
        })
    }
}

/// The [`METHOD_HEADERS`] of `headers`, every line of each.
fn method_headers(headers: &HeaderMap) -> HeaderMap {
    let mut kept = HeaderMap::new();
    for name in METHOD_HEADERS {
        for value in headers.get_all(&name) {
            kept.append(name.clone(), value.clone());
        }
    }
    kept
}
