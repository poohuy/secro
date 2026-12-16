/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{c_char, c_void};
use std::net::SocketAddr;
use std::rc::Rc;

use servo_api::{
    AllowOrDenyRequest, ConsoleLogLevel, DevtoolsConnectionId, Notification, Servo, ServoDelegate,
    ServoError, WebResourceLoad,
};

use crate::delegate::{allow_or_deny_into_c, web_resource_load_into_c};
use crate::types::{
    ServoAllowOrDenyRequest, ServoNotification, ServoWebResourceLoad, console_log_level_to_c,
    format_error, notification_to_c, to_cstring,
};

/// Error codes passed to `ServoServoDelegate::notify_error`.
pub const SERVO_ERROR_CODE_LOST_CONNECTION_WITH_BACKEND: i32 = 0;
pub const SERVO_ERROR_CODE_DEVTOOLS_FAILED_TO_START: i32 = 1;
pub const SERVO_ERROR_CODE_RESPONSE_FAILED_TO_SEND: i32 = 2;
pub const SERVO_ERROR_CODE_WEB_RESOURCE_RESPONSE_FAILED: i32 = 3;

fn error_to_c(error: &ServoError) -> (i32, String) {
    let code = match error {
        ServoError::LostConnectionWithBackend => SERVO_ERROR_CODE_LOST_CONNECTION_WITH_BACKEND,
        ServoError::DevtoolsFailedToStart => SERVO_ERROR_CODE_DEVTOOLS_FAILED_TO_START,
        ServoError::ResponseFailedToSend(_) => SERVO_ERROR_CODE_RESPONSE_FAILED_TO_SEND,
        ServoError::WebResourceResponseFailed(_) => SERVO_ERROR_CODE_WEB_RESOURCE_RESPONSE_FAILED,
    };
    (code, format_error(error))
}

/// The delegate that receives engine-level notifications from `Servo`.
///
/// Function pointers may be `NULL`. Callbacks are invoked on the embedder
/// thread that calls `servo_spin_event_loop`.
///
/// # Ownership
///
/// Allow-or-deny and web-resource-load handles are transferred to the callback
/// and must be consumed exactly once with a response or `*_free` function.
/// Strings and notification structs passed by pointer are valid only during
/// the callback.
///
/// # Safety
///
/// Function pointers and `user_data` must remain valid for as long as the
/// delegate is registered on a `Servo` instance, and must not unwind across
/// the FFI boundary.
#[repr(C)]
pub struct ServoServoDelegate {
    pub user_data: *mut c_void,
    pub notify_error: Option<
        unsafe extern "C" fn(error_code: i32, message: *const c_char, user_data: *mut c_void),
    >,
    pub notify_devtools_server_started:
        Option<unsafe extern "C" fn(port: u16, token: *const c_char, user_data: *mut c_void)>,
    pub request_devtools_connection:
        Option<unsafe extern "C" fn(request: *mut ServoAllowOrDenyRequest, user_data: *mut c_void)>,
    pub request_devtools_connection_from: Option<
        unsafe extern "C" fn(
            peer: *const c_char,
            request: *mut ServoAllowOrDenyRequest,
            user_data: *mut c_void,
        ),
    >,
    pub show_devtools_connection_prompt: Option<
        unsafe extern "C" fn(
            id: *const c_char,
            peer: *const c_char,
            request: *mut ServoAllowOrDenyRequest,
            user_data: *mut c_void,
        ),
    >,
    pub dismiss_devtools_connection_prompt:
        Option<unsafe extern "C" fn(id: *const c_char, user_data: *mut c_void)>,
    pub load_web_resource:
        Option<unsafe extern "C" fn(load: *mut ServoWebResourceLoad, user_data: *mut c_void)>,
    pub show_notification: Option<
        unsafe extern "C" fn(notification: *const ServoNotification, user_data: *mut c_void),
    >,
    pub show_console_message:
        Option<unsafe extern "C" fn(level: i32, message: *const c_char, user_data: *mut c_void)>,
}

