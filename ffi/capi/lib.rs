/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod delegate;
mod input;
mod javascript;
mod managers;
mod options;
mod preferences;
mod protocol;
mod refresh_driver;
mod rendering_context;
mod servo;
mod servo_delegate;
mod types;
mod webview;
mod webview_delegate;
mod webview_methods;
mod window_rendering;

extern crate servo as servo_api;

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::io::Write as _;

use options::ServoOptions;
use preferences::ServoPreferences;
use protocol::{
    CallbackProtocolHandler, ServoProtocolHandlerCallback, ServoProtocolRequest,
    ServoProtocolResponse,
};
use servo_api::protocol_handler::ProtocolRegistry;

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

/// Records a thread-local error message that can be retrieved with
/// [`servo_last_error`].
///
/// This function must not panic: it can be called from a panic hook or from
/// the `extern "C"` boundary.
pub(crate) fn set_last_error(message: &str) {
    let bytes: Vec<u8> = message
        .bytes()
        .map(|byte| if byte == 0 { b' ' } else { byte })
        .collect();
    if let Ok(message) = CString::new(bytes) {
        let _ = LAST_ERROR.try_with(move |last_error| {
            if let Ok(mut last_error) = last_error.try_borrow_mut() {
                *last_error = Some(message);
            }
        });
    }
}

/// Like [`set_last_error`], but formats the message lazily.
pub(crate) fn set_last_error_args(args: std::fmt::Arguments<'_>) {
    set_last_error(&args.to_string());
}

/// Writes a diagnostic line to stderr without using the panicking `eprintln!`
/// machinery, so a closed stderr cannot unwind across the C ABI boundary.
pub(crate) fn write_stderr(args: std::fmt::Arguments<'_>) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_fmt(args);
    let _ = stderr.write_all(b"\n");
}

fn catch_unwind_or<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    // Mark the panic as contained before it unwinds so the default panic hook
    // does not forward a caught C API panic to the constellation crash handler
    // (which may terminate the process in hard-fail mode).
    let _suppression = servo_base::panic_hook::PanicHookSuppressionGuard::new();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            write_stderr(format_args!("Secro: caught panic at C API boundary"));
            set_last_error("panic caught at C API boundary");
            fallback
        },
    }
}

/// Clears the last error message recorded on the calling thread, if any.
///
/// After this call [`servo_last_error`] returns `NULL` until another error is
/// recorded.
#[unsafe(no_mangle)]
pub extern "C" fn servo_clear_last_error() {
    let _ = LAST_ERROR.try_with(|last_error| {
        if let Ok(mut last_error) = last_error.try_borrow_mut() {
            *last_error = None;
        }
    });
}

/// Frees a string allocated by the C API, for example a URL returned by
/// [`servo_webview_url`] or a label returned by
/// [`servo_embedder_control_select_option_label`].
///
/// `value` may be `NULL`, in which case this function is a no-op. Passing a
/// pointer not allocated by the C API, or freeing the same string twice, is
/// undefined behavior. The string must not be used after this call. This is
/// equivalent to calling `free(value)` with the system C allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_string_free(value: *mut c_char) {
    catch_unwind_or((), || {
        if value.is_null() {
            return;
        }
        // SAFETY: The caller guarantees `value` was allocated by the C API
        // with `libc::malloc` and has not been freed yet.
        unsafe {
            libc::free(value.cast());
        }
    });
}

/// Returns the last error message recorded on the calling thread by a C API
/// function, or `NULL` if no error has been recorded.
///
/// The returned string is owned by Servo, is NUL terminated UTF-8, and stays
/// valid until another C API call records or clears an error on the same
/// thread. It must not be freed or modified by the caller.
///
/// Functions document when they update this message. In particular, fallible
/// operations returning `NULL`, `-1`, or an invalid input-event id record a
/// human-readable reason; simple getters and predicates returning documented
/// defaults for `NULL` handles do not necessarily record an error. Use
/// [`servo_clear_last_error`] to clear a sticky error explicitly.
///
/// This function never panics; if thread-local state is unavailable it
/// returns `NULL`.
#[unsafe(no_mangle)]
pub extern "C" fn servo_last_error() -> *const c_char {
    LAST_ERROR
        .try_with(|last_error| {
            last_error
                .try_borrow()
                .map_or(std::ptr::null(), |last_error| {
                    last_error
                        .as_ref()
                        .map_or(std::ptr::null(), |message| message.as_ptr())
                })
        })
        .unwrap_or(std::ptr::null())
}

