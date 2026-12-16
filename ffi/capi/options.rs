/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CStr, c_char, c_int};
use std::path::PathBuf;

use log::warn;

/// An opaque struct representing an Options object for configuring
/// Servo at initialization time. These configuration options cannot
/// be changed at runtime.
///
/// Handles to this object can be created using [`servo_options_create`].
///
/// # Thread safety
///
/// `ServoOptions` has no internal synchronization, so the embedder is
/// responsible for serializing access if the handle is shared between threads.
// cbindgen:no-export
pub type ServoOptions = servo::Opts;

pub use servo::DiagnosticsLoggingOption;

/// Creates a handle to new [`ServoOptions`] object populated with
/// the default values.
///
/// By default both multiprocess content processes and the OS content-process
/// sandbox are enabled except on iOS. C embedders using multiprocess mode must
/// dispatch the `--content-process <token>` child invocation to
/// [`crate::servo_run_content_process`] before creating any Servo instance.
/// Supported sandbox platforms are macOS (Seatbelt), Linux 6.7+ with Landlock
/// ABI v4+, and GrapheneOS/Android 16+ with a Landlock-enabled kernel and
/// permitted Landlock syscalls; all legacy kernels and other configurations
/// (including Android without Landlock, Windows, FreeBSD, and iOS) fail closed.
/// Building Servo fails closed (`servo_builder_build` returns `NULL`) when the
/// sandbox backend is unavailable, when `sandbox` is enabled without
/// multiprocess, or when `multiprocess` is explicitly enabled on iOS.
///
/// Returns a newly allocated `ServoOptions` handle.
/// The ownership of the returned handle is transferred to the caller, who
/// must free it using [`servo_options_free`].
#[unsafe(no_mangle)]
pub extern "C" fn servo_options_create() -> *mut ServoOptions {
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        let options = Box::new(servo::Opts::default());
        Box::into_raw(options)
    })
}

/// Enables and configures Servo's time profiler to write profiling data in TSV
/// format to the given file path upon Servo's termination.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `file_path` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `file_path` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `file_path` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_enable_time_profiling_to_file(
    options: *mut ServoOptions,
    file_path: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if file_path.is_null() {
        crate::set_last_error("servo_options: null file path");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `file_path` documented above.
    let Ok(filename) = (unsafe { CStr::from_ptr(file_path) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 file path");
        return;
    };
    let filename = filename.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || {
        unsafe { &mut *options }.time_profiling = Some(servo::OutputOptions::FileName(filename));
    });
}

/// Sets the path to dump a self-contained HTML file visualizing the
/// traces as a timeline. This only has effect when time profiler
/// is enabled.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `trace_path` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `trace_path` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `trace_path` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_time_profiler_trace_path(
    options: *mut ServoOptions,
    trace_path: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if trace_path.is_null() {
        crate::set_last_error("servo_options: null trace path");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `trace_path` documented above.
    let Ok(trace_path) = (unsafe { CStr::from_ptr(trace_path) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 trace path");
        return;
    };
    let trace_path = trace_path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || {
        unsafe { &mut *options }.time_profiler_trace_path = Some(trace_path);
    });
}

/// Enables and configures Servo's time profiler to write profiling data to
/// stdout at the given interval in seconds.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_enable_time_profiling_to_stdout(
    options: *mut ServoOptions,
    interval_seconds: f64,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || {
        unsafe { &mut *options }.time_profiling =
            Some(servo::OutputOptions::Stdout(interval_seconds));
    });
}

/// Enables or diables the hard fail option. When enabled Servo exits
/// on thread failure instead of displaying about:failure
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_hard_fail(options: *mut ServoOptions, hard_fail: bool) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || unsafe { &mut *options }.hard_fail = hard_fail);
}

/// Enables or disables the multiprocess mode.
///
/// Multiprocess mode is enabled by default except on iOS, where it is
/// unavailable. Disabling it requires also disabling `sandbox` (see
/// [`servo_options_set_sandbox`]); otherwise [`crate::servo_builder_build`]
/// refuses to start and returns `NULL`. Enabling `multiprocess` on iOS also
/// makes [`crate::servo_builder_build`] return `NULL`.
/// C embedders that keep multiprocess enabled must handle the child
/// `--content-process <token>` invocation with [`crate::servo_run_content_process`].
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_multiprocess(
    options: *mut ServoOptions,
    multiprocess: bool,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || unsafe { &mut *options }.multiprocess = multiprocess);
}

