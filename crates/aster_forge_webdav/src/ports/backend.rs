//! Product adapter ports consumed by the `WebDAV` protocol layer.

use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

use aster_forge_utils::http_range::HttpByteRange;
use bytes::Bytes;
use futures::Stream;

use crate::ports::credential::protects;
use crate::{
    path::DavPath,
    ports::credential::{DavMutationCredentials, DavPrincipalId},
    wire::headers::DavTreeDepth,
    wire::xml::DavXmlFragment,
};

mod resolve;
pub use resolve::{DavRequestResource, DavResolve, DavResolveError, DavTarget, DavTargetMismatch};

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
    /// The target changed since the request's preconditions were evaluated: the
    /// [`DavWriteMode`] does not hold at the commit. The response is 412
    /// ([RFC 9110 §13.1.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.1.1),
    /// [§13.2.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.2.1)).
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
        /// The resource whose check the lock refused: the target or the parent passed to
        /// [`blocking_lock`](crate::ports::credential::DavMutationCredentials::blocking_lock), as
        /// its path. Only a COPY or MOVE step reads it, for the side it reports the refusal under.
        checked: DavPath,
    },
    /// The request submitted the token, but its principal may not use the lock: another principal
    /// created it, or no `WebDAV` principal did (§6.4). The 423 does not ask for the token again.
    #[error("the lock on `{lock_root:?}` cannot be used by this principal")]
    NotUsable {
        /// Root of the lock.
        lock_root: DavPath,
        /// The resource whose check the lock refused, as for [`Self::TokenNotSubmitted`].
        checked: DavPath,
    },
}

impl DavLockRefusal {
    /// Returns the root of the lock that refuses the request.
    #[must_use]
    pub const fn lock_root(&self) -> &DavPath {
        match self {
            Self::TokenNotSubmitted { lock_root, .. } | Self::NotUsable { lock_root, .. } => {
                lock_root
            }
        }
    }

    /// Returns the resource whose check the lock refused.
    #[must_use]
    pub const fn checked(&self) -> &DavPath {
        match self {
            Self::TokenNotSubmitted { checked, .. } | Self::NotUsable { checked, .. } => checked,
        }
    }
}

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

/// Product adapter used while evaluating `WebDAV` `If` conditions.
pub trait DavIfStateResolver: DavResolve {
    /// Reads the protocol-visible `If` state of one resolved resource.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the adapter cannot read the resource state.
    fn resolve_if_state<'a>(
        &'a self,
        target: &'a Self::Target,
    ) -> impl Future<Output = Result<DavIfResourceState, DavBackendError>> + Send + 'a;
}

/// What a complete write may find at its target when it commits: the state the request's
/// preconditions were evaluated against ([RFC 9110 §13.1](https://www.rfc-editor.org/rfc/rfc9110#section-13.1)).
///
/// Another request can change the target between the evaluation and the commit, also while the
/// body is uploading. RFC 9110 §13.1.1 has `If-Match` for exactly that lost update, so the backend
/// checks the mode **in the transaction that commits the write**, in [`DavWriteHandle::finish`],
/// and fails with [`DavWriteError::PreconditionFailed`] (412) when it no longer holds. A check in
/// `open_write` only saves the upload of a write that is already refused; it is never the only
/// one. A handle keeps the version identity it needs for that (for `ReplaceUnchanged`, from the
/// metadata). The preconditions are
/// `If-Match`, `If-None-Match`, `If-Unmodified-Since` and the entity tags of the `If` header's
/// untagged lists ([RFC 4918 §10.4](https://www.rfc-editor.org/rfc/rfc4918#section-10.4)).
pub enum DavWriteMode<'a, M> {
    /// The request has no precondition: create the target, or replace whatever is there.
    CreateOrReplace,
    /// The URL must still be unmapped: `If-None-Match: *`, or preconditions that were evaluated
    /// against an unmapped target.
    CreateOnly,
    /// `If-Match: *` alone: replace whatever representation is current, and fail if there is none.
    ReplaceOnly,
    /// The preconditions were evaluated against this representation, the metadata
    /// [`DavFileSystem::metadata`] returned for the target: replace it only if it is still the
    /// current one. The backend compares by its own identity of the version (an entity tag, a
    /// row version), never by the time.
    ReplaceUnchanged(&'a M),
}

impl<M> Clone for DavWriteMode<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M> Copy for DavWriteMode<'_, M> {}

/// Shows the mode, not the product's metadata, which need not be `Debug`.
impl<M> std::fmt::Debug for DavWriteMode<'_, M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::CreateOrReplace => "CreateOrReplace",
            Self::CreateOnly => "CreateOnly",
            Self::ReplaceOnly => "ReplaceOnly",
            Self::ReplaceUnchanged(_) => "ReplaceUnchanged",
        })
    }
}

