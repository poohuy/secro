/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! C bindings for the remaining `WebView` lifecycle, navigation, viewport and
//! accessibility methods.

use std::ffi::{c_char, c_int};
use std::ptr;

use euclid::{Point2D, Vector2D};
use servo_api::{
    CSSPixel, DevicePoint, DeviceVector2D, Scroll, Servo, Theme, WebView, WebViewPoint,
    WebViewVector, accesskit,
};

use crate::types::{
    ServoPixelFormat, ServoScrollKind, ServoTheme, accessibility_action_from_c, create_c_string,
    create_c_string_opt, media_session_action_from_c, pixel_format_to_c,
};

fn theme_from_c(theme: c_int) -> Option<Theme> {
    if theme == ServoTheme::Light as c_int {
        Some(Theme::Light)
    } else if theme == ServoTheme::Dark as c_int {
        Some(Theme::Dark)
    } else {
        None
    }
}

fn scroll_from_c(
    kind: c_int,
    delta_x: f32,
    delta_y: f32,
    page_coordinates: bool,
) -> Option<Scroll> {
    if kind == ServoScrollKind::Start as c_int {
        Some(Scroll::Start)
    } else if kind == ServoScrollKind::End as c_int {
        Some(Scroll::End)
    } else if kind == ServoScrollKind::Delta as c_int {
        let vector = if page_coordinates {
            WebViewVector::Page(Vector2D::<f32, CSSPixel>::new(delta_x, delta_y))
        } else {
            WebViewVector::Device(DeviceVector2D::new(delta_x, delta_y))
        };
        Some(Scroll::Delta(vector))
    } else {
        None
    }
}

/// Returns the current load status as one of the `SERVO_LOAD_STATUS_*`
/// constants, or `-1` for a null handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_load_status(webview: *const WebView) -> i32 {
    if webview.is_null() {
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.load_status() as i32
    })
}

/// Returns the current URL as an allocated NUL-terminated string, or `NULL`
/// when unavailable. The caller must free the returned string with
/// `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_url(webview: *const WebView) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let webview = unsafe { &*webview };
        webview
            .url()
            .map_or(ptr::null_mut(), |url| create_c_string(url.as_str()))
    })
}

/// Returns the page title as an allocated string, or `NULL` when unavailable.
/// The caller must free the string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_page_title(webview: *const WebView) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let webview = unsafe { &*webview };
        create_c_string_opt(webview.page_title().as_deref())
    })
}

/// Returns the status text as an allocated string, or `NULL` when unavailable.
/// The caller must free the string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_status_text(webview: *const WebView) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let webview = unsafe { &*webview };
        create_c_string_opt(webview.status_text().as_deref())
    })
}

/// Writes the viewport size in device pixels to `width` and `height`.
/// Returns 0 on success, or -1 for null arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_get_size(
    webview: *const WebView,
    width: *mut u32,
    height: *mut u32,
) -> i32 {
    if webview.is_null() || width.is_null() || height.is_null() {
        crate::set_last_error("servo_webview_get_size: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid pointers.
        let size = unsafe { &*webview }.size();
        // SAFETY: Both output pointers are writable by contract.
        unsafe {
            width.write(size.width.max(0.0) as u32);
            height.write(size.height.max(0.0) as u32);
        }
        0
    })
}

/// Returns whether the WebView currently has system focus.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_is_focused(webview: *const WebView) -> bool {
    if webview.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.focused()
    })
}

/// Updates the keyboard focus state of the WebView.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_focused(webview: *mut WebView, focused: bool) {
    crate::catch_unwind_or((), || {
        if webview.is_null() {
            return;
        }
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.set_focused(focused);
    });
}

/// Returns whether the WebView is currently animating.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_is_animating(webview: *const WebView) -> bool {
    if webview.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.animating()
    })
}

/// Reloads the currently loaded page.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_reload(webview: *mut WebView) {
    crate::catch_unwind_or((), || {
        if webview.is_null() {
            return;
        }
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.reload();
    });
}

/// Returns whether the WebView can navigate backward in session history.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_can_go_back(webview: *const WebView) -> bool {
    if webview.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.can_go_back()
    })
}

/// Returns whether the WebView can navigate forward in session history.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_can_go_forward(webview: *const WebView) -> bool {
    if webview.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.can_go_forward()
    })
}

/// Navigates backward by `amount` entries and returns the traversal id as an
/// allocated string (free with `servo_string_free()` or `free()`), or `NULL`
/// for a null WebView.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_go_back(
    webview: *mut WebView,
    amount: usize,
) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let traversal_id = unsafe { &*webview }.go_back(amount);
        create_c_string(&format!("{traversal_id:?}"))
    })
}

