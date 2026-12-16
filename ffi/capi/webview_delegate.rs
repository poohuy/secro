/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CString, c_char, c_void};

pub use servo_api::LoadStatus;
use servo_api::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, ConsoleLogLevel,
    CreateNewWebViewRequest, Cursor, CursorId, DeviceIntPoint, DeviceIntRect, DeviceIntSize,
    EmbedderControl, EmbedderControlId, InputEventId, InputEventResult, MediaSessionEvent,
    NavigationRequest, PermissionRequest, RegisterOrUnregister, ScreenGeometry, TraversalId,
    WebResourceLoad, WebView, WebViewDelegate,
};
use url::Url;

use crate::delegate::{
    allow_or_deny_into_c, authentication_request_into_c, bluetooth_request_into_c,
    create_new_request_into_c, embedder_control_into_c, navigation_request_into_c,
    permission_request_into_c, web_resource_load_into_c,
};
use crate::input::{ServoInputEventId, input_event_result_to_c};
use crate::types::{
    ServoCursor, ServoMediaSessionEvent, ServoProtocolHandlerRegistration, ServoScreenGeometry,
    accessibility_tree_update_to_c, console_log_level_to_c, control_id_string, cursor_to_c,
    media_session_event_to_c, notification_to_c, to_cstring,
};

/// The delegate that receives notifications about `WebView` events.
///
/// Function pointers may be set to `NULL` for callbacks that are not needed.
/// All callbacks receive the `user_data` pointer from this struct and are
/// invoked on the embedder thread that calls `servo_spin_event_loop`.
///
/// # Ownership
///
/// The `webview` argument passed to each callback is a temporary handle valid
/// only for the duration of the callback. It must not be retained or passed to
/// `servo_webview_free` or any other API that frees or consumes the WebView.
/// Request handles (navigation, permission, authentication, embedder controls,
/// resource loads, ...) are transferred to the callback: the embedder must
/// consume each non-null handle exactly once with one of its response functions
/// or with its `*_free` function. Ignoring the handle of an installed callback
/// leaves the request pending.
///
/// Strings and structs passed by pointer without an explicit handle are owned
/// by Servo and valid only for the duration of the callback.
///
/// # Safety
///
/// Every non-null function pointer must be a valid C ABI function matching the
/// exact signature shown, must remain valid for as long as the delegate is
/// associated with a `WebView`, and must not unwind across the FFI boundary.
/// `user_data` must remain valid for the same duration.
#[repr(C)]
pub struct ServoWebViewDelegate {
    /// An opaque pointer passed to all delegate callbacks. May be `NULL`.
    pub user_data: *mut c_void,

