//! Accepted fetch-data requests, their single terminal gate, and portable transfer outcomes.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use aster_forge_cloud_files_core::HydrationCoordinator;
use aster_forge_cloud_files_core::{
    Alignment, CloudBackendErrorKind, ContentReadRange, ContentReadResponse, ContentRevision,
    HydrationError, HydrationRequest, SessionGeneration,
};
use bytes::Bytes;

#[cfg(windows)]
use super::NativeCompletionAuthority;
use super::{hydration_byte_range, invalid_transfer};
#[cfg(windows)]
use crate::WindowsCloudFilesError;
use crate::{
    CFAPI_TRANSFER_ALIGNMENT_BYTES, Result, WindowsCallbackInfoSnapshot, WindowsCallbackLease,
    WindowsConnectionKey, WindowsFetchDataSnapshot, WindowsFetchDataWaiterRegistry,
    WindowsFileIdentity, WindowsRequestKey, WindowsTransferKey,
};

/// Accepted hydration request plus its non-cloneable active-session lease.
#[derive(Debug)]
pub struct WindowsFetchDataRequest {
    pub(super) snapshot: WindowsFetchDataSnapshot,
    pub(super) lease: WindowsCallbackLease,
    pub(super) terminal: FetchTerminalGate,
    #[cfg(windows)]
    pub(super) completion_authority: NativeCompletionAuthority,
}

/// Product-neutral metadata replacement for one CFAPI `RESTART_HYDRATION` operation.
///
/// The optional identity must still decode to the same stable `CloudItemKey` as the callback.
/// Revision resolution remains in the product backend adapter; this value only carries the native
/// placeholder state that CFAPI may update while restarting pending I/O.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsRestartHydration {
    metadata: Option<crate::WindowsPlaceholderMetadata>,
    identity: Option<WindowsFileIdentity>,
    mark_in_sync: bool,
}

impl WindowsRestartHydration {
    /// Starts with no metadata or identity replacement.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            metadata: None,
            identity: None,
            mark_in_sync: false,
        }
    }

    /// Replaces the native filesystem metadata, including the logical file size.
    #[must_use]
    pub const fn with_metadata(mut self, metadata: crate::WindowsPlaceholderMetadata) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Replaces the persisted native identity after same-item validation.
    #[must_use]
    pub fn with_identity(mut self, identity: WindowsFileIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Marks the restarted placeholder in-sync after successful native completion.
    #[must_use]
    pub const fn mark_in_sync(mut self) -> Self {
        self.mark_in_sync = true;
        self
    }

    /// Returns the optional replacement metadata.
    #[must_use]
    pub const fn metadata(&self) -> Option<crate::WindowsPlaceholderMetadata> {
        self.metadata
    }

    /// Returns the optional replacement identity.
    #[must_use]
    pub const fn identity(&self) -> Option<&WindowsFileIdentity> {
        self.identity.as_ref()
    }

    /// Returns whether the native restart should set CFAPI in-sync state.
    #[must_use]
    pub const fn should_mark_in_sync(&self) -> bool {
        self.mark_in_sync
    }

    #[cfg(windows)]
    fn validate_for(&self, info: &WindowsCallbackInfoSnapshot) -> Result<()> {
        if let Some(identity) = &self.identity
            && identity.decode()? != info.file_identity().decode()?
        {
            return Err(WindowsCloudFilesError::IdentityItemMismatch);
        }
        Ok(())
    }
}

/// Cloneable correlation handle for reporting progress while the request itself is awaiting
/// hydration. It owns no terminal completion authority.
#[derive(Debug, Clone)]
pub struct WindowsFetchDataProgressReporter {
    correlation: WindowsFetchDataCorrelation,
    #[cfg(windows)]
    completion_authority: NativeCompletionAuthority,
}

impl WindowsFetchDataProgressReporter {
    /// Returns the owned callback correlation used for progress reporting.
    #[must_use]
    pub const fn correlation(&self) -> WindowsFetchDataCorrelation {
        self.correlation
    }

