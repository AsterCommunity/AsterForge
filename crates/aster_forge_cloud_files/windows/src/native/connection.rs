//! Windows-only CFAPI callback connection and trampoline ownership.
#![expect(
    unsafe_code,
    reason = "CFAPI callback registration and `extern \"system\"` trampolines receive raw callback structures and opaque context pointers from the OS and must reconstruct owned state from them."
)]

use std::{
    ffi::{OsStr, c_void},
    mem::{offset_of, size_of},
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{SyncSender, TrySendError},
    },
};

use aster_forge_cloud_files_core::{SessionGeneration, SessionState};
use windows::{
    Win32::Storage::CloudFilters::{
        CF_CALLBACK_PARAMETERS, CF_CALLBACK_PARAMETERS_0_0, CF_CALLBACK_PARAMETERS_0_0_0_0,
        CF_CALLBACK_PARAMETERS_0_1, CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION,
        CF_CONNECT_FLAG_NONE, CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH,
        CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO, CF_CONNECT_FLAGS, CF_CONNECTION_KEY,
        CF_OPERATION_PARAMETERS, CF_OPERATION_PARAMETERS_0_0, CF_OPERATION_PARAMETERS_0_2,
        CF_OPERATION_PARAMETERS_0_3, CF_OPERATION_PARAMETERS_0_5, CF_OPERATION_PARAMETERS_0_6,
        CF_OPERATION_PARAMETERS_0_7, CfConnectSyncRoot, CfDisconnectSyncRoot,
    },
    core::PCWSTR,
};

use crate::{
    Result, WindowsCallbackQueueMetrics, WindowsCallbackRequest, WindowsCloudFilesError,
    WindowsConnectionKey, WindowsConnectionSession, WindowsFetchDataWaiterRegistry,
    WindowsSyncRootConnectOptions,
};

mod callbacks;
mod completion;
mod snapshot;
#[cfg(test)]
mod tests;

use callbacks::CALLBACK_TABLE;
pub(crate) use completion::{
    PreflightVerdict, complete_fetch_failure, complete_fetch_success, complete_preflight,
    report_fetch_progress, restart_fetch_hydration,
};

const CALLBACK_PARAMETERS_UNION_OFFSET: usize = offset_of!(CF_CALLBACK_PARAMETERS, Anonymous);
const FETCH_PARAMETERS_SIZE: usize =
    CALLBACK_PARAMETERS_UNION_OFFSET + size_of::<CF_CALLBACK_PARAMETERS_0_1>();
const CANCEL_FETCH_PARAMETERS_SIZE: usize = CALLBACK_PARAMETERS_UNION_OFFSET
    + offset_of!(CF_CALLBACK_PARAMETERS_0_0, Anonymous)
    + size_of::<CF_CALLBACK_PARAMETERS_0_0_0_0>();
const OPERATION_PARAMETERS_UNION_OFFSET: usize = offset_of!(CF_OPERATION_PARAMETERS, Anonymous);
const TRANSFER_DATA_PARAMETERS_SIZE: usize =
    OPERATION_PARAMETERS_UNION_OFFSET + size_of::<CF_OPERATION_PARAMETERS_0_0>();
const RESTART_HYDRATION_PARAMETERS_SIZE: usize =
    OPERATION_PARAMETERS_UNION_OFFSET + size_of::<CF_OPERATION_PARAMETERS_0_3>();
const ACK_DEHYDRATE_PARAMETERS_SIZE: usize =
    OPERATION_PARAMETERS_UNION_OFFSET + size_of::<CF_OPERATION_PARAMETERS_0_5>();
const ACK_RENAME_PARAMETERS_SIZE: usize =
    OPERATION_PARAMETERS_UNION_OFFSET + size_of::<CF_OPERATION_PARAMETERS_0_6>();
const ACK_DELETE_PARAMETERS_SIZE: usize =
    OPERATION_PARAMETERS_UNION_OFFSET + size_of::<CF_OPERATION_PARAMETERS_0_7>();
const ACK_DATA_PARAMETERS_SIZE: usize =
    OPERATION_PARAMETERS_UNION_OFFSET + size_of::<CF_OPERATION_PARAMETERS_0_2>();
const MAX_CALLBACK_WIDE_UNITS: usize = 32_767;

#[derive(Debug, Clone)]
struct CallbackContext {
    session: WindowsConnectionSession,
    ingress: CallbackIngress,
    waiters: WindowsFetchDataWaiterRegistry,
}

#[derive(Debug, Clone)]
struct CallbackIngress {
    sender: Arc<Mutex<Option<SyncSender<WindowsCallbackRequest>>>>,
}

