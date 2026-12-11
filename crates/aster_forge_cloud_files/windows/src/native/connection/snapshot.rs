//! Size-validated copies of callback-scoped CFAPI structures into owned snapshots.

use std::{
    ffi::{OsString, c_void},
    mem::{offset_of, size_of},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
};

use windows::{
    Win32::Storage::CloudFilters::{
        CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_CALLBACK_PARAMETERS_0_0,
        CF_CALLBACK_PARAMETERS_0_0_0_0, CF_CALLBACK_PARAMETERS_0_1, CF_CALLBACK_PARAMETERS_0_2,
        CF_CALLBACK_PARAMETERS_0_6, CF_CALLBACK_PARAMETERS_0_7, CF_CALLBACK_PARAMETERS_0_8,
        CF_CALLBACK_PARAMETERS_0_9, CF_CALLBACK_PARAMETERS_0_10, CF_CALLBACK_PARAMETERS_0_11,
        CF_PROCESS_INFO,
    },
    core::PCWSTR,
};

use super::{
    CALLBACK_PARAMETERS_UNION_OFFSET, CANCEL_FETCH_PARAMETERS_SIZE, CallbackContext,
    FETCH_PARAMETERS_SIZE, MAX_CALLBACK_WIDE_UNITS, ObservationKind, PreflightKind,
    invalid_callback, signed_bits,
};
use crate::{
    CFAPI_FILE_IDENTITY_MAX_BYTES, CFAPI_SYNC_ROOT_IDENTITY_MAX_BYTES, Result,
    WindowsCallbackInfoSnapshot, WindowsCallbackRange, WindowsCancelFetchDataFlags,
    WindowsCancelFetchDataSnapshot, WindowsCloudFilesError, WindowsConnectionKey,
    WindowsFetchDataFlags, WindowsFetchDataSnapshot, WindowsFileIdentity,
    WindowsObservedNotification, WindowsPreflightSnapshot, WindowsProcessInfoSnapshot,
    WindowsRequestKey, WindowsSyncRootIdentity, WindowsTransferKey,
};

pub(super) unsafe fn snapshot_fetch_data(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) -> Result<(CallbackContext, WindowsFetchDataSnapshot)> {
    // SAFETY: the caller is the registered FETCH_DATA trampoline, and CFAPI keeps callback info
    // plus every pointer-backed field readable until that trampoline returns.
    let (context, info) = unsafe { snapshot_info(callback_info)? };
    // SAFETY: the caller is the registered FETCH_DATA trampoline, and CFAPI keeps the parameter
    // buffer readable for its reported `ParamSize` until that trampoline returns.
    let fetch = unsafe { read_fetch_parameters(callback_parameters)? };
    let required_range =
        WindowsCallbackRange::from_cfapi(fetch.RequiredFileOffset, fetch.RequiredLength)?;
    let optional_range = match fetch.OptionalLength {
        0 => None,
        length => Some(WindowsCallbackRange::from_cfapi(
            fetch.OptionalFileOffset,
            length,
        )?),
    };
    Ok((
        context,
        WindowsFetchDataSnapshot::new(
            info,
            WindowsFetchDataFlags::from_bits_retain(signed_bits(fetch.Flags.0)),
            required_range,
            optional_range,
            fetch.LastDehydrationTime,
            signed_bits(fetch.LastDehydrationReason.0),
        ),
    ))
}

pub(super) unsafe fn snapshot_cancel_fetch_data(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) -> Result<(CallbackContext, WindowsCancelFetchDataSnapshot)> {
    // SAFETY: the caller is the registered CANCEL_FETCH_DATA trampoline, and CFAPI keeps callback
    // info plus every pointer-backed field readable until that trampoline returns.
    let (context, info) = unsafe { snapshot_info(callback_info)? };
    // SAFETY: the caller is the registered CANCEL_FETCH_DATA trampoline, and CFAPI keeps the
    // parameter buffer readable for its reported `ParamSize` until that trampoline returns.
    let (cancel_flags, fetch) = unsafe { read_cancel_fetch_parameters(callback_parameters)? };
    Ok((
        context,
        WindowsCancelFetchDataSnapshot::new(
            info,
            WindowsCancelFetchDataFlags::from_bits_retain(signed_bits(cancel_flags)),
            WindowsCallbackRange::from_cfapi(fetch.FileOffset, fetch.Length)?,
        ),
    ))
}