    /// Reports one monotonic progress sample and refreshes the matching local watchdog.
    ///
    /// # Errors
    ///
    /// Returns an error when this reporter has no native completion authority, the progress sample
    /// is invalid, or CFAPI rejects the native progress report.
    #[cfg(windows)]
    pub fn report(
        &self,
        registry: &WindowsFetchDataWaiterRegistry,
        progress: crate::WindowsFetchDataProgress,
        now: std::time::Instant,
    ) -> Result<usize> {
        self.completion_authority.require_native()?;
        let updated = registry.report_progress_correlation(self.correlation, progress, now)?;
        if updated != 0 {
            crate::native::connection::report_fetch_progress(self.correlation, progress)?;
        }
        Ok(updated)
    }
}

/// Compact scalar correlation needed by waiter lookup and `CfReportProviderProgress`.
///
/// Unlike [`WindowsCallbackInfoSnapshot`], this value owns no paths, identities, or process text,
/// so cloning a progress reporter does not duplicate callback payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsFetchDataCorrelation {
    generation: SessionGeneration,
    connection_key: WindowsConnectionKey,
    transfer_key: WindowsTransferKey,
    request_key: WindowsRequestKey,
    file_id: i64,
}

impl WindowsFetchDataCorrelation {
    pub(crate) fn from_info(info: &WindowsCallbackInfoSnapshot) -> Self {
        Self {
            generation: info.generation(),
            connection_key: info.connection_key(),
            transfer_key: info.transfer_key(),
            request_key: info.request_key(),
            file_id: info.file_id(),
        }
    }

    /// Returns the accepting session generation.
    #[must_use]
    pub const fn generation(self) -> SessionGeneration {
        self.generation
    }

    /// Returns the native connection key.
    #[must_use]
    pub const fn connection_key(self) -> WindowsConnectionKey {
        self.connection_key
    }

    /// Returns the native transfer key.
    #[must_use]
    pub const fn transfer_key(self) -> WindowsTransferKey {
        self.transfer_key
    }

    /// Returns the native request key.
    #[must_use]
    pub const fn request_key(self) -> WindowsRequestKey {
        self.request_key
    }