/// An opaque struct representing builder for a `Servo` instance.
/// Refer to the documentation of the corresponding
/// [servo::ServoBuilder] struct in Rust API for more information.
/// [servo::ServoBuilder]: https://doc.servo.org/servo/struct.ServoBuilder.html
///
/// # Thread safety
///
/// `ServoBuilder` has no internal synchronization, so the embedder is
/// responsible for serializing access if the handle is shared between
/// threads. All calls to `servo_builder_set_*` should be made from the
/// same thread on which `servo_builder_build` will eventually invoked.
/// This is usually the embedder's main thread that will drive the event
/// loop by calling `servo_spin_event_loop`.
// cbindgen:opaque
#[derive(Default)]
pub struct ServoBuilder {
    options: Option<Box<ServoOptions>>,
    event_loop_waker: ServoEventLoopWaker,
    preferences: Option<Box<ServoPreferences>>,
    protocol_registry: ProtocolRegistry,
}

/// A callback used by Servo to wake the embedder thread when
/// Servo has new work to process. The embedder is expected to
/// pump Servo's event loop in response to this callback.
///
/// # Safety
///
/// The embedder must ensure that:
///
/// - `wake_callback` is a valid C ABI function matching the signature
///   shown.
/// - `wake_callback` remains valid for the lifetime of the `Servo`
///   instance the waker is associated with.
/// - `wake_callback` does not unwind across the FFI boundary.
/// - `wake_callback` is safe to invoke from any thread, since Servo may
///   call it from internal threads.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ServoEventLoopWaker {
    pub wake_callback: extern "C" fn(),
}

/// A no-op default `wake_callback` used when the embedder has not set
/// one explicitly.
pub extern "C" fn default_event_loop_waker_wake_callback() {}

impl Default for ServoEventLoopWaker {
    fn default() -> Self {
        Self {
            wake_callback: default_event_loop_waker_wake_callback,
        }
    }
}

impl servo_api::EventLoopWaker for ServoEventLoopWaker {
    fn clone_box(&self) -> Box<dyn servo_api::EventLoopWaker> {
        Box::new(*self)
    }

    fn wake(&self) {
        (self.wake_callback)()
    }
}

/// Creates a new `ServoBuilder` populated with default values.
///
/// Returns a newly allocated `ServoBuilder` handle. The ownership of
/// the returned handle is transferred to the caller, who must free it
/// with [`servo_builder_free`] or consume it by passing it to
/// [`servo_builder_build`].
#[unsafe(no_mangle)]
pub extern "C" fn servo_builder_create() -> *mut ServoBuilder {
    catch_unwind_or(std::ptr::null_mut(), || {
        Box::into_raw(Box::new(ServoBuilder::default()))
    })
}

/// Sets the preferences to be used by the `Servo` instance.
///
/// `builder` is a handle to a `ServoBuilder` object.
/// The ownership of `builder` remains with the caller after the call.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` is transferred to the function.
/// A non-`NULL` `preferences` is consumed on every path, including when
/// `builder` is `NULL`; the caller must not use or free `preferences` again. A
/// `NULL` `preferences` is not consumed. This function will free the
/// previously set preferences, if any.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoBuilder` previously
///   returned by `servo_builder_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_builder_set_preferences(
    builder: *mut ServoBuilder,
    preferences: *mut ServoPreferences,
) {
    if builder.is_null() && preferences.is_null() {
        set_last_error("servo_builder_set_preferences: null argument");
        return;
    }

    catch_unwind_or((), || {
        // SAFETY: A non-null `preferences` is an owned handle consumed on every
        // path by contract, even when `builder` is null.
        let preferences = (!preferences.is_null()).then(|| unsafe { Box::from_raw(preferences) });
        if builder.is_null() {
            drop(preferences);
            set_last_error("servo_builder_set_preferences: null builder");
            return;
        }
        let Some(preferences) = preferences else {
            set_last_error("servo_builder_set_preferences: null preferences");
            return;
        };
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        unsafe {
            (*builder).preferences = Some(preferences);
        }
    });
}