pub(super) unsafe fn snapshot_preflight(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
    kind: PreflightKind,
) -> Result<(CallbackContext, WindowsPreflightSnapshot)> {
    // SAFETY: the registered trampoline guarantees callback-scoped ownership of callback info.
    let (context, info) = unsafe { snapshot_info(callback_info)? };
    let snapshot = match kind {
        PreflightKind::ValidateData => {
            // SAFETY: the trampoline's active member is ValidateData and `ParamSize` is validated
            // for the exact generated structure extent.
            let value =
                unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_2>(callback_parameters)? };
            WindowsPreflightSnapshot::ValidateData {
                info,
                flags: signed_bits(value.Flags.0),
                range: WindowsCallbackRange::from_cfapi(
                    value.RequiredFileOffset,
                    value.RequiredLength,
                )?,
            }
        }
        PreflightKind::Dehydrate => {
            // SAFETY: the trampoline's active union member is Dehydrate and the generic reader
            // validates `ParamSize` for its exact ABI extent.
            let value =
                unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_6>(callback_parameters)? };
            WindowsPreflightSnapshot::Dehydrate {
                info,
                flags: signed_bits(value.Flags.0),
                reason: signed_bits(value.Reason.0),
            }
        }
        PreflightKind::Delete => {
            // SAFETY: identical contract for the active Delete union member.
            let value =
                unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_8>(callback_parameters)? };
            WindowsPreflightSnapshot::Delete {
                info,
                flags: signed_bits(value.Flags.0),
            }
        }
        PreflightKind::Rename => {
            // SAFETY: identical contract for the active Rename union member.
            let value = unsafe {
                read_callback_member::<CF_CALLBACK_PARAMETERS_0_10>(callback_parameters)?
            };
            // SAFETY: CFAPI keeps the optional target path readable through its NUL terminator
            // until the callback returns; the helper applies a bounded scan.
            let target_path = unsafe { copy_optional_wide(value.TargetPath)? }.map(PathBuf::from);
            WindowsPreflightSnapshot::Rename {
                info,
                flags: signed_bits(value.Flags.0),
                target_path,
            }
        }
    };
    Ok((context, snapshot))
}

pub(super) unsafe fn snapshot_observation(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
    kind: ObservationKind,
) -> Result<(CallbackContext, WindowsObservedNotification)> {
    // SAFETY: the registered trampoline guarantees callback-scoped ownership of callback info.
    let (context, info) = unsafe { snapshot_info(callback_info)? };
    let notification = match kind {
        ObservationKind::Dehydrate => {
            // SAFETY: the active member is DehydrateCompletion and `ParamSize` is validated.
            let value =
                unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_7>(callback_parameters)? };
            WindowsObservedNotification::DehydrateCompleted {
                info,
                flags: signed_bits(value.Flags.0),
                reason: signed_bits(value.Reason.0),
            }
        }
        ObservationKind::Delete => {
            // SAFETY: the active member is DeleteCompletion and `ParamSize` is validated.
            let value =
                unsafe { read_callback_member::<CF_CALLBACK_PARAMETERS_0_9>(callback_parameters)? };
            WindowsObservedNotification::DeleteCompleted {
                info,
                flags: signed_bits(value.Flags.0),
            }
        }
        ObservationKind::Rename => {
            // SAFETY: the active member is RenameCompletion and `ParamSize` is validated.
            let value = unsafe {
                read_callback_member::<CF_CALLBACK_PARAMETERS_0_11>(callback_parameters)?
            };
            // SAFETY: CFAPI keeps the optional source path readable through its NUL terminator
            // until the callback returns; the helper applies a bounded scan.
            let source_path = unsafe { copy_optional_wide(value.SourcePath)? }.map(PathBuf::from);
            WindowsObservedNotification::RenameCompleted {
                info,
                flags: signed_bits(value.Flags.0),
                source_path,
            }
        }
    };
    Ok((context, notification))
}

