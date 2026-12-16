/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CStr, c_void};
use std::os::raw::c_char;
use std::rc::Rc;

use euclid::Scale;
use servo_api::{CreateNewWebViewRequest, Servo, UserContentManager, WebView, WebViewBuilder};

use crate::javascript::{ServoJSValue, ServoJavaScriptEvaluationError};
use crate::rendering_context::RenderingContext;
use crate::webview_delegate::ServoWebViewDelegate;

/// An opaque struct representing a builder object for constructing new
/// `WebView`s.
///
/// Handles to this object can be created using [`servo_webview_builder_create`].
///
/// # Thread safety
///
/// The handle must be used only from the thread that created it.
/// It must also be created on the same thread that created the `Servo`
/// instance passed to `servo_webview_builder_create``.
// cbindgen:opaque
pub struct ServoWebViewBuilder {
    servo: Option<Servo>,
    rendering_context: Rc<dyn servo_api::RenderingContext>,
    url: Option<url::Url>,
    delegate: Option<ServoWebViewDelegate>,
    private: Option<bool>,
    hidpi_scale_factor: Option<f32>,
    user_content_manager: Option<Rc<UserContentManager>>,
    create_request: Option<CreateNewWebViewRequest>,
}

/// Creates a handle to a new `WebViewBuilder` object for the given
/// `servo` instance and rendering context.
///
/// `servo` is a handle to a `Servo` object.
/// The ownership of `servo` remains with the caller after the call.
///
/// `context` is a handle to a `RenderingContext` object.
/// The ownership of `context` is transferred to the function.
/// A non-`NULL` `context` is consumed on every path, including when `servo` is
/// `NULL`; the caller must not use or free `context` again. A `NULL` `context`
/// is not consumed.
///
/// Returns a newly allocated `ServoWebViewBuilder` handle. The
/// ownership of the returned handle is transferred to the caller, who
/// must free it with [`servo_webview_builder_free`] or consume it by
/// passing it to `servo_webview_builder_build`.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `servo` is a non-null pointer to a `Servo` instance previously
///   returned by `servo_builder_build` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `context` is a non-null pointer to a `RenderingContext` previously
///   returned by `servo_rendering_context_create_software`,
///   `servo_rendering_context_create_software_with_refresh_driver`,
///   `servo_window_rendering_context_as_rendering_context`, or
///   `servo_window_rendering_context_create_offscreen`, and has not yet
///   been freed nor passed to another API that takes ownership of it.
/// - The call is made from the same thread that created `servo` and
///   `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_create(
    servo: *mut Servo,
    context: *mut RenderingContext,
) -> *mut ServoWebViewBuilder {
    if servo.is_null() && context.is_null() {
        crate::set_last_error("servo_webview_builder_create: null argument");
        return std::ptr::null_mut();
    }

    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: A non-null `context` is an owned handle consumed on every
        // path by contract, even when `servo` is null.
        let boxed_c_context = (!context.is_null()).then(|| unsafe { Box::from_raw(context) });

        if servo.is_null() {
            drop(boxed_c_context);
            crate::set_last_error("servo_webview_builder_create: null servo");
            return std::ptr::null_mut();
        }

        let Some(boxed_c_context) = boxed_c_context else {
            crate::set_last_error("servo_webview_builder_create: null context");
            return std::ptr::null_mut();
        };

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `servo` documented above.
        let servo = unsafe { &*servo };

        Box::into_raw(Box::new(ServoWebViewBuilder {
            servo: Some(servo.clone()),
            rendering_context: boxed_c_context.inner,
            url: None,
            delegate: None,
            private: None,
            hidpi_scale_factor: None,
            user_content_manager: None,
            create_request: None,
        }))
    })
}

/// Sets the initial URL for the `WebView`.
///
/// `builder` is a handle to a `ServoWebViewBuilder` object.
/// The ownership of `builder` remains with the caller after the call.
///
/// `url` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is rejected (the function returns -1).
/// The ownership of `url` remains with the caller after the call.
///
/// Returns 0 on success, or -1 if the URL could not be parsed.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoWebViewBuilder`
///   previously returned by `servo_webview_builder_create` and has not
///   yet been freed nor passed to another API that takes ownership of
///   it.
/// - `url` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_set_url(
    builder: *mut ServoWebViewBuilder,
    url: *const c_char,
) -> i32 {
    if builder.is_null() || url.is_null() {
        crate::set_last_error("servo_webview_builder_set_url: null argument");
        return -1;
    }

    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        let builder = unsafe { &mut *builder };

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `url` documented above.
        let Ok(url_str) = (unsafe { CStr::from_ptr(url) }).to_str() else {
            crate::set_last_error("servo_webview_builder_set_url: invalid UTF-8 URL");
            return -1;
        };

        match url::Url::parse(url_str) {
            Ok(parsed) => {
                builder.url = Some(parsed);
                0
            },
            Err(error) => {
                crate::set_last_error_args(format_args!(
                    "servo_webview_builder_set_url: invalid URL: {error}"
                ));
                -1
            },
        }
    })
}

