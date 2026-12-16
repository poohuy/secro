/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Request handle constructors, accessors and response functions used by the
//! C delegate bindings.

use std::ffi::{CStr, c_char, c_int};
use std::path::PathBuf;
use std::ptr;

use http::{HeaderName, HeaderValue, StatusCode};
use servo_api::profile_traits::mem::MemoryReportResult;
use servo_api::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, ContextMenu,
    CreateNewWebViewRequest, EmbedderControl, NavigationRequest, PermissionRequest, SimpleDialog,
    WebResourceLoad, WebResourceResponse,
};

use crate::types::{
    ServoAccessibilityTreeUpdate, ServoAllowOrDenyRequest, ServoAuthenticationRequest,
    ServoBluetoothDeviceSelectionRequest, ServoContextMenuAction, ServoCreateNewWebViewRequest,
    ServoDeviceIntRect, ServoEmbedderControl, ServoEmbedderControlKind,
    ServoInterceptedWebResourceLoad, ServoMemoryReportKind, ServoMemoryReportResult,
    ServoNavigationRequest, ServoPermissionFeature, ServoPermissionRequest, ServoRgbColor,
    ServoSimpleDialogKind, ServoWebResourceLoad, ServoWebResourceResponse, control_id_string,
    control_kind, create_c_string, filter_patterns_to_c, memory_report_kind_to_c, select_option_at,
    select_option_count, to_cstring, to_cstring_bytes,
};

const MAX_INTERCEPTED_BODY_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn navigation_request_into_c(request: NavigationRequest) -> *mut ServoNavigationRequest {
    let url = to_cstring(request.url.as_str());
    Box::into_raw(Box::new(ServoNavigationRequest {
        inner: Some(request),
        url,
    }))
}

pub(crate) fn allow_or_deny_into_c(request: AllowOrDenyRequest) -> *mut ServoAllowOrDenyRequest {
    Box::into_raw(Box::new(ServoAllowOrDenyRequest {
        inner: Some(request),
    }))
}

pub(crate) fn permission_request_into_c(request: PermissionRequest) -> *mut ServoPermissionRequest {
    let (feature, wake_lock_type) = crate::types::feature_to_c(request.feature());
    let origin = request.requesting_origin().map(to_cstring);
    let local_network_message = request
        .local_network_message()
        .map(|message| to_cstring(&message));
    Box::into_raw(Box::new(ServoPermissionRequest {
        inner: Some(request),
        feature,
        wake_lock_type,
        origin,
        local_network_message,
    }))
}

pub(crate) fn authentication_request_into_c(
    request: AuthenticationRequest,
) -> *mut ServoAuthenticationRequest {
    let url = to_cstring(request.url().as_str());
    let for_proxy = request.for_proxy();
    Box::into_raw(Box::new(ServoAuthenticationRequest {
        inner: Some(request),
        url,
        for_proxy,
    }))
}

pub(crate) fn bluetooth_request_into_c(
    request: BluetoothDeviceSelectionRequest,
) -> *mut ServoBluetoothDeviceSelectionRequest {
    let devices = request
        .devices()
        .iter()
        .map(|device| (to_cstring(&device.address), to_cstring(&device.name)))
        .collect();
    Box::into_raw(Box::new(ServoBluetoothDeviceSelectionRequest {
        inner: Some(request),
        devices,
    }))
}

pub(crate) fn create_new_request_into_c(
    request: CreateNewWebViewRequest,
) -> *mut ServoCreateNewWebViewRequest {
    Box::into_raw(Box::new(ServoCreateNewWebViewRequest {
        inner: Some(request),
    }))
}

pub(crate) fn embedder_control_into_c(control: EmbedderControl) -> *mut ServoEmbedderControl {
    Box::into_raw(Box::new(ServoEmbedderControl {
        inner: Some(control),
    }))
}

pub(crate) fn web_resource_load_into_c(load: WebResourceLoad) -> *mut ServoWebResourceLoad {
    let request = load.request();
    let url = to_cstring(request.url.as_str());
    let method = to_cstring(request.method.as_str());
    let destination = to_cstring(request.destination.as_str());
    let referrer = request
        .referrer_url
        .as_ref()
        .map(|url| to_cstring(url.as_str()));
    let headers = request
        .headers
        .iter()
        .map(|(name, value)| {
            (
                to_cstring(name.as_str()),
                to_cstring_bytes(value.as_bytes()),
            )
        })
        .collect();
    let is_for_main_frame = request.is_for_main_frame;
    let is_redirect = request.is_redirect;
    Box::into_raw(Box::new(ServoWebResourceLoad {
        inner: Some(load),
        url,
        method,
        destination,
        referrer,
        headers,
        is_for_main_frame,
        is_redirect,
    }))
}

fn take_request<T>(request: &mut Option<T>) -> Option<T> {
    request.take()
}

/// Cancels a control without applying any pending value. Used by error paths
/// and by `servo_embedder_control_free` so releasing a handle never commits an
/// unsubmitted selection or color.
fn cancel_control(control: EmbedderControl) {
    match control {
        EmbedderControl::SelectElement(select) => select.dismiss(),
        EmbedderControl::ColorPicker(picker) => picker.dismiss(),
        EmbedderControl::FilePicker(picker) => picker.dismiss(),
        EmbedderControl::SimpleDialog(dialog) => dialog.dismiss(),
        EmbedderControl::ContextMenu(menu) => menu.dismiss(),
        EmbedderControl::InputMethod(_) | EmbedderControl::Tooltip(_) => {},
    }
}

// ---------------------------------------------------------------------------
// NavigationRequest
// ---------------------------------------------------------------------------

/// Returns the URL of the navigation request, or `NULL` for a null handle.
/// The returned string is owned by the handle and valid until the handle is
/// consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_navigation_request_url(
    request: *const ServoNavigationRequest,
) -> *const c_char {
    if request.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }.url.as_ptr()
    })
}

/// Allows the navigation request and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_navigation_request_allow(request: *mut ServoNavigationRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.allow();
        }
    });
}

/// Denies the navigation request and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_navigation_request_deny(request: *mut ServoNavigationRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.deny();
        }
    });
}

/// Releases the navigation request without an explicit decision, applying
/// Servo's default behavior (allow).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_navigation_request_free(request: *mut ServoNavigationRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(request) });
    });
}

// ---------------------------------------------------------------------------
// AllowOrDenyRequest
// ---------------------------------------------------------------------------

/// Allows the pending request and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_allow_or_deny_request_allow(request: *mut ServoAllowOrDenyRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.allow();
        }
    });
}

/// Denies the pending request and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_allow_or_deny_request_deny(request: *mut ServoAllowOrDenyRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.deny();
        }
    });
}

