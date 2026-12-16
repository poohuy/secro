/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CStr, c_char};

use servo_api::Servo;

/// Destroys the `Servo` instance returned by `servo_builder_build` and
/// frees its memory.
///
/// `servo` is a handle to a `Servo` object.
/// The ownership of `servo` is transferred to the function. The caller
/// must not use or free `servo` again.
///
/// Pending asynchronous callbacks registered on this `Servo` (for example
/// site-data cookie clearing or JavaScript evaluations) are cancelled and
/// will not be invoked after this function returns, even if other internal
/// handles keep the underlying engine state alive until they are freed.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `servo` was previously returned by `servo_builder_build` and has
///   not yet been freed nor passed to another API that takes ownership
///   of it.
/// - The call is made from the same thread that originally created the
///   `Servo` instance via `servo_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_free(servo: *mut Servo) {
    if servo.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `servo` documented above.
        let servo = unsafe { Box::from_raw(servo) };
        servo.cancel_pending_async_callbacks();
        drop(servo);
    });
}

/// Spin the Servo event loop once. The embedder should call this
/// periodically to process incoming messages and perform rendering
/// updates.
///
/// `servo` is a handle to a `Servo` object.
/// The ownership of `servo` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `servo` is a non-null pointer to a `Servo` instance previously
///   returned by `servo_builder_build` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - The call is made from the same thread that originally created the
///   `Servo` instance via `servo_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_spin_event_loop(servo: *mut Servo) {
    if servo.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `servo` documented above.
        let servo = unsafe { &*servo };

        servo.spin_event_loop();
    });
}

/// Entry point for a multiprocess content process.
///
/// When Servo runs with multiprocess content processes (the default), it
/// re-executes the embedder executable with `--content-process <token>`.
/// The C embedder must detect those arguments before creating a `Servo` or a
/// WebView and call this function with the token.
///
/// Panics are caught and reported to stderr rather than crossing the C
/// boundary. Because this function is the content-process entry point, an
/// invalid token or an internal failure terminates the process with a
/// non-zero exit status (fail closed). On normal completion it returns, and the
/// embedder should exit its `main` function.
///
/// `token` is a NUL terminated C string. A null pointer or invalid UTF-8 is
/// rejected with a non-zero exit status.
///
/// # Safety
///
/// The caller must ensure that `token` is either null or a valid pointer to a
/// NUL terminated C string for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_run_content_process(token: *const c_char) {
    if token.is_null() {
        crate::write_stderr(format_args!("Secro: missing content-process token"));
        std::process::exit(1);
    }
    // SAFETY: the caller guarantees `token` is a valid NUL-terminated string.
    let Ok(token) = (unsafe { CStr::from_ptr(token) }).to_str() else {
        crate::write_stderr(format_args!("Secro: invalid content-process token"));
        std::process::exit(1);
    };
    let token = token.to_owned();
    let suppression = servo_base::panic_hook::PanicHookSuppressionGuard::new();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        servo_api::run_content_process(token)
    }));
    drop(suppression);
    if result.is_err() {
        crate::write_stderr(format_args!("Secro: content process failed"));
        std::process::exit(1);
    }
}

/// Initialize logging for the Servo instance.
///
/// `servo` is a handle to a `Servo` object.
/// The ownership of `servo` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `servo` is a non-null pointer to a `Servo` instance previously
///   returned by `servo_builder_build` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - The call is made from the same thread that originally created the
///   `Servo` instance via `servo_builder_build`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_setup_logging(servo: *mut Servo) {
    if servo.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `servo` documented above.
        let servo = unsafe { &*servo };

        servo.setup_logging();
    });
}
