//! CFAPI callback table, `extern "system"` trampolines, and bounded callback ingress.

use std::panic::{AssertUnwindSafe, catch_unwind};

use aster_forge_cloud_files_core::SessionState;
use windows::Win32::{
    Foundation::{
        STATUS_CLOUD_FILE_INVALID_REQUEST, STATUS_CLOUD_FILE_PROVIDER_TERMINATED,
        STATUS_CLOUD_FILE_UNSUCCESSFUL,
    },
    Storage::CloudFilters::{
        CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS, CF_CALLBACK_REGISTRATION,
        CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA, CF_CALLBACK_TYPE_NONE,
        CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE, CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE_COMPLETION,
        CF_CALLBACK_TYPE_NOTIFY_DELETE, CF_CALLBACK_TYPE_NOTIFY_DELETE_COMPLETION,
        CF_CALLBACK_TYPE_NOTIFY_RENAME, CF_CALLBACK_TYPE_NOTIFY_RENAME_COMPLETION,
        CF_CALLBACK_TYPE_VALIDATE_DATA,
    },
};

use super::{
    CallbackIngressOutcome, ObservationKind, PreflightKind, PreflightVerdict, complete_preflight,
    completion::{
        fail_fetch_from_raw, fail_fetch_request, fail_fetch_snapshot, fail_preflight_from_raw,
        fail_preflight_request,
    },
    snapshot::{
        clone_callback_context, read_callback_info, snapshot_cancel_fetch_data,
        snapshot_fetch_data, snapshot_observation, snapshot_preflight,
    },
};
use crate::{WindowsCallbackRequest, WindowsCloudFilesError, WindowsFetchDataFailure};

pub(super) static CALLBACK_TABLE: [CF_CALLBACK_REGISTRATION; 10] = [
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_FETCH_DATA,
        Callback: Some(fetch_data_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
        Callback: Some(cancel_fetch_data_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_VALIDATE_DATA,
        Callback: Some(validate_data_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE,
        Callback: Some(dehydrate_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DEHYDRATE_COMPLETION,
        Callback: Some(dehydrate_completion_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DELETE,
        Callback: Some(delete_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_DELETE_COMPLETION,
        Callback: Some(delete_completion_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_RENAME,
        Callback: Some(rename_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NOTIFY_RENAME_COMPLETION,
        Callback: Some(rename_completion_callback),
    },
    CF_CALLBACK_REGISTRATION {
        Type: CF_CALLBACK_TYPE_NONE,
        Callback: None,
    },
];

unsafe extern "system" fn fetch_data_callback(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        handle_fetch_data(callback_info, callback_parameters);
    }));
    if outcome.is_err() {
        // The context may be unavailable for a malformed native callback, so the raw fallback is
        // still the only terminal operation available here. A valid callback context still gets a
        // process-local panic counter for diagnostics.
        // SAFETY: CFAPI owns the callback structures until this trampoline returns; the helper
        // validates the leading structure size before reading the context pointer.
        unsafe { record_panic_metric(callback_info) };
        // SAFETY: CFAPI owns both callback pointers for the duration of this callback. The helper
        // copies only size-validated scalar data and stores no native borrow.
        unsafe {
            fail_fetch_from_raw(
                callback_info,
                callback_parameters,
                STATUS_CLOUD_FILE_UNSUCCESSFUL,
            );
        }
    }
}

unsafe fn record_panic_metric(callback_info: *const CF_CALLBACK_INFO) {
    // SAFETY: the trampoline guarantees callback-scoped readability, and the reader validates
    // `StructSize` before copying the structure.
    let Ok(info) = (unsafe { read_callback_info(callback_info) }) else {
        return;
    };
    // SAFETY: the callback info came from CFAPI and contains the exact context pointer supplied by
    // `CfConnectSyncRoot`; the connection keeps that Box allocation alive through the callback.
    let Ok(context) = (unsafe { clone_callback_context(info.CallbackContext) }) else {
        return;
    };
    context.session.record_panic_failure();
}

unsafe extern "system" fn cancel_fetch_data_callback(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        handle_cancel_fetch_data(callback_info, callback_parameters);
    }));
    if outcome.is_err() {
        // SAFETY: identical callback-lifetime and size-validation contract to the fetch
        // trampoline's panic metric path.
        unsafe { record_panic_metric(callback_info) };
    }
}

macro_rules! preflight_callback {
    ($name:ident, $kind:expr) => {
        unsafe extern "system" fn $name(
            callback_info: *const CF_CALLBACK_INFO,
            callback_parameters: *const CF_CALLBACK_PARAMETERS,
        ) {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                handle_preflight(callback_info, callback_parameters, $kind);
            }));
            if outcome.is_err() {
                // SAFETY: CFAPI keeps callback info readable until this trampoline returns; the
                // helper validates `StructSize` before copying the context pointer.
                unsafe { record_panic_metric(callback_info) };
                // SAFETY: the same callback lifetime remains active; the fallback independently
                // validates `StructSize` before copying native correlation keys.
                unsafe { fail_preflight_from_raw(callback_info, $kind) };
            }
        }
    };
}

