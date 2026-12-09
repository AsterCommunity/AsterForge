//! Product adapter ports consumed by the `WebDAV` protocol layer.

use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use aster_forge_utils::http_range::HttpByteRange;
use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;

use crate::ports::credential::protects;
use crate::{
    path::DavPath,
    ports::credential::{DavMutationCredentials, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::request::DavRequestHead,
    wire::xml::DavXmlFragment,
};

/// Stream used for product-independent `WebDAV` content transfer.
pub type DavContentStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, DavBackendError>> + Send + 'static>>;

/// Opened representation stream and the exact number of bytes it is expected to yield.
pub struct DavOpenedDownload {
    /// Byte stream producing the representation payload in order.
    pub stream: DavContentStream,
    /// Exact payload length the open must yield; the protocol layer validates it.
    pub expected_length: u64,
}

impl DavOpenedDownload {
    /// Creates an opened download from a stream and its planned payload length.
    #[must_use]
    pub const fn new(stream: DavContentStream, expected_length: u64) -> Self {
        Self {
            stream,
            expected_length,
        }
    }
}

/// Failure while opening a planned representation stream.
///
/// No response bytes exist yet, so the caller is free to choose another response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavDownloadOpenError {
    /// The bytes of the selected version no longer exist.
    ///
    /// The resource may well have a newer representation, so neither 404 (RFC 9110 §15.5.5) nor,
    /// for a request without preconditions, 412 (RFC 4918 §12.1: MUST NOT) describes this. Resolve
    /// the representation again and repeat the plan, which evaluates the preconditions, `If-Range`
    /// and `Range` against what is current now. A second failure is a storage fault: 500.
    #[error("the selected representation's bytes no longer exist")]
    RepresentationGone,
    /// Backend failure reported while opening the planned representation.
    #[error(transparent)]
    Backend(DavBackendError),
    /// Opened bytes disagree with the length planned from the representation's metadata.
    #[error("download length does not match the protocol plan")]
    LengthMismatch {
        /// Representation size planned from protocol-visible metadata.
        planned: u64,
        /// Length actually reported by the opened stream.
        opened: u64,
    },
}

impl From<DavBackendError> for DavDownloadOpenError {
    /// Classifies a failure of [`DavRepresentation::open`].
    fn from(error: DavBackendError) -> Self {
        match error.kind {
            DavBackendErrorKind::NotFound => Self::RepresentationGone,
            _ => Self::Backend(error),
        }
    }
}

/// Stable backend failure categories mapped by the protocol layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavBackendErrorKind {
    /// Target resource or a required parent collection does not exist.
    NotFound,
    /// Adapter policy or permission denied the operation.
    Forbidden,
    /// Current resource state conflicts with the requested mutation.
    Conflict,
    /// Target resource name already exists.
    AlreadyExists,
    /// Storage quota or space is exhausted.
    InsufficientStorage,
    /// Payload exceeds an adapter or storage size limit.
    PayloadTooLarge,
    /// Request content is invalid for the adapter.
    InvalidInput,
    /// Operation or option is not supported by the adapter.
    Unsupported,
    /// Unclassified adapter-side failure.
    Internal,
}

/// Product-neutral failure returned by a product adapter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("WebDAV backend operation failed: {kind:?}")]
pub struct DavBackendError {
    /// Coarse failure category the protocol layer maps to a response status.
    pub kind: DavBackendErrorKind,
}

impl DavBackendError {
    /// Creates an error from a stable failure category.
    #[must_use]
    pub const fn new(kind: DavBackendErrorKind) -> Self {
        Self { kind }
    }
}

