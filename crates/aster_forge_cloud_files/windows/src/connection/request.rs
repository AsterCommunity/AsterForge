//! Observed notifications, preflight and cancellation requests, and the callback request envelope.

use std::path::PathBuf;

use aster_forge_cloud_files_core::SessionGeneration;

#[cfg(windows)]
use super::NativeCompletionAuthority;
use super::{FetchTerminalGate, validate_request_generation};
#[cfg(windows)]
use crate::WindowsFetchDataFailure;
#[cfg(windows)]
use crate::native::connection::PreflightVerdict;
use crate::{
    Result, WindowsCallbackInfoSnapshot, WindowsCallbackLease, WindowsCallbackRange,
    WindowsCancelFetchDataSnapshot, WindowsFetchDataRequest, WindowsFetchDataSnapshot,
};

/// Owned notification that CFAPI has already completed a local filesystem effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsObservedNotification {
    /// CFAPI completed a dehydration operation.
    DehydrateCompleted {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native completion flag bits, including future values.
        flags: u32,
        /// Native dehydration reason bits, including future values.
        reason: u32,
    },
    /// CFAPI completed a deletion operation.
    DeleteCompleted {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native completion flag bits, including future values.
        flags: u32,
    },
    /// CFAPI completed a rename or move operation.
    RenameCompleted {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native completion flag bits, including future values.
        flags: u32,
        /// Source path copied before the native callback returned.
        source_path: Option<PathBuf>,
    },
}

impl WindowsObservedNotification {
    /// Returns the common callback information.
    #[must_use]
    pub const fn info(&self) -> &WindowsCallbackInfoSnapshot {
        match self {
            Self::DehydrateCompleted { info, .. }
            | Self::DeleteCompleted { info, .. }
            | Self::RenameCompleted { info, .. } => info,
        }
    }
}

/// Owned CFAPI operation that blocks a local filesystem effect until the provider acknowledges it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsPreflightSnapshot {
    /// Previously transferred data must be validated before CFAPI may serve it.
    ValidateData {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native validation flag bits, including future values.
        flags: u32,
        /// Exact logical range awaiting validation.
        range: WindowsCallbackRange,
    },
    /// A placeholder is about to dehydrate.
    Dehydrate {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native dehydration flag bits, including future values.
        flags: u32,
        /// Native dehydration reason bits, including future values.
        reason: u32,
    },
    /// A placeholder is about to be deleted.
    Delete {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native delete flag bits, including future values.
        flags: u32,
    },
    /// A placeholder is about to be renamed or moved.
    Rename {
        /// Common owned callback correlation and stable identity.
        info: WindowsCallbackInfoSnapshot,
        /// Native rename flag bits, including future values.
        flags: u32,
        /// Target path copied before the native callback returned.
        target_path: Option<PathBuf>,
    },
}

impl WindowsPreflightSnapshot {
    /// Returns common callback information.
    #[must_use]
    pub const fn info(&self) -> &WindowsCallbackInfoSnapshot {
        match self {
            Self::ValidateData { info, .. }
            | Self::Dehydrate { info, .. }
            | Self::Delete { info, .. }
            | Self::Rename { info, .. } => info,
        }
    }
}

/// Accepted preflight request with exactly one native acknowledgement responsibility.
#[derive(Debug)]
pub struct WindowsPreflightRequest {
    snapshot: WindowsPreflightSnapshot,
    lease: WindowsCallbackLease,
    acknowledged: bool,
    #[cfg(windows)]
    completion_authority: NativeCompletionAuthority,
}

impl WindowsPreflightRequest {
    /// Returns the immutable preflight snapshot.
    #[must_use]
    pub const fn snapshot(&self) -> &WindowsPreflightSnapshot {
        &self.snapshot
    }

    /// Returns the accepted generation lease.
    #[must_use]
    pub const fn lease(&self) -> &WindowsCallbackLease {
        &self.lease
    }

    /// Returns whether this request has already attempted its native acknowledgement.
    #[must_use]
    pub const fn acknowledged(&self) -> bool {
        self.acknowledged
    }

    /// Acknowledges that the product has durably accepted this local platform effect.
    ///
    /// # Errors
    ///
    /// Returns an error when this request has no native completion authority or CFAPI rejects the
    /// acknowledgement.
    #[cfg(windows)]
    pub fn approve(mut self) -> Result<()> {
        self.acknowledge_inner(PreflightVerdict::Approve)
    }

    /// Denies the local platform effect with a structured CFAPI failure classification.
    ///
    /// # Errors
    ///
    /// Returns an error when this request has no native completion authority or CFAPI rejects the
    /// acknowledgement.
    #[cfg(windows)]
    pub fn deny(mut self, failure: WindowsFetchDataFailure) -> Result<()> {
        self.acknowledge_inner(PreflightVerdict::Deny(failure))
    }

    #[cfg(windows)]
    pub(crate) fn acknowledge_inner(&mut self, verdict: PreflightVerdict) -> Result<()> {
        self.completion_authority.require_native()?;
        if self.acknowledged {
            return Ok(());
        }
        self.acknowledged = true;
        crate::native::connection::complete_preflight(&self.snapshot, verdict)
    }
}