    /// Returns the native placeholder file identifier.
    #[must_use]
    pub const fn file_id(self) -> i64 {
        self.file_id
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FetchTerminalGate {
    state: Arc<AtomicU8>,
}

impl Default for FetchTerminalGate {
    fn default() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(FetchTerminalState::Pending as u8)),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum FetchTerminalState {
    #[default]
    Pending,
    NativeAttempted,
    PlatformCancelled,
    WatchdogTimedOut,
}

impl FetchTerminalGate {
    fn state(&self) -> FetchTerminalState {
        match self.state.load(Ordering::Acquire) {
            value if value == FetchTerminalState::NativeAttempted as u8 => {
                FetchTerminalState::NativeAttempted
            }
            value if value == FetchTerminalState::PlatformCancelled as u8 => {
                FetchTerminalState::PlatformCancelled
            }
            value if value == FetchTerminalState::WatchdogTimedOut as u8 => {
                FetchTerminalState::WatchdogTimedOut
            }
            _ => FetchTerminalState::Pending,
        }
    }

    fn attempted(&self) -> bool {
        self.state() == FetchTerminalState::NativeAttempted
    }

    pub(crate) fn platform_cancelled(&self) -> bool {
        self.state() == FetchTerminalState::PlatformCancelled
    }

    pub(crate) fn watchdog_timed_out(&self) -> bool {
        self.state() == FetchTerminalState::WatchdogTimedOut
    }

    #[cfg(any(windows, test))]
    pub(crate) fn begin_native(&self) -> bool {
        self.transition(
            FetchTerminalState::Pending,
            FetchTerminalState::NativeAttempted,
        ) || self.transition(
            FetchTerminalState::WatchdogTimedOut,
            FetchTerminalState::NativeAttempted,
        )
    }

    pub(crate) fn cancel_by_platform(&self) -> bool {
        self.transition(
            FetchTerminalState::Pending,
            FetchTerminalState::PlatformCancelled,
        ) || self.transition(
            FetchTerminalState::WatchdogTimedOut,
            FetchTerminalState::PlatformCancelled,
        )
    }

    pub(crate) fn cancel_by_watchdog(&self) -> bool {
        self.transition(
            FetchTerminalState::Pending,
            FetchTerminalState::WatchdogTimedOut,
        )
    }

    fn transition(&self, from: FetchTerminalState, to: FetchTerminalState) -> bool {
        self.state
            .compare_exchange(from as u8, to as u8, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

impl WindowsFetchDataRequest {
    /// Returns the immutable callback snapshot.
    #[must_use]
    pub const fn snapshot(&self) -> &WindowsFetchDataSnapshot {
        &self.snapshot
    }

    /// Returns the accepted generation lease.
    #[must_use]
    pub const fn lease(&self) -> &WindowsCallbackLease {
        &self.lease
    }

    /// Returns whether this request already made its one terminal native completion attempt.
    #[must_use]
    pub fn terminal_attempted(&self) -> bool {
        self.terminal.attempted()
    }

    /// Creates an owned progress reporter that can be moved to another worker while this request
    /// awaits hydration.
    #[must_use]
    pub fn progress_reporter(&self) -> WindowsFetchDataProgressReporter {
        WindowsFetchDataProgressReporter {
            correlation: WindowsFetchDataCorrelation::from_info(self.snapshot.info()),
            #[cfg(windows)]
            completion_authority: self.completion_authority,
        }
    }

    /// Restarts pending CFAPI hydration after the backend has established that the original
    /// placeholder bytes or revision are no longer valid. This consumes the terminal native
    /// attempt for the old callback; CFAPI will issue a subsequent callback for the restart.
    ///
    /// # Errors
    ///
    /// Returns an error when this request has no native completion authority, the replacement
    /// identity does not match the callback item, or CFAPI rejects the restart operation.
    #[cfg(windows)]
    pub fn restart_hydration(self, replacement: &WindowsRestartHydration) -> Result<()> {
        self.completion_authority.require_native()?;
        replacement.validate_for(self.snapshot.info())?;
        if !self.terminal.begin_native() {
            return Ok(());
        }
        crate::native::connection::restart_fetch_hydration(&self.snapshot, replacement)
    }

    /// Builds the exact revision-bound core hydration request for this callback.
    ///
    /// The caller resolves `revision` from product-owned metadata using the stable item identity
    /// in the snapshot. Windows callback paths and filenames are never used as revision sources.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn hydration_request(
        &self,
        revision: ContentRevision,
        alignment: Alignment,
    ) -> Result<HydrationRequest> {
        let info = self.snapshot.info();
        let key = info.file_identity().decode()?;
        let range = hydration_byte_range(self.snapshot.required_range(), info.file_size())?;
        let platform_alignment = Alignment::new(CFAPI_TRANSFER_ALIGNMENT_BYTES)
            .ok_or_else(|| invalid_transfer("CFAPI transfer alignment must be non-zero"))?;
        let alignment = platform_alignment.intersection(alignment)?;
        Ok(HydrationRequest::range(
            key,
            revision,
            info.file_size(),
            range,
            alignment,
            info.generation(),
        ))
    }

    /// Waits for product-neutral hydration work and returns an owned, callback-bound transfer.
    ///
    /// This method performs no native call and does not consume terminal completion ownership.
    /// Platform workers may use it for explicit orchestration; ordinary Windows workers should
    /// prefer `WindowsFetchDataRequest::hydrate` so every error is terminally reported to CFAPI.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn prepare_transfer(
        &self,
        coordinator: &HydrationCoordinator,
        revision: ContentRevision,
        alignment: Alignment,
    ) -> Result<WindowsFetchDataTransfer> {
        let hydration = self.hydration_request(revision.clone(), alignment)?;
        let waiter = coordinator.request(hydration)?;
        let response = waiter.wait().await?;
        WindowsFetchDataTransfer::from_response(&self.snapshot, &revision, response)
    }

    /// Registers this callback's core waiter for native cancellation while hydration is pending.
    ///
    /// A platform cancellation that covers the complete waiter range returns `Cancelled` without
    /// manufacturing a core/backend failure. Partial cancellation retains the waiter because bytes
    /// outside that subrange remain required by CFAPI.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub async fn prepare_registered_transfer(
        &mut self,
        coordinator: &HydrationCoordinator,
        revision: ContentRevision,
        alignment: Alignment,
        registry: &WindowsFetchDataWaiterRegistry,
    ) -> Result<WindowsFetchDataPreparation> {
        if self.terminal.platform_cancelled() {
            return Ok(WindowsFetchDataPreparation::Cancelled);
        }
        if self.terminal.watchdog_timed_out() {
            return Ok(WindowsFetchDataPreparation::TimedOut);
        }
        let hydration = self.hydration_request(revision.clone(), alignment)?;
        let range = match hydration.read().read_range() {
            ContentReadRange::Range(range) => range,
            ContentReadRange::Whole => {
                return Err(invalid_transfer(
                    "CFAPI fetch hydration must use one logical range",
                ));
            }
        };
        let waiter = coordinator.request(hydration)?;
        let registration = registry.register(
            &self.snapshot,
            range,
            waiter.cancellation_handle(),
            self.terminal.clone(),
        )?;
        let response = waiter.wait().await;
        let platform_cancelled = registration.platform_cancelled();
        let watchdog_timed_out = registration.watchdog_timed_out();
        drop(registration);
        if platform_cancelled {
            return Ok(WindowsFetchDataPreparation::Cancelled);
        }
        if watchdog_timed_out {
            return Ok(WindowsFetchDataPreparation::TimedOut);
        }
        match response {
            Ok(response) => {
                WindowsFetchDataTransfer::from_response(&self.snapshot, &revision, response)
                    .map(WindowsFetchDataPreparation::Transfer)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Resolves this request through the product-neutral hydration coordinator and transfers the
    /// exact logical bytes to CFAPI.
    ///
    /// Backend lookup, authentication, retries, and revision selection remain in the backend and
    /// product adapter. This method owns the terminal success/failure mapping once work starts.
    ///
    /// # Errors
    ///
    /// Returns an error when hydration preparation fails or CFAPI rejects the terminal transfer or
    /// failure completion.
    #[cfg(windows)]
    pub async fn hydrate(
        mut self,
        coordinator: &HydrationCoordinator,
        revision: ContentRevision,
        alignment: Alignment,
        registry: &WindowsFetchDataWaiterRegistry,
    ) -> Result<()> {
        match self
            .prepare_registered_transfer(coordinator, revision, alignment, registry)
            .await
        {
            Ok(WindowsFetchDataPreparation::Transfer(transfer)) => {
                self.complete_transfer_inner(&transfer)
            }
            Ok(WindowsFetchDataPreparation::Cancelled) => Ok(()),
            Ok(WindowsFetchDataPreparation::TimedOut) => {
                self.finish_request_error(WindowsCloudFilesError::FetchDataWatchdogTimeout)
            }
            Err(error) => self.finish_request_error(error),
        }
    }

    /// Completes this request with one already resolved core content response.
    ///
    /// # Errors
    ///
    /// Returns an error when the response does not match this callback or CFAPI rejects the
    /// terminal transfer or failure completion.
    #[cfg(windows)]
    pub fn complete(
        mut self,
        revision: &ContentRevision,
        response: ContentReadResponse,
    ) -> Result<()> {
        self.complete_inner(revision, response)
    }

    /// Completes this request with a structured CFAPI failure at most once.
    ///
    /// # Errors
    ///
    /// Returns an error when this request has no native completion authority or CFAPI rejects the
    /// failure completion.
    #[cfg(windows)]
    pub fn fail(mut self, failure: WindowsFetchDataFailure) -> Result<()> {
        self.fail_inner(failure)
    }

    #[cfg(windows)]
    pub(crate) fn fail_inner(&mut self, failure: WindowsFetchDataFailure) -> Result<()> {
        self.completion_authority.require_native()?;
        if !self.terminal.begin_native() {
            return Ok(());
        }
        crate::native::connection::complete_fetch_failure(&self.snapshot, failure)
    }

    #[cfg(windows)]
    fn complete_inner(
        &mut self,
        revision: &ContentRevision,
        response: ContentReadResponse,
    ) -> Result<()> {
        if self.terminal.attempted() {
            return Ok(());
        }
        let transfer =
            match WindowsFetchDataTransfer::from_response(&self.snapshot, revision, response) {
                Ok(transfer) => transfer,
                Err(error) => return self.finish_request_error(error),
            };
        self.complete_transfer_inner(&transfer)
    }

    #[cfg(windows)]
    fn complete_transfer_inner(&mut self, transfer: &WindowsFetchDataTransfer) -> Result<()> {
        self.completion_authority.require_native()?;
        if !self.terminal.begin_native() {
            return Ok(());
        }
        crate::native::connection::complete_fetch_success(&self.snapshot, transfer)
    }

    #[cfg(windows)]
    fn finish_request_error(&mut self, error: WindowsCloudFilesError) -> Result<()> {
        let failure = match &error {
            WindowsCloudFilesError::Hydration(error) => {
                WindowsFetchDataFailure::from_hydration_error(error)
            }
            WindowsCloudFilesError::FileIdentityTooLarge { .. }
            | WindowsCloudFilesError::SyncRootIdentityTooLarge { .. }
            | WindowsCloudFilesError::InvalidFileIdentity { .. }
            | WindowsCloudFilesError::InvalidSyncRootIdentity { .. }
            | WindowsCloudFilesError::Core(_)
            | WindowsCloudFilesError::IdentityItemMismatch
            | WindowsCloudFilesError::RootFileIdentityScopeMismatch
            | WindowsCloudFilesError::InvalidRegistrationString { .. }
            | WindowsCloudFilesError::EmptyProviderId
            | WindowsCloudFilesError::InvalidSyncRootPolicy { .. }
            | WindowsCloudFilesError::UnsupportedPlatformIntegration { .. }
            | WindowsCloudFilesError::InvalidSyncRootPath { .. }
            | WindowsCloudFilesError::NativeStructureSizeOverflow { .. }
            | WindowsCloudFilesError::InvalidPlaceholderName { .. }
            | WindowsCloudFilesError::InvalidPlaceholderMetadata { .. }
            | WindowsCloudFilesError::FileSizeTooLarge { .. }
            | WindowsCloudFilesError::EmbeddedNul
            | WindowsCloudFilesError::PlaceholderBatchTooLarge
            | WindowsCloudFilesError::InvalidCallbackSnapshot { .. }
            | WindowsCloudFilesError::MissingNativeCompletionAuthority
            | WindowsCloudFilesError::InvalidFetchTransfer { .. }
            | WindowsCloudFilesError::StaleConnectionGeneration { .. }
            | WindowsCloudFilesError::ConnectionNotAccepting { .. }
            | WindowsCloudFilesError::InvalidConnectionTransition { .. }
            | WindowsCloudFilesError::ActiveCallbackCountOverflow
            | WindowsCloudFilesError::ActiveFetchWaiterIdOverflow
            | WindowsCloudFilesError::ActiveFetchWaiterCountOverflow
            | WindowsCloudFilesError::InvalidProviderProgress { .. }
            | WindowsCloudFilesError::InvalidWatchdogTimeout { .. }
            | WindowsCloudFilesError::FetchDataWatchdogTimeout
            | WindowsCloudFilesError::Native(_) => WindowsFetchDataFailure::InvalidRequest,
        };
        match self.fail_inner(failure) {
            Ok(()) => Err(error),
            Err(completion_error) => Err(completion_error),
        }
    }
}

/// Portable outcome of waiting for one cancellation-registered CFAPI hydration request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsFetchDataPreparation {
    /// Owned logical bytes are ready for a synchronous native transfer.
    Transfer(WindowsFetchDataTransfer),
    /// CFAPI cancelled the complete waiter range before hydration completed.
    Cancelled,
    /// The host watchdog cancelled the waiter before the platform callback deadline.
    TimedOut,
}

/// Owned logical bytes ready for one synchronous CFAPI transfer call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsFetchDataTransfer {
    offset: i64,
    length: i64,
    bytes: Bytes,
}

impl WindowsFetchDataTransfer {
    /// Validates that a core response exactly satisfies the native required range.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn from_response(
        snapshot: &WindowsFetchDataSnapshot,
        revision: &ContentRevision,
        response: ContentReadResponse,
    ) -> Result<Self> {
        let info = snapshot.info();
        let expected = hydration_byte_range(snapshot.required_range(), info.file_size())?;
        let request = aster_forge_cloud_files_core::ContentReadRequest::range(
            info.file_identity().decode()?,
            revision.clone(),
            info.file_size(),
            expected,
        );
        request.validate_response(&response)?;
        let (_, offset, bytes, total_size) = response.into_parts();
        if total_size != info.file_size() {
            return Err(invalid_transfer(
                "hydrated response size does not match callback file size",
            ));
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryFromIntError` says only that the value does not fit, which the error \
                      says"
        )]
        let offset = i64::try_from(offset)
            .map_err(|_| invalid_transfer("transfer offset exceeds signed CFAPI boundary"))?;
        if bytes.is_empty() {
            return Err(invalid_transfer("successful transfer must contain bytes"));
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryFromIntError` says only that the value does not fit, which the error \
                      says"
        )]
        let length = i64::try_from(bytes.len())
            .map_err(|_| invalid_transfer("transfer length exceeds signed CFAPI boundary"))?;
        Ok(Self {
            offset,
            length,
            bytes,
        })
    }

    /// Returns the first logical byte offset.
    pub const fn offset(&self) -> i64 {
        self.offset
    }

    /// Returns the owned bytes kept alive for the synchronous native call.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the signed CFAPI transfer length.
    pub const fn length(&self) -> i64 {
        self.length
    }
}

impl Drop for WindowsFetchDataRequest {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if self.completion_authority == NativeCompletionAuthority::Native {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "drop has no caller to report to; CFAPI times the request out when \
                              this completion fails"
                )]
                let _ = self.fail_inner(WindowsFetchDataFailure::ProviderTerminated);
            }
        }
    }
}