/// Failure of a change to one resource, from the lock check before it or from the commit itself.
///
/// Both answer with [`write_error_response`](crate::methods::lock::write_error_response), so a lock that first
/// shows up in the writing transaction gives the same response as one the earlier check saw.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavWriteError {
    /// The request does not satisfy a lock that protects what it changes.
    #[error(transparent)]
    Locked(#[from] DavLockRefusal),
    /// The request's `If-Match` or `If-None-Match` no longer holds: [`DavWriteMode`] does not allow
    /// the write now, or the stored entity tag is another one. The response is 412 (RFC 9110
    /// §13.1.1, §13.1.2).
    #[error("a precondition of the write no longer holds")]
    PreconditionFailed,
    /// The backend failed or refused for another reason.
    #[error(transparent)]
    Backend(#[from] DavBackendError),
}

/// Why a request may not change what a lock protects (RFC 4918 §6.4, §7.5).
///
/// [`DavBlockingLock::refusal`](crate::ports::credential::DavBlockingLock::refusal) makes one from the lock decision.
/// A write ([`DavWriteError::Locked`]), a step of a COPY, MOVE or DELETE
/// ([`DavMutationStepError::Locked`](crate::methods::mutation::DavMutationStepError::Locked)) and a LOCK that creates a
/// resource under a locked parent ([`DavLockError::ParentLocked`]) all carry it as it is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DavLockRefusal {
    /// The request did not submit the lock's token. The 423 names the lock root in
    /// `DAV:lock-token-submitted` (§16).
    #[error("the token of the lock on `{lock_root:?}` was not submitted")]
    TokenNotSubmitted {
        /// Root of the lock.
        lock_root: DavPath,
    },
    /// The request submitted the token, but its principal may not use the lock: another principal
    /// created it, or no `WebDAV` principal did (§6.4). The 423 does not ask for the token again.
    #[error("the lock on `{lock_root:?}` cannot be used by this principal")]
    NotUsable {
        /// Root of the lock.
        lock_root: DavPath,
    },
}

impl DavLockRefusal {
    /// Returns the root of the lock that refuses the request.
    #[must_use]
    pub const fn lock_root(&self) -> &DavPath {
        match self {
            Self::TokenNotSubmitted { lock_root } | Self::NotUsable { lock_root } => lock_root,
        }
    }
}

/// Low-level file-system failure exposed by the product adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FsError {
    /// Target path does not exist.
    #[error("not found")]
    NotFound,
    /// Adapter policy or permission denied the file-system operation.
    #[error("forbidden")]
    Forbidden,
    /// Failure that fits no more specific file-system category.
    #[error("general failure")]
    GeneralFailure,
    /// Target name already exists.
    #[error("already exists")]
    Exists,
    /// Storage quota or space is exhausted.
    #[error("insufficient storage")]
    InsufficientStorage,
    /// Payload exceeds the storage size limit.
    #[error("too large")]
    TooLarge,
    /// Request arguments are invalid for the file-system port.
    #[error("bad request")]
    BadRequest,
}

impl From<FsError> for DavBackendError {
    fn from(error: FsError) -> Self {
        let kind = match error {
            FsError::NotFound => DavBackendErrorKind::NotFound,
            FsError::Forbidden => DavBackendErrorKind::Forbidden,
            FsError::GeneralFailure => DavBackendErrorKind::Internal,
            FsError::Exists => DavBackendErrorKind::AlreadyExists,
            FsError::InsufficientStorage => DavBackendErrorKind::InsufficientStorage,
            FsError::TooLarge => DavBackendErrorKind::PayloadTooLarge,
            FsError::BadRequest => DavBackendErrorKind::InvalidInput,
        };
        Self::new(kind)
    }
}

/// Result type used by the canonical [`DavFileSystem`] port.
pub type FsResult<T> = Result<T, FsError>;
/// Pinned future type used by the canonical [`DavFileSystem`] port.
pub type FsFuture<'a, T> = Pin<Box<dyn Future<Output = FsResult<T>> + Send + 'a>>;

/// `WebDAV` resource type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavResourceKind {
    /// Non-collection resource with a representation.
    File,
    /// `WebDAV` collection per RFC 4918.
    Collection,
}

/// Protocol-visible state used to evaluate one resource referenced by an `If` header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DavIfResourceState {
    /// Current entity tag compared against `If` list members.
    pub etag: Option<String>,
    /// Lock tokens currently held on the resource.
    pub lock_tokens: Vec<String>,
}

/// A resource of one request, resolved once by its backend ([`DavResolve::resolve`]).
///
/// The ports that read a resource take this value instead of a [`DavPath`], so a backend that
/// stores resources by id turns a path into a resource once per request, and a second resolution of
/// the same target has no input to start from. The type is the product's: it holds whatever the
/// product looked up (ids, ancestors, or nothing for a resource that does not exist) and is built
/// only by the product's resolver. Forge never clones or keeps it beyond the call it was passed to.
///
/// A target describes the resource when it was resolved. A write that commits re-checks what it
/// relies on in its own transaction.
pub trait DavTarget: Send + Sync {
    /// The path the target was resolved from. Forge reads every path of a target here, so the
    /// path and the resolved resource cannot disagree.
    fn path(&self) -> &DavPath;
}

