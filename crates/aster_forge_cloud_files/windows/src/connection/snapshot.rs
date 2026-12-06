//! Owned CFAPI callback-information, fetch-data, and cancel-fetch-data snapshots.

use std::{ffi::OsString, fmt, path::PathBuf};

use aster_forge_cloud_files_core::SessionGeneration;

use super::invalid_callback;
use crate::{
    CFAPI_MAX_PRIORITY_HINT, Result, WindowsCallbackRange, WindowsConnectionKey,
    WindowsFileIdentity, WindowsRequestKey, WindowsSyncRootIdentity, WindowsTransferKey,
};

/// Owned process information requested through `CF_CONNECT_FLAG_REQUIRE_PROCESS_INFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsProcessInfoSnapshot {
    /// Native process identifier.
    pub process_id: u32,
    /// Executable image path, preserving Windows wide-string data.
    pub image_path: Option<PathBuf>,
    /// Optional package name.
    pub package_name: Option<OsString>,
    /// Optional application identifier.
    pub application_id: Option<OsString>,
    /// Optional command line.
    pub command_line: Option<OsString>,
    /// Native logon session identifier.
    pub session_id: u32,
}

/// Owned common data copied from `CF_CALLBACK_INFO` before the callback returns.
#[derive(Clone, PartialEq, Eq)]
pub struct WindowsCallbackInfoSnapshot {
    generation: SessionGeneration,
    connection_key: WindowsConnectionKey,
    transfer_key: WindowsTransferKey,
    request_key: WindowsRequestKey,
    volume_guid_name: Option<OsString>,
    volume_dos_name: Option<OsString>,
    volume_serial_number: u32,
    sync_root_file_id: i64,
    sync_root_identity: WindowsSyncRootIdentity,
    file_id: i64,
    file_size: u64,
    file_identity: WindowsFileIdentity,
    normalized_path: Option<PathBuf>,
    priority_hint: u8,
    process: Option<WindowsProcessInfoSnapshot>,
}

