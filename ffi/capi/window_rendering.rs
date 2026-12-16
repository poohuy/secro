/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! C bindings for native (`WindowRenderingContext`) and offscreen rendering.

use std::ffi::{c_int, c_ulong, c_void};
use std::num::{NonZeroIsize, NonZeroU32};
use std::ptr::NonNull;
use std::rc::Rc;

use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, AppKitDisplayHandle, AppKitWindowHandle,
    DisplayHandle, DrmDisplayHandle, DrmWindowHandle, GbmDisplayHandle, GbmWindowHandle,
    HaikuDisplayHandle, HaikuWindowHandle, OhosDisplayHandle, OhosNdkWindowHandle,
    OrbitalDisplayHandle, OrbitalWindowHandle, RawDisplayHandle, RawWindowHandle,
    UiKitDisplayHandle, UiKitWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
    WebCanvasWindowHandle, WebDisplayHandle, WebOffscreenCanvasWindowHandle, WebWindowHandle,
    Win32WindowHandle, WinRtWindowHandle, WindowHandle, WindowsDisplayHandle, XcbDisplayHandle,
    XcbWindowHandle, XlibDisplayHandle, XlibWindowHandle,
};
use servo_api::{OffscreenRenderingContext, WindowRenderingContext};

use crate::refresh_driver::ServoRefreshDriver;
use crate::rendering_context::RenderingContext;

/// Kind discriminants for `ServoRawDisplayHandle`.
pub const SERVO_DISPLAY_HANDLE_KIND_APP_KIT: i32 = 0;
pub const SERVO_DISPLAY_HANDLE_KIND_UI_KIT: i32 = 1;
pub const SERVO_DISPLAY_HANDLE_KIND_ORBITAL: i32 = 2;
pub const SERVO_DISPLAY_HANDLE_KIND_OHOS: i32 = 3;
pub const SERVO_DISPLAY_HANDLE_KIND_XLIB: i32 = 4;
pub const SERVO_DISPLAY_HANDLE_KIND_XCB: i32 = 5;
pub const SERVO_DISPLAY_HANDLE_KIND_WAYLAND: i32 = 6;
pub const SERVO_DISPLAY_HANDLE_KIND_DRM: i32 = 7;
pub const SERVO_DISPLAY_HANDLE_KIND_GBM: i32 = 8;
pub const SERVO_DISPLAY_HANDLE_KIND_WINDOWS: i32 = 9;
pub const SERVO_DISPLAY_HANDLE_KIND_WEB: i32 = 10;
pub const SERVO_DISPLAY_HANDLE_KIND_ANDROID: i32 = 11;
pub const SERVO_DISPLAY_HANDLE_KIND_HAIKU: i32 = 12;

/// Kind discriminants for `ServoRawWindowHandle`.
pub const SERVO_WINDOW_HANDLE_KIND_APP_KIT: i32 = 0;
pub const SERVO_WINDOW_HANDLE_KIND_UI_KIT: i32 = 1;
pub const SERVO_WINDOW_HANDLE_KIND_ORBITAL: i32 = 2;
pub const SERVO_WINDOW_HANDLE_KIND_OHOS_NDK: i32 = 3;
pub const SERVO_WINDOW_HANDLE_KIND_XLIB: i32 = 4;
pub const SERVO_WINDOW_HANDLE_KIND_XCB: i32 = 5;
pub const SERVO_WINDOW_HANDLE_KIND_WAYLAND: i32 = 6;
pub const SERVO_WINDOW_HANDLE_KIND_DRM: i32 = 7;
pub const SERVO_WINDOW_HANDLE_KIND_GBM: i32 = 8;
pub const SERVO_WINDOW_HANDLE_KIND_WIN32: i32 = 9;
pub const SERVO_WINDOW_HANDLE_KIND_WIN_RT: i32 = 10;
pub const SERVO_WINDOW_HANDLE_KIND_WEB: i32 = 11;
pub const SERVO_WINDOW_HANDLE_KIND_WEB_CANVAS: i32 = 12;
pub const SERVO_WINDOW_HANDLE_KIND_WEB_OFFSCREEN_CANVAS: i32 = 13;
pub const SERVO_WINDOW_HANDLE_KIND_ANDROID_NDK: i32 = 14;
pub const SERVO_WINDOW_HANDLE_KIND_HAIKU: i32 = 15;