/// Navigates forward by `amount` entries and returns the traversal id as an
/// allocated string (free with `servo_string_free()` or `free()`), or `NULL`
/// for a null WebView.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_go_forward(
    webview: *mut WebView,
    amount: usize,
) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let traversal_id = unsafe { &*webview }.go_forward(amount);
        create_c_string(&format!("{traversal_id:?}"))
    })
}

/// Makes the WebView visible within its rendering context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_show(webview: *mut WebView) {
    crate::catch_unwind_or((), || {
        if webview.is_null() {
            return;
        }
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.show();
    });
}

/// Hides the WebView within its rendering context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_hide(webview: *mut WebView) {
    crate::catch_unwind_or((), || {
        if webview.is_null() {
            return;
        }
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.hide();
    });
}

/// Notifies the WebView of a system theme change. `theme` must be one of the
/// `SERVO_THEME_*` constants; invalid values are rejected and recorded in
/// `servo_last_error()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_notify_theme_change(webview: *mut WebView, theme: c_int) {
    if webview.is_null() {
        crate::set_last_error("servo_webview_notify_theme_change: null webview");
        return;
    }
    let Some(theme) = theme_from_c(theme) else {
        crate::set_last_error("servo_webview_notify_theme_change: invalid theme value");
        return;
    };
    crate::catch_unwind_or((), || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.notify_theme_change(theme);
    });
}

/// Sets the page zoom (clamped to [0.1, 10.0] by Servo). Non-finite or
/// non-positive values are rejected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_page_zoom(webview: *mut WebView, zoom: f32) -> i32 {
    if webview.is_null() {
        crate::set_last_error("servo_webview_set_page_zoom: null webview");
        return -1;
    }
    if !zoom.is_finite() || zoom <= 0.0 {
        crate::set_last_error("servo_webview_set_page_zoom: zoom must be finite and positive");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.set_page_zoom(zoom);
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_page_zoom(webview: *const WebView) -> f32 {
    if webview.is_null() {
        return 1.0;
    }
    crate::catch_unwind_or(1.0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.page_zoom()
    })
}