    /// Called when the load status changes. `load_status` is one of the
    /// `SERVO_LOAD_STATUS_*` constants.
    pub notify_load_status_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, load_status: i32, user_data: *mut c_void),
    >,

    /// Called when a new frame is ready to be painted.
    pub notify_new_frame_ready:
        Option<unsafe extern "C" fn(webview: *mut WebView, user_data: *mut c_void)>,

    /// Called when an input event has been handled.
    pub notify_input_event_handled: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            event_id: ServoInputEventId,
            result: u32,
            user_data: *mut c_void,
        ),
    >,

    /// Called to query the screen geometry for the `WebView`. Returning
    /// `has_value = false` lets Servo use default geometry.
    pub screen_geometry: Option<
        unsafe extern "C" fn(webview: *mut WebView, user_data: *mut c_void) -> ServoScreenGeometry,
    >,

    /// Called when the current URL changes. `url` is NUL-terminated UTF-8.
    pub notify_url_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, url: *const c_char, user_data: *mut c_void),
    >,

    /// Called when the page title changes, or is cleared (`NULL`).
    pub notify_page_title_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, title: *const c_char, user_data: *mut c_void),
    >,

    /// Called when the status text changes, or is cleared (`NULL`).
    pub notify_status_text_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, status: *const c_char, user_data: *mut c_void),
    >,

    /// Called when the animating state changes.
    pub notify_animating_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, animating: bool, user_data: *mut c_void),
    >,

    /// Called when the cursor changes.
    pub notify_cursor_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, cursor: ServoCursor, user_data: *mut c_void),
    >,

    /// Called when cached custom cursors have been removed.
    pub notify_custom_cursors_removed: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            cursors: *const u64,
            count: usize,
            user_data: *mut c_void,
        ),
    >,

    /// Called when the favicon changes. Query it with
    /// `servo_webview_favicon_size`.
    pub notify_favicon_changed:
        Option<unsafe extern "C" fn(webview: *mut WebView, user_data: *mut c_void)>,

    /// Called when the navigation history changes. `entries` points to an
    /// array of `count` NUL-terminated UTF-8 URLs.
    pub notify_history_changed: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            entries: *const *const c_char,
            count: usize,
            current: usize,
            user_data: *mut c_void,
        ),
    >,

    /// Called when a history traversal completes. `traversal_id` matches the
    /// string returned by `servo_webview_go_back`/`servo_webview_go_forward`.
    pub notify_traversal_complete: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            traversal_id: *const c_char,
            user_data: *mut c_void,
        ),
    >,

    /// Called when page content closed the `WebView`.
    pub notify_closed: Option<unsafe extern "C" fn(webview: *mut WebView, user_data: *mut c_void)>,

    /// Called when a pipeline crashed. `backtrace` may be `NULL`.
    pub notify_crashed: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            reason: *const c_char,
            backtrace: *const c_char,
            user_data: *mut c_void,
        ),
    >,

    /// Called with media session events.
    pub notify_media_session_event: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            event: *const ServoMediaSessionEvent,
            user_data: *mut c_void,
        ),
    >,

    /// Called when fullscreen state changes.
    pub notify_fullscreen_state_changed: Option<
        unsafe extern "C" fn(webview: *mut WebView, is_fullscreen: bool, user_data: *mut c_void),
    >,

    /// Request navigation permission. The request handle must be consumed with
    /// `servo_navigation_request_allow`/`deny`/`free`.
    pub request_navigation: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            request: *mut crate::types::ServoNavigationRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Request unload permission. Consume with
    /// `servo_allow_or_deny_request_allow`/`deny`/`free`.
    pub request_unload: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            request: *mut crate::types::ServoAllowOrDenyRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Request moving the containing window to (`x`, `y`).
    pub request_move_to:
        Option<unsafe extern "C" fn(webview: *mut WebView, x: i32, y: i32, user_data: *mut c_void)>,

    /// Request (un)registering a protocol handler. `registration` is valid only
    /// for the duration of the callback; consume `request` with the
    /// allow/deny request functions.
    pub request_protocol_handler: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            registration: *const ServoProtocolHandlerRegistration,
            request: *mut crate::types::ServoAllowOrDenyRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Request resizing the containing window.
    pub request_resize_to: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            width: i32,
            height: i32,
            user_data: *mut c_void,
        ),
    >,

    /// Request creating a new auxiliary WebView. Consume the request with
    /// `servo_create_new_webview_request_builder` or
    /// `servo_create_new_webview_request_free`.
    pub request_create_new: Option<
        unsafe extern "C" fn(
            parent: *mut WebView,
            request: *mut crate::types::ServoCreateNewWebViewRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Request a permission. Consume the request with
    /// `servo_permission_request_allow`/`deny`/`free`.
    pub request_permission: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            request: *mut crate::types::ServoPermissionRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Request HTTP authentication credentials. Consume the request with
    /// `servo_authentication_request_authenticate`/`cancel`/`free`.
    pub request_authentication: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            request: *mut crate::types::ServoAuthenticationRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Show a Bluetooth device selection dialog. Consume the request with
    /// `servo_bluetooth_device_selection_pick`/`cancel`/`free`.
    pub show_bluetooth_device_dialog: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            request: *mut crate::types::ServoBluetoothDeviceSelectionRequest,
            user_data: *mut c_void,
        ),
    >,

    /// Show an embedder control (select, color/file picker, IME, simple dialog,
    /// context menu, tooltip). Consume the handle with the corresponding
    /// getters and response/free functions.
    pub show_embedder_control: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            control: *mut crate::types::ServoEmbedderControl,
            user_data: *mut c_void,
        ),
    >,

    /// Hide a previously shown embedder control. `control_id` is the string
    /// returned by `servo_embedder_control_id`.
    pub hide_embedder_control: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            control_id: *const c_char,
            user_data: *mut c_void,
        ),
    >,

    /// Triggered when a web resource is about to be loaded. Consume the handle
    /// with `servo_web_resource_load_intercept` or `servo_web_resource_load_free`.
    pub load_web_resource: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            load: *mut crate::types::ServoWebResourceLoad,
            user_data: *mut c_void,
        ),
    >,

    /// Request to display a notification. The notification pointer is valid
    /// only during the callback.
    pub show_notification: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            notification: *const crate::types::ServoNotification,
            user_data: *mut c_void,
        ),
    >,

    /// Report a console message. `message` is NUL-terminated UTF-8.
    pub show_console_message: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            level: i32,
            message: *const c_char,
            user_data: *mut c_void,
        ),
    >,

    /// Called with an accessibility tree update. The update pointer is valid
    /// only during the callback.
    pub notify_accessibility_tree_update: Option<
        unsafe extern "C" fn(
            webview: *mut WebView,
            update: *const crate::types::ServoAccessibilityTreeUpdate,
            user_data: *mut c_void,
        ),
    >,
}