/// Sets the delegate that will receive notification for `WebView` events.
///
/// `builder` is a handle to a `ServoWebViewBuilder` object.
/// The ownership of `builder` remains with the caller after the call.
///
/// `delegate` is a `ServoWebViewDelegate` struct with callbacks
/// for the notifications you are interested in.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoWebViewBuilder`
///   previously returned by `servo_webview_builder_create` and has not
///   yet been freed nor passed to another API that takes ownership of
///   it.
/// - `delegate` must uphold the safety requirements documented on the
///   `ServoWebViewDelegate` type.
///
/// Servo copies the delegate's function pointers — they must remain
/// valid for the lifetime of the `WebView` (or until a new delegate is set).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_set_delegate(
    builder: *mut ServoWebViewBuilder,
    delegate: ServoWebViewDelegate,
) {
    if builder.is_null() {
        crate::set_last_error("servo_webview_builder_set_delegate: null builder");
        return;
    }
    crate::catch_unwind_or((), || {
        let builder = unsafe { &mut *builder };
        builder.delegate = Some(delegate);
    });
}

/// Marks the new `WebView` as a private view using isolated storage and
/// network state. Returns 0 on success, or -1 for a null builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_set_private(
    builder: *mut ServoWebViewBuilder,
    private: bool,
) -> i32 {
    if builder.is_null() {
        crate::set_last_error("servo_webview_builder_set_private: null builder");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid mutable handle.
        unsafe { &mut *builder }.private = Some(private);
        0
    })
}

/// Sets the initial HiDPI scale factor for the new `WebView`. The value must
/// be finite and positive. Returns 0 on success, or -1 on invalid input.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_set_hidpi_scale_factor(
    builder: *mut ServoWebViewBuilder,
    scale_factor: f32,
) -> i32 {
    if builder.is_null() {
        crate::set_last_error("servo_webview_builder_set_hidpi_scale_factor: null builder");
        return -1;
    }
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        crate::set_last_error(
            "servo_webview_builder_set_hidpi_scale_factor: scale factor must be finite and positive",
        );
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid mutable handle.
        unsafe { &mut *builder }.hidpi_scale_factor = Some(scale_factor);
        0
    })
}

/// Assigns a user content manager to the new `WebView`. The manager handle
/// remains owned by the caller and can be reused for other WebViews.
/// Returns 0 on success, or -1 for null arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_set_user_content_manager(
    builder: *mut ServoWebViewBuilder,
    manager: *const crate::managers::ServoUserContentManager,
) -> i32 {
    if builder.is_null() || manager.is_null() {
        crate::set_last_error("servo_webview_builder_set_user_content_manager: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid handles.
        let manager = unsafe { &*manager };
        let builder = unsafe { &mut *builder };
        builder.user_content_manager = Some(manager.clone_inner());
        0
    })
}

/// Creates a builder for a WebView requested through `request_create_new`.
///
/// A `NULL` argument is not consumed. Any non-`NULL` `request` or `context`
/// handle is consumed on every path, including validation errors; the caller
/// must not use or free either handle again after this call returns.
pub(crate) unsafe fn create_builder_from_request(
    request: *mut crate::types::ServoCreateNewWebViewRequest,
    context: *mut RenderingContext,
) -> *mut ServoWebViewBuilder {
    if request.is_null() && context.is_null() {
        crate::set_last_error("servo_create_new_webview_request_builder: null argument");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: Each non-null handle is consumed exactly once by contract.
        let mut request = (!request.is_null()).then(|| unsafe { Box::from_raw(request) });
        let context = (!context.is_null()).then(|| unsafe { Box::from_raw(context) });
        let (Some(request), Some(context)) = (request.as_mut(), context) else {
            crate::set_last_error("servo_create_new_webview_request_builder: null argument");
            return std::ptr::null_mut();
        };
        let Some(create_request) = request.inner.take() else {
            crate::set_last_error(
                "servo_create_new_webview_request_builder: invalid request handle state",
            );
            return std::ptr::null_mut();
        };
        let context = *context;
        Box::into_raw(Box::new(ServoWebViewBuilder {
            servo: None,
            rendering_context: context.inner,
            url: None,
            delegate: None,
            private: None,
            hidpi_scale_factor: None,
            user_content_manager: None,
            create_request: Some(create_request),
        }))
    })
}