/// Flat C representation of a `raw-window-handle` display handle.
///
/// Pointer fields must point to the native objects described by
/// `raw-window-handle`. A display handle passed when creating a
/// `ServoWindowRenderingContext` must remain valid until that context is
/// freed; Surfman stores the raw display pointer and reuses it for
/// presentation and teardown.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoRawDisplayHandle {
    pub kind: i32,
    /// Xlib `Display*`, Xcb `xcb_connection_t*`, Wayland `wl_display*`, or
    /// GBM `gbm_device*` depending on `kind`. May be null for Xlib/Xcb to
    /// request the default display.
    pub display: *mut c_void,
    /// Xlib/Xcb screen number.
    pub screen: c_int,
    /// DRM file descriptor.
    pub fd: i32,
}

/// Flat C representation of a `raw-window-handle` window handle.
///
/// Pointer fields must point to the native objects described by
/// `raw-window-handle`. A window handle passed to context creation must remain
/// valid until the context is freed or a later successful
/// `servo_window_rendering_context_set_window` replaces it; a handle passed
/// to `servo_window_rendering_context_set_window` must remain valid until the
/// context is freed or replaced again. Surfman stores these raw handles and
/// uses them during presentation and teardown.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoRawWindowHandle {
    pub kind: i32,
    /// Primary pointer: NSView*, UIView*, orbital window, ANativeWindow*,
    /// wl_surface*, gbm_surface*, CoreWindow*, JS canvas object*, or BWindow*.
    pub handle: *mut c_void,
    /// Secondary pointer: UIViewController* or BDirectWindow*.
    pub handle2: *mut c_void,
    /// Integer handle: Xlib window, XCB window id, Win32 HWND, DRM plane,
    /// or Web window id.
    pub value: u64,
    /// Secondary integer: Xlib/XCB visual id or Win32 HINSTANCE.
    pub value2: u64,
}

fn non_null_pointer(pointer: *mut c_void) -> Result<NonNull<c_void>, &'static str> {
    NonNull::new(pointer).ok_or("native handle pointer must not be null")
}

fn raw_display_handle_from_c(
    display: ServoRawDisplayHandle,
) -> Result<RawDisplayHandle, &'static str> {
    match display.kind {
        SERVO_DISPLAY_HANDLE_KIND_APP_KIT => {
            Ok(RawDisplayHandle::AppKit(AppKitDisplayHandle::new()))
        },
        SERVO_DISPLAY_HANDLE_KIND_UI_KIT => Ok(RawDisplayHandle::UiKit(UiKitDisplayHandle::new())),
        SERVO_DISPLAY_HANDLE_KIND_ORBITAL => {
            Ok(RawDisplayHandle::Orbital(OrbitalDisplayHandle::new()))
        },
        SERVO_DISPLAY_HANDLE_KIND_OHOS => Ok(RawDisplayHandle::Ohos(OhosDisplayHandle::new())),
        SERVO_DISPLAY_HANDLE_KIND_XLIB => Ok(RawDisplayHandle::Xlib(XlibDisplayHandle::new(
            NonNull::new(display.display),
            display.screen,
        ))),
        SERVO_DISPLAY_HANDLE_KIND_XCB => Ok(RawDisplayHandle::Xcb(XcbDisplayHandle::new(
            NonNull::new(display.display),
            display.screen,
        ))),
        SERVO_DISPLAY_HANDLE_KIND_WAYLAND => {
            let display = non_null_pointer(display.display)?;
            Ok(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
                display,
            )))
        },
        SERVO_DISPLAY_HANDLE_KIND_DRM => {
            Ok(RawDisplayHandle::Drm(DrmDisplayHandle::new(display.fd)))
        },
        SERVO_DISPLAY_HANDLE_KIND_GBM => {
            let gbm_device = non_null_pointer(display.display)?;
            Ok(RawDisplayHandle::Gbm(GbmDisplayHandle::new(gbm_device)))
        },
        SERVO_DISPLAY_HANDLE_KIND_WINDOWS => {
            Ok(RawDisplayHandle::Windows(WindowsDisplayHandle::new()))
        },
        SERVO_DISPLAY_HANDLE_KIND_WEB => Ok(RawDisplayHandle::Web(WebDisplayHandle::new())),
        SERVO_DISPLAY_HANDLE_KIND_ANDROID => {
            Ok(RawDisplayHandle::Android(AndroidDisplayHandle::new()))
        },
        SERVO_DISPLAY_HANDLE_KIND_HAIKU => Ok(RawDisplayHandle::Haiku(HaikuDisplayHandle::new())),
        _ => Err("unknown display handle kind"),
    }
}