/// Sets the options to be used by the `Servo` instance.
///
/// `builder` is a handle to a `ServoBuilder` object.
/// The ownership of `builder` remains with the caller after the call.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` is transferred to the function. A non-`NULL`
/// `options` is consumed on every path, including when `builder` is `NULL`;
/// the caller must not use or free `options` again. A `NULL` `options` is not
/// consumed. This function will free the previously set options, if any.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoBuilder` previously
///   returned by `servo_builder_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_builder_set_options(
    builder: *mut ServoBuilder,
    options: *mut ServoOptions,
) {
    if builder.is_null() && options.is_null() {
        set_last_error("servo_builder_set_options: null argument");
        return;
    }

    catch_unwind_or((), || {
        // SAFETY: A non-null `options` is an owned handle consumed on every
        // path by contract, even when `builder` is null.
        let options = (!options.is_null()).then(|| unsafe { Box::from_raw(options) });
        if builder.is_null() {
            drop(options);
            set_last_error("servo_builder_set_options: null builder");
            return;
        }
        let Some(options) = options else {
            set_last_error("servo_builder_set_options: null options");
            return;
        };
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        unsafe {
            (*builder).options = Some(options);
        }
    });
}

/// Sets the callback used to wake the embedder's event loop when Servo
/// has new work to process (e.g, rendering updates).
///
/// `builder` is a handle to a `ServoBuilder` object.
/// The ownership of `builder` remains with the caller after the call.
///
/// `event_loop_waker` is a `ServoEventLoopWaker` struct that is copied
/// by value. See [`ServoEventLoopWaker`] for the safety requirements on
/// its fields.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoBuilder` previously
///   returned by `servo_builder_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - The safety requirements documented on [`ServoEventLoopWaker`] are
///   uphelp by `event_loop_waker`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_builder_set_event_loop_waker(
    builder: *mut ServoBuilder,
    event_loop_waker: ServoEventLoopWaker,
) {
    if builder.is_null() {
        set_last_error("servo_builder_set_event_loop_waker: null builder");
        return;
    }

    catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        unsafe {
            (*builder).event_loop_waker = event_loop_waker;
        }
    });
}

/// Registers a handler for a custom URL scheme, so that the embedder can
/// serve resources of its own to the pages it loads, and pages can send
/// requests to it with `fetch()`.
///
/// `builder` is a handle to a `ServoBuilder` object.
/// The ownership of `builder` remains with the caller after the call.
///
/// `scheme` is a NUL terminated UTF-8 string, without the `:` separator. It
/// must follow RFC 3986 scheme syntax (`ALPHA *( ALPHA / DIGIT / "+" / "-" /
/// "." )`) and is normalized to ASCII lower case before duplicate and
/// forbidden-scheme checks. Invalid UTF-8 or invalid syntax is rejected (the
/// function returns -1). The ownership of `scheme` remains with the caller
/// after the call.
///
/// `callback` is invoked for every request of a resource of `scheme`, on
/// one of Servo's internal threads. See [`ServoProtocolHandlerCallback`].
///
/// `user_data` is an opaque pointer that is passed to `callback` when it
/// is invoked. The ownership and validity of `user_data` is the caller's
/// responsibility.
///
/// `is_fetchable` specifies whether pages can retrieve resources of
/// `scheme` with `fetch()` without no-cors mode, which gives them direct
/// access to the content of the resources.
///
/// Returns 0 on success, or -1 if `scheme` is already registered, has invalid
/// syntax, or is one that Servo does not allow to be registered, such as
/// `http` or the internal `data`/`blob`/`file` schemes.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `builder` is a non-null pointer to a `ServoBuilder` previously
///   returned by `servo_builder_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `scheme` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
/// - `callback` is either null (in which case the call returns -1) or a valid
///   C ABI function matching the signature of `ServoProtocolHandlerCallback`,
///   remains valid for the lifetime of the `Servo` instance, is safe to invoke
///   from any thread, and does not unwind across the FFI boundary.
/// - `user_data` is either null or remains valid for the lifetime of the
///   `Servo` instance, and is safe to use from any thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_builder_add_protocol_handler(
    builder: *mut ServoBuilder,
    scheme: *const c_char,
    callback: Option<
        unsafe extern "C" fn(
            request: *const ServoProtocolRequest,
            response: *mut ServoProtocolResponse,
            user_data: *mut c_void,
        ),
    >,
    user_data: *mut c_void,
    is_fetchable: bool,
) -> i32 {
    catch_unwind_or(-1, || {
        if builder.is_null() || scheme.is_null() {
            set_last_error("servo_builder_add_protocol_handler: null argument");
            return -1;
        }
        let Some(callback) = callback else {
            set_last_error("servo_builder_add_protocol_handler: null callback");
            return -1;
        };
        let callback: ServoProtocolHandlerCallback = callback;

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        let builder = unsafe { &mut *builder };

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `scheme` documented above.
        let Ok(scheme) = (unsafe { CStr::from_ptr(scheme) }).to_str() else {
            set_last_error("servo_builder_add_protocol_handler: invalid UTF-8 scheme");
            return -1;
        };

        match builder.protocol_registry.register(
            scheme,
            CallbackProtocolHandler::new(callback, user_data, is_fetchable),
        ) {
            Ok(()) => 0,
            Err(error) => {
                set_last_error_args(format_args!(
                    "servo_builder_add_protocol_handler: cannot register scheme '{scheme}': {error:?}"
                ));
                -1
            },
        }
    })
}

