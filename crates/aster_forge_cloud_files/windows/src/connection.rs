//! Owned callback snapshots and active CFAPI connection lifecycle fencing.

use aster_forge_cloud_files_core::{ByteRange, SessionGeneration};

use crate::{Result, WindowsCloudFilesError};

mod fetch;
mod request;
mod session;
mod snapshot;

pub(crate) use fetch::FetchTerminalGate;
pub use fetch::{
    WindowsFetchDataCorrelation, WindowsFetchDataFailure, WindowsFetchDataPreparation,
    WindowsFetchDataProgressReporter, WindowsFetchDataRequest, WindowsFetchDataTransfer,
    WindowsRestartHydration,
};
pub use request::{
    WindowsCallbackRequest, WindowsCancelFetchDataRequest, WindowsObservedNotification,
    WindowsPreflightRequest, WindowsPreflightSnapshot,
};
pub use session::{WindowsCallbackLease, WindowsCallbackQueueMetrics, WindowsConnectionSession};
pub use snapshot::{
    WindowsCallbackInfoSnapshot, WindowsCancelFetchDataFlags, WindowsCancelFetchDataSnapshot,
    WindowsFetchDataFlags, WindowsFetchDataSnapshot, WindowsProcessInfoSnapshot,
};

/// Maximum priority value documented by CFAPI.
pub const CFAPI_MAX_PRIORITY_HINT: u8 = 15;
/// Physical range alignment required by CFAPI transfer operations.
pub const CFAPI_TRANSFER_ALIGNMENT_BYTES: u64 = 4096;

/// Additional callback metadata and implicit-hydration behavior requested at connect time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowsSyncRootConnectOptions {
    /// Ask CFAPI to populate owned process metadata in callback snapshots.
    pub require_process_info: bool,
    /// Ask CFAPI to provide a full normalized placeholder path.
    pub require_full_file_path: bool,
    /// Block provider-originated implicit hydration before a callback is generated.
    pub block_self_implicit_hydration: bool,
}

/// Opaque native connection key returned by `CfConnectSyncRoot`.
///
/// This value is deliberately distinct from [`SessionGeneration`]. The key addresses one native
/// communication channel; the generation is the durable monotonic fence used by Forge work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsConnectionKey(i64);

impl WindowsConnectionKey {
    /// Wraps the exact opaque scalar returned by CFAPI.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    /// Returns the exact native scalar.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// Opaque transfer key used by CFAPI to correlate hydration operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsTransferKey(i64);

impl WindowsTransferKey {
    /// Wraps the exact callback scalar.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    /// Returns the exact callback scalar.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// Opaque request key used by newer CFAPI operation correlation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsRequestKey(i64);

impl WindowsRequestKey {
    /// Wraps the exact callback scalar.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    /// Returns the exact callback scalar.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// CFAPI callback range length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowsCallbackRangeLength {
    /// One exact non-zero byte count.
    Exact(u64),
    /// Native `CF_EOF` (`-1`), meaning from the offset through end of file.
    ToEnd,
}

/// Owned CFAPI callback range preserving the native `CF_EOF` distinction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsCallbackRange {
    offset: u64,
    length: WindowsCallbackRangeLength,
}

impl WindowsCallbackRange {
    /// Creates one exact non-empty range and rejects end overflow.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn exact(offset: u64, length: u64) -> Result<Self> {
        if offset > i64::MAX as u64 {
            return Err(invalid_callback(
                "callback range offset exceeds signed CFAPI boundary",
            ));
        }
        if length == 0 {
            return Err(invalid_callback("callback range length must be non-zero"));
        }
        if length > i64::MAX as u64 {
            return Err(invalid_callback(
                "callback range length exceeds signed CFAPI boundary",
            ));
        }
        if offset
            .checked_add(length)
            .is_none_or(|end| end > i64::MAX as u64)
        {
            return Err(invalid_callback(
                "callback range end exceeds signed CFAPI boundary",
            ));
        }
        Ok(Self {
            offset,
            length: WindowsCallbackRangeLength::Exact(length),
        })
    }