impl WebViewDelegate for ServoWebViewDelegate {
    fn screen_geometry(&self, mut webview: WebView) -> Option<ScreenGeometry> {
        let callback = self.screen_geometry?;
        let raw = crate::catch_unwind_or(ServoScreenGeometry::none(), || {
            // SAFETY: The embedder is assumed to uphold the safety requirements of the
            // `ServoWebViewDelegate` struct.
            unsafe { callback(&mut webview as *mut WebView, self.user_data) }
        });
        if !raw.has_value {
            return None;
        }
        Some(ScreenGeometry {
            size: DeviceIntSize::new(raw.width, raw.height),
            available_size: DeviceIntSize::new(raw.available_width, raw.available_height),
            window_rect: DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::new(raw.window_x, raw.window_y),
                DeviceIntSize::new(raw.window_width, raw.window_height),
            ),
        })
    }

    fn notify_url_changed(&self, mut webview: WebView, url: Url) {
        let Some(callback) = self.notify_url_changed else {
            return;
        };
        let url = to_cstring(url.as_str());
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, url.as_ptr(), self.user_data) };
        });
    }

    fn notify_page_title_changed(&self, mut webview: WebView, title: Option<String>) {
        let Some(callback) = self.notify_page_title_changed else {
            return;
        };
        let title = title.map(|title| to_cstring(&title));
        let title_ptr = title
            .as_ref()
            .map_or(std::ptr::null(), |title| title.as_ptr());
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, title_ptr, self.user_data) };
        });
    }

    fn notify_status_text_changed(&self, mut webview: WebView, status: Option<String>) {
        let Some(callback) = self.notify_status_text_changed else {
            return;
        };
        let status = status.map(|status| to_cstring(&status));
        let status_ptr = status
            .as_ref()
            .map_or(std::ptr::null(), |status| status.as_ptr());
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, status_ptr, self.user_data) };
        });
    }

    fn notify_animating_changed(&self, mut webview: WebView, animating: bool) {
        let Some(callback) = self.notify_animating_changed else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, animating, self.user_data) };
        });
    }

    fn notify_load_status_changed(&self, mut webview: WebView, load_status: LoadStatus) {
        let Some(callback) = self.notify_load_status_changed else {
            return;
        };
        let load_status = load_status as _;
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, load_status, self.user_data) };
        });
    }

    fn notify_cursor_changed(&self, mut webview: WebView, cursor: Cursor) {
        let Some(callback) = self.notify_cursor_changed else {
            return;
        };
        let cursor = cursor_to_c(cursor);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, cursor, self.user_data) };
        });
    }

    fn notify_custom_cursors_removed(&self, mut webview: WebView, cursors: &[CursorId]) {
        let Some(callback) = self.notify_custom_cursors_removed else {
            return;
        };
        let ids: Vec<u64> = cursors
            .iter()
            .map(|cursor| ((cursor.namespace_id.0 as u64) << 32) | cursor.index.0.get() as u64)
            .collect();
        let count = ids.len();
        let ptr = if ids.is_empty() {
            std::ptr::null()
        } else {
            ids.as_ptr()
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, ptr, count, self.user_data) };
        });
    }

    fn notify_favicon_changed(&self, mut webview: WebView) {
        let Some(callback) = self.notify_favicon_changed else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, self.user_data) };
        });
    }

    fn notify_new_frame_ready(&self, mut webview: WebView) {
        let Some(callback) = self.notify_new_frame_ready else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, self.user_data) };
        });
    }

    fn notify_history_changed(&self, mut webview: WebView, entries: Vec<Url>, current: usize) {
        let Some(callback) = self.notify_history_changed else {
            return;
        };
        let strings: Vec<CString> = entries.iter().map(|url| to_cstring(url.as_str())).collect();
        let pointers: Vec<*const c_char> = strings.iter().map(|url| url.as_ptr()).collect();
        let count = pointers.len();
        let ptr = if pointers.is_empty() {
            std::ptr::null()
        } else {
            pointers.as_ptr()
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    ptr,
                    count,
                    current,
                    self.user_data,
                )
            };
        });
    }

    fn notify_traversal_complete(&self, mut webview: WebView, traversal_id: TraversalId) {
        let Some(callback) = self.notify_traversal_complete else {
            return;
        };
        let id = to_cstring(&format!("{traversal_id:?}"));
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, id.as_ptr(), self.user_data) };
        });
    }

    fn notify_closed(&self, mut webview: WebView) {
        let Some(callback) = self.notify_closed else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, self.user_data) };
        });
    }

    fn notify_input_event_handled(
        &self,
        mut webview: WebView,
        event_id: InputEventId,
        result: InputEventResult,
    ) {
        let Some(callback) = self.notify_input_event_handled else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    event_id.into(),
                    input_event_result_to_c(result),
                    self.user_data,
                )
            };
        });
    }

    fn notify_crashed(&self, mut webview: WebView, reason: String, backtrace: Option<String>) {
        let Some(callback) = self.notify_crashed else {
            return;
        };
        let reason = to_cstring(&reason);
        let backtrace = backtrace.map(|backtrace| to_cstring(&backtrace));
        let backtrace_ptr = backtrace
            .as_ref()
            .map_or(std::ptr::null(), |backtrace| backtrace.as_ptr());
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    reason.as_ptr(),
                    backtrace_ptr,
                    self.user_data,
                )
            };
        });
    }

    fn notify_media_session_event(&self, mut webview: WebView, event: MediaSessionEvent) {
        let Some(callback) = self.notify_media_session_event else {
            return;
        };
        let converted = media_session_event_to_c(&event);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    &converted.event,
                    self.user_data,
                )
            };
        });
    }

    fn notify_fullscreen_state_changed(&self, mut webview: WebView, is_fullscreen: bool) {
        let Some(callback) = self.notify_fullscreen_state_changed else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, is_fullscreen, self.user_data) };
        });
    }

    fn request_navigation(&self, mut webview: WebView, request: NavigationRequest) {
        let Some(callback) = self.request_navigation else {
            return;
        };
        let request = navigation_request_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, request, self.user_data) };
        });
    }

    fn request_unload(&self, mut webview: WebView, request: AllowOrDenyRequest) {
        let Some(callback) = self.request_unload else {
            return;
        };
        let request = allow_or_deny_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, request, self.user_data) };
        });
    }

    fn request_move_to(&self, mut webview: WebView, point: DeviceIntPoint) {
        let Some(callback) = self.request_move_to else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    point.x,
                    point.y,
                    self.user_data,
                )
            };
        });
    }

    fn request_protocol_handler(
        &self,
        mut webview: WebView,
        registration: servo_api::protocol_handler::ProtocolHandlerRegistration,
        request: AllowOrDenyRequest,
    ) {
        let Some(callback) = self.request_protocol_handler else {
            return;
        };
        let scheme = to_cstring(&registration.scheme);
        let url = to_cstring(registration.url.as_str());
        let registration_c = ServoProtocolHandlerRegistration {
            scheme: scheme.as_ptr(),
            url: url.as_ptr(),
            is_register: matches!(
                registration.register_or_unregister,
                RegisterOrUnregister::Register
            ),
        };
        let request = allow_or_deny_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    &registration_c,
                    request,
                    self.user_data,
                )
            };
        });
    }

    fn request_resize_to(&self, mut webview: WebView, requested_outer_size: DeviceIntSize) {
        let Some(callback) = self.request_resize_to else {
            return;
        };
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    requested_outer_size.width,
                    requested_outer_size.height,
                    self.user_data,
                )
            };
        });
    }

    fn request_create_new(&self, mut parent_webview: WebView, request: CreateNewWebViewRequest) {
        let Some(callback) = self.request_create_new else {
            return;
        };
        let request = create_new_request_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut parent_webview as *mut WebView, request, self.user_data) };
        });
    }

    fn request_permission(&self, mut webview: WebView, request: PermissionRequest) {
        let Some(callback) = self.request_permission else {
            return;
        };
        let request = permission_request_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, request, self.user_data) };
        });
    }

    fn request_authentication(&self, mut webview: WebView, request: AuthenticationRequest) {
        let Some(callback) = self.request_authentication else {
            return;
        };
        let request = authentication_request_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, request, self.user_data) };
        });
    }

    fn show_bluetooth_device_dialog(
        &self,
        mut webview: WebView,
        request: BluetoothDeviceSelectionRequest,
    ) {
        let Some(callback) = self.show_bluetooth_device_dialog else {
            return;
        };
        let request = bluetooth_request_into_c(request);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, request, self.user_data) };
        });
    }

    fn show_embedder_control(&self, mut webview: WebView, embedder_control: EmbedderControl) {
        let Some(callback) = self.show_embedder_control else {
            return;
        };
        let control = embedder_control_into_c(embedder_control);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, control, self.user_data) };
        });
    }

    fn hide_embedder_control(&self, mut webview: WebView, control_id: EmbedderControlId) {
        let Some(callback) = self.hide_embedder_control else {
            return;
        };
        let id = control_id_string(control_id);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, id.as_ptr(), self.user_data) };
        });
    }

    fn load_web_resource(&self, mut webview: WebView, load: WebResourceLoad) {
        let Some(callback) = self.load_web_resource else {
            return;
        };
        let load = web_resource_load_into_c(load);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, load, self.user_data) };
        });
    }

    fn show_notification(&self, mut webview: WebView, notification: servo_api::Notification) {
        let Some(callback) = self.show_notification else {
            return;
        };
        let notification = notification_to_c(&notification);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    &notification.notification,
                    self.user_data,
                )
            };
        });
    }

    fn show_console_message(&self, mut webview: WebView, level: ConsoleLogLevel, message: String) {
        let Some(callback) = self.show_console_message else {
            return;
        };
        let level = console_log_level_to_c(level) as i32;
        let message = to_cstring(&message);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe {
                callback(
                    &mut webview as *mut WebView,
                    level,
                    message.as_ptr(),
                    self.user_data,
                )
            };
        });
    }

    fn notify_accessibility_tree_update(
        &self,
        mut webview: WebView,
        tree_update: servo_api::accesskit::TreeUpdate,
    ) {
        let Some(callback) = self.notify_accessibility_tree_update else {
            return;
        };
        let update = accessibility_tree_update_to_c(&tree_update);
        crate::catch_unwind_or((), || {
            // SAFETY: The embedder upholds the delegate contract.
            unsafe { callback(&mut webview as *mut WebView, &update, self.user_data) };
        });
    }
}