/// Releases the request without an explicit decision, applying Servo's
/// default behavior.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_allow_or_deny_request_free(request: *mut ServoAllowOrDenyRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(request) });
    });
}

// ---------------------------------------------------------------------------
// PermissionRequest
// ---------------------------------------------------------------------------

/// Returns the requested `ServoPermissionFeature`, or `UNKNOWN` for a null
/// handle. The `UNKNOWN` value is represented by `-1` in C.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_feature(
    request: *const ServoPermissionRequest,
) -> ServoPermissionFeature {
    if request.is_null() {
        return ServoPermissionFeature::Unknown;
    }
    crate::catch_unwind_or(ServoPermissionFeature::Unknown, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }.feature
    })
}

/// Returns the wake lock type for `ScreenWakeLock` requests (`0` = Screen), or
/// `-1` for other requests and null handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_wake_lock_type(
    request: *const ServoPermissionRequest,
) -> i32 {
    if request.is_null() {
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let handle = unsafe { &*request };
        handle.wake_lock_type.map_or(-1, |kind| kind as i32)
    })
}

/// Returns the verified requesting origin, or `NULL` if unavailable or the
/// handle is null. Valid until the handle is consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_requesting_origin(
    request: *const ServoPermissionRequest,
) -> *const c_char {
    if request.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }
            .origin
            .as_ref()
            .map_or(ptr::null(), |origin| origin.as_ptr())
    })
}

/// Returns the user-facing local network prompt message, or `NULL`.
/// Valid until the handle is consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_local_network_message(
    request: *const ServoPermissionRequest,
) -> *const c_char {
    if request.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }
            .local_network_message
            .as_ref()
            .map_or(ptr::null(), |message| message.as_ptr())
    })
}

/// Grants the requested permission and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_allow(request: *mut ServoPermissionRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.allow();
        }
    });
}

/// Denies the requested permission and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_deny(request: *mut ServoPermissionRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.deny();
        }
    });
}

/// Releases the permission request without an explicit decision, applying the
/// default (deny) behavior.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_permission_request_free(request: *mut ServoPermissionRequest) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(request) });
    });
}

// ---------------------------------------------------------------------------
// AuthenticationRequest
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_authentication_request_url(
    request: *const ServoAuthenticationRequest,
) -> *const c_char {
    if request.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }.url.as_ptr()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_authentication_request_for_proxy(
    request: *const ServoAuthenticationRequest,
) -> bool {
    if request.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }.for_proxy
    })
}

/// Supplies credentials and returns 0 on success, or -1 for null/invalid UTF-8
/// arguments or an invalid handle.
///
/// A `NULL` `request` is not consumed. Any non-`NULL` `request` is consumed on
/// every path, including argument-validation errors; the caller must not use
/// or free it again after this call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_authentication_request_authenticate(
    request: *mut ServoAuthenticationRequest,
    username: *const c_char,
    password: *const c_char,
) -> i32 {
    if request.is_null() {
        crate::set_last_error("servo_authentication_request_authenticate: null request");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The handle is consumed exactly once by contract. Consume it
        // before validating strings so every non-null path frees the handle.
        let mut handle = unsafe { Box::from_raw(request) };
        if username.is_null() || password.is_null() {
            crate::set_last_error("servo_authentication_request_authenticate: null argument");
            return -1;
        }
        // SAFETY: The caller guarantees valid C strings.
        let Ok(username) = (unsafe { CStr::from_ptr(username) }).to_str() else {
            crate::set_last_error(
                "servo_authentication_request_authenticate: invalid UTF-8 username",
            );
            return -1;
        };
        // SAFETY: The caller guarantees valid C strings.
        let Ok(password) = (unsafe { CStr::from_ptr(password) }).to_str() else {
            crate::set_last_error(
                "servo_authentication_request_authenticate: invalid UTF-8 password",
            );
            return -1;
        };
        let Some(inner) = take_request(&mut handle.inner) else {
            crate::set_last_error(
                "servo_authentication_request_authenticate: invalid request handle state",
            );
            return -1;
        };
        inner.authenticate(username.to_owned(), password.to_owned());
        0
    })
}

/// Cancels the authentication request and consumes the handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_authentication_request_cancel(
    request: *mut ServoAuthenticationRequest,
) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(request) });
    });
}

/// Alias for `servo_authentication_request_cancel`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_authentication_request_free(
    request: *mut ServoAuthenticationRequest,
) {
    // SAFETY: Forwarding the same pointer contract.
    unsafe { servo_authentication_request_cancel(request) };
}

// ---------------------------------------------------------------------------
// BluetoothDeviceSelectionRequest
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_bluetooth_device_selection_count(
    request: *const ServoBluetoothDeviceSelectionRequest,
) -> usize {
    if request.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }.devices.len()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_bluetooth_device_selection_address(
    request: *const ServoBluetoothDeviceSelectionRequest,
    index: usize,
) -> *const c_char {
    if request.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }
            .devices
            .get(index)
            .map_or(ptr::null(), |(address, _)| address.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_bluetooth_device_selection_name(
    request: *const ServoBluetoothDeviceSelectionRequest,
    index: usize,
) -> *const c_char {
    if request.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*request }
            .devices
            .get(index)
            .map_or(ptr::null(), |(_, name)| name.as_ptr())
    })
}

/// Picks the device with the given address and returns 0 on success, or -1 on
/// failure.
///
/// A `NULL` `request` is not consumed. Any non-`NULL` `request` is consumed on
/// every path, including argument-validation errors; the caller must not use
/// or free it again after this call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_bluetooth_device_selection_pick(
    request: *mut ServoBluetoothDeviceSelectionRequest,
    address: *const c_char,
) -> i32 {
    if request.is_null() {
        crate::set_last_error("servo_bluetooth_device_selection_pick: null request");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The handle is consumed exactly once by contract. Consume it
        // before validating the address so every non-null path frees the
        // handle.
        let mut handle = unsafe { Box::from_raw(request) };
        if address.is_null() {
            crate::set_last_error("servo_bluetooth_device_selection_pick: null address");
            return -1;
        }
        // SAFETY: The caller guarantees a valid C string.
        let Ok(address) = (unsafe { CStr::from_ptr(address) }).to_str() else {
            crate::set_last_error("servo_bluetooth_device_selection_pick: invalid UTF-8 address");
            return -1;
        };
        let Some(inner) = take_request(&mut handle.inner) else {
            crate::set_last_error(
                "servo_bluetooth_device_selection_pick: invalid request handle state",
            );
            return -1;
        };
        let Some(device) = inner
            .devices()
            .iter()
            .find(|device| device.address == address)
            .cloned()
        else {
            crate::set_last_error("servo_bluetooth_device_selection_pick: unknown device address");
            return -1;
        };
        if inner.pick_device(&device).is_err() {
            crate::set_last_error("servo_bluetooth_device_selection_pick: response channel closed");
            return -1;
        }
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_bluetooth_device_selection_cancel(
    request: *mut ServoBluetoothDeviceSelectionRequest,
) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(request) };
        if let Some(inner) = take_request(&mut handle.inner) {
            let _ = inner.cancel();
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_bluetooth_device_selection_free(
    request: *mut ServoBluetoothDeviceSelectionRequest,
) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(request) });
    });
}