fn raw_window_handle_from_c(window: ServoRawWindowHandle) -> Result<RawWindowHandle, &'static str> {
    match window.kind {
        SERVO_WINDOW_HANDLE_KIND_APP_KIT => {
            let ns_view = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::AppKit(AppKitWindowHandle::new(ns_view)))
        },
        SERVO_WINDOW_HANDLE_KIND_UI_KIT => {
            let ui_view = non_null_pointer(window.handle)?;
            let mut handle = UiKitWindowHandle::new(ui_view);
            handle.ui_view_controller = NonNull::new(window.handle2);
            Ok(RawWindowHandle::UiKit(handle))
        },
        SERVO_WINDOW_HANDLE_KIND_ORBITAL => {
            let orbital_window = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::Orbital(OrbitalWindowHandle::new(
                orbital_window,
            )))
        },
        SERVO_WINDOW_HANDLE_KIND_OHOS_NDK => {
            let native_window = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::OhosNdk(OhosNdkWindowHandle::new(
                native_window,
            )))
        },
        SERVO_WINDOW_HANDLE_KIND_XLIB => {
            let mut handle = XlibWindowHandle::new(window.value as c_ulong);
            handle.visual_id = window.value2 as c_ulong;
            Ok(RawWindowHandle::Xlib(handle))
        },
        SERVO_WINDOW_HANDLE_KIND_XCB => {
            let xcb_window = u32::try_from(window.value)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or("XCB window id must be a non-zero 32-bit value")?;
            let visual_id = if window.value2 == 0 {
                None
            } else {
                Some(
                    u32::try_from(window.value2)
                        .ok()
                        .and_then(NonZeroU32::new)
                        .ok_or("XCB visual id must be a non-zero 32-bit value")?,
                )
            };
            let mut handle = XcbWindowHandle::new(xcb_window);
            handle.visual_id = visual_id;
            Ok(RawWindowHandle::Xcb(handle))
        },
        SERVO_WINDOW_HANDLE_KIND_WAYLAND => {
            let surface = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::Wayland(WaylandWindowHandle::new(surface)))
        },
        SERVO_WINDOW_HANDLE_KIND_DRM => {
            let plane = u32::try_from(window.value)
                .map_err(|_| "DRM plane id must fit in a 32-bit unsigned integer")?;
            Ok(RawWindowHandle::Drm(DrmWindowHandle::new(plane)))
        },
        SERVO_WINDOW_HANDLE_KIND_GBM => {
            let gbm_surface = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::Gbm(GbmWindowHandle::new(gbm_surface)))
        },
        SERVO_WINDOW_HANDLE_KIND_WIN32 => {
            let hwnd = isize::try_from(window.value)
                .ok()
                .and_then(NonZeroIsize::new)
                .ok_or("Win32 HWND must be a non-zero value")?;
            let hinstance = if window.value2 == 0 {
                None
            } else {
                Some(
                    isize::try_from(window.value2)
                        .ok()
                        .and_then(NonZeroIsize::new)
                        .ok_or("Win32 HINSTANCE must be a non-zero value")?,
                )
            };
            let mut handle = Win32WindowHandle::new(hwnd);
            handle.hinstance = hinstance;
            Ok(RawWindowHandle::Win32(handle))
        },
        SERVO_WINDOW_HANDLE_KIND_WIN_RT => {
            let core_window = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::WinRt(WinRtWindowHandle::new(core_window)))
        },
        SERVO_WINDOW_HANDLE_KIND_WEB => {
            let id = u32::try_from(window.value)
                .map_err(|_| "Web window id must fit in a 32-bit unsigned integer")?;
            Ok(RawWindowHandle::Web(WebWindowHandle::new(id)))
        },
        SERVO_WINDOW_HANDLE_KIND_WEB_CANVAS => {
            let obj = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::WebCanvas(WebCanvasWindowHandle::new(obj)))
        },
        SERVO_WINDOW_HANDLE_KIND_WEB_OFFSCREEN_CANVAS => {
            let obj = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::WebOffscreenCanvas(
                WebOffscreenCanvasWindowHandle::new(obj),
            ))
        },
        SERVO_WINDOW_HANDLE_KIND_ANDROID_NDK => {
            let a_native_window = non_null_pointer(window.handle)?;
            Ok(RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(
                a_native_window,
            )))
        },
        SERVO_WINDOW_HANDLE_KIND_HAIKU => {
            let b_window = non_null_pointer(window.handle)?;
            let mut handle = HaikuWindowHandle::new(b_window);
            handle.b_direct_window = NonNull::new(window.handle2);
            Ok(RawWindowHandle::Haiku(handle))
        },
        _ => Err("unknown window handle kind"),
    }
}

