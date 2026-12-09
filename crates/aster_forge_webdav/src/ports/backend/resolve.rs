//! Resolution: a path becomes the backend's resolved resource once per request.

use std::future::Future;
use std::pin::Pin;

use super::{DavBackendError, DavBackendErrorKind};
use crate::{path::DavPath, wire::request::DavRequestHead};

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
/// [`DavFileSystem`](super::DavFileSystem) and [`DavIfStateResolver`](super::DavIfStateResolver).
pub trait DavResolve: Send + Sync {
    /// The resolved resource the backend's read ports take.
    type Target: DavTarget;

    /// Resolves `path` once for the request. Every later read of the resource takes the result.
    ///
    /// Every path in the mount resolves. A path that maps to nothing, **also one below a missing
    /// collection**, resolves to an unmapped target, whose metadata is [`FsError::NotFound`](super::FsError::NotFound) and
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