// ---------------------------------------------------------------------------
// CreateNewWebViewRequest
// ---------------------------------------------------------------------------

/// Releases the request without creating a WebView, applying the default
/// behavior (ignore).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_create_new_webview_request_free(
    request: *mut ServoCreateNewWebViewRequest,
) {
    crate::catch_unwind_or((), || {
        if request.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(request) });
    });
}

/// Consumes `request` and creates a WebView builder bound to `context`.
/// Transfers ownership of `context` to the builder. Returns `NULL` on invalid
/// arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_create_new_webview_request_builder(
    request: *mut ServoCreateNewWebViewRequest,
    context: *mut crate::rendering_context::RenderingContext,
) -> *mut crate::webview::ServoWebViewBuilder {
    // SAFETY: The handles are consumed exactly once by contract.
    unsafe { crate::webview::create_builder_from_request(request, context) }
}

// ---------------------------------------------------------------------------
// EmbedderControl
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_kind(
    control: *const ServoEmbedderControl,
) -> ServoEmbedderControlKind {
    if control.is_null() {
        return ServoEmbedderControlKind::Unknown;
    }
    crate::catch_unwind_or(ServoEmbedderControlKind::Unknown, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        control
            .inner
            .as_ref()
            .map_or(ServoEmbedderControlKind::Unknown, control_kind)
    })
}

/// Returns an allocated opaque identifier string for the control. The caller
/// owns the string and must free it with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_id(
    control: *const ServoEmbedderControl,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        control.inner.as_ref().map_or(ptr::null_mut(), |inner| {
            create_c_string(control_id_string(inner.id()).to_str().unwrap_or(""))
        })
    })
}

fn control_position(control: &EmbedderControl) -> Option<ServoDeviceIntRect> {
    let rect = match control {
        EmbedderControl::SelectElement(select) => select.position(),
        EmbedderControl::ColorPicker(picker) => picker.position(),
        EmbedderControl::InputMethod(input_method) => input_method.position(),
        EmbedderControl::ContextMenu(menu) => menu.position(),
        EmbedderControl::FilePicker(_)
        | EmbedderControl::SimpleDialog(_)
        | EmbedderControl::Tooltip(_) => {
            return None;
        },
    };
    Some(ServoDeviceIntRect {
        x: rect.min.x,
        y: rect.min.y,
        width: rect.width(),
        height: rect.height(),
    })
}

/// Writes the control position to `rect` if available. Returns true on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_position(
    control: *const ServoEmbedderControl,
    rect: *mut ServoDeviceIntRect,
) -> bool {
    if control.is_null() || rect.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let control = unsafe { &*control };
        let Some(position) = control.inner.as_ref().and_then(control_position) else {
            return false;
        };
        // SAFETY: `rect` is non-null and writable by contract.
        unsafe { rect.write(position) };
        true
    })
}

// Select element getters and response functions.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_option_count(
    control: *const ServoEmbedderControl,
) -> usize {
    if control.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => select_option_count(select.options()),
            _ => 0,
        }
    })
}

/// Returns an allocated label for the option at `index`, or `NULL`.
/// The caller must free the returned string with `servo_string_free()` or
/// `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_option_label(
    control: *const ServoEmbedderControl,
    index: usize,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => {
                select_option_at(select.options(), index)
                    .map_or(ptr::null_mut(), |(label, _, _)| create_c_string(label))
            },
            _ => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_option_disabled(
    control: *const ServoEmbedderControl,
    index: usize,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => {
                select_option_at(select.options(), index).is_some_and(|(_, disabled, _)| disabled)
            },
            _ => false,
        }
    })
}

/// Returns an allocated group label for the option at `index`, or `NULL`. The
/// caller must free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_option_group(
    control: *const ServoEmbedderControl,
    index: usize,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => {
                select_option_at(select.options(), index)
                    .and_then(|(_, _, group)| group)
                    .map_or(ptr::null_mut(), create_c_string)
            },
            _ => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_allow_multiple(
    control: *const ServoEmbedderControl,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => select.allow_select_multiple(),
            _ => false,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_selected_count(
    control: *const ServoEmbedderControl,
) -> usize {
    if control.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => select.selected_options().len(),
            _ => 0,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_selected_index(
    control: *const ServoEmbedderControl,
    index: usize,
) -> isize {
    if control.is_null() {
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::SelectElement(select)) => select
                .selected_options()
                .get(index)
                .map_or(-1, |value| *value as isize),
            _ => -1,
        }
    })
}

/// Sets the selected option indices without consuming the handle.
///
/// Indices are flat option indices as reported by
/// [`servo_embedder_control_select_option_count`] and
/// [`servo_embedder_control_select_option_label`]. Returns 0 on success, or -1
/// for invalid arguments, out-of-range indices, or a non-select control.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_select_set_selected(
    control: *mut ServoEmbedderControl,
    indices: *const usize,
    count: usize,
) -> i32 {
    if control.is_null() || (indices.is_null() && count != 0) {
        crate::set_last_error("servo_embedder_control_select_set_selected: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        if count > 1024 {
            crate::set_last_error(
                "servo_embedder_control_select_set_selected: too many selections",
            );
            return -1;
        }
        // SAFETY: The caller provides `count` valid indices.
        let selected = if count == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(indices, count) }.to_vec()
        };
        // SAFETY: The caller guarantees a valid mutable handle.
        let control = unsafe { &mut *control };
        match control.inner.as_mut() {
            Some(EmbedderControl::SelectElement(select)) => {
                let option_count = select_option_count(select.options());
                if let Some(index) = selected.iter().find(|index| **index >= option_count) {
                    crate::set_last_error_args(format_args!(
                        "servo_embedder_control_select_set_selected: option index {index} out of range (option count {option_count})"
                    ));
                    return -1;
                }
                select.select(selected);
                0
            },
            _ => {
                crate::set_last_error(
                    "servo_embedder_control_select_set_selected: not a select element",
                );
                -1
            },
        }
    })
}