/// Opaque handle to a native `WindowRenderingContext`.
///
/// # Thread safety
///
/// This handle is not thread-safe: it wraps an `Rc<WindowRenderingContext>`
/// with interior mutability and must only be used from the thread that created
/// it. Cross-thread or concurrent use is undefined behavior.
// cbindgen:opaque
pub struct ServoWindowRenderingContext {
    pub(crate) inner: Rc<WindowRenderingContext>,
}

fn validate_size(width: u32, height: u32, function: &'static str) -> bool {
    if width == 0 || height == 0 {
        crate::set_last_error_args(format_args!("{function}: dimensions must be at least 1x1"));
        return false;
    }
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        crate::set_last_error_args(format_args!(
            "{function}: dimensions must fit in a signed 32-bit integer (at most {})",
            i32::MAX
        ));
        return false;
    }
    true
}

/// Creates a native window rendering context for the given raw display and
/// window handles.
///
/// # Safety
///
/// The caller must ensure that the native objects referenced by `display`
/// remain valid until the returned context is freed, that the native object
/// referenced by `window` remains valid until the returned context is freed
/// or a later successful `servo_window_rendering_context_set_window` replaces
/// it, and that `window` describes a native window suitable for OpenGL/GLES
/// surface creation on the current platform. Surfman retains and later uses
/// these raw handles for presentation and teardown. The returned handle must
/// only be used from the calling thread, and calls on it must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_create(
    display: ServoRawDisplayHandle,
    window: ServoRawWindowHandle,
    width: u32,
    height: u32,
) -> *mut ServoWindowRenderingContext {
    if !validate_size(width, height, "servo_window_rendering_context_create") {
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees native handles remain valid for the
        // lifetime of the returned context.
        let result = (|| -> Result<WindowRenderingContext, String> {
            let raw_display =
                raw_display_handle_from_c(display).map_err(|error| error.to_owned())?;
            let raw_window = raw_window_handle_from_c(window).map_err(|error| error.to_owned())?;
            // SAFETY: The raw handles are retained by Surfman and the caller
            // guarantees the underlying native objects outlive the context.
            let display_handle = unsafe { DisplayHandle::borrow_raw(raw_display) };
            let window_handle = unsafe { WindowHandle::borrow_raw(raw_window) };
            WindowRenderingContext::new(
                display_handle,
                window_handle,
                dpi::PhysicalSize::new(width, height),
            )
            .map_err(|error| format!("{error:?}"))
        })();
        match result {
            Ok(context) => Box::into_raw(Box::new(ServoWindowRenderingContext {
                inner: Rc::new(context),
            })),
            Err(error) => {
                log::error!("Failed to create WindowRenderingContext: {error}");
                crate::set_last_error_args(format_args!(
                    "servo_window_rendering_context_create: {error}"
                ));
                std::ptr::null_mut()
            },
        }
    })
}

