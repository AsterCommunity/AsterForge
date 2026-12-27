//! Product adapter ports consumed by the `WebDAV` protocol layer.

use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::time::SystemTime;

use aster_forge_utils::http_range::HttpByteRange;
use bytes::Bytes;
use futures::Stream;

use crate::{path::DavPath, ports::credential::DavMutationCredentials};

mod lock;
mod resolve;
pub use lock::{
    DavLock, DavLockAcquireRequest, DavLockAcquireResult, DavLockError, DavLockRemoval,
    DavLockRenewal, DavLockScope, DavLockSystem,
};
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
            DavBackendErrorKind::Forbidden
            | DavBackendErrorKind::Conflict
            | DavBackendErrorKind::AlreadyExists
            | DavBackendErrorKind::QuotaExceeded
            | DavBackendErrorKind::StorageLimit
            | DavBackendErrorKind::PayloadTooLarge
            | DavBackendErrorKind::InvalidInput
            | DavBackendErrorKind::Unsupported
            | DavBackendErrorKind::Internal => Self::Backend(error),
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
    /// The change would exceed the principal's storage quota: 507 with the
    /// `DAV:quota-not-exceeded` precondition
    /// ([RFC 4331 §6](https://www.rfc-editor.org/rfc/rfc4331#section-6)). There is no kind for
    /// physical storage that is full: no backend reports it to `WebDAV` yet.
    QuotaExceeded,
    /// A server-side storage or resource limit that is neither the principal's quota nor a full
    /// disk, such as a walk limit or a memory budget: a plain 507
    /// ([RFC 4918 §11.5](https://www.rfc-editor.org/rfc/rfc4918#section-11.5), "unable to store
    /// the representation needed to successfully complete the request") with no RFC 4331
    /// precondition, since neither `DAV:quota-not-exceeded` nor `DAV:sufficient-disk-space` holds.
    StorageLimit,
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
    #[error("the lock token was not submitted")]
    TokenNotSubmitted {
        /// Root of the lock.
        lock_root: DavPath,
        /// The resource whose check the lock refused: the target or the parent passed to
        /// [`blocking_lock`](crate::ports::credential::DavMutationCredentials::blocking_lock), as
        /// its path. `None` when the backend error carries no path; only a COPY or MOVE step reads
        /// it, for the side it reports the refusal under (without it, the destination side).
        checked: Option<DavPath>,
    },
    /// The request submitted the token, but its principal may not use the lock: another principal
    /// created it, or no `WebDAV` principal did (§6.4). The 423 does not ask for the token again.
    #[error("the lock cannot be used by this principal")]
    NotUsable {
        /// Root of the lock.
        lock_root: DavPath,
        /// The resource whose check the lock refused, as for [`Self::TokenNotSubmitted`].
        checked: Option<DavPath>,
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

    /// Returns the resource whose check the lock refused, when the refusal carries it.
    ///
    /// A backend error from a product store often has no path; it sets `checked: None` rather than
    /// fabricating one. Forge reports a refusal without a checked path under a MOVE's or COPY's
    /// destination side; a DELETE has only one side.
    #[must_use]
    pub const fn checked(&self) -> Option<&DavPath> {
        match self {
            Self::TokenNotSubmitted { checked, .. } | Self::NotUsable { checked, .. } => {
                checked.as_ref()
            }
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
    /// Current entity tag of the resource, strong or weak, compared against `If` list members
    /// with the weak comparison function (RFC 9110 §8.8.3.2; RFC 4918 §10.4.4 lets the server
    /// choose weak or strong comparison).
    pub etag: Option<DavEntityTag>,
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
/// one. A handle keeps the [`DavWriteSystem::Version`] it needs for that. The preconditions are
/// `If-Match`, `If-None-Match`, `If-Unmodified-Since` and the entity tags of the `If` header's
/// untagged lists ([RFC 4918 §10.4](https://www.rfc-editor.org/rfc/rfc4918#section-10.4)).
pub enum DavWriteMode<'a, V> {
    /// The request has no precondition: create the target, or replace whatever is there.
    ///
    /// The backend resolves `target`'s path by name inside the committing transaction and decides
    /// there which of the two it is: an existing representation is replaced (checking its lock
    /// with `options.credentials`), an unmapped one is created (checking the parent's lock). The
    /// target's existence read before the upload binds nothing. A target that turns out to be a
    /// collection is a 405 the protocol layer has already refused.
    CreateOrReplace,
    /// The URL must still be unmapped: `If-None-Match: *`, or preconditions that were evaluated
    /// against an unmapped target.
    CreateOnly,
    /// `If-Match: *` alone: replace whatever representation is current, and fail if there is none.
    ReplaceOnly,
    /// The preconditions were evaluated against the version [`DavWriteSystem::version`] returned
    /// for the metadata [`DavFileSystem::metadata`] read for the target: replace it only if it is
    /// still the current one. The backend compares by its own identity of the version (an entity
    /// tag, a row version), never by the time.
    ReplaceUnchanged(&'a V),
}

impl<V> Clone for DavWriteMode<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<V> Copy for DavWriteMode<'_, V> {}

/// Shows the mode, not the backend's version, which need not be `Debug`.
impl<V> std::fmt::Debug for DavWriteMode<'_, V> {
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
    /// Planned final length of a complete write, when the protocol layer can determine it up
    /// front. For a range write it is only the complete length the client declared
    /// (`Content-Range: bytes S-E/L`), a hint the backend may check but never truncates to.
    pub expected_length: Option<u64>,
    /// Credentials the backend checks again in the transaction that commits.
    pub credentials: DavMutationCredentials,
}

/// An entity tag: the opaque value **without its quotes or weakness indicator**
/// ([RFC 9110 §8.8.3](https://www.rfc-editor.org/rfc/rfc9110#section-8.8.3):
/// `entity-tag = [ weak ] opaque-tag`, `opaque-tag = DQUOTE *etagc DQUOTE`,
/// `weak = %s"W/"`).
///
/// The one shape a backend gives: [`Self::new`] makes a strong tag and [`Self::weak`] a weak
/// one. Both refuse a quoted or already prefixed (`W/"…"`) tag, since the quotes and the `W/`
/// contain characters outside `etagc`, and refuse `obs-text`: RFC 9110 §5.5 asks new fields to
/// use visible US-ASCII, and a header value cannot carry it portably. Forge adds the quotes —
/// and the `W/` for a weak tag — when it renders the tag ([`Self::quoted`]).
///
/// RFC 9110 §8.8.1 and §8.8.3: a strong validator changes whenever the representation data
/// changes observably in a GET; a weak validator might not change for every change to the
/// representation data (a collection's timestamp with one-second resolution, for example). An
/// origin server whose entity tag does not satisfy all the characteristics of a strong validator
/// **MUST** mark it weak. A weak tag is sent as `W/"value"` and compares weakly: usable in
/// `If-None-Match` and the `If` header, never satisfying `If-Match` or `If-Range` (RFC 9110
/// §8.8.3.2, §13.1.1, §13.1.5).
///
/// ```
/// use aster_forge_webdav::ports::backend::DavEntityTag;
/// let strong = DavEntityTag::new("v7").unwrap();
/// assert_eq!(strong.as_str(), "v7");
/// assert_eq!(strong.quoted(), "\"v7\"");
/// assert!(!strong.is_weak());
/// let weak = DavEntityTag::weak("v7").unwrap();
/// assert_eq!(weak.quoted(), "W/\"v7\"");
/// assert!(weak.is_weak());
/// assert!(DavEntityTag::new("\"v7\"").is_err());
/// assert!(DavEntityTag::new("W/\"v7\"").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DavEntityTag {
    opaque: String,
    weak: bool,
}

/// A value that is not a bare entity-tag value: it holds a character outside `etagc`
/// (`%x21 / %x23-7E`), such as the quotes or `W/` of a rendered tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("an entity tag is the opaque value without quotes or W/, of visible ASCII other than '\"'")]
pub struct DavEntityTagError;

impl DavEntityTag {
    /// Checks `opaque` against `etagc` and keeps it as a strong tag.
    ///
    /// # Errors
    ///
    /// [`DavEntityTagError`] when a character is not `%x21 / %x23-7E`.
    pub fn new(opaque: impl Into<String>) -> Result<Self, DavEntityTagError> {
        Ok(Self {
            opaque: checked_opaque(opaque.into())?,
            weak: false,
        })
    }

    /// Checks `opaque` against `etagc` and keeps it as a weak tag (`W/"opaque"` when rendered):
    /// the tag may stay the same when the representation data changes, for example a timestamp
    /// with one-second resolution (RFC 9110 §8.8.1, §8.8.3).
    ///
    /// # Errors
    ///
    /// [`DavEntityTagError`] when a character is not `%x21 / %x23-7E`.
    pub fn weak(opaque: impl Into<String>) -> Result<Self, DavEntityTagError> {
        Ok(Self {
            opaque: checked_opaque(opaque.into())?,
            weak: true,
        })
    }

    /// The opaque value, without quotes or the weakness indicator.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.opaque
    }

    /// Whether this is a weak entity tag (`W/"…"`).
    #[must_use]
    pub const fn is_weak(&self) -> bool {
        self.weak
    }

    /// The tag as it is sent: `"value"` for a strong tag, `W/"value"` for a weak one.
    #[must_use]
    pub fn quoted(&self) -> String {
        if self.weak {
            format!("W/\"{}\"", self.opaque)
        } else {
            format!("\"{}\"", self.opaque)
        }
    }
}