/// Consumes `builder` and creates a new `WebView` instance.
///
/// `builder` is a handle to a `ServoWebViewBuilder` object.
/// The ownership of `builder` is transferred to the function. The
/// caller must not use or free `builder` again. A non-null `builder` is
/// consumed on every path, including validation failure; a `NULL` builder is
/// rejected without consuming anything.
///
/// Returns a newly allocated `WebView` handle. The ownership of the
/// returned handle is transferred to the caller, who must free it with
/// [`servo_webview_free`].
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoWebViewBuilder`
///   previously returned by `servo_webview_builder_create` and has not
///   yet been freed nor passed to another API that takes ownership of
///   it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_build(
    builder: *mut ServoWebViewBuilder,
) -> *mut WebView {
    if builder.is_null() {
        crate::set_last_error("servo_webview_builder_build: null builder");
        return std::ptr::null_mut();
    }

    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above. We take ownership here.
        let builder = unsafe { Box::from_raw(builder) };
        let ServoWebViewBuilder {
            servo,
            rendering_context,
            url,
            delegate,
            private,
            hidpi_scale_factor,
            user_content_manager,
            create_request,
        } = *builder;

        let mut webview_builder = if let Some(create_request) = create_request {
            create_request.builder(rendering_context)
        } else {
            let Some(servo) = servo.as_ref() else {
                crate::set_last_error("servo_webview_builder_build: builder has no Servo");
                return std::ptr::null_mut();
            };
            WebViewBuilder::new(servo, rendering_context)
        };

        if let Some(url) = url {
            webview_builder = webview_builder.url(url);
        }
        if let Some(private) = private {
            webview_builder = webview_builder.private(private);
        }
        if let Some(scale_factor) = hidpi_scale_factor {
            webview_builder = webview_builder.hidpi_scale_factor(Scale::new(scale_factor));
        }
        if let Some(user_content_manager) = user_content_manager {
            webview_builder = webview_builder.user_content_manager(user_content_manager);
        }
        if let Some(delegate) = delegate {
            webview_builder = webview_builder.delegate(std::rc::Rc::new(delegate));
        }

        Box::into_raw(Box::new(webview_builder.build()))
    })
}

/// Destroys `builder` and frees its memory.
///
/// `builder` is a handle to a `ServoWebViewBuilder` object.
/// The ownership of `builder` is transferred to the function. The
/// caller must not use or free `builder` again.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` was previously returned by `servo_webview_builder_create`
///   and has not yet been freed nor passed to another API that takes
///   ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_builder_free(builder: *mut ServoWebViewBuilder) {
    if builder.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        unsafe {
            let _ = Box::from_raw(builder);
        }
    });
}

/// Paints the contents of the `WebView` to the rendering context's
/// surface.
///
/// Should be called when the embedder receives a
/// [`notify_new_frame_ready`] notification via [`ServoWebViewDelegate`]
/// or when a repaint is needed for other reasons.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_paint(webview: *mut WebView) {
    if webview.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `webview` documented above.
    crate::catch_unwind_or((), || {
        let webview = unsafe { &*webview };

        webview.paint();
    });
}

/// Sets the HiDPI scale factor of the `WebView`: the number of device pixels
/// per CSS pixel, e.g. 2.0 on a display with twice the standard density.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_set_hidpi_scale_factor(
    webview: *mut WebView,
    scale_factor: f32,
) {
    if webview.is_null() {
        crate::set_last_error("servo_webview_set_hidpi_scale_factor: null webview");
        return;
    }
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        crate::set_last_error(
            "servo_webview_set_hidpi_scale_factor: scale factor must be finite and positive",
        );
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `webview` documented above.
        let webview = unsafe { &*webview };

        webview.set_hidpi_scale_factor(Scale::new(scale_factor));
    });
}

/// Gets the HiDPI scale factor of the `WebView`: the number of device
/// pixels per CSS pixel.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_get_hidpi_scale_factor(webview: *mut WebView) -> f32 {
    if webview.is_null() {
        return 1.0;
    }

    crate::catch_unwind_or(1.0, || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `webview` documented above.
        let webview = unsafe { &*webview };

        webview.hidpi_scale_factor().get()
    })
}