/// Why a path could not be resolved. There is no "not found": every path in the mount resolves
/// ([`DavResolve::resolve`]).
///
/// ```
/// use aster_forge_webdav::ports::backend::DavResolveError;
/// let _ = DavResolveError::Internal;
/// ```
///
/// A backend cannot report an unmapped path as an error:
///
/// ```compile_fail
/// use aster_forge_webdav::ports::backend::DavResolveError;
/// let _ = DavResolveError::NotFound;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DavResolveError {
    /// The adapter may not look at the namespace for this principal.
    #[error("the namespace may not be read")]
    Forbidden,
    /// The path names something the adapter cannot represent, such as a name its storage rejects.
    #[error("the path cannot be represented")]
    InvalidInput,
    /// The adapter could not read the namespace.
    #[error("the namespace could not be read")]
    Internal,
}

impl From<DavResolveError> for DavBackendError {
    fn from(error: DavResolveError) -> Self {
        Self::new(match error {
            DavResolveError::Forbidden => DavBackendErrorKind::Forbidden,
            DavResolveError::InvalidInput => DavBackendErrorKind::InvalidInput,
            DavResolveError::Internal => DavBackendErrorKind::Internal,
        })
    }
}

/// Pinned future returned by [`DavResolve::resolve`].
pub type DavResolveFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, DavResolveError>> + Send + 'a>>;

/// Turns a path into the backend's resolved resource: the one port that resolves, shared by
/// [`DavFileSystem`] and [`DavIfStateResolver`].
pub trait DavResolve: Send + Sync {
    /// The resolved resource the backend's read ports take.
    type Target: DavTarget;

    /// Resolves `path` once for the request. Every later read of the resource takes the result.
    ///
    /// Every path in the mount resolves. A path that maps to nothing, **also one below a missing
    /// collection**, resolves to an unmapped target, whose metadata is [`FsError::NotFound`] and
    /// whose `If` state has no entity tag. An adapter that looks paths up by id stops its walk at
    /// the first missing segment and returns that unmapped target: the protocol answers for it
    /// are the engine's (412 for an `If` condition that needs state, 409 for a missing parent,
    /// RFC 4918 §9.3.1, §9.7.1), and the parent's locks still apply to it. [`DavResolveError`]
    /// has no "not found" for that reason.
    ///
    /// # Errors
    ///
    /// Returns a failure when the adapter cannot read the namespace or may not look at it.
    fn resolve<'a>(&'a self, path: &'a DavPath) -> DavResolveFuture<'a, Self::Target>;
}

/// The resource a request names in its own URL, resolved once: the one its untagged `If` lists and
/// its own checks apply to.
///
/// Only [`Self::resolve`] builds one, from the parsed request it belongs to, and it keeps that
/// request: the functions that evaluate the request's `If` header take only this value, so the
/// header and the resource cannot come from different requests. A destination, a parent or a
/// resource named by an `If` tag is a plain [`DavResolve::Target`] and cannot stand in for it.
///
/// A head's target comes only from parsing the request, so a head for another path cannot be made
/// from a parsed one:
///
/// ```
/// use aster_forge_webdav::wire::request::{DavMethod, DavRequestHead, DavRequestOrigin};
/// let origin = DavRequestOrigin { scheme: "https".to_owned(), host: "dav.example".to_owned() };
/// let uri = "/webdav/a.txt".parse().unwrap();
/// let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).unwrap();
/// let mut head =
///     DavRequestHead::parse_known_method(DavMethod::Get, &target, &http::HeaderMap::new()).unwrap();
/// head.method = DavMethod::Put; // the parsed fields stay the caller's
/// assert_eq!(head.target().as_str(), "/a.txt");
/// ```
///
/// ```compile_fail
/// use aster_forge_webdav::{path::DavPath, wire::request::{DavMethod, DavRequestHead, DavRequestOrigin}};
/// let origin = DavRequestOrigin { scheme: "https".to_owned(), host: "dav.example".to_owned() };
/// let uri = "/webdav/a.txt".parse().unwrap();
/// let target = DavRequestHead::parse_target(&uri, "/webdav", &origin).unwrap();
/// let mut head =
///     DavRequestHead::parse_known_method(DavMethod::Get, &target, &http::HeaderMap::new()).unwrap();
/// head.target = DavPath::new("/destination.txt").unwrap();
/// ```
///
/// ```compile_fail
/// use aster_forge_webdav::{path::DavPath, wire::request::{DavRequestOrigin, DavRequestTarget}};
/// let origin = DavRequestOrigin { scheme: "https".to_owned(), host: "dav.example".to_owned() };
/// let forged = DavRequestTarget {
///     target: DavPath::new("/destination.txt").unwrap(),
///     origin,
///     mount_path: "/webdav",
/// };
/// ```
#[derive(Debug)]
pub struct DavRequestResource<'h, T> {
    head: &'h DavRequestHead,
    target: T,
}