impl ServoDelegate for ServoServoDelegate {
    fn notify_error(&self, error: ServoError) {
        let Some(callback) = self.notify_error else {
            return;
        };
        let (code, message) = error_to_c(&error);
        let message = to_cstring(&message);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(code, message.as_ptr(), self.user_data) };
        });
    }

    fn notify_devtools_server_started(&self, port: u16, token: String) {
        let Some(callback) = self.notify_devtools_server_started else {
            return;
        };
        let token = to_cstring(&token);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(port, token.as_ptr(), self.user_data) };
        });
    }

    fn request_devtools_connection(&self, request: AllowOrDenyRequest) {
        let Some(callback) = self.request_devtools_connection else {
            return;
        };
        let request = allow_or_deny_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(request, self.user_data) };
        });
    }

    fn request_devtools_connection_from(&self, peer: SocketAddr, request: AllowOrDenyRequest) {
        if let Some(callback) = self.request_devtools_connection_from {
            let peer = to_cstring(&peer.to_string());
            let request = allow_or_deny_into_c(request);
            crate::catch_unwind_or((), || {
                // SAFETY: The embedder upholds the delegate contract.
                unsafe { callback(peer.as_ptr(), request, self.user_data) };
            });
        } else if let Some(callback) = self.request_devtools_connection {
            let request = allow_or_deny_into_c(request);
            crate::catch_unwind_or((), || {
                // SAFETY: The embedder upholds the delegate contract.
                unsafe { callback(request, self.user_data) };
            });
        }
    }

    fn show_devtools_connection_prompt(
        &self,
        id: DevtoolsConnectionId,
        peer: SocketAddr,
        request: AllowOrDenyRequest,
    ) {
        if let Some(callback) = self.show_devtools_connection_prompt {
            let id = to_cstring(&format!("{id:?}"));
            let peer = to_cstring(&peer.to_string());
            let request = allow_or_deny_into_c(request);
            crate::catch_unwind_or((), || {
                // SAFETY: The embedder upholds the delegate contract.
                unsafe { callback(id.as_ptr(), peer.as_ptr(), request, self.user_data) };
            });
        } else {
            self.request_devtools_connection_from(peer, request);
        }
    }

    fn dismiss_devtools_connection_prompt(&self, id: DevtoolsConnectionId) {
        let Some(callback) = self.dismiss_devtools_connection_prompt else {
            return;
        };
        let id = to_cstring(&format!("{id:?}"));
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(id.as_ptr(), self.user_data) };
        });
    }

    fn load_web_resource(&self, load: WebResourceLoad) {
        let Some(callback) = self.load_web_resource else {
            return;
        };
        let load = web_resource_load_into_c(load);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(load, self.user_data) };
        });
    }

    fn show_notification(&self, notification: Notification) {
        let Some(callback) = self.show_notification else {
            return;
        };
        let notification = notification_to_c(&notification);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&notification.notification, self.user_data) };
        });
    }

    fn show_console_message(&self, level: ConsoleLogLevel, message: String) {
        let Some(callback) = self.show_console_message else {
            return;
        };
        let level = console_log_level_to_c(level) as i32;
        let message = to_cstring(&message);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(level, message.as_ptr(), self.user_data) };
        });
    }
}

/// Registers the engine-level delegate on `servo`. The delegate is copied by
/// value and remains active until replaced or until `servo` is freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_set_delegate(servo: *mut Servo, delegate: ServoServoDelegate) {
    if servo.is_null() {
        crate::set_last_error("servo_set_delegate: null servo");
        return;
    }
    crate::catch_unwind_or((), || {
        // SAFETY: The caller guarantees a valid `Servo` handle.
        let servo = unsafe { &*servo };
        servo.set_delegate(Rc::new(delegate));
    });
}
