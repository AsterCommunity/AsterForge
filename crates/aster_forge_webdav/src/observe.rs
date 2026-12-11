//! Observation helpers: the values a product builds to report one finished `WebDAV` operation
//! to its own tracing, metrics or audit.
//!
//! Forge emits no events: the product dispatches each request, so it records the operation, the
//! status and the observations it sees, and publishes them to a sink of its own. This is not a
//! port, since Forge calls nothing here.

use std::time::Duration;

use crate::{path::DavPath, ports::backend::DavBackendErrorKind, wire::request::DavRequestHead};

/// Protocol operations exposed to event observers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavOperation {
    /// `OPTIONS`.
    Options,
    /// `PROPFIND`.
    Propfind,
    /// `PROPPATCH`.
    Proppatch,
    /// `GET`.
    Get,
    /// `HEAD`.
    Head,
    /// `POST`.
    Post,
    /// `PUT`.
    Put,
    /// `PATCH`.
    Patch,
    /// `MKCOL`.
    Mkcol,
    /// `DELETE`.
    Delete,
    /// `COPY`.
    Copy,
    /// `MOVE`.
    Move,
    /// `LOCK`.
    Lock,
    /// `UNLOCK`.
    Unlock,
    /// `ACL`.
    Acl,
    /// `REPORT`.
    Report,
    /// `VERSION-CONTROL`.
    VersionControl,
    /// `CHECKOUT`.
    Checkout,
    /// `CHECKIN`.
    Checkin,
    /// `UNCHECKOUT`.
    Uncheckout,
    /// `MKWORKSPACE`.
    Mkworkspace,
    /// `UPDATE`.
    Update,
    /// `LABEL`.
    Label,
    /// `MERGE`.
    Merge,
    /// `BASELINE-CONTROL`.
    BaselineControl,
    /// `MKACTIVITY`.
    Mkactivity,
    /// `SEARCH`.
    Search,
    /// `ORDERPATCH`.
    Orderpatch,
    /// `MKREDIRECTREF`.
    Mkredirectref,
    /// `UPDATEREDIRECTREF`.
    Updateredirectref,
    /// `BIND`.
    Bind,
    /// `UNBIND`.
    Unbind,
    /// `REBIND`.
    Rebind,
}

/// Protocol result exposed to observers without credentials, bodies, or lock tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavEventOutcome {
    /// Operation completed with an informational, success, or redirection status.
    Succeeded {
        /// HTTP/WebDAV response status without leaking a transport crate version.
        status: u16,
    },
    /// Operation completed with a client or server error status.
    Failed {
        /// HTTP/WebDAV response status without leaking a transport crate version.
        status: u16,
        /// Stable backend classification behind the failure, when one was recorded.
        backend_error: Option<DavBackendErrorKind>,
    },
}

/// Product-neutral class for a protocol-side failure observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavProtocolFailureClass {
    /// Request line, headers, or body failed protocol grammar.
    Request,
    /// A typed precondition such as `If`, `ETag`, or lock state rejected the mutation.
    Precondition,
    /// Capability snapshot did not advertise the method or feature.
    Capability,
    /// Product backend classification surfaced as the failure.
    Backend,
    /// Canonical response composition failed after planning succeeded.
    Response,
    /// Transport-level failure such as a client disconnect or deadline.
    Transport,
}

/// Outcome of a response stream after the operation has been planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavStreamOutcome {
    /// Response stream drained to completion.
    Completed,
    /// Stream was cancelled before or while draining.
    Cancelled {
        /// Whether response bytes had already started reaching the client.
        response_start: DavResponseStart,
    },
    /// Stream terminated with an error before or while draining.
    Failed {
        /// Whether response bytes had already started reaching the client.
        response_start: DavResponseStart,
    },
}

/// Whether any response bytes had reached the transport when a response stream stopped: a
/// response not started can still become an error status, a started one can only be cut off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DavResponseStart {
    /// No body chunk was handed to the transport.
    #[default]
    NotStarted,
    /// At least one body chunk was handed to the transport.
    Started,
}

/// Low-frequency scalar observations attached to a completed operation.
///
/// `None` means that a product did not collect that fact; zero is a collected zero. The type
/// intentionally contains no request body, credential, lock token, object key, or label string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DavOperationObservations {
    /// Request payload bytes accepted, excluding protocol framing.
    pub bytes_received: Option<u64>,
    /// Response payload bytes produced, excluding protocol framing.
    pub bytes_sent: Option<u64>,
    /// Number of byte ranges the request asked for.
    pub requested_ranges: Option<u64>,
    /// Number of byte ranges the response actually served.
    pub served_ranges: Option<u64>,
    /// Number of distinct backend resources the operation touched.
    pub resources: Option<u64>,
    /// Number of representation streams the adapter opened.
    pub backend_open_count: Option<u64>,
    /// Number of backend port calls issued by the protocol layer.
    pub backend_call_count: Option<u64>,
    /// Protocol-side failure class, when the operation failed before completion.
    pub protocol_failure: Option<DavProtocolFailureClass>,
    /// Outcome of the response stream, when the operation produced one.
    pub stream: Option<DavStreamOutcome>,
}

impl DavEventOutcome {
    /// Classifies a completed response. Informational, success, and redirection statuses are
    /// successful protocol outcomes; client and server errors are failures.
    #[must_use]
    pub const fn from_status(status: u16, backend_error: Option<DavBackendErrorKind>) -> Self {
        if status < 400 {
            Self::Succeeded { status }
        } else {
            Self::Failed {
                status,
                backend_error,
            }
        }
    }

    /// Returns the completed HTTP/WebDAV status.
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::Succeeded { status } | Self::Failed { status, .. } => status,
        }
    }
}

/// One completed `WebDAV` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavEvent {
    /// Correlation identifier propagated from the transport, when one was supplied.
    pub request_id: Option<String>,
    /// Protocol operation that completed.
    pub operation: DavOperation,
    /// Target path of the operation.
    pub source: DavPath,
    /// Destination path for two-resource operations such as `COPY` and `MOVE`.
    pub destination: Option<DavPath>,
    /// Terminal protocol result of the operation.
    pub outcome: DavEventOutcome,
    /// Wall time from request entry to completed response composition.
    pub elapsed: Duration,
    /// Optional low-frequency scalars collected while the operation ran.
    pub observations: DavOperationObservations,
}

impl DavEvent {
    /// Builds the transport-neutral event for one completed request.
    ///
    /// Only protocol routing data is copied from the request head. Conditional headers,
    /// credentials, request bodies, and lock tokens are deliberately excluded.
    #[must_use]
    pub fn completed(
        request_head: &DavRequestHead,
        status: u16,
        elapsed: Duration,
        backend_error: Option<DavBackendErrorKind>,
    ) -> Self {
        Self::completed_with_observations(
            request_head,
            status,
            elapsed,
            backend_error,
            DavOperationObservations::default(),
        )
    }

    /// Builds a completed event with optional low-frequency observations.
    #[must_use]
    pub fn completed_with_observations(
        request_head: &DavRequestHead,
        status: u16,
        elapsed: Duration,
        backend_error: Option<DavBackendErrorKind>,
        observations: DavOperationObservations,
    ) -> Self {
        Self {
            request_id: None,
            operation: request_head.method.operation(),
            source: request_head.target().clone(),
            destination: request_head
                .destination
                .as_ref()
                .map(|destination| destination.path.clone()),
            outcome: DavEventOutcome::from_status(status, backend_error),
            elapsed,
            observations,
        }
    }
}