impl<'h, T: DavTarget> DavRequestResource<'h, T> {
    /// Resolves the target of `head` through `resolver`, once for the request.
    ///
    /// # Errors
    ///
    /// Returns the backend's failure when it cannot resolve the path.
    pub async fn resolve(
        resolver: &dyn DavResolve<Target = T>,
        head: &'h DavRequestHead,
    ) -> Result<Self, DavResolveError> {
        let target = resolver.resolve(head.target()).await?;
        Ok(Self { head, target })
    }

    /// The parsed request the resource belongs to.
    #[must_use]
    pub const fn head(&self) -> &'h DavRequestHead {
        self.head
    }

    /// The resolved resource, for the ports that read it.
    #[must_use]
    pub const fn target(&self) -> &T {
        &self.target
    }
}

/// Product adapter used while evaluating `WebDAV` `If` conditions.
#[async_trait]
pub trait DavIfStateResolver: DavResolve {
    /// Reads the protocol-visible `If` state of one resolved resource.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the adapter cannot read the resource state.
    async fn resolve_if_state(
        &self,
        target: &Self::Target,
    ) -> Result<DavIfResourceState, DavBackendError>;
}

/// Whether a complete write may create its target, replace it, or both (RFC 9110 §9.3.4,
/// §13.1.1, §13.1.2).
///
/// The target can appear or disappear after the conditional headers were evaluated, so the backend
/// decides it atomically with the write, in `open_write` or in `finish`. A write that the mode does
/// not allow fails with [`DavWriteError::PreconditionFailed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DavWriteMode {
    /// A PUT without `If-Match` or `If-None-Match: *`: create the target, or replace it.
    CreateOrReplace,
    /// `If-None-Match: *`: create the target, and fail if it exists.
    CreateOnly,
    /// `If-Match`, with `*` or entity tags: replace the existing target, and fail if it is gone.
    ReplaceOnly,
}

/// What every write passes to the backend: the planned size, a checksum, and the credentials.
///
/// A complete write ([`DavWriteSystem::open_write`]) gets a [`DavWriteMode`] as well. A random
/// write ([`DavRandomWriteSystem::open_random_write`]) changes ranges of an existing
/// representation and never creates one, so it has no mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavWriteOptions {
    /// Planned final length, when the protocol layer can determine it up front.
    pub expected_length: Option<u64>,
    /// Integrity checksum the adapter should verify across the committed write, when provided.
    pub checksum: Option<String>,
    /// Credentials the backend checks again in the transaction that commits.
    pub credentials: DavMutationCredentials,
}

/// Protocol-visible resource metadata supplied by the product adapter.
pub trait DavMetaData: Send + Sync {
    /// Representation size in bytes; collections report zero.
    fn len(&self) -> u64;
    ///
    /// # Errors
    ///
    /// Returns a backend error when the product adapter cannot read the metadata value.
    fn modified(&self) -> FsResult<SystemTime>;
    /// Reports whether the resource is a `WebDAV` collection.
    fn is_dir(&self) -> bool;
    /// Current entity tag used for conditional requests, when the adapter provides one.
    fn etag(&self) -> Option<String>;
    /// Content type advertised for the representation, when the adapter provides one.
    fn content_type(&self) -> Option<&str> {
        None
    }
    ///
    /// # Errors
    ///
    /// Returns a backend error when the product adapter cannot read the metadata value.
    fn created(&self) -> FsResult<SystemTime>;
    /// Reports whether the representation carries no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Reports whether the resource is a non-collection resource.
    fn is_file(&self) -> bool {
        !self.is_dir()
    }
}

/// One entry returned by a bounded directory page.
///
/// Metadata is part of the page so product adapters can batch it with enumeration instead of
/// creating an N+1 lookup contract. `stable_key` must be strictly ordered within and across pages.
pub trait DavDirectoryEntry: Send {
    /// Metadata type batched into the page by the adapter.
    type Metadata: DavMetaData;