/// Keeps `opaque` when every byte is `etagc` (`%x21 / %x23-7E`).
fn checked_opaque(opaque: String) -> Result<String, DavEntityTagError> {
    if opaque
        .bytes()
        .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte))
    {
        Ok(opaque)
    } else {
        Err(DavEntityTagError)
    }
}

/// Metadata of one resource: the one model the ports return and the property composer reads.
///
/// Every value is read from metadata the backend already fetched, so no accessor fails.
pub trait DavMetaData: Send + Sync {
    /// Representation size in bytes: `Content-Length` and `DAV:getcontentlength`
    /// ([RFC 4918 §15.4](https://www.rfc-editor.org/rfc/rfc4918#section-15.4)), defined for a
    /// non-collection only. Collections report zero.
    fn content_length(&self) -> u64;
    /// Last modification time: the `Last-Modified` header
    /// ([RFC 9110 §8.8.2](https://www.rfc-editor.org/rfc/rfc9110#section-8.8.2)) and
    /// `DAV:getlastmodified` ([RFC 4918 §15.7](https://www.rfc-editor.org/rfc/rfc4918#section-15.7)).
    /// `None` defines neither.
    fn modified(&self) -> Option<SystemTime>;
    /// Reports whether the resource is a `WebDAV` collection.
    fn is_dir(&self) -> bool;
    /// The entity tag of the representation ([`DavEntityTag`]), strong or weak. Forge renders it
    /// once, the same way, for the `ETag` header, `DAV:getetag`
    /// ([RFC 4918 §15.6](https://www.rfc-editor.org/rfc/rfc4918#section-15.6): "MUST" be the
    /// same) and the comparisons of `If-Match` (strong, RFC 9110 §13.1.1), `If-None-Match` (weak,
    /// §13.1.2), `If` (RFC 4918 §10.4.4) and `If-Range` (strong, §13.1.5).
    ///
    /// A validator that does not satisfy the strong-validator rules (RFC 9110 §8.8.1), such as a
    /// collection whose timestamp has one-second resolution and can stay the same when the
    /// representation data changes, must be returned with [`DavEntityTag::weak`]: RFC 9110
    /// §8.8.3 requires an entity tag that might not change for every change to the representation
    /// data to be marked weak. `None` means the resource has no entity tag at all; Forge then
    /// sends no `ETag` and no `DAV:getetag`.
    fn etag(&self) -> Option<DavEntityTag>;
    /// Media type of the representation (`DAV:getcontenttype`, RFC 4918 §15.5).
    fn content_type(&self) -> Option<&str> {
        None
    }
    /// Language of the representation (`DAV:getcontentlanguage`, RFC 4918 §15.3).
    fn content_language(&self) -> Option<&str> {
        None
    }
    /// Creation time (`DAV:creationdate`, RFC 4918 §15.1).
    fn created(&self) -> Option<SystemTime> {
        None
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
    /// Collection whose children are enumerated, as the enumerator resolved it
    /// ([`DavResolve::resolve`], the one resolution port): paging resolves no path.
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
pub trait DavDirectoryEnumerator: DavResolve {
    /// Opaque, product-owned continuation cursor type.
    type Cursor: Eq + Hash + Send + Sync;
    /// Entry type yielded by pages of this enumerator.
    type Entry: DavDirectoryEntry;

    /// Returns one page satisfying the bounds and ordering contract on
    /// [`DavDirectoryPageRequest`] and [`DavDirectoryPage`].
    fn read_directory_page<'a>(
        &'a self,
        request: DavDirectoryPageRequest<'a, Self::Target, Self::Cursor>,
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

    /// The backend's version identity of a representation, which
    /// [`DavWriteMode::ReplaceUnchanged`] binds a write to and the committing transaction
    /// compares. The backend chooses what an identity is (an entity tag, a row version, a small
    /// snapshot); [`DavMetaData`] does not have to carry or expose a product row for it.
    ///
    /// `Sync` because [`DavWriteMode`] borrows the version across the write's awaits.
    type Version: Sync;

    /// Returns the version identity of the representation `metadata` describes, for
    /// [`DavWriteMode::ReplaceUnchanged`]. `None` when this metadata cannot name a version: a
    /// precondition-bound write then fails with 412 rather than going unbound.
    fn version<'a>(&'a self, metadata: &'a Self::Metadata) -> Option<&'a Self::Version>;

    /// Opens a sequential write that replaces the whole representation of `target`, as `mode`
    /// allows.
    ///
    /// `target` is the request's resource as it was resolved. In its transaction the backend
    /// resolves `target`'s path again, checks the parent's or the resource's locks with
    /// `options.credentials`, and checks that `mode` still holds. For
    /// [`DavWriteMode::CreateOrReplace`] that means resolving the name by path in the transaction
    /// and deciding create-or-replace there.
    ///
    /// # Errors
    ///
    /// [`DavWriteError::PreconditionFailed`] when `mode` no longer holds; [`DavWriteError::Locked`]
    /// for a lock; a backend error otherwise.
    fn open_write<'a>(
        &'a self,
        target: &'a Self::Target,
        mode: DavWriteMode<'a, Self::Version>,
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
    /// Forge calls this only for a partial update the product declared, and capability planning
    /// refuses that declaration when `RangeHandle` is [`DavNoRangeWrite`]. A backend without
    /// partial updates keeps the default with `type RangeHandle = DavNoRangeWrite;`; one with a
    /// real handle implements this.
    ///
    /// # Errors
    ///
    /// [`DavBackendErrorKind::NotFound`] when the representation is gone, and the errors of
    /// [`Self::open_write`].
    fn open_range_write<'a>(
        &'a self,
        _target: &'a Self::Target,
        _mode: DavWriteMode<'a, Self::Version>,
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
    /// Whether this is a real range write. Only [`DavNoRangeWrite`] says no, and capability
    /// planning refuses a partial update whose backend names it
    /// ([`DavCapabilityProfile::RANGE_WRITES`](crate::discovery::capability::DavCapabilityProfile::RANGE_WRITES)).
    const IMPLEMENTED: bool = true;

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
    const IMPLEMENTED: bool = false;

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
    /// The stored value: the text of a [`DavXmlFragment`](crate::wire::xml::DavXmlFragment), or any other text. `None` for a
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