// Color picker getters and response functions.

/// Writes the currently selected color to `color` and returns `true`, or
/// returns `false` when the control is not a color picker or has no color.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_color_current(
    control: *const ServoEmbedderControl,
    color: *mut ServoRgbColor,
) -> bool {
    if control.is_null() || color.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let control = unsafe { &*control };
        let Some(EmbedderControl::ColorPicker(picker)) = control.inner.as_ref() else {
            return false;
        };
        let Some(current) = picker.current_color() else {
            return false;
        };
        // SAFETY: `color` is writable by contract.
        unsafe {
            color.write(ServoRgbColor {
                red: current.red,
                green: current.green,
                blue: current.blue,
            })
        };
        true
    })
}

/// Sets the selected color for a color picker without consuming the handle.
/// Returns 0 on success, or -1 if the handle is null or the control is not a
/// color picker. When `has_color` is `false`, the default color (`#000000`) is
/// selected; use [`servo_embedder_control_dismiss`] to cancel without
/// changing the value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_color_select(
    control: *mut ServoEmbedderControl,
    has_color: bool,
    red: u8,
    green: u8,
    blue: u8,
) -> i32 {
    if control.is_null() {
        crate::set_last_error("servo_embedder_control_color_select: null control");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid mutable handle.
        let control = unsafe { &mut *control };
        match control.inner.as_mut() {
            Some(EmbedderControl::ColorPicker(picker)) => {
                picker.select(has_color.then_some(servo_api::RgbColor { red, green, blue }));
                0
            },
            _ => {
                crate::set_last_error("servo_embedder_control_color_select: not a color picker");
                -1
            },
        }
    })
}

// File picker getters and response functions.

fn file_picker(control: &ServoEmbedderControl) -> Option<&servo_api::FilePicker> {
    match control.inner.as_ref() {
        Some(EmbedderControl::FilePicker(file_picker)) => Some(file_picker),
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_filter_count(
    control: *const ServoEmbedderControl,
) -> usize {
    if control.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        file_picker(control).map_or(0, |picker| picker.filter_patterns().len())
    })
}

/// Returns an allocated filter pattern at `index`, or `NULL`. The caller must
/// free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_filter_pattern(
    control: *const ServoEmbedderControl,
    index: usize,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        let Some(picker) = file_picker(control) else {
            return ptr::null_mut();
        };
        filter_patterns_to_c(picker.filter_patterns())
            .get(index)
            .map_or(ptr::null_mut(), |pattern| {
                create_c_string(pattern.to_str().unwrap_or(""))
            })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_allow_multiple(
    control: *const ServoEmbedderControl,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        file_picker(control).is_some_and(|picker| picker.allow_select_multiple())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_select_directory(
    control: *const ServoEmbedderControl,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        file_picker(control).is_some_and(|picker| picker.select_directory())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_current_path_count(
    control: *const ServoEmbedderControl,
) -> usize {
    if control.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        file_picker(control).map_or(0, |picker| picker.current_paths().len())
    })
}

/// Returns an allocated current path at `index`, or `NULL`.
///
/// Paths are returned as NUL-terminated UTF-8 C strings. A path that is not
/// valid UTF-8 is reported as `NULL` with an error in [`crate::servo_last_error`]
/// instead of being replaced lossily. The caller must free the returned string
/// with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_current_path(
    control: *const ServoEmbedderControl,
    index: usize,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        let Some(picker) = file_picker(control) else {
            return ptr::null_mut();
        };
        picker
            .current_paths()
            .get(index)
            .map_or(ptr::null_mut(), |path| match path.to_str() {
                Some(path) => create_c_string(path),
                None => {
                    crate::set_last_error(
                        "servo_embedder_control_file_current_path: path is not valid UTF-8",
                    );
                    ptr::null_mut()
                },
            })
    })
}

/// Sets the selected file paths without consuming the handle.
///
/// Paths must be NUL-terminated UTF-8 C strings; non-UTF-8 paths are rejected
/// with an error. Returns 0 on success, or -1 on invalid arguments or a
/// non-file-picker control.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_file_select_paths(
    control: *mut ServoEmbedderControl,
    paths: *const *const c_char,
    count: usize,
) -> i32 {
    if control.is_null() || (paths.is_null() && count != 0) {
        crate::set_last_error("servo_embedder_control_file_select_paths: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        if count > 1024 {
            crate::set_last_error("servo_embedder_control_file_select_paths: too many paths");
            return -1;
        }
        let mut selected = Vec::with_capacity(count);
        if count != 0 {
            // SAFETY: The caller provides `count` string pointers.
            let raw_paths = unsafe { std::slice::from_raw_parts(paths, count) };
            for path in raw_paths {
                if path.is_null() {
                    crate::set_last_error("servo_embedder_control_file_select_paths: null path");
                    return -1;
                }
                // SAFETY: Each non-null entry is a C string by contract.
                let Ok(path) = (unsafe { CStr::from_ptr(*path) }).to_str() else {
                    crate::set_last_error(
                        "servo_embedder_control_file_select_paths: invalid UTF-8 path",
                    );
                    return -1;
                };
                selected.push(PathBuf::from(path));
            }
        }
        // SAFETY: The caller guarantees a valid mutable handle.
        let control = unsafe { &mut *control };
        match control.inner.as_mut() {
            Some(EmbedderControl::FilePicker(picker)) => {
                picker.select(&selected);
                0
            },
            _ => {
                crate::set_last_error(
                    "servo_embedder_control_file_select_paths: not a file picker",
                );
                -1
            },
        }
    })
}

// Input method control getters.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_input_method_type(
    control: *const ServoEmbedderControl,
) -> crate::types::ServoInputMethodType {
    if control.is_null() {
        return crate::types::ServoInputMethodType::Text;
    }
    crate::catch_unwind_or(crate::types::ServoInputMethodType::Text, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::InputMethod(input_method)) => {
                crate::types::input_method_type_to_c(input_method.input_method_type())
            },
            _ => crate::types::ServoInputMethodType::Text,
        }
    })
}

/// Returns the current input-method text as an allocated string, or `NULL`.
/// The caller must free the returned string with `servo_string_free()` or
/// `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_input_method_text(
    control: *const ServoEmbedderControl,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::InputMethod(input_method)) => {
                create_c_string(&input_method.text())
            },
            _ => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_input_method_insertion_point(
    control: *const ServoEmbedderControl,
) -> i32 {
    if control.is_null() {
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::InputMethod(input_method)) => input_method
                .insertion_point()
                .map_or(-1, |point| point as i32),
            _ => -1,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_input_method_multiline(
    control: *const ServoEmbedderControl,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::InputMethod(input_method)) => input_method.multiline(),
            _ => false,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_input_method_allow_virtual_keyboard(
    control: *const ServoEmbedderControl,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::InputMethod(input_method)) => {
                input_method.allow_virtual_keyboard()
            },
            _ => false,
        }
    })
}