/// Creates a native window rendering context whose frames are started by
/// `refresh_driver`. The caller retains ownership of `refresh_driver`.
///
/// # Safety
///
/// In addition to the requirements of
/// [`servo_window_rendering_context_create`], `refresh_driver` must be a
/// valid handle previously returned by `servo_refresh_driver_create`. The
/// returned handle must only be used from the calling thread, and calls on it
/// must not overlap.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_create_with_refresh_driver(
    display: ServoRawDisplayHandle,
    window: ServoRawWindowHandle,
    width: u32,
    height: u32,
    refresh_driver: *mut ServoRefreshDriver,
) -> *mut ServoWindowRenderingContext {
    if refresh_driver.is_null() {
        crate::set_last_error(
            "servo_window_rendering_context_create_with_refresh_driver: null refresh driver",
        );
        return std::ptr::null_mut();
    }
    if !validate_size(
        width,
        height,
        "servo_window_rendering_context_create_with_refresh_driver",
    ) {
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid refresh driver handle.
        let refresh_driver = unsafe { &*refresh_driver };
        // SAFETY: The caller guarantees native handles remain valid for the
        // lifetime of the returned context.
        let result = (|| -> Result<WindowRenderingContext, String> {
            let raw_display =
                raw_display_handle_from_c(display).map_err(|error| error.to_owned())?;
            let raw_window = raw_window_handle_from_c(window).map_err(|error| error.to_owned())?;
            // SAFETY: The raw handles are retained by Surfman and the caller
            // guarantees the underlying native objects outlive the context.
            let display_handle = unsafe { DisplayHandle::borrow_raw(raw_display) };
            let window_handle = unsafe { WindowHandle::borrow_raw(raw_window) };
            WindowRenderingContext::new_with_refresh_driver(
                display_handle,
                window_handle,
                dpi::PhysicalSize::new(width, height),
                refresh_driver.inner.clone(),
            )
            .map_err(|error| format!("{error:?}"))
        })();
        match result {
            Ok(context) => Box::into_raw(Box::new(ServoWindowRenderingContext {
                inner: Rc::new(context),
            })),
            Err(error) => {
                log::error!("Failed to create WindowRenderingContext: {error}");
                crate::set_last_error_args(format_args!(
                    "servo_window_rendering_context_create_with_refresh_driver: {error}"
                ));
                std::ptr::null_mut()
            },
        }
    })
}

/// Destroys `context` and frees its memory.
///
/// `context` is a handle to a `ServoWindowRenderingContext` object.
/// The ownership of `context` is transferred to the function. The caller
/// must not use or free `context` again.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `context` was previously returned by one of the
///   `servo_window_rendering_context_create*` functions and has not yet been
///   freed nor passed to another API that takes ownership of it.
/// - The call is made from the thread that created `context` and no other
///   call on `context` is running concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_free(
    context: *mut ServoWindowRenderingContext,
) {
    crate::catch_unwind_or((), || {
        if context.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(context) });
    });
}

/// Consumes a `ServoWindowRenderingContext` and returns a generic
/// `RenderingContext` handle for use with the WebView builder.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `context` was previously returned by a
///   `servo_window_rendering_context_create*` function and has not yet been
///   freed nor passed to another API that takes ownership of it.
/// - The call is made from the thread that created `context` and no other
///   call on `context` is running concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_as_rendering_context(
    context: *mut ServoWindowRenderingContext,
) -> *mut RenderingContext {
    if context.is_null() {
        crate::set_last_error("servo_window_rendering_context_as_rendering_context: null context");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The handle is consumed exactly once by contract.
        let context = unsafe { Box::from_raw(context) };
        let inner: Rc<dyn servo_api::RenderingContext> = context.inner.clone();
        Box::into_raw(Box::new(RenderingContext { inner }))
    })
}