enum CallbackIngressOutcome {
    Sent,
    Full(WindowsCallbackRequest),
    Disconnected(WindowsCallbackRequest),
}

impl CallbackIngress {
    fn new(sender: SyncSender<WindowsCallbackRequest>) -> Self {
        Self {
            sender: Arc::new(Mutex::new(Some(sender))),
        }
    }

    fn try_send(&self, request: WindowsCallbackRequest) -> CallbackIngressOutcome {
        let sender = lock_ingress(&self.sender);
        match sender.as_ref() {
            Some(sender) => match sender.try_send(request) {
                Ok(()) => CallbackIngressOutcome::Sent,
                Err(TrySendError::Full(request)) => CallbackIngressOutcome::Full(request),
                Err(TrySendError::Disconnected(request)) => {
                    CallbackIngressOutcome::Disconnected(request)
                }
            },
            None => CallbackIngressOutcome::Disconnected(request),
        }
    }

    fn close(&self) {
        lock_ingress(&self.sender).take();
    }
}

fn lock_ingress<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisconnectState {
    Connected,
    RetryableFailure,
    Disconnected,
}

/// Outcome of an explicit connection disconnect request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsDisconnectOutcome {
    /// This call performed the one native disconnect attempt.
    Disconnected,
    /// This connection is already disconnected.
    AlreadyDisconnected,
}

/// Owned active CFAPI connection with retryable RAII disconnect.
///
/// Dropping the value starts the closing fence before calling `CfDisconnectSyncRoot`. Accepted
/// callback snapshots remain alive through their independent session leases and never borrow this
/// native context.
pub struct WindowsSyncRootConnection {
    connection_key: WindowsConnectionKey,
    session: WindowsConnectionSession,
    waiters: WindowsFetchDataWaiterRegistry,
    context: Option<Box<CallbackContext>>,
    disconnect_state: DisconnectState,
}

impl WindowsSyncRootConnection {
    /// Returns the opaque native connection key.
    #[must_use]
    pub const fn connection_key(&self) -> WindowsConnectionKey {
        self.connection_key
    }

    /// Returns the durable generation fence owned by this connection.
    #[must_use]
    pub fn generation(&self) -> SessionGeneration {
        self.session.generation()
    }

    /// Returns the current lifecycle state without exposing transition authority.
    #[must_use]
    pub fn state(&self) -> SessionState {
        self.session.state()
    }

    /// Returns the number of accepted callbacks still draining.
    #[must_use]
    pub fn active_callbacks(&self) -> usize {
        self.session.active_callbacks()
    }

    /// Returns callback ingress counters for this native connection.
    #[must_use]
    pub fn queue_metrics(&self) -> WindowsCallbackQueueMetrics {
        self.session.queue_metrics()
    }

    /// Returns the registry workers use to make pending hydration cancellable by CFAPI callbacks.
    #[must_use]
    pub fn fetch_data_waiters(&self) -> WindowsFetchDataWaiterRegistry {
        self.waiters.clone()
    }

    /// Explicitly disconnects this connection, retrying after a previous native failure.
    ///
    /// # Errors
    ///
    /// Returns an error when CFAPI rejects the disconnect or the session cannot enter its draining
    /// state after native disconnection.
    pub fn disconnect(&mut self) -> Result<WindowsDisconnectOutcome> {
        self.disconnect_inner()
    }

    fn disconnect_inner(&mut self) -> Result<WindowsDisconnectOutcome> {
        self.disconnect_with(|connection_key| {
            // SAFETY: `connection_key` came directly from a successful `CfConnectSyncRoot`
            // call owned by this value. A previous failed call leaves the key active and
            // retryable; only a successful call moves the state to `Disconnected`.
            unsafe { CfDisconnectSyncRoot(CF_CONNECTION_KEY(connection_key.get())) }
                .map_err(Into::into)
        })
    }

    fn disconnect_with(
        &mut self,
        disconnect: impl FnOnce(WindowsConnectionKey) -> Result<()>,
    ) -> Result<WindowsDisconnectOutcome> {
        if self.disconnect_state == DisconnectState::Disconnected {
            return Ok(WindowsDisconnectOutcome::AlreadyDisconnected);
        }
        #[expect(
            clippy::let_underscore_must_use,
            reason = "`false` means the session was closing already, which is where disconnecting \
                      leaves it"
        )]
        let _ = self.session.begin_closing();
        if let Some(context) = self.context.as_ref() {
            // Closing ingress independently releases the bounded-channel sender even when CFAPI
            // keeps the callback context alive after a failed disconnect.
            context.ingress.close();
        }

        match disconnect(self.connection_key) {
            Ok(()) => {
                self.disconnect_state = DisconnectState::Disconnected;
                self.session.mark_disconnected()?;
                self.context.take();
                Ok(WindowsDisconnectOutcome::Disconnected)
            }
            Err(error) => {
                self.disconnect_state = DisconnectState::RetryableFailure;
                Err(error)
            }
        }
    }
}