/// Adjusts pinch zoom by `delta` around (`x`, `y`) in device pixels.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_adjust_pinch_zoom(
    webview: *mut WebView,
    delta: f32,
    x: f32,
    y: f32,
) -> i32 {
    if webview.is_null() {
        crate::set_last_error("servo_webview_adjust_pinch_zoom: null webview");
        return -1;
    }
    if !delta.is_finite() || !x.is_finite() || !y.is_finite() {
        crate::set_last_error("servo_webview_adjust_pinch_zoom: non-finite argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.adjust_pinch_zoom(delta, DevicePoint::new(x, y));
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_pinch_zoom(webview: *const WebView) -> f32 {
    if webview.is_null() {
        return 1.0;
    }
    crate::catch_unwind_or(1.0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.pinch_zoom()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_device_pixels_per_css_pixel(webview: *const WebView) -> f32 {
    if webview.is_null() {
        return 1.0;
    }
    crate::catch_unwind_or(1.0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.device_pixels_per_css_pixel().get()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_exit_fullscreen(webview: *mut WebView) {
    crate::catch_unwind_or((), || {
        if webview.is_null() {
            return;
        }
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.exit_fullscreen();
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_clear_session_history(webview: *mut WebView) {
    crate::catch_unwind_or((), || {
        if webview.is_null() {
            return;
        }
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.clear_session_history();
    });
}

/// Notifies the WebView of a scroll event. `kind` must be a `ServoScrollKind`.
/// For `DELTA`, `delta_x`/`delta_y` and coordinates (`x`, `y`) are in CSS
/// pixels when `page_coordinates` is true, otherwise in device pixels.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_notify_scroll_event(
    webview: *mut WebView,
    kind: c_int,
    delta_x: f32,
    delta_y: f32,
    x: f32,
    y: f32,
    page_coordinates: bool,
) -> i32 {
    if webview.is_null() {
        crate::set_last_error("servo_webview_notify_scroll_event: null webview");
        return -1;
    }
    if !delta_x.is_finite() || !delta_y.is_finite() || !x.is_finite() || !y.is_finite() {
        crate::set_last_error("servo_webview_notify_scroll_event: non-finite argument");
        return -1;
    }
    let Some(scroll) = scroll_from_c(kind, delta_x, delta_y, page_coordinates) else {
        crate::set_last_error("servo_webview_notify_scroll_event: invalid scroll kind");
        return -1;
    };
    crate::catch_unwind_or(-1, || {
        let point = if page_coordinates {
            WebViewPoint::Page(Point2D::<f32, CSSPixel>::new(x, y))
        } else {
            WebViewPoint::Device(DevicePoint::new(x, y))
        };
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.notify_scroll_event(scroll, point);
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_notify_media_session_action(
    webview: *mut WebView,
    action: c_int,
) -> i32 {
    if webview.is_null() {
        crate::set_last_error("servo_webview_notify_media_session_action: null webview");
        return -1;
    }
    let Some(action) = media_session_action_from_c(action) else {
        crate::set_last_error(
            "servo_webview_notify_media_session_action: invalid media session action",
        );
        return -1;
    };
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*webview }.notify_media_session_action_event(action);
        0
    })
}

/// Activates or deactivates accessibility for the WebView. Returns a newly
/// allocated tree id string when one is available (free with
/// `servo_string_free()` or `free()`), otherwise `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_accessibility_active(
    webview: *mut WebView,
    active: bool,
) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let tree_id = unsafe { &*webview }.set_accessibility_active(active);
        tree_id.map_or(ptr::null_mut(), |id| create_c_string(&id.0.to_string()))
    })
}

/// Returns the current accessibility tree id as an allocated string, or
/// `NULL`. The caller must free the returned string with
/// `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_accessibility_tree_id(
    webview: *const WebView,
) -> *mut c_char {
    if webview.is_null() {
        return ptr::null_mut();
    }
    crate::catch_unwind_or(ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let tree_id = unsafe { &*webview }.accesskit_tree_id();
        tree_id.map_or(ptr::null_mut(), |id| create_c_string(&id.0.to_string()))
    })
}

/// Forwards an accessibility action to the Servo instance. `tree_id` is the
/// string obtained from `servo_webview_accessibility_tree_id` or
/// `servo_accessibility_tree_update_tree_id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_forward_accessibility_action(
    servo: *mut Servo,
    tree_id: *const c_char,
    node_id: u64,
    action: c_int,
) -> i32 {
    if servo.is_null() || tree_id.is_null() {
        crate::set_last_error("servo_forward_accessibility_action: null argument");
        return -1;
    }
    let Some(action) = accessibility_action_from_c(action) else {
        crate::set_last_error("servo_forward_accessibility_action: invalid accessibility action");
        return -1;
    };
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid C string.
        let Ok(tree_id) = (unsafe { std::ffi::CStr::from_ptr(tree_id) }).to_str() else {
            crate::set_last_error("servo_forward_accessibility_action: invalid UTF-8 tree id");
            return -1;
        };
        let Ok(uuid) = accesskit::Uuid::parse_str(tree_id) else {
            crate::set_last_error("servo_forward_accessibility_action: invalid tree id");
            return -1;
        };
        let request = accesskit::ActionRequest {
            action,
            target_tree: accesskit::TreeId(uuid),
            target_node: accesskit::NodeId(node_id),
            data: None,
        };
        // SAFETY: The caller guarantees a valid Servo handle.
        unsafe { &*servo }.forward_accessibility_action(request);
        0
    })
}

/// Writes the favicon dimensions to `width` and `height`. Returns false when
/// no favicon is available or arguments are null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_favicon_size(
    webview: *mut WebView,
    width: *mut u32,
    height: *mut u32,
) -> bool {
    if webview.is_null() || width.is_null() || height.is_null() {
        return false;
    }
    crate::catch_unwind_or(false, || {
        // SAFETY: The caller guarantees valid pointers.
        let Some(favicon) = (unsafe { &*webview }).favicon() else {
            return false;
        };
        // SAFETY: Both output pointers are writable by contract.
        unsafe {
            width.write(favicon.width);
            height.write(favicon.height);
        }
        true
    })
}

/// Returns the favicon pixel format, or `UNKNOWN` when no favicon is
/// available.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_favicon_format(webview: *mut WebView) -> ServoPixelFormat {
    if webview.is_null() {
        return ServoPixelFormat::Unknown;
    }
    crate::catch_unwind_or(ServoPixelFormat::Unknown, || {
        // SAFETY: The caller guarantees a valid handle.
        let Some(favicon) = (unsafe { &*webview }).favicon() else {
            return ServoPixelFormat::Unknown;
        };
        pixel_format_to_c(favicon.format)
    })
}

/// Copies unmultiplied favicon pixel bytes into `buffer`. Returns the
/// required byte length (0 when no favicon is available). When `buffer` is
/// null or `capacity` is smaller than the image, nothing is copied.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_copy_favicon(
    webview: *mut WebView,
    buffer: *mut u8,
    capacity: usize,
) -> usize {
    if webview.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let Some(favicon) = (unsafe { &*webview }).favicon() else {
            return 0;
        };
        let bytes = favicon.unmultiply_data();
        if !buffer.is_null() && capacity >= bytes.len() {
            // SAFETY: The caller provides `capacity` writable bytes.
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len()) };
        }
        bytes.len()
    })
}