/// Enables or disables the force IPC option. When enabled
/// Servo uses `ipc_channel` instead of `crossbeam_channel` event in
/// singleprocess mode. Does nothing in multiprocess mode.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_force_ipc(options: *mut ServoOptions, force_ipc: bool) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || unsafe { &mut *options }.force_ipc = force_ipc);
}

/// Enables or disables the background hang monitor.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_background_hang_monitor(
    options: *mut ServoOptions,
    background_hang_monitor: bool,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.background_hang_monitor = background_hang_monitor,
    );
}

/// Enables or disables Servo's sandbox.
///
/// The sandbox is enabled by default and requires multiprocess mode. If the
/// sandbox is requested without multiprocess mode, or on a platform/kernel
/// where no sandbox backend is available (for example Windows, FreeBSD,
/// legacy Linux <6.7 without Landlock ABI v4+, or Android without Landlock),
/// [`crate::servo_builder_build`] fails closed and returns `NULL`. Only disable
/// the sandbox when the embedder provides another isolation boundary.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_sandbox(options: *mut ServoOptions, sandbox: bool) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || unsafe { &mut *options }.sandbox = sandbox);
}

/// Enables or disables the option to ignore SSL certificate
/// validation errors.
///
/// This is a test-only escape hatch: builds with debug assertions disabled
/// (release builds) keep certificate validation enabled and log a warning if
/// the option is requested.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_ignore_certificate_errors(
    options: *mut ServoOptions,
    ignore_certificate_errors: bool,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.ignore_certificate_errors = ignore_certificate_errors,
    );
}

/// Enables or disables the unminification of JavaScript for debugging.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_unminify_js(
    options: *mut ServoOptions,
    unminify_js: bool,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || unsafe { &mut *options }.unminify_js = unminify_js);
}

/// Enables or disables the unminification of stylesheets for debugging.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_unminify_css(
    options: *mut ServoOptions,
    unminify_css: bool,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || unsafe { &mut *options }.unminify_css = unminify_css);
}

/// Sets the PEM-encoded SSL CA certificate store path.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `certificate_path` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `certificate_path` remains with the caller after the
/// call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `certificate_path` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_certificate_path(
    options: *mut ServoOptions,
    certificate_path: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if certificate_path.is_null() {
        crate::set_last_error("servo_options: null certificate path");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `certificate_path` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(certificate_path) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 certificate path");
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.certificate_path = Some(path),
    );
}

/// Sets the directory path that was created with 'unminify-js'.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `local_script_source` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `local_script_source` remains with the caller after
/// the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `local_script_source` is a non-null pointer to a C string that
///   remains unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_local_script_source(
    options: *mut ServoOptions,
    local_script_source: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if local_script_source.is_null() {
        crate::set_last_error("servo_options: null local script source");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `local_script_source` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(local_script_source) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 local script source");
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.local_script_source_override = Some(path),
    );
}

/// Sets the path to a hosts file (like `/etc/hosts`) used for host name
/// resolution. The final path component must not be a symlink and the file
/// must be a regular file no larger than 1 MiB.
///
/// Validation is deferred until Servo first reads the file for name
/// resolution: the path is opened with `O_NOFOLLOW` (on Windows,
/// `FILE_FLAG_OPEN_REPARSE_POINT`), the opened descriptor is checked with
/// `fstat` to be a regular file, and the read is bounded to 1 MiB. The file
/// therefore does not need to exist when this setter is called. The embedder
/// remains responsible for pointing at a private path with no symlink traps.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `host_file` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 or a null handle is rejected and recorded in
/// [`crate::servo_last_error`].
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `host_file` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_host_file(
    options: *mut ServoOptions,
    host_file: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options_set_host_file: null options");
        return;
    }
    if host_file.is_null() {
        crate::set_last_error("servo_options_set_host_file: null host file");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `host_file` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(host_file) }).to_str() else {
        crate::set_last_error("servo_options_set_host_file: invalid UTF-8 host file");
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.host_file = Some(PathBuf::from(path)),
    );
}

/// Sets the directory where unminified JavaScript and CSS are written when
/// unminification is enabled. If not set, a temporary directory is used.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `directory` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 or a null handle is rejected and recorded in
/// [`crate::servo_last_error`].
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `directory` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_unminification_output_directory(
    options: *mut ServoOptions,
    directory: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options_set_unminification_output_directory: null options");
        return;
    }
    if directory.is_null() {
        crate::set_last_error("servo_options_set_unminification_output_directory: null directory");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `directory` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(directory) }).to_str() else {
        crate::set_last_error(
            "servo_options_set_unminification_output_directory: invalid UTF-8 directory",
        );
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.unminification_output_directory = Some(PathBuf::from(path)),
    );
}