// Simple dialog getters and response functions.

fn simple_dialog(control: &ServoEmbedderControl) -> Option<&SimpleDialog> {
    match control.inner.as_ref() {
        Some(EmbedderControl::SimpleDialog(dialog)) => Some(dialog),
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_simple_dialog_kind(
    control: *const ServoEmbedderControl,
) -> ServoSimpleDialogKind {
    if control.is_null() {
        return ServoSimpleDialogKind::Alert;
    }
    crate::catch_unwind_or(ServoSimpleDialogKind::Alert, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match simple_dialog(control) {
            Some(SimpleDialog::Alert(_)) => ServoSimpleDialogKind::Alert,
            Some(SimpleDialog::Confirm(_)) => ServoSimpleDialogKind::Confirm,
            Some(SimpleDialog::Prompt(_)) => ServoSimpleDialogKind::Prompt,
            None => ServoSimpleDialogKind::Alert,
        }
    })
}

/// Returns the dialog message as an allocated string, or `NULL`. The caller
/// must free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_simple_dialog_message(
    control: *const ServoEmbedderControl,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        simple_dialog(control).map_or(ptr::null_mut(), |dialog| create_c_string(dialog.message()))
    })
}

/// Returns the prompt's current value as an allocated string, or `NULL`. The
/// caller must free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_simple_dialog_current_value(
    control: *const ServoEmbedderControl,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match simple_dialog(control) {
            Some(SimpleDialog::Prompt(prompt)) => create_c_string(prompt.current_value()),
            _ => ptr::null_mut(),
        }
    })
}

/// Sets the prompt's current value without consuming the handle. Returns 0 on
/// success, or -1 for invalid arguments or a non-prompt dialog.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_simple_dialog_set_current_value(
    control: *mut ServoEmbedderControl,
    value: *const c_char,
) -> i32 {
    if control.is_null() || value.is_null() {
        crate::set_last_error(
            "servo_embedder_control_simple_dialog_set_current_value: null argument",
        );
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid C string.
        let Ok(value) = (unsafe { CStr::from_ptr(value) }).to_str() else {
            crate::set_last_error(
                "servo_embedder_control_simple_dialog_set_current_value: invalid UTF-8 value",
            );
            return -1;
        };
        // SAFETY: The caller guarantees a valid mutable handle.
        let control = unsafe { &mut *control };
        match control.inner.as_mut() {
            Some(EmbedderControl::SimpleDialog(SimpleDialog::Prompt(prompt))) => {
                prompt.set_current_value(value);
                0
            },
            _ => {
                crate::set_last_error(
                    "servo_embedder_control_simple_dialog_set_current_value: not a prompt dialog",
                );
                -1
            },
        }
    })
}

// Context menu getters and response functions.

fn context_menu(control: &ServoEmbedderControl) -> Option<&ContextMenu> {
    match control.inner.as_ref() {
        Some(EmbedderControl::ContextMenu(menu)) => Some(menu),
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_context_menu_item_count(
    control: *const ServoEmbedderControl,
) -> usize {
    if control.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        context_menu(control).map_or(0, |menu| menu.items().len())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_context_menu_item_is_separator(
    control: *const ServoEmbedderControl,
    index: usize,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        context_menu(control).is_some_and(|menu| {
            menu.items()
                .get(index)
                .is_some_and(|item| matches!(item, servo_api::ContextMenuItem::Separator))
        })
    })
}

/// Returns an allocated copy of the context menu item label, or `NULL`. The
/// caller must free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_context_menu_item_label(
    control: *const ServoEmbedderControl,
    index: usize,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        let Some(menu) = context_menu(control) else {
            return ptr::null_mut();
        };
        match menu.items().get(index) {
            Some(servo_api::ContextMenuItem::Item { label, .. }) => create_c_string(label),
            _ => ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_context_menu_item_enabled(
    control: *const ServoEmbedderControl,
    index: usize,
) -> bool {
    if control.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        let Some(menu) = context_menu(control) else {
            return false;
        };
        match menu.items().get(index) {
            Some(servo_api::ContextMenuItem::Item { enabled, .. }) => *enabled,
            _ => false,
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_context_menu_item_action(
    control: *const ServoEmbedderControl,
    index: usize,
    action: *mut ServoContextMenuAction,
) -> bool {
    if control.is_null() || action.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let control = unsafe { &*control };
        let Some(menu) = context_menu(control) else {
            return false;
        };
        let Some(servo_api::ContextMenuItem::Item {
            action: menu_action,
            ..
        }) = menu.items().get(index)
        else {
            return false;
        };
        // SAFETY: `action` is writable by contract.
        unsafe { action.write(crate::types::context_menu_action_to_c(*menu_action)) };
        true
    })
}

/// Selects an action in the context menu and consumes the control handle.
/// Returns 0 on success, or -1 if the handle is null, not a context menu, or
/// the action is invalid.
///
/// A `NULL` `control` is not consumed. Any non-`NULL` `control` is consumed on
/// every path; on error the control is cancelled without applying an action.
/// The caller must not use or free it again after this call returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_context_menu_select(
    control: *mut ServoEmbedderControl,
    action: c_int,
) -> i32 {
    if control.is_null() {
        crate::set_last_error("servo_embedder_control_context_menu_select: null control");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(control) };
        let Some(inner) = take_request(&mut handle.inner) else {
            crate::set_last_error(
                "servo_embedder_control_context_menu_select: invalid control handle state",
            );
            return -1;
        };
        let Some(action) = crate::types::context_menu_action_from_c(action) else {
            cancel_control(inner);
            crate::set_last_error("servo_embedder_control_context_menu_select: invalid action");
            return -1;
        };
        match inner {
            EmbedderControl::ContextMenu(menu) => {
                menu.select(action);
                0
            },
            other => {
                cancel_control(other);
                crate::set_last_error(
                    "servo_embedder_control_context_menu_select: not a context menu",
                );
                -1
            },
        }
    })
}

// Tooltip getter.

/// Returns the tooltip text as an allocated string, or `NULL`. The caller must
/// free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_tooltip_text(
    control: *const ServoEmbedderControl,
) -> *mut c_char {
    if control.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let control = unsafe { &*control };
        match control.inner.as_ref() {
            Some(EmbedderControl::Tooltip(tooltip)) => create_c_string(&tooltip.text),
            _ => ptr::null_mut(),
        }
    })
}