    /// Creates a range extending from `offset` through the current end of file.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn to_end(offset: u64) -> Result<Self> {
        if offset > i64::MAX as u64 {
            return Err(invalid_callback(
                "callback range offset exceeds signed CFAPI boundary",
            ));
        }
        Ok(Self {
            offset,
            length: WindowsCallbackRangeLength::ToEnd,
        })
    }

    /// Converts the signed CFAPI offset/length pair into an owned range.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn from_cfapi(offset: i64, length: i64) -> Result<Self> {
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryFromIntError` says only that the value does not fit, which the error \
                      says"
        )]
        let offset = u64::try_from(offset)
            .map_err(|_| invalid_callback("callback range offset must be non-negative"))?;
        #[expect(
            clippy::map_err_ignore,
            reason = "`TryFromIntError` says only that the value does not fit, which the error \
                      says"
        )]
        match length {
            -1 => Self::to_end(offset),
            1.. => Self::exact(
                offset,
                u64::try_from(length)
                    .map_err(|_| invalid_callback("callback range length exceeds u64"))?,
            ),
            _ => Err(invalid_callback(
                "callback range length must be positive or CF_EOF",
            )),
        }
    }

    /// Returns the first requested byte offset.
    #[must_use]
    pub const fn offset(self) -> u64 {
        self.offset
    }

    /// Returns the exact native length semantics.
    #[must_use]
    pub const fn length(self) -> WindowsCallbackRangeLength {
        self.length
    }

    /// Returns the exclusive end for an exact range, or `None` for `ToEnd`.
    #[must_use]
    pub const fn end_exclusive(self) -> Option<u64> {
        match self.length {
            // Both are at most `i64::MAX` (`exact` checks), so the sum fits in `u64`.
            WindowsCallbackRangeLength::Exact(length) => Some(self.offset.saturating_add(length)),
            WindowsCallbackRangeLength::ToEnd => None,
        }
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeCompletionAuthority {
    Detached,
    Native,
}

#[cfg(windows)]
impl NativeCompletionAuthority {
    fn require_native(self) -> Result<()> {
        match self {
            Self::Native => Ok(()),
            Self::Detached => Err(WindowsCloudFilesError::MissingNativeCompletionAuthority),
        }
    }
}

fn invalid_callback(reason: &'static str) -> WindowsCloudFilesError {
    WindowsCloudFilesError::InvalidCallbackSnapshot { reason }
}

fn invalid_transfer(reason: &'static str) -> WindowsCloudFilesError {
    WindowsCloudFilesError::InvalidFetchTransfer { reason }
}

fn hydration_byte_range(range: WindowsCallbackRange, file_size: u64) -> Result<ByteRange> {
    if !range
        .offset()
        .is_multiple_of(CFAPI_TRANSFER_ALIGNMENT_BYTES)
    {
        return Err(invalid_transfer(
            "CFAPI transfer offset must be aligned to 4096 bytes",
        ));
    }
    let length = match range.length() {
        WindowsCallbackRangeLength::Exact(length) => length,
        WindowsCallbackRangeLength::ToEnd => file_size
            .checked_sub(range.offset())
            .ok_or_else(|| invalid_transfer("CF_EOF transfer offset exceeds callback file size"))?,
    };
    if length == 0 {
        return Err(invalid_transfer(
            "CFAPI fetch range resolves to an empty successful transfer",
        ));
    }
    let Some(end) = range.offset().checked_add(length) else {
        return Err(invalid_transfer("CFAPI fetch range end exceeds u64"));
    };
    if end > file_size {
        return Err(invalid_transfer(
            "CFAPI fetch range exceeds callback file size",
        ));
    }
    if end != file_size && !length.is_multiple_of(CFAPI_TRANSFER_ALIGNMENT_BYTES) {
        return Err(invalid_transfer(
            "CFAPI transfer length must be aligned to 4096 bytes unless it reaches end-of-file",
        ));
    }
    ByteRange::new(range.offset(), length).map_err(Into::into)
}

fn validate_request_generation(
    snapshot: SessionGeneration,
    lease: SessionGeneration,
) -> Result<()> {
    if snapshot == lease {
        return Ok(());
    }
    Err(WindowsCloudFilesError::StaleConnectionGeneration {
        expected: lease.get(),
        actual: snapshot.get(),
    })
}