/// Resizes the rendering context of the `WebView` to `width` x `height`
/// pixels. Sizes below 1 x 1 are clamped to 1 x 1.
///
/// A `WebView` is always as big as its rendering context, so this also
/// resizes any other `WebView` that uses the same rendering context.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_resize(webview: *mut WebView, width: u32, height: u32) {
    if webview.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `webview` documented above.
    crate::catch_unwind_or((), || {
        let webview = unsafe { &*webview };

        webview.resize(dpi::PhysicalSize::new(width, height));
    });
}

/// Loads the given URL into the `WebView`.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// `url` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is rejected (the function returns -1).
/// The ownership of `url` remains with the caller after the call.
///
/// Returns 0 on success, or -1 if the URL could not be parsed.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - `url` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_load(webview: *mut WebView, url: *const c_char) -> i32 {
    if webview.is_null() || url.is_null() {
        crate::set_last_error("servo_webview_load: null argument");
        return -1;
    }

    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `webview` documented above.
        let webview = unsafe { &*webview };

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `url` documented above.
        let Ok(url_str) = (unsafe { CStr::from_ptr(url) }).to_str() else {
            crate::set_last_error("servo_webview_load: invalid UTF-8 URL");
            return -1;
        };

        match url::Url::parse(url_str) {
            Ok(parsed) => {
                webview.load(parsed);
                0
            },
            Err(error) => {
                crate::set_last_error_args(format_args!(
                    "servo_webview_load: invalid URL: {error}"
                ));
                -1
            },
        }
    })
}

/// Asynchronously takes a screenshot of the full `WebView` viewport.
///
/// The provided `callback` will be invoked with either the image data
/// when the screenshot is ready, or error information if Servo was not able
/// to handle the screenshot request successfully.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// `callback` is a function pointer that will be invoked at
/// most once when the screenshot completes. The callback is invoked
/// asynchronously on the embedder thread that runs `servo_spin_event_loop`.
///
/// The callback receives:
/// - `data`  : pointer to raw pixel data, or `NULL` on error. Data is in
///   RGBA format with 4 bytes per pixel.
/// - `width` : image width in pixels or 0 on error.
/// - `height`: image height in pixels or 0 on error.
/// - `error` : error code represented by one of
///   the `SERVO_SCREENSHOT_CAPTURE_ERROR_*` constants.
///   Only valid when `data` is `NULL`.
/// - `user_data`: the user data pointer that was passed to`servo_webview_take_screenshot`.
///
/// The `data` pointer is valid only for the duration of the callback.
/// The callback must copy the data if it needs to be persist after the callback
/// returns. The ownership of `data` remains with Servo.
///
/// `user_data` is an opaque pointer that is passed to `callback` when it is invoked.
/// Its ownership remains with the caller; it must remain valid until the callback
/// runs or the `WebView`/`Servo` is freed, whichever comes first.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - If `callback` is not null, it is a valid C ABI function matching
///   the exact signature shown, remains valid until it is invoked or
///   the `WebView` or `Servo` is freed, and does not unwind across the
///   FFI boundary.
/// - `user_data` is either null or remains valid until `callback` is
///   invoked or the `WebView` or `Servo` is freed, whichever comes first.
///   The callback is not invoked if the `WebView` or `Servo` is freed
///   before completion; pending callbacks are cancelled without invocation.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_take_screenshot(
    webview: *mut WebView,
    callback: Option<
        unsafe extern "C" fn(
            data: *const u8,
            width: u32,
            height: u32,
            error: i32,
            user_data: *mut c_void,
        ),
    >,
    user_data: *mut c_void,
) {
    if webview.is_null() {
        crate::set_last_error("servo_webview_take_screenshot: null webview");
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `webview` documented above.
        let webview = unsafe { &*webview };

        let Some(callback) = callback else {
            return;
        };

        webview.take_screenshot(None, move |result| {
            match result {
                Ok(image) => {
                    let (width, height) = image.dimensions();
                    let data = image.into_raw();
                    // SAFETY: The caller is assumed to uphold the safety
                    // requirements for `callback` documented above.
                    // `data.as_ptr()` is valid for the call as the backing `Vec`
                    // is dropped only after `callback` returns.
                    unsafe {
                        callback(data.as_ptr(), width, height, 0, user_data);
                    }
                },
                Err(error) => {
                    let error_code = error as _;
                    // SAFETY: The caller is assumed to uphold the safety
                    // requirements for `callback` documented above.
                    // `data` pointer is null as part of the contract.
                    unsafe {
                        callback(std::ptr::null(), 0, 0, error_code, user_data);
                    }
                },
            }
        });
    });
}