// Generic control response functions.

/// Submits the currently selected value and consumes the control handle.
///
/// Valid for select, color-picker, and file-picker controls. A `NULL` handle
/// is rejected without consuming anything; any non-`NULL` handle is consumed
/// on every path, including when the control has no submit action (the
/// control is then cancelled without applying a value). Returns 0 on success,
/// or -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_submit(control: *mut ServoEmbedderControl) -> i32 {
    if control.is_null() {
        crate::set_last_error("servo_embedder_control_submit: null control");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(control) };
        let Some(inner) = take_request(&mut handle.inner) else {
            crate::set_last_error("servo_embedder_control_submit: invalid control handle state");
            return -1;
        };
        match inner {
            EmbedderControl::SelectElement(select) => {
                select.submit();
                0
            },
            EmbedderControl::ColorPicker(picker) => {
                picker.submit();
                0
            },
            EmbedderControl::FilePicker(picker) => {
                picker.submit();
                0
            },
            other => {
                cancel_control(other);
                crate::set_last_error(
                    "servo_embedder_control_submit: control has no submit action",
                );
                -1
            },
        }
    })
}

/// Cancels/dismisses the control and consumes the handle.
///
/// A `NULL` handle is rejected without consuming anything; any non-`NULL`
/// handle is consumed on every path. For select elements and color pickers,
/// selection/color changes made before this call are discarded and the page
/// value is left unchanged. Confirm and prompt dialogs return their cancel
/// result, and the file picker returns no files. An alert dialog has only an
/// acknowledge action, so dismissing it acknowledges it. Context menus are
/// dismissed with no action. Input-method and tooltip controls are simply
/// released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_dismiss(control: *mut ServoEmbedderControl) -> i32 {
    if control.is_null() {
        crate::set_last_error("servo_embedder_control_dismiss: null control");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(control) };
        let Some(inner) = take_request(&mut handle.inner) else {
            crate::set_last_error("servo_embedder_control_dismiss: invalid control handle state");
            return -1;
        };
        match inner {
            EmbedderControl::SimpleDialog(dialog) => {
                dialog.dismiss();
                0
            },
            EmbedderControl::ContextMenu(menu) => {
                menu.dismiss();
                0
            },
            EmbedderControl::FilePicker(picker) => {
                picker.dismiss();
                0
            },
            EmbedderControl::SelectElement(select) => {
                select.dismiss();
                0
            },
            EmbedderControl::ColorPicker(picker) => {
                picker.dismiss();
                0
            },
            EmbedderControl::InputMethod(_) | EmbedderControl::Tooltip(_) => 0,
        }
    })
}

/// Confirms a simple dialog and consumes the control handle.
///
/// A `NULL` handle is rejected without consuming anything; any non-`NULL`
/// handle is consumed on every path, including when it is not a simple dialog
/// (the control is then cancelled without applying a value). Returns 0 on
/// success, or -1 on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_confirm(control: *mut ServoEmbedderControl) -> i32 {
    if control.is_null() {
        crate::set_last_error("servo_embedder_control_confirm: null control");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(control) };
        let Some(inner) = take_request(&mut handle.inner) else {
            crate::set_last_error("servo_embedder_control_confirm: invalid control handle state");
            return -1;
        };
        match inner {
            EmbedderControl::SimpleDialog(dialog) => {
                dialog.confirm();
                0
            },
            other => {
                cancel_control(other);
                crate::set_last_error("servo_embedder_control_confirm: not a simple dialog");
                -1
            },
        }
    })
}

/// Cancels/releases the control handle without an explicit response and
/// consumes it. Pending select/color/file changes are discarded without
/// changing the page value; dialogs and menus are dismissed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_embedder_control_free(control: *mut ServoEmbedderControl) {
    crate::catch_unwind_or((), || {
        if control.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(control) };
        if let Some(inner) = handle.inner.take() {
            cancel_control(inner);
        }
    });
}

// ---------------------------------------------------------------------------
// WebResourceLoad / WebResourceResponse / InterceptedWebResourceLoad
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_url(
    load: *const ServoWebResourceLoad,
) -> *const c_char {
    if load.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }.url.as_ptr()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_method(
    load: *const ServoWebResourceLoad,
) -> *const c_char {
    if load.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }.method.as_ptr()
    })
}

/// Returns the Fetch request destination token (`""` when there is no
/// destination, otherwise a lowercase ASCII token such as `"document"` or
/// `"script"`), or `NULL` for a null handle. The returned string is valid until
/// the load handle is freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_destination(
    load: *const ServoWebResourceLoad,
) -> *const c_char {
    if load.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }.destination.as_ptr()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_referrer(
    load: *const ServoWebResourceLoad,
) -> *const c_char {
    if load.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }
            .referrer
            .as_ref()
            .map_or(ptr::null(), |referrer| referrer.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_is_for_main_frame(
    load: *const ServoWebResourceLoad,
) -> bool {
    if load.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }.is_for_main_frame
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_is_redirect(
    load: *const ServoWebResourceLoad,
) -> bool {
    if load.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }.is_redirect
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_header_count(
    load: *const ServoWebResourceLoad,
) -> usize {
    if load.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }.headers.len()
    })
}

/// Returns the name of the header at `index` as a NUL-terminated ASCII C
/// string, or `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_header_name(
    load: *const ServoWebResourceLoad,
    index: usize,
) -> *const c_char {
    if load.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }
            .headers
            .get(index)
            .map_or(ptr::null(), |(name, _)| name.as_ptr())
    })
}

/// Returns the value of the header at `index` as a NUL-terminated HTTP byte
/// string, or `NULL`. Header values may contain non-UTF-8 obs-text octets
/// (`0x80..=0xFF`); bytes are returned unchanged. The returned string is owned
/// by the load handle and valid until the load is consumed or freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_header_value(
    load: *const ServoWebResourceLoad,
    index: usize,
) -> *const c_char {
    if load.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*load }
            .headers
            .get(index)
            .map_or(ptr::null(), |(_, value)| value.as_ptr())
    })
}

/// Releases the load without intercepting it, letting the network request
/// continue normally.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_free(load: *mut ServoWebResourceLoad) {
    crate::catch_unwind_or((), || {
        if load.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(load) });
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_response_create(
    url: *const c_char,
) -> *mut ServoWebResourceResponse {
    if url.is_null() {
        crate::set_last_error("servo_web_resource_response_create: null URL");
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid C string.
        let Ok(url) = (unsafe { CStr::from_ptr(url) }).to_str() else {
            crate::set_last_error("servo_web_resource_response_create: invalid UTF-8 URL");
            return ptr::null_mut();
        };
        let Ok(url) = url::Url::parse(url) else {
            crate::set_last_error("servo_web_resource_response_create: invalid URL");
            return ptr::null_mut();
        };
        Box::into_raw(Box::new(ServoWebResourceResponse {
            inner: Some(WebResourceResponse::new(url)),
        }))
    })
}