/// Sets the path to load WebRender shaders from disk.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `shaders_path` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `shaders_path` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `shaders_path` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_shaders_path(
    options: *mut ServoOptions,
    shaders_path: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if shaders_path.is_null() {
        crate::set_last_error("servo_options: null shaders path");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `shaders_path` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(shaders_path) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 shaders path");
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.shaders_path = Some(PathBuf::from(path)),
    );
}

/// Sets the path to the storage directory.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `storage_directory` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `storage_directory` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `storage_directory` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_storage_dir(
    options: *mut ServoOptions,
    storage_directory: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if storage_directory.is_null() {
        crate::set_last_error("servo_options: null storage directory");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `storage_directory` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(storage_directory) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 storage directory");
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.storage_directory = Some(PathBuf::from(path)),
    );
}

/// Sets the path to the cache directory.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `cache_directory` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 is ignored (the call returns without changing `options`).
/// The ownership of `cache_directory` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `options` is a non-null pointer to a `ServoOptions` previously
///   returned by `servo_options_create` and has not yet been freed nor
///   passed to another API that takes ownership of it.
/// - `cache_directory` is a non-null pointer to a C string that remains
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_cache_dir(
    options: *mut ServoOptions,
    cache_directory: *const c_char,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    if cache_directory.is_null() {
        crate::set_last_error("servo_options: null cache directory");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `cache_directory` documented above.
    let Ok(path) = (unsafe { CStr::from_ptr(cache_directory) }).to_str() else {
        crate::set_last_error("servo_options: invalid UTF-8 cache directory");
        return;
    };
    let path = path.to_string();

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.cache_directory = Some(PathBuf::from(path)),
    );
}

/// Sets the probability of randomly closing a pipeline. This is
/// used for testing the hardening of the constellation.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_random_pipeline_closure_probability(
    options: *mut ServoOptions,
    probability: f32,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    if !probability.is_finite() || !(0.0..=1.0).contains(&probability) {
        crate::set_last_error(
            "servo_options_set_random_pipeline_closure_probability: probability must be finite and between 0.0 and 1.0",
        );
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.random_pipeline_closure_probability = Some(probability),
    );
}

/// Sets the seed for the random number generator used to randomly close
/// pipelines. This only has effect when random pipline closure is enabled
/// using `servo_options_set_random_pipeline_closure_probability`.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_random_pipeline_closure_seed(
    options: *mut ServoOptions,
    seed: usize,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or(
        (),
        || unsafe { &mut *options }.random_pipeline_closure_seed = Some(seed),
    );
}

/// Enables or disables a specific diagnostics option.
///
/// `options` is a handle to a `ServoOptions` object.
/// The ownership of `options` remains with the caller after the call.
///
/// `option` must be one of the `SERVO_DIAGNOSTICS_LOGGIN_OPTION_*` constants.
///
/// # Safety
///
/// The caller must ensure that `options` is a non-null pointer to a
/// `ServoOptions` previously returned by `servo_options_create` and has
/// not yet been freed nor passed to another API that takes ownership of
/// it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_set_debug_option(
    options: *mut ServoOptions,
    option: c_int,
    enabled: bool,
) {
    if options.is_null() {
        crate::set_last_error("servo_options: null options");
        return;
    }
    let Ok(diagnostics_option) = DiagnosticsLoggingOption::try_from(option) else {
        crate::set_last_error(&format!(
            "servo_options_set_debug_option: invalid diagnostics option value {option}"
        ));
        warn!("invalid diagnostics option value: {option}");
        return;
    };

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `options` documented above.
    crate::catch_unwind_or((), || {
        unsafe { &mut *options }
            .debug
            .toggle_option(diagnostics_option, enabled);
    });
}

/// Destroys `servo_options` and frees its memory.
///
/// `servo_options` is a handle to a `ServoOptions` object.
/// The ownership of `servo_options` is transferred to the function. The
/// caller must not use or free `servo_options` again.
///
/// # Safety
///
/// The caller must ensure that `servo_options` was previously returned by
/// `servo_options_create` and has not yet been freed nor passed to
/// another API that takes ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_options_free(servo_options: *mut ServoOptions) {
    if servo_options.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `servo_options` documented above.
        unsafe {
            let _ = Box::from_raw(servo_options);
        }
    });
}