/// Consumes the builder and creates a new `Servo` instance.
///
/// `builder` is a handle to a `ServoBuilder` object.
/// The ownership of `builder` is transferred to the function. The
/// caller must not use or free `builder` again. A non-null `builder` is
/// consumed on every path, including validation failure; a `NULL` builder is
/// rejected without consuming anything.
///
/// Returns a newly allocated `Servo` handle. The ownership of the
/// returned handle is transferred to the caller, who must free it with
/// [`servo_free`]. The resulting `Servo` instance is tied to the thread
/// that called this function and must only be used from that thread.
///
/// Returns `NULL` if the options fail validation or the requested sandbox
/// is unavailable (for example `sandbox=true` with `multiprocess=false`, or
/// a sandbox request on a platform/kernel without a sandbox backend).
///
/// # Safety
///
/// The caller must ensure that `builder` was previously returned by
/// `servo_builder_create` and has not yet been freed nor passed to
/// another API that takes ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_builder_build(builder: *mut ServoBuilder) -> *mut servo_api::Servo {
    if builder.is_null() {
        set_last_error("servo_builder_build: null builder");
        return std::ptr::null_mut();
    }
    catch_unwind_or(std::ptr::null_mut(), || {
        let mut rust_builder = servo_api::ServoBuilder::default();

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above. Taking ownership here both honours the
        // documented ownership transfer and frees the builder after it is built.
        let mut builder = unsafe { Box::from_raw(builder) };

        if let Some(options) = builder.options.take() {
            rust_builder = rust_builder.opts(*options);
        }

        if let Some(preferences) = builder.preferences.take() {
            rust_builder = rust_builder.preferences(*preferences);
        }

        rust_builder = rust_builder.event_loop_waker(Box::new(builder.event_loop_waker));
        rust_builder =
            rust_builder.protocol_registry(std::mem::take(&mut builder.protocol_registry));

        let servo = match rust_builder.try_build() {
            Ok(servo) => servo,
            Err(error) => {
                write_stderr(format_args!("Secro: failed to build Servo: {error}"));
                set_last_error_args(format_args!("servo_builder_build: {error}"));
                return std::ptr::null_mut();
            },
        };
        Box::into_raw(Box::new(servo))
    })
}

/// Destroys `builder` and frees its memory.
///
/// `builder` is a handle to a `ServoBuilder` object.
/// The ownership of `builder` is transferred to the function. The
/// caller must not use or free `builder` again.
///
/// # Safety
///
/// The caller must ensure that `builder` was previously returned by
/// `servo_builder_create` and has not yet been freed nor passed to
/// another API that takes ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_builder_free(builder: *mut ServoBuilder) {
    if builder.is_null() {
        return;
    }

    catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `builder` documented above.
        unsafe {
            let _ = Box::from_raw(builder);
        }
    });
}