/// Asynchronously evaluates `script` in the `WebView`'s main frame.
///
/// The provided `callback` will be invoked with either the value the
/// script evaluated to, or error information if the script could not
/// produce a value.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` remains with the caller after the call.
///
/// `script` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is reported to `callback` as an evaluation error synchronously
/// before this function returns and is also recorded in `servo_last_error()`.
/// The ownership of `script` remains with the caller after the call.
///
/// `callback` is a function pointer that will be invoked at most once
/// when the evaluation completes, or NULL to ignore the result. For valid
/// arguments the callback is invoked asynchronously on the embedder thread
/// that runs `servo_spin_event_loop`. If `script` is invalid UTF-8, the
/// argument error is reported synchronously before this function returns and
/// `callback` (if non-null) is invoked with a `NULL` value and an error code.
///
/// The callback receives:
/// - `value`: a handle to the value, or `NULL` on error. Inspect it with
///   the `servo_js_value_*` functions.
/// - `error`: error code represented by one of the
///   `SERVO_JAVASCRIPT_EVALUATION_ERROR_*` constants.
///   Only valid when `value` is `NULL`.
/// - `user_data`: the user data pointer that was passed to
///   `servo_webview_evaluate_javascript`.
///
/// `value`, and every value and string reached from it, is valid only for
/// the duration of the callback. The ownership of `value` remains with Servo.
///
/// `user_data` is an opaque pointer that is passed to `callback` when it is invoked.
/// Its ownership remains with the caller; it must remain valid until the callback
/// runs or the `WebView`/`Servo` is freed, whichever comes first.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` is a non-null pointer to a `WebView` previously returned
///   by `servo_webview_builder_build` and not yet passed to
///   `servo_webview_free`. No other code may read or write `*webview`
///   for the duration of this call.
/// - `script` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
/// - If `callback` is not null, it is a valid C ABI function matching
///   the exact signature shown, remains valid until it is invoked or
///   the `WebView` or `Servo` is freed, and does not unwind across the
///   FFI boundary.
/// - `user_data` is either null or remains valid until `callback` is
///   invoked or the `WebView` or `Servo` is freed, whichever comes first.
///   The callback is not invoked if the `WebView` or `Servo` is freed
///   before completion; pending callbacks are cancelled without invocation.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_evaluate_javascript(
    webview: *mut WebView,
    script: *const c_char,
    callback: Option<
        unsafe extern "C" fn(value: *const ServoJSValue, error: i32, user_data: *mut c_void),
    >,
    user_data: *mut c_void,
) {
    if webview.is_null() || script.is_null() {
        crate::set_last_error("servo_webview_evaluate_javascript: null argument");
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `webview` documented above.
        let webview = unsafe { &*webview };

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `script` documented above.
        let Ok(script) = (unsafe { CStr::from_ptr(script) }).to_str() else {
            crate::set_last_error("servo_webview_evaluate_javascript: invalid UTF-8 script");
            if let Some(callback) = callback {
                // SAFETY: The caller is assumed to uphold the safety requirements
                // for `callback` documented above.
                unsafe {
                    callback(
                        std::ptr::null(),
                        ServoJavaScriptEvaluationError::InternalError as i32,
                        user_data,
                    );
                }
            }
            return;
        };

        webview.evaluate_javascript(script, move |result| {
            let Some(callback) = callback else {
                return;
            };
            match result {
                Ok(value) => {
                    // SAFETY: The caller is assumed to uphold the safety
                    // requirements for `callback` documented above.
                    // `value` is valid for the call as it is dropped only
                    // after `callback` returns.
                    unsafe {
                        callback(&value, 0, user_data);
                    }
                },
                Err(error) => {
                    let error_code = ServoJavaScriptEvaluationError::from(&error) as _;
                    // SAFETY: The caller is assumed to uphold the safety
                    // requirements for `callback` documented above.
                    // `value` pointer is null as part of the contract.
                    unsafe {
                        callback(std::ptr::null(), error_code, user_data);
                    }
                },
            }
        });
    });
}

/// Destroys the `WebView` instance and frees its memory.
///
/// `webview` is a handle to a `WebView` object.
/// The ownership of `webview` is transferred to the function. The
/// caller must not use or free `webview` again.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `webview` was previously returned by `servo_webview_builder_build`
///   and has not yet been freed nor passed to another API that takes
///   ownership of it.
/// - The call is made from the same thread that originally created the
///   `WebView` via `servo_webview_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_webview_free(webview: *mut WebView) {
    if webview.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `webview` documented above.
        unsafe {
            let _ = Box::from_raw(webview);
        }
    });
}