    /// Entry base name in the adapter's native byte representation.
    fn name(&self) -> &[u8];
    /// Metadata captured with the page to avoid per-entry lookups.
    fn metadata(&self) -> &Self::Metadata;
    /// Page-ordering key; defaults to the name and must stay stable across pages.
    fn stable_key(&self) -> &[u8] {
        self.name()
    }
}

/// One bounded directory-page request with an opaque product-owned continuation cursor.
///
/// [`DavDirectoryEnumerator::read_directory_page`] receives a non-zero `maximum_entries` value.
/// The backend must return no more than that number of entries.
pub struct DavDirectoryPageRequest<'a, K, C> {
    /// Collection whose children are enumerated, as the enumerator identifies it
    /// ([`DavDirectoryEnumerator::Collection`]).
    pub collection: &'a K,
    /// Continuation cursor from the previous page, if any.
    pub cursor: Option<&'a C>,
    /// Upper bound on returned entries; the protocol layer always sends a non-zero value.
    pub maximum_entries: usize,
}

impl<K, C> Clone for DavDirectoryPageRequest<'_, K, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, C> Copy for DavDirectoryPageRequest<'_, K, C> {}

/// Shows the bounds of the request. The collection and the cursor are the product's opaque values
/// and need not be `Debug`.
impl<K, C> std::fmt::Debug for DavDirectoryPageRequest<'_, K, C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DavDirectoryPageRequest")
            .field("has_cursor", &self.cursor.is_some())
            .field("maximum_entries", &self.maximum_entries)
            .finish_non_exhaustive()
    }
}

/// One product-owned directory page.
///
/// Entries must be in strictly ascending [`DavDirectoryEntry::stable_key`] order and must not
/// exceed the request's `maximum_entries`. An empty `entries` collection must use `None` for
/// `next_cursor` rather than returning an empty continuation page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavDirectoryPage<E, C> {
    /// Entries in strictly ascending stable-key order within the request bounds.
    pub entries: Vec<E>,
    /// Opaque continuation cursor; `None` once the enumeration is complete.
    pub next_cursor: Option<C>,
}

/// Product adapter for stable, bounded directory enumeration.
pub trait DavDirectoryEnumerator: Send + Sync {
    /// How a page request names its collection: the product's resolved value (for example its
    /// [`DavTarget`], or a collection handle made from it), so paging resolves no path.
    type Collection: Send + Sync;
    /// Opaque, product-owned continuation cursor type.
    type Cursor: Eq + Hash + Send + Sync;
    /// Entry type yielded by pages of this enumerator.
    type Entry: DavDirectoryEntry;

    /// Names the collection at `path` for listing.
    ///
    /// The recursive COPY, MOVE and DELETE executor knows only the paths of the collections below
    /// the request's resource. It calls this once for each collection it lists, never once per
    /// page.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the collection cannot be resolved; the walk reports it for
    /// that collection.
    fn collection_at<'a>(
        &'a self,
        path: &'a DavPath,
    ) -> impl Future<Output = Result<Self::Collection, DavBackendError>> + Send + 'a;

    /// Returns one page satisfying the bounds and ordering contract on
    /// [`DavDirectoryPageRequest`] and [`DavDirectoryPage`].
    fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Self::Collection, Self::Cursor>,
    ) -> impl Future<Output = Result<DavDirectoryPage<Self::Entry, Self::Cursor>, DavBackendError>>
    + Send
    + 'a;
}

/// One selected representation: its metadata and its bytes belong to the same version.
///
/// GET and HEAD resolve the request path once into a representation, plan the response from its
/// metadata, and open the planned bytes from the same value. [`Self::open`] takes no path, so the
/// validators of a response always describe the bytes it sends (RFC 9110 §8.8.1, §15.3.7), also
/// when every part of a `multipart/byteranges` response is opened separately.
pub trait DavRepresentation: DavMetaData {
    /// Opens the bytes of exactly this version: all of them, or one negotiated range.
    ///
    /// # Errors
    ///
    /// [`DavBackendErrorKind::NotFound`] means that this version's bytes no longer exist. An
    /// implementation never substitutes a newer version, and reports any other storage failure
    /// with another kind.
    fn open(
        &self,
        range: Option<HttpByteRange>,
    ) -> impl Future<Output = Result<DavOpenedDownload, DavBackendError>> + Send;
}