/// What every write passes to the backend: the planned size and the credentials.
///
/// Both a complete write ([`DavWriteSystem::open_write`]) and a range write
/// ([`DavWriteSystem::open_range_write`]) get a [`DavWriteMode`] as well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavWriteOptions {
    /// Planned final length, when the protocol layer can determine it up front.
    pub expected_length: Option<u64>,
    /// Credentials the backend checks again in the transaction that commits.
    pub credentials: DavMutationCredentials,
}

/// Protocol-visible resource metadata supplied by the product adapter.
pub trait DavMetaData: Send + Sync {
    /// Representation size in bytes; collections report zero.
    fn len(&self) -> u64;
    /// Last modification time of the representation.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the product adapter cannot read the metadata value.
    fn modified(&self) -> Result<SystemTime, DavBackendError>;
    /// Reports whether the resource is a `WebDAV` collection.
    fn is_dir(&self) -> bool;
    /// Current entity tag used for conditional requests, when the adapter provides one.
    fn etag(&self) -> Option<String>;
    /// Content type advertised for the representation, when the adapter provides one.
    fn content_type(&self) -> Option<&str> {
        None
    }
    /// Creation time of the resource.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the product adapter cannot read the metadata value.
    fn created(&self) -> Result<SystemTime, DavBackendError>;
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

/// Product adapter for complete, sequential representation writes: the port PUT writes through
/// ([`crate::methods::put::put`]).
pub trait DavWriteSystem: DavFileSystem {
    /// Sequential write handle type produced by this system.
    type Handle: DavWriteHandle;

    /// Opens a sequential write that replaces the whole representation of `target`, as `mode`
    /// allows.
    ///
    /// `target` is the request's resource as it was resolved. In its transaction the backend
    /// resolves `target`'s path again, checks the parent's or the resource's locks with
    /// `options.credentials`, and checks that `mode` still holds.
    ///
    /// # Errors
    ///
    /// [`DavWriteError::PreconditionFailed`] when `mode` no longer holds; [`DavWriteError::Locked`]
    /// for a lock; a backend error otherwise.
    fn open_write<'a>(
        &'a self,
        target: &'a Self::Target,
        mode: DavWriteMode<'a, Self::Metadata>,
        options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::Handle, DavWriteError>> + Send + 'a;

    /// The handle of a range write: [`DavNoRangeWrite`] for a backend that declares no partial
    /// update.
    type RangeHandle: DavRandomWriteHandle;

    /// Opens a range write of the existing representation of `target`, for a partial update the
    /// product declared (a `Content-Range` PUT or an `X-Update-Range` PATCH). `mode` is
    /// [`DavWriteMode::ReplaceOnly`] or [`DavWriteMode::ReplaceUnchanged`]: a partial update never
    /// creates a representation.
    ///
    /// The default refuses with [`DavBackendErrorKind::Unsupported`] (405). Forge calls this only
    /// for a capability the product declared, so a product that declares one implements it.
    ///
    /// # Errors
    ///
    /// [`DavBackendErrorKind::NotFound`] when the representation is gone, and the errors of
    /// [`Self::open_write`].
    fn open_range_write<'a>(
        &'a self,
        _target: &'a Self::Target,
        _mode: DavWriteMode<'a, Self::Metadata>,
        _options: DavWriteOptions,
    ) -> impl Future<Output = Result<Self::RangeHandle, DavWriteError>> + Send + 'a {
        std::future::ready(Err(
            DavBackendError::new(DavBackendErrorKind::Unsupported).into()
        ))
    }
}

/// A write of byte ranges of an existing representation, for the partial updates a product
/// declares: a `Content-Range` PUT ([RFC 9110 §14.5](https://www.rfc-editor.org/rfc/rfc9110#section-14.5))
/// and the sabre/dav `X-Update-Range` PATCH (<https://sabre.io/dav/http-patch/>).
///
/// Dropping a handle before `finish` or `abort` must roll back or clean up the uncommitted write.
/// It must never commit implicitly or leak staging resources. `finish` remains the sole commit
/// boundary, while `abort` is the explicit abandonment and cleanup path.
pub trait DavRandomWriteHandle: Send {
    /// The length of the representation the write started from, for a range that Forge places
    /// relative to its end (`X-Update-Range: bytes=-N` and `append`).
    fn current_length(&self) -> u64;

    /// Writes one chunk at an explicit byte offset. An offset beyond the current end extends the
    /// representation, and the gap reads as zero bytes ("the space in between will be filled with
    /// NULL bytes", sabre/dav).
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

/// The range-write handle of a backend that declares no partial update: it cannot exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavNoRangeWrite {}

impl DavRandomWriteHandle for DavNoRangeWrite {
    fn current_length(&self) -> u64 {
        match *self {}
    }