/// Structured failure classifications accepted by the minimal fetch terminal path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsFetchDataFailure {
    /// The callback snapshot or request contract was malformed.
    InvalidRequest,
    /// The bounded callback queue or provider resources were exhausted.
    InsufficientResources,
    /// The provider connection is closing or its worker is gone.
    ProviderTerminated,
    /// Product credentials are missing, expired, or rejected.
    AuthenticationFailed,
    /// The requesting principal cannot read this item.
    AccessDenied,
    /// The callback metadata no longer matches current backend content state.
    NotInSync,
    /// A transient backend or transport outage prevented hydration.
    NetworkUnavailable,
    /// The backend does not support the requested content operation.
    NotSupported,
    /// The platform or user cancelled the hydration request.
    Cancelled,
    /// The provider failed without a narrower portable classification.
    Unsuccessful,
}

impl WindowsFetchDataFailure {
    /// Maps a product-neutral hydration failure to the closest CFAPI terminal classification.
    #[must_use]
    pub fn from_hydration_error(error: &HydrationError) -> Self {
        match error {
            HydrationError::Cancelled => Self::Cancelled,
            HydrationError::Contract(_) => Self::InvalidRequest,
            HydrationError::InFlightLimitExceeded { .. } => Self::InsufficientResources,
            HydrationError::Backend(error) => match error.kind() {
                CloudBackendErrorKind::AuthenticationRequired => Self::AuthenticationFailed,
                CloudBackendErrorKind::PermissionDenied => Self::AccessDenied,
                CloudBackendErrorKind::NotFound
                | CloudBackendErrorKind::Conflict
                | CloudBackendErrorKind::PreconditionFailed => Self::NotInSync,
                CloudBackendErrorKind::InvalidRequest => Self::InvalidRequest,
                CloudBackendErrorKind::RateLimited
                | CloudBackendErrorKind::TemporarilyUnavailable => Self::NetworkUnavailable,
                CloudBackendErrorKind::Unsupported => Self::NotSupported,
                CloudBackendErrorKind::InvalidResponse | CloudBackendErrorKind::Internal => {
                    Self::Unsuccessful
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::FetchTerminalGate;

    #[test]
    fn fetch_terminal_gate_allows_exactly_one_attempt() {
        let gate = FetchTerminalGate::default();
        assert!(!gate.attempted());
        assert!(gate.begin_native());
        assert!(gate.attempted());
        assert!(!gate.begin_native());
        assert!(gate.attempted());
        assert!(!gate.cancel_by_platform());
    }

    #[test]
    fn platform_cancellation_suppresses_every_native_attempt() {
        let gate = FetchTerminalGate::default();
        assert!(gate.cancel_by_platform());
        assert!(!gate.attempted());
        assert!(!gate.cancel_by_platform());
        assert!(!gate.begin_native());
        assert!(!gate.attempted());
    }

    #[test]
    fn watchdog_timeout_preserves_one_native_failure_attempt() {
        let gate = FetchTerminalGate::default();
        assert!(gate.cancel_by_watchdog());
        assert!(gate.watchdog_timed_out());
        assert!(!gate.attempted());
        assert!(gate.begin_native());
        assert!(gate.attempted());
        assert!(!gate.begin_native());
    }
}