impl std::fmt::Debug for WindowsSyncRootConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WindowsSyncRootConnection")
            .field("connection_key", &self.connection_key)
            .field("generation", &self.session.generation())
            .field("state", &self.session.state())
            .field("disconnect_state", &self.disconnect_state)
            .finish_non_exhaustive()
    }
}

impl Drop for WindowsSyncRootConnection {
    fn drop(&mut self) {
        if self.disconnect_inner().is_err()
            && let Some(context) = self.context.take()
        {
            // A failed final disconnect may leave CFAPI able to invoke the raw context pointer.
            // Ingress is already closed, so the retained context no longer owns the channel
            // sender. Keeping the stable allocation is required to avoid native use-after-free.
            let _ = Box::leak(context);
        }
    }
}

/// Connects a registered sync root and registers bounded `FETCH_DATA`/`CANCEL_FETCH_DATA` ingress.
///
/// The supplied synchronous channel should be bounded. Callback threads only copy native values,
/// acquire a generation lease, and call `try_send`; they never wait for remote I/O or a database.
///
/// # Errors
///
/// Returns an error when the path is invalid, contains an embedded NUL, or CFAPI rejects the native
/// connection request.
pub fn connect_sync_root(
    sync_root_path: &Path,
    generation: SessionGeneration,
    sender: SyncSender<WindowsCallbackRequest>,
    options: WindowsSyncRootConnectOptions,
) -> Result<WindowsSyncRootConnection> {
    validate_sync_root_path(sync_root_path)?;
    let path = wide_null(sync_root_path.as_os_str())?;
    let session = WindowsConnectionSession::new(generation);
    let waiters = WindowsFetchDataWaiterRegistry::new();
    let context = Box::new(CallbackContext {
        session: session.clone(),
        ingress: CallbackIngress::new(sender),
        waiters: waiters.clone(),
    });
    let context_pointer = (&raw const *context).cast::<c_void>();
    // SAFETY: the callback table is static and sentinel-terminated; the context has a stable
    // Box allocation that remains alive until `CfDisconnectSyncRoot` returns successfully;
    // the UTF-16 path remains alive for the complete synchronous connect call.
    let connection_key = unsafe {
        CfConnectSyncRoot(
            PCWSTR(path.as_ptr()),
            CALLBACK_TABLE.as_ptr(),
            Some(context_pointer),
            native_connect_flags(options),
        )
    }?;
    Ok(WindowsSyncRootConnection {
        connection_key: WindowsConnectionKey::new(connection_key.0),
        session,
        waiters,
        context: Some(context),
        disconnect_state: DisconnectState::Connected,
    })
}

#[derive(Debug, Clone, Copy)]
enum PreflightKind {
    ValidateData,
    Dehydrate,
    Delete,
    Rename,
}

#[derive(Debug, Clone, Copy)]
enum ObservationKind {
    Dehydrate,
    Delete,
    Rename,
}

fn native_connect_flags(options: WindowsSyncRootConnectOptions) -> CF_CONNECT_FLAGS {
    let mut flags = CF_CONNECT_FLAG_NONE;
    if options.require_process_info {
        flags |= CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO;
    }
    if options.require_full_file_path {
        flags |= CF_CONNECT_FLAG_REQUIRE_FULL_FILE_PATH;
    }
    if options.block_self_implicit_hydration {
        flags |= CF_CONNECT_FLAG_BLOCK_SELF_IMPLICIT_HYDRATION;
    }
    flags
}

fn validate_sync_root_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(WindowsCloudFilesError::InvalidSyncRootPath {
            reason: "path must be non-empty",
        });
    }
    Ok(())
}

fn wide_null(value: &OsStr) -> Result<Vec<u16>> {
    let mut encoded = value.encode_wide().collect::<Vec<_>>();
    if encoded.contains(&0) {
        return Err(WindowsCloudFilesError::EmbeddedNul);
    }
    encoded.push(0);
    Ok(encoded)
}

const fn signed_bits(value: i32) -> u32 {
    u32::from_ne_bytes(value.to_ne_bytes())
}

fn invalid_callback(reason: &'static str) -> WindowsCloudFilesError {
    WindowsCloudFilesError::InvalidCallbackSnapshot { reason }
}