pub(super) unsafe fn read_callback_member<T: Copy>(
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) -> Result<T> {
    if callback_parameters.is_null() {
        return Err(invalid_callback("callback parameters pointer is null"));
    }
    // SAFETY: CFAPI guarantees the callback parameter pointer addresses at least its leading
    // `ParamSize` field for the callback duration.
    let raw_parameter_size = unsafe { callback_parameters.cast::<u32>().read_unaligned() };
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let parameter_size = usize::try_from(raw_parameter_size)
        .map_err(|_| invalid_callback("callback parameter size exceeds usize"))?;
    let required_size = CALLBACK_PARAMETERS_UNION_OFFSET
        .checked_add(size_of::<T>())
        .ok_or_else(|| invalid_callback("callback parameter member size exceeds usize"))?;
    if parameter_size < required_size {
        return Err(invalid_callback("callback parameter member is truncated"));
    }
    let member = callback_parameters
        .wrapping_byte_add(CALLBACK_PARAMETERS_UNION_OFFSET)
        .cast::<T>();
    // SAFETY: the validated `ParamSize` covers the complete active member at the union ABI offset,
    // and CFAPI keeps the allocation readable for this callback.
    Ok(unsafe { member.read_unaligned() })
}

pub(super) unsafe fn read_fetch_parameters(
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) -> Result<CF_CALLBACK_PARAMETERS_0_1> {
    if callback_parameters.is_null() {
        return Err(invalid_callback("callback parameters pointer is null"));
    }
    // SAFETY: CFAPI guarantees the callback parameter pointer addresses at least its leading
    // `ParamSize` field for the callback duration.
    let raw_parameter_size = unsafe { callback_parameters.cast::<u32>().read_unaligned() };
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let parameter_size = usize::try_from(raw_parameter_size)
        .map_err(|_| invalid_callback("FETCH_DATA parameter size exceeds usize"))?;
    if parameter_size < FETCH_PARAMETERS_SIZE {
        return Err(invalid_callback("FETCH_DATA parameter size is truncated"));
    }
    let fetch_pointer = callback_parameters
        .wrapping_byte_add(CALLBACK_PARAMETERS_UNION_OFFSET)
        .cast::<CF_CALLBACK_PARAMETERS_0_1>();
    // SAFETY: the validated `ParamSize` covers the complete `Anonymous.FetchData` member at its
    // exact ABI offset, and CFAPI keeps that parameter buffer readable for this callback.
    Ok(unsafe { fetch_pointer.read_unaligned() })
}

pub(super) unsafe fn read_cancel_fetch_parameters(
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) -> Result<(i32, CF_CALLBACK_PARAMETERS_0_0_0_0)> {
    if callback_parameters.is_null() {
        return Err(invalid_callback("callback parameters pointer is null"));
    }
    // SAFETY: CFAPI guarantees the callback parameter pointer addresses at least its leading
    // `ParamSize` field for the callback duration.
    let raw_parameter_size = unsafe { callback_parameters.cast::<u32>().read_unaligned() };
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let parameter_size = usize::try_from(raw_parameter_size)
        .map_err(|_| invalid_callback("CANCEL_FETCH_DATA parameter size exceeds usize"))?;
    if parameter_size < CANCEL_FETCH_PARAMETERS_SIZE {
        return Err(invalid_callback(
            "CANCEL_FETCH_DATA parameter size is truncated",
        ));
    }
    let cancel_base = callback_parameters
        .wrapping_byte_add(CALLBACK_PARAMETERS_UNION_OFFSET)
        .cast::<CF_CALLBACK_PARAMETERS_0_0>();
    // SAFETY: the validated `ParamSize` covers the leading cancel flags at the union's exact ABI
    // offset, and CFAPI keeps the parameter buffer readable for this callback.
    let flags = unsafe { cancel_base.cast::<i32>().read_unaligned() };
    let fetch_pointer = cancel_base
        .wrapping_byte_add(offset_of!(CF_CALLBACK_PARAMETERS_0_0, Anonymous))
        .cast::<CF_CALLBACK_PARAMETERS_0_0_0_0>();
    // SAFETY: the validated `ParamSize` covers the complete nested cancel FetchData member at its
    // exact ABI offset, and CFAPI keeps the parameter buffer readable for this callback.
    let fetch = unsafe { fetch_pointer.read_unaligned() };
    Ok((flags, fetch))
}