impl Drop for WindowsPreflightRequest {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if self.completion_authority == NativeCompletionAuthority::Native {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "drop has no caller to report to; CFAPI times the request out when \
                              this completion fails"
                )]
                let _ = self.acknowledge_inner(PreflightVerdict::Deny(
                    WindowsFetchDataFailure::ProviderTerminated,
                ));
            }
        }
    }
}

/// Accepted cancellation notification plus its non-cloneable active-session lease.
#[derive(Debug)]
pub struct WindowsCancelFetchDataRequest {
    snapshot: WindowsCancelFetchDataSnapshot,
    lease: WindowsCallbackLease,
}

impl WindowsCancelFetchDataRequest {
    /// Returns the immutable callback snapshot.
    #[must_use]
    pub const fn snapshot(&self) -> &WindowsCancelFetchDataSnapshot {
        &self.snapshot
    }

    /// Returns the accepted generation lease.
    #[must_use]
    pub const fn lease(&self) -> &WindowsCallbackLease {
        &self.lease
    }
}

/// One immutable callback snapshot accepted by a specific connection generation.
#[derive(Debug)]
pub enum WindowsCallbackRequest {
    /// A hydration request that requires a later terminal `CfExecute` operation.
    FetchData(WindowsFetchDataRequest),
    /// A cancellation notification for an existing hydration request or subrange.
    CancelFetchData(WindowsCancelFetchDataRequest),
    /// A blocking native filesystem operation awaiting one explicit acknowledgement.
    Preflight(WindowsPreflightRequest),
    /// A completed native filesystem effect delivered for durable observation/reconciliation.
    Observation {
        /// Owned completion snapshot.
        notification: WindowsObservedNotification,
        /// Lease fencing this observation to the accepting session generation.
        lease: WindowsCallbackLease,
    },
}

impl WindowsCallbackRequest {
    /// Returns common owned callback information.
    #[must_use]
    pub const fn info(&self) -> &WindowsCallbackInfoSnapshot {
        match self {
            Self::FetchData(request) => request.snapshot.info(),
            Self::CancelFetchData(request) => request.snapshot.info(),
            Self::Preflight(request) => request.snapshot.info(),
            Self::Observation { notification, .. } => notification.info(),
        }
    }

    /// Returns the generation that accepted this request.
    #[must_use]
    pub fn generation(&self) -> SessionGeneration {
        self.info().generation()
    }

    /// Binds a detached fetch snapshot to an exact generation lease for portable orchestration
    /// and contract tests. Detached requests never call CFAPI, including from `Drop`.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn detached_fetch_data(
        snapshot: WindowsFetchDataSnapshot,
        lease: WindowsCallbackLease,
    ) -> Result<Self> {
        validate_request_generation(snapshot.info().generation(), lease.generation())?;
        Ok(Self::FetchData(WindowsFetchDataRequest {
            snapshot,
            lease,
            terminal: FetchTerminalGate::default(),
            #[cfg(windows)]
            completion_authority: NativeCompletionAuthority::Detached,
        }))
    }

    #[cfg(windows)]
    pub(crate) fn native_fetch_data(
        snapshot: WindowsFetchDataSnapshot,
        lease: WindowsCallbackLease,
    ) -> Result<Self> {
        validate_request_generation(snapshot.info().generation(), lease.generation())?;
        Ok(Self::FetchData(WindowsFetchDataRequest {
            snapshot,
            lease,
            terminal: FetchTerminalGate::default(),
            completion_authority: NativeCompletionAuthority::Native,
        }))
    }

    /// Binds a cancellation snapshot to the exact generation lease that accepted it.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn cancel_fetch_data(
        snapshot: WindowsCancelFetchDataSnapshot,
        lease: WindowsCallbackLease,
    ) -> Result<Self> {
        validate_request_generation(snapshot.info().generation(), lease.generation())?;
        Ok(Self::CancelFetchData(WindowsCancelFetchDataRequest {
            snapshot,
            lease,
        }))
    }

    /// Binds a detached preflight snapshot to the generation that accepted it for portable
    /// orchestration and contract tests. Detached requests never acknowledge through CFAPI.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn detached_preflight(
        snapshot: WindowsPreflightSnapshot,
        lease: WindowsCallbackLease,
    ) -> Result<Self> {
        validate_request_generation(snapshot.info().generation(), lease.generation())?;
        Ok(Self::Preflight(WindowsPreflightRequest {
            snapshot,
            lease,
            acknowledged: false,
            #[cfg(windows)]
            completion_authority: NativeCompletionAuthority::Detached,
        }))
    }

    #[cfg(windows)]
    pub(crate) fn native_preflight(
        snapshot: WindowsPreflightSnapshot,
        lease: WindowsCallbackLease,
    ) -> Result<Self> {
        validate_request_generation(snapshot.info().generation(), lease.generation())?;
        Ok(Self::Preflight(WindowsPreflightRequest {
            snapshot,
            lease,
            acknowledged: false,
            completion_authority: NativeCompletionAuthority::Native,
        }))
    }

    /// Binds a completed notification to the generation that accepted it.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn observation(
        notification: WindowsObservedNotification,
        lease: WindowsCallbackLease,
    ) -> Result<Self> {
        validate_request_generation(notification.info().generation(), lease.generation())?;
        Ok(Self::Observation {
            notification,
            lease,
        })
    }
}