/// Sequential write handle. A successful `finish` is the product adapter's commit boundary.
///
/// Dropping a handle before `finish` or `abort` must roll back or clean up the uncommitted write.
/// It must never commit implicitly or leak staging resources. `abort` is the explicit abandonment
/// path and must perform the same cleanup before it returns.
pub trait DavWriteHandle: Send {
    /// Appends one chunk to the sequential write at the current offset.
    fn write_bytes(
        &mut self,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_;
    /// Commits the write; the only success path that may make content visible.
    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send;
    /// Abandons the write and releases staging resources.
    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send;
}

/// Product adapter used for complete, sequential representation writes.
pub trait DavWriteSystem: Send + Sync {
    /// Sequential write handle type produced by this system.
    type Handle: DavWriteHandle;

    /// Opens a sequential write that replaces the whole representation, as `mode` allows.
    fn open_write<'a>(
        &'a self,
        path: &'a DavPath,
        mode: DavWriteMode,
        options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::Handle, DavWriteError>> + Send + 'a;
}

/// Explicit random-write handle used only by negotiated partial-write capabilities.
///
/// Dropping a handle before `finish` or `abort` must roll back or clean up the uncommitted write.
/// It must never commit implicitly or leak staging resources. `finish` remains the sole commit
/// boundary, while `abort` is the explicit abandonment and cleanup path.
pub trait DavRandomWriteHandle: Send {
    /// Writes one chunk at an explicit byte offset.
    fn write_at(
        &mut self,
        offset: u64,
        buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_;
    /// Commits the partial write; the only success path that may make content visible.
    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send;
    /// Abandons the partial write and releases staging resources.
    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send;
}

/// Optional product adapter for random writes. Ordinary writers do not implement this port.
pub trait DavRandomWriteSystem: Send + Sync {
    /// Random-write handle type produced by this system.
    type Handle: DavRandomWriteHandle;

    /// Opens an explicit-offset write of an existing representation and returns its handle. It
    /// fails with [`DavBackendErrorKind::NotFound`] if the representation is gone.
    fn open_random_write<'a>(
        &'a self,
        path: &'a DavPath,
        options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::Handle, DavWriteError>> + Send + 'a;
}

/// Stored dead property exchanged with the product adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavProp {
    /// Dead-property local name.
    pub name: String,
    /// Namespace prefix used for serialization, when known.
    pub prefix: Option<String>,
    /// Namespace URI of the property, when declared.
    pub namespace: Option<String>,
    /// The stored value: the text of a [`DavXmlFragment`], or any other text. `None` for a
    /// property without one. [`DavPropertyElement::from_stored`](crate::wire::xml::DavPropertyElement::from_stored)
    /// says how a response shows it.
    pub xml: Option<Vec<u8>>,
}

/// Resource port for metadata, MKCOL and quota.
///
/// COPY, MOVE and DELETE go through [`crate::methods::mutation::DavMutationPort`]. Dead properties have no port: a
/// product reads them by its own resource identity, in one query for each directory page, and
/// writes them in a transaction that checks the request's credentials again.
pub trait DavFileSystem: DavResolve {
    /// Reads protocol-visible metadata for one resolved resource.
    fn metadata<'a>(&'a self, target: &'a Self::Target) -> FsFuture<'a, Box<dyn DavMetaData>>;
    /// Creates the collection at `path` and checks the parent's locks again in the same
    /// transaction.
    ///
    /// # Errors
    ///
    /// RFC 4918 §9.3.1 gives two failures a status of their own for MKCOL, which the handler sends
    /// instead of [`write_error_response`](crate::methods::lock::write_error_response): 405 for
    /// [`DavBackendErrorKind::AlreadyExists`], and 409 for [`DavBackendErrorKind::NotFound`], a
    /// missing parent.
    fn create_dir<'a>(
        &'a self,
        path: &'a DavPath,
        credentials: DavMutationCredentials,
    ) -> Pin<Box<dyn Future<Output = Result<(), DavWriteError>> + Send + 'a>>;

    /// Returns used bytes and the quota limit, when the adapter enforces one.
    fn get_quota(&self) -> FsFuture<'_, (u64, Option<u64>)> {
        Box::pin(async { Ok((0, None)) })
    }
}