impl WindowsCallbackInfoSnapshot {
    /// Creates and validates a fully owned callback-info snapshot.
    #[expect(
        clippy::too_many_arguments,
        reason = "the constructor mirrors the flat, versioned CF_CALLBACK_INFO ownership boundary"
    )]
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn new(
        generation: SessionGeneration,
        connection_key: WindowsConnectionKey,
        transfer_key: WindowsTransferKey,
        request_key: WindowsRequestKey,
        volume_guid_name: Option<OsString>,
        volume_dos_name: Option<OsString>,
        volume_serial_number: u32,
        sync_root_file_id: i64,
        sync_root_identity: WindowsSyncRootIdentity,
        file_id: i64,
        file_size: u64,
        file_identity: WindowsFileIdentity,
        normalized_path: Option<PathBuf>,
        priority_hint: u8,
        process: Option<WindowsProcessInfoSnapshot>,
    ) -> Result<Self> {
        if priority_hint > CFAPI_MAX_PRIORITY_HINT {
            return Err(invalid_callback("priority hint exceeds CFAPI maximum"));
        }
        if file_size > i64::MAX as u64 {
            return Err(invalid_callback(
                "callback file size exceeds signed CFAPI boundary",
            ));
        }
        let scope = sync_root_identity.decode()?;
        let item_key = file_identity.decode()?;
        if item_key.scope() != &scope {
            return Err(invalid_callback(
                "file identity belongs to another sync-root scope",
            ));
        }
        Ok(Self {
            generation,
            connection_key,
            transfer_key,
            request_key,
            volume_guid_name,
            volume_dos_name,
            volume_serial_number,
            sync_root_file_id,
            sync_root_identity,
            file_id,
            file_size,
            file_identity,
            normalized_path,
            priority_hint,
            process,
        })
    }

    /// Returns the durable platform session fence captured at callback ingress.
    #[must_use]
    pub fn generation(&self) -> SessionGeneration {
        self.generation
    }

    /// Returns the native connection key used by later CFAPI operations.
    #[must_use]
    pub const fn connection_key(&self) -> WindowsConnectionKey {
        self.connection_key
    }

    /// Returns the native transfer key.
    #[must_use]
    pub const fn transfer_key(&self) -> WindowsTransferKey {
        self.transfer_key
    }

    /// Returns the native request key.
    #[must_use]
    pub const fn request_key(&self) -> WindowsRequestKey {
        self.request_key
    }

    /// Returns the optional volume GUID name.
    #[must_use]
    pub fn volume_guid_name(&self) -> Option<&std::ffi::OsStr> {
        self.volume_guid_name.as_deref()
    }

    /// Returns the optional DOS volume name.
    #[must_use]
    pub fn volume_dos_name(&self) -> Option<&std::ffi::OsStr> {
        self.volume_dos_name.as_deref()
    }

    /// Returns the native volume serial number.
    #[must_use]
    pub const fn volume_serial_number(&self) -> u32 {
        self.volume_serial_number
    }

    /// Returns the sync-root file identifier.
    #[must_use]
    pub const fn sync_root_file_id(&self) -> i64 {
        self.sync_root_file_id
    }

    /// Returns the owned sync-root identity bytes.
    #[must_use]
    pub const fn sync_root_identity(&self) -> &WindowsSyncRootIdentity {
        &self.sync_root_identity
    }

    /// Returns the native placeholder file identifier.
    #[must_use]
    pub const fn file_id(&self) -> i64 {
        self.file_id
    }

    /// Returns the non-negative file size copied from CFAPI.
    #[must_use]
    pub const fn file_size(&self) -> u64 {
        self.file_size
    }

    /// Returns the owned stable item identity.
    #[must_use]
    pub const fn file_identity(&self) -> &WindowsFileIdentity {
        &self.file_identity
    }

    /// Returns the optional owned normalized path.
    #[must_use]
    pub fn normalized_path(&self) -> Option<&std::path::Path> {
        self.normalized_path.as_deref()
    }

    /// Returns the native scheduling priority hint.
    #[must_use]
    pub const fn priority_hint(&self) -> u8 {
        self.priority_hint
    }

    /// Returns optional owned process metadata.
    #[must_use]
    pub const fn process(&self) -> Option<&WindowsProcessInfoSnapshot> {
        self.process.as_ref()
    }
}

impl fmt::Debug for WindowsCallbackInfoSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WindowsCallbackInfoSnapshot")
            .field("generation", &self.generation)
            .field("connection_key", &self.connection_key)
            .field("transfer_key", &self.transfer_key)
            .field("request_key", &self.request_key)
            .field("volume_serial_number", &self.volume_serial_number)
            .field("sync_root_file_id", &self.sync_root_file_id)
            .field("sync_root_identity", &self.sync_root_identity)
            .field("file_id", &self.file_id)
            .field("file_size", &self.file_size)
            .field("file_identity", &self.file_identity)
            .field("priority_hint", &self.priority_hint)
            .field("has_process_info", &self.process.is_some())
            .finish_non_exhaustive()
    }
}

/// Bitset copied from `CF_CALLBACK_FETCH_DATA_FLAGS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct WindowsFetchDataFlags(u32);

impl WindowsFetchDataFlags {
    /// Recovery of a hydration interrupted by an unclean provider or system shutdown.
    pub const RECOVERY: Self = Self(0x1);
    /// Hydration was explicitly initiated rather than caused by ordinary file I/O.
    pub const EXPLICIT_HYDRATION: Self = Self(0x2);