macro_rules! observation_callback {
    ($name:ident, $kind:expr) => {
        unsafe extern "system" fn $name(
            callback_info: *const CF_CALLBACK_INFO,
            callback_parameters: *const CF_CALLBACK_PARAMETERS,
        ) {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                handle_observation(callback_info, callback_parameters, $kind);
            }));
            if outcome.is_err() {
                // SAFETY: CFAPI keeps callback info readable until the trampoline returns and the
                // helper validates `StructSize` before accessing the owned context handle.
                unsafe { record_panic_metric(callback_info) };
            }
        }
    };
}

preflight_callback!(dehydrate_callback, PreflightKind::Dehydrate);
preflight_callback!(validate_data_callback, PreflightKind::ValidateData);
preflight_callback!(delete_callback, PreflightKind::Delete);
preflight_callback!(rename_callback, PreflightKind::Rename);
observation_callback!(dehydrate_completion_callback, ObservationKind::Dehydrate);
observation_callback!(delete_completion_callback, ObservationKind::Delete);
observation_callback!(rename_completion_callback, ObservationKind::Rename);

fn handle_preflight(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
    kind: PreflightKind,
) {
    // SAFETY: this handler runs only from a registered CFAPI trampoline; callback allocations and
    // every pointer-backed member remain readable until that trampoline returns.
    let result = unsafe { snapshot_preflight(callback_info, callback_parameters, kind) };
    let Ok((context, snapshot)) = result else {
        // SAFETY: the callback lifetime still holds and the raw fallback validates `StructSize`
        // before copying native correlation keys.
        unsafe { fail_preflight_from_raw(callback_info, kind) };
        return;
    };
    let Ok(lease) = context.session.begin_callback(snapshot.info().generation()) else {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to go; \
                      CFAPI times the operation out"
        )]
        let _ = complete_preflight(
            &snapshot,
            PreflightVerdict::Deny(WindowsFetchDataFailure::ProviderTerminated),
        );
        return;
    };
    context.session.record_accepted_callback();
    let Ok(request) = WindowsCallbackRequest::native_preflight(snapshot, lease) else {
        return;
    };
    match context.ingress.try_send(request) {
        CallbackIngressOutcome::Sent => context.session.record_queued_preflight(),
        CallbackIngressOutcome::Full(mut request) => {
            context.session.record_preflight_queue_full();
            fail_preflight_request(&mut request, WindowsFetchDataFailure::InsufficientResources);
        }
        CallbackIngressOutcome::Disconnected(mut request) => {
            context.session.record_receiver_disconnected();
            fail_preflight_request(&mut request, WindowsFetchDataFailure::ProviderTerminated);
        }
    }
}

fn handle_observation(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
    kind: ObservationKind,
) {
    // SAFETY: identical callback-scoped ownership contract to `handle_preflight`.
    let Ok((context, notification)) =
        (unsafe { snapshot_observation(callback_info, callback_parameters, kind) })
    else {
        return;
    };
    let Ok(lease) = context
        .session
        .begin_callback(notification.info().generation())
    else {
        return;
    };
    context.session.record_accepted_callback();
    let Ok(request) = WindowsCallbackRequest::observation(notification, lease) else {
        return;
    };
    match context.ingress.try_send(request) {
        CallbackIngressOutcome::Sent => context.session.record_queued_observation(),
        CallbackIngressOutcome::Full(_) => context.session.record_observation_queue_full(),
        CallbackIngressOutcome::Disconnected(_) => context.session.record_receiver_disconnected(),
    }
}