    #[expect(
        unreachable_code,
        reason = "the type has no values, so no write is ever made"
    )]
    fn write_at(
        &mut self,
        _offset: u64,
        _buf: Bytes,
    ) -> impl Future<Output = Result<(), DavBackendError>> + Send + '_ {
        std::future::ready(match *self {})
    }

    #[expect(
        unreachable_code,
        reason = "the type has no values, so no write is ever made"
    )]
    fn finish(self) -> impl Future<Output = Result<(), DavWriteError>> + Send {
        std::future::ready(match self {})
    }

    #[expect(
        unreachable_code,
        reason = "the type has no values, so no write is ever made"
    )]
    fn abort(self) -> impl Future<Output = Result<(), DavBackendError>> + Send {
        std::future::ready(match self {})
    }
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

/// Resource port for metadata and MKCOL.
///
/// COPY, MOVE and DELETE go through [`crate::methods::mutation::DavMutationPort`]. Dead properties have no port: a
/// product reads them by its own resource identity, in one query for each directory page, and
/// writes them in a transaction that checks the request's credentials again. Quota is a live
/// property ([RFC 4331 §3](https://www.rfc-editor.org/rfc/rfc4331#section-3)), read with the
/// others through [`DavLivePropertyValueSnapshot::quota`](crate::methods::property::DavLivePropertyValueSnapshot::quota).
pub trait DavFileSystem: DavResolve {
    /// The metadata this backend reads for one resolved resource.
    type Metadata: DavMetaData;

    /// Reads protocol-visible metadata for one resolved resource.
    ///
    /// # Errors
    ///
    /// [`DavBackendErrorKind::NotFound`] for an unmapped target; another kind when the metadata
    /// cannot be read.
    fn metadata<'a>(
        &'a self,
        target: &'a Self::Target,
    ) -> impl Future<Output = Result<Self::Metadata, DavBackendError>> + Send + 'a;

    /// Creates the collection at `target`'s path, which was unmapped when it was resolved. Called
    /// through [`crate::methods::resource::mkcol`], which has checked the parent and its locks.
    ///
    /// In its transaction the backend resolves the path again and checks the parent's locks with
    /// `credentials`, since another request may have created the resource or locked the parent.
    ///
    /// # Errors
    ///
    /// [RFC 4918 §9.3.1](https://www.rfc-editor.org/rfc/rfc4918#section-9.3.1) gives two failures
    /// a status of their own: [`DavBackendErrorKind::AlreadyExists`] is 405 ("MKCOL can only be
    /// executed on an unmapped URL"), and [`DavBackendErrorKind::NotFound`], a missing parent, is
    /// 409. Any other failure is answered like any refused write.
    fn create_dir<'a>(
        &'a self,
        target: &'a Self::Target,
        credentials: DavMutationCredentials,
    ) -> impl Future<Output = Result<(), DavWriteError>> + Send + 'a;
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
    /// The backend stores no more locks for this scope: 507
    /// ([RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5)).
    #[error("the lock limit is reached")]
    LimitExceeded,
    /// Any other backend failure, answered by its kind; never [`DavBackendErrorKind::Forbidden`],
    /// which is [`Self::Forbidden`].
    #[error(transparent)]
    Backend(DavBackendError),
}

impl From<DavBackendError> for DavLockError {
    /// A backend's refusal is [`Self::Forbidden`]; every other failure is [`Self::Backend`].
    fn from(error: DavBackendError) -> Self {
        match error.kind {
            DavBackendErrorKind::Forbidden => Self::Forbidden,
            _ => Self::Backend(error),
        }
    }
}

/// Outcome of a successful lock acquisition.
#[derive(Debug, Clone)]
pub struct DavLockAcquireResult {
    /// Persisted lock state as created.
    pub lock: DavLock,
    /// Whether the locked resource already existed before the request.
    pub resource_existed: bool,
}

/// A new lock on the request's own resource, which only [`crate::methods::lock::lock`] builds.
///
/// A LOCK always locks the request's resource. The target read before the transaction only saves
/// work: in its transaction the backend resolves `target().path()` again, because since the
/// pre-read the resource may have appeared, gone, or moved (a concurrent MOVE leaves an id-keyed
/// resource at another path), and the lock is always recorded for the path.
/// [`DavLockAcquireResult::resource_existed`] and a lock-null resource's parent come from that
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
    /// The resolved resource the lock reads take: the request's [`DavResolve::Target`].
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
    /// its own limit on the number of locks ([`DavLockError::LimitExceeded`]).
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
    /// [`DavLockError::TokenMismatch`] if not. An expired lock never comes back.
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