/// Sets the HTTP status code of an intercepted response.
///
/// Returns `0` on success and `-1` when `response` is null or `status_code`
/// is outside the accepted HTTP status range (`100..=599`). Rejections are
/// recorded in [`crate::servo_last_error`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_response_set_status_code(
    response: *mut ServoWebResourceResponse,
    status_code: u16,
) -> i32 {
    if response.is_null() {
        crate::set_last_error("servo_web_resource_response_set_status_code: null response");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        if !(100..=599).contains(&status_code) {
            crate::set_last_error_args(format_args!(
                "servo_web_resource_response_set_status_code: invalid status code {status_code} (must be 100-599)"
            ));
            return -1;
        }
        let Ok(status_code) = StatusCode::from_u16(status_code) else {
            crate::set_last_error(
                "servo_web_resource_response_set_status_code: invalid status code (must be 100-599)",
            );
            return -1;
        };
        // SAFETY: The caller guarantees a valid mutable handle.
        let response = unsafe { &mut *response };
        let Some(inner) = response.inner.as_mut() else {
            crate::set_last_error(
                "servo_web_resource_response_set_status_code: invalid response handle state",
            );
            return -1;
        };
        inner.status_code = status_code;
        0
    })
}

/// Sets the HTTP reason phrase of an intercepted response. Returns `0` on
/// success, or `-1` for a null handle, an invalid handle state, or a phrase
/// containing CR/LF characters. The reason phrase is stored as raw bytes; it
/// does not need to be valid UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_response_set_status_message(
    response: *mut ServoWebResourceResponse,
    status_message: *const c_char,
) -> i32 {
    if response.is_null() || status_message.is_null() {
        crate::set_last_error("servo_web_resource_response_set_status_message: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid C string.
        let status_message = unsafe { CStr::from_ptr(status_message) };
        let bytes = status_message.to_bytes();
        if bytes.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
            crate::set_last_error(
                "servo_web_resource_response_set_status_message: status message must not contain CR or LF",
            );
            return -1;
        }
        // SAFETY: The caller guarantees a valid mutable handle.
        let response = unsafe { &mut *response };
        let Some(inner) = response.inner.as_mut() else {
            crate::set_last_error(
                "servo_web_resource_response_set_status_message: invalid response handle state",
            );
            return -1;
        };
        inner.status_message = bytes.to_vec();
        0
    })
}

/// Appends an HTTP header to the intercepted response. Returns 0 on success,
/// or -1 for null arguments, an invalid header name/value, or an invalid
/// handle state. Header values are raw HTTP byte strings and may contain
/// non-UTF-8 obs-text octets (`0x80..=0xFF`); CR/LF and NUL are rejected.
/// Rejections are recorded in [`crate::servo_last_error`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_response_add_header(
    response: *mut ServoWebResourceResponse,
    name: *const c_char,
    value: *const c_char,
) -> i32 {
    if response.is_null() || name.is_null() || value.is_null() {
        crate::set_last_error("servo_web_resource_response_add_header: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid C strings.
        let (name, value) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(value)) };
        let Ok(name) = HeaderName::from_bytes(name.to_bytes()) else {
            crate::set_last_error("servo_web_resource_response_add_header: invalid header name");
            return -1;
        };
        let Ok(value) = HeaderValue::from_bytes(value.to_bytes()) else {
            crate::set_last_error("servo_web_resource_response_add_header: invalid header value");
            return -1;
        };
        // SAFETY: The caller guarantees a valid mutable handle.
        let response = unsafe { &mut *response };
        let Some(inner) = response.inner.as_mut() else {
            crate::set_last_error(
                "servo_web_resource_response_add_header: invalid response handle state",
            );
            return -1;
        };
        inner.headers.append(name, value);
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_response_free(response: *mut ServoWebResourceResponse) {
    crate::catch_unwind_or((), || {
        if response.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(response) });
    });
}

/// Intercepts `load` with `response`, consuming both non-null handles. Returns
/// an intercepted-load handle that must be finished, cancelled or freed, or
/// `NULL` on error.
///
/// A `NULL` handle is not consumed. Any non-`NULL` handle is consumed on every
/// path, including when the other handle is `NULL` or validation fails.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_web_resource_load_intercept(
    load: *mut ServoWebResourceLoad,
    response: *mut ServoWebResourceResponse,
) -> *mut ServoInterceptedWebResourceLoad {
    if load.is_null() && response.is_null() {
        crate::set_last_error("servo_web_resource_load_intercept: null argument");
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: Each non-null handle is consumed exactly once by contract.
        let mut load = (!load.is_null()).then(|| unsafe { Box::from_raw(load) });
        let mut response = (!response.is_null()).then(|| unsafe { Box::from_raw(response) });
        let (Some(load), Some(response)) = (load.as_mut(), response.as_mut()) else {
            crate::set_last_error("servo_web_resource_load_intercept: null argument");
            return ptr::null_mut();
        };
        let (Some(inner_load), Some(inner_response)) = (
            take_request(&mut load.inner),
            take_request(&mut response.inner),
        ) else {
            crate::set_last_error("servo_web_resource_load_intercept: invalid handle state");
            return ptr::null_mut();
        };
        let intercepted = inner_load.intercept(inner_response);
        Box::into_raw(Box::new(ServoInterceptedWebResourceLoad {
            inner: Some(intercepted),
            sent_bytes: 0,
        }))
    })
}