pub(super) unsafe fn snapshot_info(
    callback_info: *const CF_CALLBACK_INFO,
) -> Result<(CallbackContext, WindowsCallbackInfoSnapshot)> {
    // SAFETY: the caller is a registered CFAPI trampoline, and CFAPI keeps the info allocation
    // readable for its reported `StructSize` until that trampoline returns.
    let info = unsafe { read_callback_info(callback_info)? };
    // SAFETY: CFAPI returns the exact Box-backed context pointer supplied to `CfConnectSyncRoot`.
    // The allocation remains alive through every callback and until a successful disconnect
    // returns; a failed disconnect intentionally retains it.
    let context = unsafe { clone_callback_context(info.CallbackContext)? };

    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let sync_root_identity_length = usize::try_from(info.SyncRootIdentityLength)
        .map_err(|_| invalid_callback("sync-root identity length exceeds usize"))?;
    if sync_root_identity_length > CFAPI_SYNC_ROOT_IDENTITY_MAX_BYTES {
        return Err(WindowsCloudFilesError::SyncRootIdentityTooLarge {
            actual: sync_root_identity_length,
            maximum: CFAPI_SYNC_ROOT_IDENTITY_MAX_BYTES,
        });
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let file_identity_length = usize::try_from(info.FileIdentityLength)
        .map_err(|_| invalid_callback("file identity length exceeds usize"))?;
    if file_identity_length > CFAPI_FILE_IDENTITY_MAX_BYTES {
        return Err(WindowsCloudFilesError::FileIdentityTooLarge {
            actual: file_identity_length,
            maximum: CFAPI_FILE_IDENTITY_MAX_BYTES,
        });
    }
    // SAFETY: the length was bounded by the documented CFAPI sync-root identity limit, and CFAPI
    // keeps the reported identity buffer readable for the callback duration.
    let sync_root_identity_bytes = unsafe {
        copy_bytes(
            info.SyncRootIdentity,
            sync_root_identity_length,
            "sync-root identity pointer is null",
        )?
    };
    let sync_root_identity = WindowsSyncRootIdentity::from_bytes(sync_root_identity_bytes)?;
    // SAFETY: the length was bounded by the documented CFAPI file identity limit, and CFAPI keeps
    // the reported identity buffer readable for the callback duration.
    let file_identity_bytes = unsafe {
        copy_bytes(
            info.FileIdentity,
            file_identity_length,
            "file identity pointer is null",
        )?
    };
    let file_identity = WindowsFileIdentity::from_bytes(file_identity_bytes)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let file_size = u64::try_from(info.FileSize)
        .map_err(|_| invalid_callback("callback file size must be non-negative"))?;
    // SAFETY: CFAPI keeps each optional callback PCWSTR readable through its NUL terminator until
    // the callback returns. The helper also applies an explicit maximum scan length.
    let volume_guid_name = unsafe { copy_optional_wide(info.VolumeGuidName)? };
    // SAFETY: identical callback-lifetime and bounded-scan contract to `VolumeGuidName`.
    let volume_dos_name = unsafe { copy_optional_wide(info.VolumeDosName)? };
    // SAFETY: identical callback-lifetime and bounded-scan contract to the other callback strings.
    let normalized_path = unsafe { copy_optional_wide(info.NormalizedPath)? }.map(PathBuf::from);
    // SAFETY: CFAPI keeps the optional process structure and its nested strings readable for the
    // callback duration; the helper validates `StructSize` before copying the full structure.
    let process = unsafe { copy_process_info(info.ProcessInfo)? };

    let generation = context.session.generation();
    Ok((
        context,
        WindowsCallbackInfoSnapshot::new(
            generation,
            WindowsConnectionKey::new(info.ConnectionKey.0),
            WindowsTransferKey::new(info.TransferKey),
            WindowsRequestKey::new(info.RequestKey),
            volume_guid_name,
            volume_dos_name,
            info.VolumeSerialNumber,
            info.SyncRootFileId,
            sync_root_identity,
            info.FileId,
            file_size,
            file_identity,
            normalized_path,
            info.PriorityHint,
            process,
        )?,
    ))
}

pub(super) unsafe fn clone_callback_context(pointer: *mut c_void) -> Result<CallbackContext> {
    if pointer.is_null() {
        return Err(invalid_callback("callback context pointer is null"));
    }
    // SAFETY: the caller guarantees this is the exact Box-backed `CallbackContext` pointer passed
    // to CFAPI and that the allocation remains alive for the current callback. The reference is
    // used only to clone owned handles and does not escape.
    let context = unsafe { &*pointer.cast::<CallbackContext>() };
    Ok(context.clone())
}

pub(super) unsafe fn read_callback_info(
    callback_info: *const CF_CALLBACK_INFO,
) -> Result<CF_CALLBACK_INFO> {
    if callback_info.is_null() {
        return Err(invalid_callback("callback info pointer is null"));
    }
    // SAFETY: CFAPI guarantees a callback-info pointer addresses at least its leading `StructSize`
    // field for the callback duration.
    let raw_structure_size = unsafe { callback_info.cast::<u32>().read_unaligned() };
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let structure_size = usize::try_from(raw_structure_size)
        .map_err(|_| invalid_callback("callback info structure size exceeds usize"))?;
    if structure_size < size_of::<CF_CALLBACK_INFO>() {
        return Err(invalid_callback("callback info structure is truncated"));
    }
    // SAFETY: the validated `StructSize` covers the complete `CF_CALLBACK_INFO`, and CFAPI keeps
    // the allocation readable for the callback duration.
    Ok(unsafe { callback_info.read_unaligned() })
}

unsafe fn copy_bytes(
    pointer: *const c_void,
    length: usize,
    null_reason: &'static str,
) -> Result<Vec<u8>> {
    if length == 0 {
        return Err(invalid_callback("callback identity must be non-empty"));
    }
    if pointer.is_null() {
        return Err(invalid_callback(null_reason));
    }
    // SAFETY: `snapshot_info` has already bounded `length` by the documented CFAPI identity limit,
    // and its callback ABI precondition guarantees the non-null identity buffer is readable for
    // exactly the reported length. `to_vec` immediately detaches the owned bytes.
    let bytes = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), length) };
    Ok(bytes.to_vec())
}