/// Detaches the native window from the rendering context. Returns 0 on
/// success, or -1 on error (see `servo_last_error()`), including when no
/// window is currently attached. On success the attached surface is destroyed
/// and the reported size is reset to 0x0.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `context` is a valid handle previously returned by a
///   `servo_window_rendering_context_create*` function and has not yet been
///   freed nor consumed by another API.
/// - The call is made from the thread that created `context` and no other
///   call on `context` is running concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_take_window(
    context: *mut ServoWindowRenderingContext,
) -> i32 {
    if context.is_null() {
        crate::set_last_error("servo_window_rendering_context_take_window: null context");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let context = unsafe { &*context };
        match context.inner.take_window() {
            Ok(()) => 0,
            Err(error) => {
                crate::set_last_error_args(format_args!(
                    "servo_window_rendering_context_take_window: {error:?}"
                ));
                -1
            },
        }
    })
}

/// Replaces the native window and resizes the rendering context. On success
/// the previous surface is destroyed and the size is updated. On failure the
/// previous window and size are restored when surfman can roll back; if the
/// new surface cannot be unbound, it remains attached and the reported size is
/// updated to match it even though `-1` is returned.
///
/// # Safety
///
/// The caller must ensure that the native objects referenced by `window`
/// remain valid until this context is freed or another successful
/// `servo_window_rendering_context_set_window` replaces them. The previous
/// window's native objects must remain valid while they are attached, including
/// when this call fails. The call is made from the thread that created
/// `context` and no other call on `context` is running concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_set_window(
    context: *mut ServoWindowRenderingContext,
    window: ServoRawWindowHandle,
    width: u32,
    height: u32,
) -> i32 {
    if context.is_null() {
        crate::set_last_error("servo_window_rendering_context_set_window: null context");
        return -1;
    }
    if !validate_size(width, height, "servo_window_rendering_context_set_window") {
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        let raw_window = match raw_window_handle_from_c(window) {
            Ok(raw_window) => raw_window,
            Err(error) => {
                crate::set_last_error_args(format_args!(
                    "servo_window_rendering_context_set_window: {error}"
                ));
                return -1;
            },
        };
        // SAFETY: The caller guarantees the new window handle remains valid
        // for the lifetime of the context or until replaced again.
        let window_handle = unsafe { WindowHandle::borrow_raw(raw_window) };
        // SAFETY: The caller guarantees a valid handle.
        let context = unsafe { &*context };
        match context
            .inner
            .set_window(window_handle, dpi::PhysicalSize::new(width, height))
        {
            Ok(()) => 0,
            Err(error) => {
                crate::set_last_error_args(format_args!(
                    "servo_window_rendering_context_set_window: {error:?}"
                ));
                -1
            },
        }
    })
}

/// Creates an offscreen rendering context that renders into an FBO tied to
/// `context`. The returned handle owns a reference to the parent window
/// context. Both `width` and `height` must be non-zero. The returned
/// `RenderingContext` handle is single-threaded and must only be used from the
/// calling thread.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `context` is a valid handle previously returned by a
///   `servo_window_rendering_context_create*` function and has not yet been
///   freed nor consumed by another API.
/// - The call is made from the thread that created `context` and no other
///   call on `context` is running concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_window_rendering_context_create_offscreen(
    context: *const ServoWindowRenderingContext,
    width: u32,
    height: u32,
) -> *mut RenderingContext {
    if context.is_null() {
        crate::set_last_error("servo_window_rendering_context_create_offscreen: null context");
        return std::ptr::null_mut();
    }
    if !validate_size(
        width,
        height,
        "servo_window_rendering_context_create_offscreen",
    ) {
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let context = unsafe { &*context };
        let offscreen: OffscreenRenderingContext = context
            .inner
            .offscreen_context(dpi::PhysicalSize::new(width, height));
        Box::into_raw(Box::new(RenderingContext {
            inner: Rc::new(offscreen),
        }))
    })
}