/// Sends body data for an intercepted response. Returns 0 on success, -1 on
/// invalid arguments, an invalid handle state or a body exceeding 32 MiB.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_intercepted_web_resource_load_send_body_data(
    load: *mut ServoInterceptedWebResourceLoad,
    data: *const u8,
    length: usize,
) -> i32 {
    if load.is_null() || (data.is_null() && length != 0) {
        crate::set_last_error("servo_intercepted_web_resource_load_send_body_data: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid mutable handle.
        let load = unsafe { &mut *load };
        let Some(inner) = load.inner.as_mut() else {
            crate::set_last_error(
                "servo_intercepted_web_resource_load_send_body_data: invalid handle state",
            );
            return -1;
        };
        let Some(new_total) = load.sent_bytes.checked_add(length) else {
            crate::set_last_error(
                "servo_intercepted_web_resource_load_send_body_data: body length overflow",
            );
            return -1;
        };
        if new_total > MAX_INTERCEPTED_BODY_BYTES {
            crate::set_last_error(
                "servo_intercepted_web_resource_load_send_body_data: body exceeds 32 MiB limit",
            );
            return -1;
        }
        let chunk = if length == 0 {
            Vec::new()
        } else {
            // SAFETY: `data` points to `length` readable bytes by contract.
            unsafe { std::slice::from_raw_parts(data, length) }.to_vec()
        };
        inner.send_body_data(chunk);
        load.sent_bytes = new_total;
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_intercepted_web_resource_load_finish(
    load: *mut ServoInterceptedWebResourceLoad,
) {
    crate::catch_unwind_or((), || {
        if load.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(load) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.finish();
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_intercepted_web_resource_load_cancel(
    load: *mut ServoInterceptedWebResourceLoad,
) {
    crate::catch_unwind_or((), || {
        if load.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        let mut handle = unsafe { Box::from_raw(load) };
        if let Some(inner) = take_request(&mut handle.inner) {
            inner.cancel();
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_intercepted_web_resource_load_free(
    load: *mut ServoInterceptedWebResourceLoad,
) {
    crate::catch_unwind_or((), || {
        if load.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(load) });
    });
}

// ---------------------------------------------------------------------------
// Accessibility tree update accessors
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_tree_id(
    update: *const ServoAccessibilityTreeUpdate,
) -> *const c_char {
    if update.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*update }.tree_id.as_ptr()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_root(
    update: *const ServoAccessibilityTreeUpdate,
    root: *mut u64,
) -> bool {
    if update.is_null() || root.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let update = unsafe { &*update };
        let Some(value) = update.root else {
            return false;
        };
        // SAFETY: `root` is writable by contract.
        unsafe { root.write(value) };
        true
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_focus(
    update: *const ServoAccessibilityTreeUpdate,
) -> u64 {
    if update.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*update }.focus
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_node_count(
    update: *const ServoAccessibilityTreeUpdate,
) -> usize {
    if update.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*update }.nodes.len()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_node_id(
    update: *const ServoAccessibilityTreeUpdate,
    index: usize,
    node_id: *mut u64,
) -> bool {
    if update.is_null() || node_id.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let update = unsafe { &*update };
        let Some(node) = update.nodes.get(index) else {
            return false;
        };
        // SAFETY: `node_id` is writable by contract.
        unsafe { node_id.write(node.id) };
        true
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_node_role(
    update: *const ServoAccessibilityTreeUpdate,
    index: usize,
) -> *const c_char {
    if update.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        let update = unsafe { &*update };
        update
            .nodes
            .get(index)
            .map_or(ptr::null(), |node| node.role.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_node_label(
    update: *const ServoAccessibilityTreeUpdate,
    index: usize,
) -> *const c_char {
    if update.is_null() {
        return ptr::null();
    }
    crate::catch_unwind_or(ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        let update = unsafe { &*update };
        update.nodes.get(index).map_or(ptr::null(), |node| {
            node.label
                .as_ref()
                .map_or(ptr::null(), |label| label.as_ptr())
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_node_bounds(
    update: *const ServoAccessibilityTreeUpdate,
    index: usize,
    x0: *mut f64,
    y0: *mut f64,
    x1: *mut f64,
    y1: *mut f64,
) -> bool {
    if update.is_null() || x0.is_null() || y0.is_null() || x1.is_null() || y1.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let update = unsafe { &*update };
        let Some((min_x, min_y, max_x, max_y)) =
            update.nodes.get(index).and_then(|node| node.bounds)
        else {
            return false;
        };
        // SAFETY: All output pointers are writable by contract.
        unsafe {
            x0.write(min_x);
            y0.write(min_y);
            x1.write(max_x);
            y1.write(max_y);
        }
        true
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_accessibility_tree_update_node_is_hidden(
    update: *const ServoAccessibilityTreeUpdate,
    index: usize,
) -> bool {
    if update.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let update = unsafe { &*update };
        update.nodes.get(index).is_some_and(|node| node.is_hidden)
    })
}

// ---------------------------------------------------------------------------
// Memory report accessors
// ---------------------------------------------------------------------------

fn memory_report_entry(
    result: &MemoryReportResult,
    mut index: usize,
) -> Option<(
    &servo_api::profile_traits::mem::MemoryReport,
    &servo_api::profile_traits::mem::Report,
)> {
    for report in &result.results {
        for entry in &report.reports {
            if index == 0 {
                return Some((report, entry));
            }
            index -= 1;
        }
    }
    None
}

fn memory_report_entry_count(result: &MemoryReportResult) -> usize {
    result
        .results
        .iter()
        .map(|report| report.reports.len())
        .sum()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_free(result: *mut ServoMemoryReportResult) {
    crate::catch_unwind_or((), || {
        if result.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(result) });
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_entry_count(
    result: *const ServoMemoryReportResult,
) -> usize {
    if result.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        memory_report_entry_count(&unsafe { &*result }.inner)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_entry_pid(
    result: *const ServoMemoryReportResult,
    index: usize,
) -> u32 {
    if result.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let result = unsafe { &*result };
        memory_report_entry(&result.inner, index).map_or(0, |(report, _)| report.pid)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_entry_is_main_process(
    result: *const ServoMemoryReportResult,
    index: usize,
) -> bool {
    if result.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        let result = unsafe { &*result };
        memory_report_entry(&result.inner, index).is_some_and(|(report, _)| report.is_main_process)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_entry_kind(
    result: *const ServoMemoryReportResult,
    index: usize,
) -> ServoMemoryReportKind {
    if result.is_null() {
        return ServoMemoryReportKind::NonExplicitSize;
    }
    crate::catch_unwind_or(ServoMemoryReportKind::NonExplicitSize, || {
        // SAFETY: The caller guarantees a valid handle.
        let result = unsafe { &*result };
        memory_report_entry(&result.inner, index)
            .map_or(ServoMemoryReportKind::NonExplicitSize, |(_, entry)| {
                memory_report_kind_to_c(&entry.kind)
            })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_entry_size(
    result: *const ServoMemoryReportResult,
    index: usize,
) -> u64 {
    if result.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let result = unsafe { &*result };
        memory_report_entry(&result.inner, index).map_or(0, |(_, entry)| entry.size as u64)
    })
}

/// Returns the allocated path of the report entry, or `NULL`. The caller must
/// free the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_memory_report_result_entry_path(
    result: *const ServoMemoryReportResult,
    index: usize,
) -> *mut c_char {
    if result.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let result = unsafe { &*result };
        memory_report_entry(&result.inner, index).map_or(ptr::null_mut(), |(_, entry)| {
            create_c_string(&entry.path.join("/"))
        })
    })
}