/// Protocol-visible lock state persisted by the product adapter.
#[derive(Debug, Clone)]
pub struct DavLock {
    /// Opaque lock token URI identifying this lock.
    pub token: String,
    /// Root path the lock directly covers.
    pub path: Box<DavPath>,
    /// Principal that created the lock through `WebDAV` (RFC 4918 §6.4).
    ///
    /// `None` for a lock that no `WebDAV` principal created, such as one of another protocol or of
    /// the product itself, and for a lock whose creator was not recorded. Such a lock is listed
    /// like any other, but no `WebDAV` request can use, refresh or remove it.
    pub creator: Option<DavPrincipalId>,
    /// Client-supplied `owner` XML.
    pub owner: Option<DavXmlFragment>,
    /// Absolute expiry time, when the adapter tracks one.
    pub timeout_at: Option<SystemTime>,
    /// Remaining lifetime granted at creation or refresh.
    pub timeout: Option<Duration>,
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

/// Pinned future type used by the [`DavLockSystem`] port.
pub type LsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Failure reported by lock preflight before persistence is touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavLockPreflightError {
    /// Lock count or depth limit for the target scope is exceeded.
    LimitExceeded,
    /// Preflight failure without a more specific category.
    GeneralFailure,
}

/// Failure while acquiring, refreshing, validating, or removing locks.
#[derive(Debug, Clone)]
pub enum DavLockError {
    /// An existing lock conflicts with the requested one: 423 from
    /// [`lock_acquire_conflict_response`](crate::methods::lock::lock_acquire_conflict_response).
    Conflict(Box<DavLock>),
    /// The lock would create a resource, and the request does not satisfy a lock on its parent
    /// (RFC 4918 §7.4). The client lacks a token here, not a compatible lock, so the response is
    /// [`write_error_response`](crate::methods::lock::write_error_response) for the refusal, as for any write.
    ParentLocked(DavLockRefusal),
    /// Parent collection required by the lock request does not exist.
    ParentMissing,
    /// Submitted token does not match the lock being modified.
    TokenMismatch,
    /// The requesting principal may not refresh or remove the lock: 403 (RFC 4918 §9.11.1).
    Forbidden,
    /// Lock count or depth limit for the target scope is exceeded.
    LimitExceeded,
    /// Referenced lock or resource does not exist.
    NotFound,
    /// Adapter-side persistence failure without a protocol mapping.
    Backend,
}

/// Outcome of a successful lock acquisition.
#[derive(Debug, Clone)]
pub struct DavLockAcquireResult {
    /// Persisted lock state as created.
    pub lock: DavLock,
    /// Whether the locked resource already existed before the request.
    pub resource_existed: bool,
}

/// Product backend input for acquiring a new `WebDAV` lock.
#[derive(Debug)]
pub struct DavLockAcquireRequest<'a> {
    /// Resource path the lock root covers.
    pub path: &'a DavPath,
    /// Client-supplied `owner` XML to persist with the lock.
    pub owner: Option<&'a DavXmlFragment>,
    /// Requested lifetime; the adapter may clamp it.
    pub timeout: Option<Duration>,
    /// Exclusive or shared.
    pub scope: DavLockScope,
    /// The lock root alone, or the whole subtree below it.
    pub depth: DavTreeDepth,
    creator: DavPrincipalId,
    credentials: DavMutationCredentials,
}

impl<'a> DavLockAcquireRequest<'a> {
    /// Asks for a lock on `path` in the name of the principal in `credentials`.
    ///
    /// # Errors
    ///
    /// Returns [`DavLockError::Forbidden`] for an anonymous principal, so that no lock is stored
    /// without a creator (RFC 4918 §6.4).
    pub fn new(
        path: &'a DavPath,
        owner: Option<&'a DavXmlFragment>,
        timeout: Option<Duration>,
        scope: DavLockScope,
        depth: DavTreeDepth,
        credentials: DavMutationCredentials,
    ) -> Result<Self, DavLockError> {
        let creator = credentials
            .principal_id()
            .cloned()
            .ok_or(DavLockError::Forbidden)?;
        Ok(Self {
            path,
            owner,
            timeout,
            scope,
            depth,
            creator,
            credentials,
        })
    }

    /// Returns the creator to store with the lock.
    #[must_use]
    pub const fn creator(&self) -> &DavPrincipalId {
        &self.creator
    }