fn handle_fetch_data(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: this handler is reachable only from the registered CFAPI callback. CFAPI keeps both
    // callback structures and all pointer-backed fields readable until the trampoline returns.
    let result = unsafe { snapshot_fetch_data(callback_info, callback_parameters) };
    let Ok((context, snapshot)) = result else {
        // SAFETY: the pointers retain the callback-scoped validity described above. The fallback
        // copies only size-validated scalar keys and range data.
        unsafe {
            fail_fetch_from_raw(
                callback_info,
                callback_parameters,
                STATUS_CLOUD_FILE_INVALID_REQUEST,
            );
        }
        return;
    };
    let lease = match context.session.begin_callback(snapshot.info().generation()) {
        Ok(lease) => lease,
        Err(WindowsCloudFilesError::ConnectionNotAccepting { state }) => {
            context.session.record_closing_rejection();
            let status = if state == SessionState::Closing
                || state == SessionState::Draining
                || state == SessionState::Closed
            {
                STATUS_CLOUD_FILE_PROVIDER_TERMINATED
            } else {
                STATUS_CLOUD_FILE_UNSUCCESSFUL
            };
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to \
                          go; CFAPI times the operation out"
            )]
            let _ = fail_fetch_snapshot(&snapshot, status);
            return;
        }
        Err(_) => {
            context.session.record_invalid_snapshot();
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a CFAPI callback returns nothing, so a failed completion has nowhere to \
                          go; CFAPI times the operation out"
            )]
            let _ = fail_fetch_snapshot(&snapshot, STATUS_CLOUD_FILE_INVALID_REQUEST);
            return;
        }
    };
    context.session.record_accepted_callback();
    let Ok(request) = WindowsCallbackRequest::native_fetch_data(snapshot, lease) else {
        return;
    };
    match context.ingress.try_send(request) {
        CallbackIngressOutcome::Sent => context.session.record_queued_fetch(),
        CallbackIngressOutcome::Full(mut request) => {
            context.session.record_fetch_queue_full();
            fail_fetch_request(&mut request, WindowsFetchDataFailure::InsufficientResources);
        }
        CallbackIngressOutcome::Disconnected(mut request) => {
            context.session.record_receiver_disconnected();
            fail_fetch_request(&mut request, WindowsFetchDataFailure::ProviderTerminated);
        }
    }
}

fn handle_cancel_fetch_data(
    callback_info: *const CF_CALLBACK_INFO,
    callback_parameters: *const CF_CALLBACK_PARAMETERS,
) {
    // SAFETY: this handler is reachable only from the registered CFAPI callback. CFAPI keeps both
    // callback structures and all pointer-backed fields readable until the trampoline returns.
    let Ok((context, snapshot)) =
        (unsafe { snapshot_cancel_fetch_data(callback_info, callback_parameters) })
    else {
        return;
    };
    // Cancellation matching is bounded, lock-local work and must not depend on the observation
    // channel having capacity. The worker owns all remote/backend cancellation effects through the
    // core cancellation handle registered for its waiter.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a CANCEL_FETCH_DATA callback returns nothing: an unmatched cancellation leaves \
                  the fetch to its own completion or watchdog"
    )]
    let _ = context.waiters.cancel(&snapshot);
    let Ok(lease) = context.session.begin_callback(snapshot.info().generation()) else {
        context.session.record_closing_rejection();
        return;
    };
    context.session.record_accepted_callback();
    let Ok(request) = WindowsCallbackRequest::cancel_fetch_data(snapshot, lease) else {
        return;
    };
    match context.ingress.try_send(request) {
        CallbackIngressOutcome::Sent => context.session.record_queued_cancel(),
        CallbackIngressOutcome::Full(_) => context.session.record_cancel_queue_full(),
        CallbackIngressOutcome::Disconnected(_) => context.session.record_receiver_disconnected(),
    }
}