pub(super) unsafe fn copy_optional_wide(value: PCWSTR) -> Result<Option<OsString>> {
    if value.is_null() {
        return Ok(None);
    }
    let pointer = value.as_ptr();
    for length in 0..=MAX_CALLBACK_WIDE_UNITS {
        // SAFETY: the caller's CFAPI ABI precondition guarantees the string remains readable
        // through its terminating NUL, so this offset stays within that allocation.
        let unit_pointer = unsafe { pointer.add(length) };
        // SAFETY: `unit_pointer` was derived from the still-live callback string allocation at the
        // current in-bounds code-unit offset and is properly aligned for `u16`.
        let unit = unsafe { unit_pointer.read() };
        if unit == 0 {
            // SAFETY: every unit in this range was read successfully while searching for the NUL,
            // and the callback still owns the unchanged string allocation.
            let units = unsafe { std::slice::from_raw_parts(pointer, length) };
            return Ok(Some(OsString::from_wide(units)));
        }
    }
    Err(invalid_callback(
        "callback wide string exceeds 32767 UTF-16 units or lacks a terminator",
    ))
}

pub(super) unsafe fn copy_process_info(
    pointer: *mut CF_PROCESS_INFO,
) -> Result<Option<WindowsProcessInfoSnapshot>> {
    if pointer.is_null() {
        return Ok(None);
    }
    // SAFETY: CFAPI guarantees a non-null process-info pointer addresses at least its leading
    // `StructSize` field for the callback duration.
    let raw_structure_size = unsafe { pointer.cast::<u32>().read_unaligned() };
    #[expect(
        clippy::map_err_ignore,
        reason = "`TryFromIntError` says only that the value does not fit, which the error says"
    )]
    let structure_size = usize::try_from(raw_structure_size)
        .map_err(|_| invalid_callback("process info structure size exceeds usize"))?;
    if structure_size < size_of::<CF_PROCESS_INFO>() {
        return Err(invalid_callback("process info structure is truncated"));
    }
    // SAFETY: the validated `StructSize` covers the complete `CF_PROCESS_INFO`, and CFAPI keeps
    // the allocation readable for the callback duration.
    let process = unsafe { pointer.read_unaligned() };
    // SAFETY: CFAPI keeps the optional nested process-info PCWSTR readable through its terminating
    // NUL until the callback returns; the helper applies a bounded scan.
    let image_path = unsafe { copy_optional_wide(process.ImagePath)? }.map(PathBuf::from);
    // SAFETY: identical nested-string contract to `ImagePath`.
    let package_name = unsafe { copy_optional_wide(process.PackageName)? };
    // SAFETY: identical nested-string contract to `ImagePath`.
    let application_id = unsafe { copy_optional_wide(process.ApplicationId)? };
    // SAFETY: identical nested-string contract to `ImagePath`.
    let command_line = unsafe { copy_optional_wide(process.CommandLine)? };
    Ok(Some(WindowsProcessInfoSnapshot {
        process_id: process.ProcessId,
        image_path,
        package_name,
        application_id,
        command_line,
        session_id: process.SessionId,
    }))
}