    /// Preserves the exact native bitset, including future bits.
    #[must_use]
    pub const fn from_bits_retain(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the exact native bitset.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns whether all bits in `other` are present.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Owned `FETCH_DATA` callback snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsFetchDataSnapshot {
    info: WindowsCallbackInfoSnapshot,
    flags: WindowsFetchDataFlags,
    required_range: WindowsCallbackRange,
    optional_range: Option<WindowsCallbackRange>,
    last_dehydration_time: i64,
    last_dehydration_reason: u32,
}

impl WindowsFetchDataSnapshot {
    /// Creates an owned fetch snapshot after native pointers have been copied.
    #[must_use]
    pub const fn new(
        info: WindowsCallbackInfoSnapshot,
        flags: WindowsFetchDataFlags,
        required_range: WindowsCallbackRange,
        optional_range: Option<WindowsCallbackRange>,
        last_dehydration_time: i64,
        last_dehydration_reason: u32,
    ) -> Self {
        Self {
            info,
            flags,
            required_range,
            optional_range,
            last_dehydration_time,
            last_dehydration_reason,
        }
    }

    /// Returns common owned callback information.
    #[must_use]
    pub const fn info(&self) -> &WindowsCallbackInfoSnapshot {
        &self.info
    }

    /// Returns native fetch flags.
    #[must_use]
    pub const fn flags(&self) -> WindowsFetchDataFlags {
        self.flags
    }

    /// Returns whether CFAPI is recovering hydration interrupted by an unclean provider or system
    /// shutdown. Products should reconcile their durable content/cache state before selecting the
    /// revision passed to `hydrate` or `restart_hydration`.
    #[must_use]
    pub const fn is_recovery(&self) -> bool {
        self.flags.contains(WindowsFetchDataFlags::RECOVERY)
    }

    /// Returns the range required to satisfy outstanding I/O.
    #[must_use]
    pub const fn required_range(&self) -> WindowsCallbackRange {
        self.required_range
    }

    /// Returns the optional broader hydration hint.
    #[must_use]
    pub const fn optional_range(&self) -> Option<WindowsCallbackRange> {
        self.optional_range
    }

    /// Returns the native last-dehydration timestamp.
    #[must_use]
    pub const fn last_dehydration_time(&self) -> i64 {
        self.last_dehydration_time
    }

    /// Returns the exact native last-dehydration reason bits.
    #[must_use]
    pub const fn last_dehydration_reason(&self) -> u32 {
        self.last_dehydration_reason
    }
}

/// Bitset copied from `CF_CALLBACK_CANCEL_FLAGS`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct WindowsCancelFetchDataFlags(u32);

impl WindowsCancelFetchDataFlags {
    /// The platform's fixed callback timeout expired.
    pub const IO_TIMEOUT: Self = Self(0x1);
    /// The requesting application or user aborted hydration.
    pub const IO_ABORTED: Self = Self(0x2);

    /// Preserves the exact native bitset, including future bits.
    #[must_use]
    pub const fn from_bits_retain(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the exact native bitset.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns whether all bits in `other` are present.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Owned `CANCEL_FETCH_DATA` callback snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsCancelFetchDataSnapshot {
    info: WindowsCallbackInfoSnapshot,
    flags: WindowsCancelFetchDataFlags,
    range: WindowsCallbackRange,
}

impl WindowsCancelFetchDataSnapshot {
    /// Creates an owned cancellation snapshot.
    #[must_use]
    pub const fn new(
        info: WindowsCallbackInfoSnapshot,
        flags: WindowsCancelFetchDataFlags,
        range: WindowsCallbackRange,
    ) -> Self {
        Self { info, flags, range }
    }

    /// Returns common owned callback information.
    #[must_use]
    pub const fn info(&self) -> &WindowsCallbackInfoSnapshot {
        &self.info
    }

    /// Returns the native cancellation reason flags.
    #[must_use]
    pub const fn flags(&self) -> WindowsCancelFetchDataFlags {
        self.flags
    }

    /// Returns the original hydration subrange that is no longer needed.
    #[must_use]
    pub const fn range(&self) -> WindowsCallbackRange {
        self.range
    }
}