    /// Returns the request's credentials, for the parent's locks when the lock creates a resource.
    #[must_use]
    pub const fn credentials(&self) -> &DavMutationCredentials {
        &self.credentials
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

/// Permission to refresh one lock, issued by [`crate::methods::lock::refresh_lock`].
#[derive(Debug)]
pub struct DavLockRenewal<'a, T> {
    pub(crate) target: &'a T,
    pub(crate) token: &'a str,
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
}

/// Canonical lock persistence and conflict backend port.
///
/// The methods that list locks may include expired ones, which Forge drops by [`Self::now`]. In
/// their own transactions, `lock` and `refresh` check expiry themselves.
pub trait DavLockSystem: Send + Sync {
    /// The resolved resource the lock reads take: the request's [`DavResolve::Target`].
    type Target: DavTarget;

    /// Reads the clock that lock timeouts are measured with.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the time is unknown. No lock decision is made then.
    fn now(&self) -> Result<SystemTime, DavBackendError>;

    /// Runs adapter-side preflight checks before a lock is created.
    ///
    /// # Errors
    ///
    /// Returns a preflight error when the target scope cannot accept another lock.
    fn prepare_lock<'a>(
        &'a self,
        _target: &'a Self::Target,
    ) -> LsFuture<'a, Result<(), DavLockPreflightError>> {
        Box::pin(async { Ok(()) })
    }

    /// Acquires a new lock atomically after preflight succeeded.
    ///
    /// In its transaction the backend ignores expired locks, whose time it compares after the row
    /// locks (RFC 4918 §6.6).
    ///
    /// The lock compatibility of RFC 4918 §9.10.5 applies to locks with a creator. A lock without
    /// one is somebody else's whatever its scope, so it conflicts with every new lock, shared or
    /// exclusive, that would protect a resource it protects.
    ///
    /// # Errors
    ///
    /// Returns a typed lock failure such as a conflicting lock or a missing parent. A lock that
    /// creates a resource checks the parent's locks with [`DavLockAcquireRequest::credentials`] in
    /// the same transaction, and returns [`DavLockError::ParentLocked`] if one blocks.
    fn lock<'a>(
        &'a self,
        request: DavLockAcquireRequest<'a>,
    ) -> LsFuture<'a, Result<DavLockAcquireResult, DavLockError>>;

    /// Removes one lock. Called through [`crate::methods::lock::unlock`], which decides whether it may go.
    fn unlock<'a>(
        &'a self,
        removal: DavLockRemoval<'a, Self::Target>,
    ) -> LsFuture<'a, Result<(), DavLockError>>;
    /// Refreshes one lock, optionally negotiating a new timeout. Called through
    /// [`crate::methods::lock::refresh_lock`], which decides whether the request may refresh it.
    ///
    /// The lock can expire between that decision and the transaction, and another principal may
    /// have changed the resource since. In its transaction, after the row locks, the backend
    /// therefore checks again that the lock has not expired and covers the target, and returns
    /// [`DavLockError::TokenMismatch`] if not. An expired lock never comes back.
    fn refresh<'a>(
        &'a self,
        renewal: DavLockRenewal<'a, Self::Target>,
        timeout: Option<Duration>,
    ) -> LsFuture<'a, Result<DavLock, DavLockError>>;
    /// Reports whether `principal`, which did not create `lock`, may remove it with UNLOCK.
    ///
    /// RFC 4918 §6.4 allows this for privileged users such as the resource owner or an
    /// administrator. The privilege covers UNLOCK only, never a change of the locked resource or a
    /// refresh, and Forge never asks about a lock without a creator. Nobody has it by default.
    fn may_remove_lock<'a>(
        &'a self,
        _principal: &'a DavPrincipalId,
        _lock: &'a DavLock,
    ) -> LsFuture<'a, Result<bool, DavBackendError>> {
        Box::pin(async { Ok(false) })
    }
    /// Returns all locks directly or deeply covering `target`.
    fn discover<'a>(
        &'a self,
        target: &'a Self::Target,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>>;
    /// Returns every visible lock that covers `collection` or any of its direct members, each
    /// lock once.
    ///
    /// Called through [`crate::methods::lock::member_locks`]. An implementation reads the locks in a fixed number
    /// of queries, never one per member.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the lock state cannot be read; never an empty set instead.
    fn discover_members<'a>(
        &'a self,
        collection: &'a Self::Target,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>>;
    /// Returns the locks that protect `target` and, at [`DavTreeDepth::Infinity`], anything below
    /// it.
    ///
    /// A target that maps to nothing is protected by the depth-infinity locks of its ancestors.
    fn conflicting_locks<'a>(
        &'a self,
        target: &'a Self::Target,
        depth: DavTreeDepth,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>>;
}
