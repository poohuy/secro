/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CStr, c_char};
use std::{ptr, slice};

use servo::{PrefValue, Preferences};

/// An opaque struct representing a Servo preferences object.
/// Refer to the documentation of the corresponding
/// [servo::Preferences] struct in Rust API for more information.
/// [servo::Preferences]: https://doc.servo.org/servo/struct.Preferences.html
///
/// Handles to the object can be created using [`servo_preferences_create`].
///
/// # Thread safety
///
/// `ServoPreferences` has no internal synchronization, so the embedder is
/// responsible for serializing access if the handle is shared between threads.
// cbindgen:no-export
pub type ServoPreferences = servo::Preferences;

/// Creates a handle to a new [`ServoPreferences`] object populated with
/// the default values.
#[unsafe(no_mangle)]
pub extern "C" fn servo_preferences_create() -> *mut ServoPreferences {
    let preferences = Box::new(servo::Preferences::default());
    Box::into_raw(preferences)
}

/// Destroys `preferences` and frees its memory.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` is transferred to the function.
/// The caller must not use or free `preferences` again.
///
/// # Safety
///
/// The caller must ensure that `preferences` was previously returned by
/// `servo_preferences_create` and has not yet been freed nor passed to
/// another API that takes ownership of it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_free(preferences: *mut ServoPreferences) {
    if preferences.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    unsafe {
        let _ = Box::from_raw(preferences);
    }
}

/// Sets a boolean preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_set_bool(
    preferences: *mut ServoPreferences,
    name: *const c_char,
    value: bool,
) {
    if preferences.is_null() {
        return;
    }
    if name.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return;
    };
    if !Preferences::exists(name) {
        return;
    }
    if Preferences::type_of(name) != "bool" {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    unsafe { &mut *preferences }.set_value(name, PrefValue::Bool(value));
}

/// Gets a boolean preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_get_bool(
    preferences: *const ServoPreferences,
    name: *const c_char,
) -> bool {
    if preferences.is_null() {
        return false;
    }
    if name.is_null() {
        return false;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return false;
    };
    if !Preferences::exists(name) {
        return false;
    }
    if Preferences::type_of(name) != "bool" {
        return false;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    match unsafe { &*preferences }.get_value(name) {
        PrefValue::Bool(value) => value,
        _ => false,
    }
}

/// Sets a string preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// `value` is a NUL terminated UTF-8 string.
/// Invalid UTF-8 in `name` or `value`, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `value` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` and `value` are non-null pointers to C strings that remain
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_set_string(
    preferences: *mut ServoPreferences,
    name: *const c_char,
    value: *const c_char,
) {
    if preferences.is_null() {
        return;
    }
    if name.is_null() {
        return;
    }
    if value.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return;
    };

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `value` documented above.
    let Ok(value) = (unsafe { CStr::from_ptr(value) }).to_str() else {
        return;
    };
    let value = value.to_string();
    if !Preferences::exists(name) {
        return;
    }
    if Preferences::type_of(name) != "alloc::string::String" {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    unsafe { &mut *preferences }.set_value(name, PrefValue::Str(value));
}

/// Gets a string preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// Returns a newly allocated NUL terminated UTF-8 string.
/// The ownership of the returned string is transferred to the caller, who
/// must free it using the system allocator i.e., C standard library's `free()`.
/// This can be NULL if allocation fails or the string is large enough
/// to cause an overflow.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_get_string(
    preferences: *const ServoPreferences,
    name: *const c_char,
) -> *mut c_char {
    if preferences.is_null() {
        return std::ptr::null_mut();
    }
    if name.is_null() {
        return std::ptr::null_mut();
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return std::ptr::null_mut();
    };
    if !Preferences::exists(name) {
        return std::ptr::null_mut();
    }
    if Preferences::type_of(name) != "alloc::string::String" {
        return std::ptr::null_mut();
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    match unsafe { &*preferences }.get_value(name) {
        PrefValue::Str(value) => create_libc_string(&value),
        _ => std::ptr::null_mut(),
    }
}

/// Allocates a new NUL-terminated copy of `string` using the system allocator
/// (`libc::malloc`).  Returns a NULL pointer if the allocation fails or
/// if `string` is too large.
fn create_libc_string(string: &str) -> *mut c_char {
    let Some(buffer_size) = string.len().checked_add(1) else {
        return ptr::null_mut();
    };

    // SAFETY: calling `malloc` is safe.
    let dest_buffer = unsafe { libc::malloc(buffer_size) as *mut u8 };

    if dest_buffer.is_null() {
        return ptr::null_mut();
    }

    let source_buffer = string.as_ptr();

    // SAFETY: `source_buffer` is derived from a valid Rust `&str` of length
    // `buffer_size - 1` and does not include a NUL terminator.
    // `dest_buffer` is a freshly allocated, non-null memory block of
    // size `buffer_size` and includes space for the NUL terminator.
    // `buffer_size - 1` is valid because we used `checked_add` above,
    //  so `buffer_size >= 1`.
    unsafe {
        ptr::copy_nonoverlapping(source_buffer, dest_buffer, buffer_size - 1);
        dest_buffer.add(buffer_size - 1).write(0);
    }

    dest_buffer as *mut c_char
}

/// Sets an i64 preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_set_i64(
    preferences: *mut ServoPreferences,
    name: *const c_char,
    value: i64,
) {
    if preferences.is_null() {
        return;
    }
    if name.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return;
    };
    if !Preferences::exists(name) {
        return;
    }
    if Preferences::type_of(name) != "i64" {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    unsafe { &mut *preferences }.set_value(name, PrefValue::Int(value));
}

/// Gets an i64 preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_get_i64(
    preferences: *const ServoPreferences,
    name: *const c_char,
) -> i64 {
    if preferences.is_null() {
        return 0;
    }
    if name.is_null() {
        return 0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return 0;
    };
    if !Preferences::exists(name) {
        return 0;
    }
    if Preferences::type_of(name) != "i64" {
        return 0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    match unsafe { &*preferences }.get_value(name) {
        PrefValue::Int(value) => value,
        _ => 0,
    }
}

/// Sets a u64 preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_set_u64(
    preferences: *mut ServoPreferences,
    name: *const c_char,
    value: u64,
) {
    if preferences.is_null() {
        return;
    }
    if name.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return;
    };
    if !Preferences::exists(name) {
        return;
    }
    if Preferences::type_of(name) != "u64" {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    unsafe { &mut *preferences }.set_value(name, PrefValue::UInt(value));
}

/// Gets a u64 preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_get_u64(
    preferences: *const ServoPreferences,
    name: *const c_char,
) -> u64 {
    if preferences.is_null() {
        return 0;
    }
    if name.is_null() {
        return 0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return 0;
    };
    if !Preferences::exists(name) {
        return 0;
    }
    if Preferences::type_of(name) != "u64" {
        return 0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    match unsafe { &*preferences }.get_value(name) {
        PrefValue::UInt(value) => value,
        _ => 0,
    }
}

/// Sets an f64 preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_set_f64(
    preferences: *mut ServoPreferences,
    name: *const c_char,
    value: f64,
) {
    if preferences.is_null() {
        return;
    }
    if name.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return;
    };
    if !Preferences::exists(name) {
        return;
    }
    if Preferences::type_of(name) != "f64" {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    unsafe { &mut *preferences }.set_value(name, PrefValue::Float(value));
}

/// Gets an f64 preference by name.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_get_f64(
    preferences: *const ServoPreferences,
    name: *const c_char,
) -> f64 {
    if preferences.is_null() {
        return 0.0;
    }
    if name.is_null() {
        return 0.0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return 0.0;
    };
    if !Preferences::exists(name) {
        return 0.0;
    }
    if Preferences::type_of(name) != "f64" {
        return 0.0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    match unsafe { &*preferences }.get_value(name) {
        PrefValue::Float(value) => value,
        _ => 0.0,
    }
}

/// Sets an f64 array preference by name, e.g. `shell_background_color_rgba`.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// `values` points to `count` f64 values.
/// If `count` does not match the preference's array length, the function returns without changing the preference.
/// The ownership of `values` remains with the caller after the call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
/// - `values` is a non-null pointer to `count` f64 values that remain
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_set_f64_array(
    preferences: *mut ServoPreferences,
    name: *const c_char,
    values: *const f64,
    count: usize,
) {
    if preferences.is_null() {
        return;
    }
    if name.is_null() {
        return;
    }
    if values.is_null() {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return;
    };
    if !Preferences::exists(name) {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    let preferences = unsafe { &mut *preferences };
    let PrefValue::Array(current) = preferences.get_value(name) else {
        return;
    };
    if !current
        .iter()
        .all(|value| matches!(value, PrefValue::Float(_)))
    {
        return;
    }
    if current.len() != count {
        return;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `values` documented above.
    let values = unsafe { slice::from_raw_parts(values, count) };
    preferences.set_value(
        name,
        PrefValue::Array(values.iter().copied().map(PrefValue::Float).collect()),
    );
}

/// Gets an f64 array preference by name, e.g. `shell_background_color_rgba`.
///
/// `preferences` is a handle to a `ServoPreferences` object.
/// The ownership of `preferences` remains with the caller after the call.
///
/// `name` is a NUL terminated UTF-8 string.
/// Invalid UTF-8, unknown or mistyped preference names are ignored (getters return a default value).
/// The ownership of `name` remains with the caller after the call.
///
/// Copies up to `capacity` values into `values` and returns the length of
/// the array, which can be larger than `capacity`. `values` can be NULL
/// when `capacity` is 0, to only get the length.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `preferences` is a non-null pointer to a `ServoPreferences` previously
///   returned by `servo_preferences_create` and has not yet been freed
///   nor passed to another API that takes ownership of it.
/// - `name` is a non-null pointer to a C string that remains unmodified
///   for the duration of the call.
/// - `values` is a pointer to space for `capacity` f64 values, or NULL if
///   `capacity` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_preferences_get_f64_array(
    preferences: *const ServoPreferences,
    name: *const c_char,
    values: *mut f64,
    capacity: usize,
) -> usize {
    if preferences.is_null() {
        return 0;
    }
    if name.is_null() {
        return 0;
    }
    if values.is_null() && capacity != 0 {
        return 0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `name` documented above.
    let Ok(name) = (unsafe { CStr::from_ptr(name) }).to_str() else {
        return 0;
    };
    if !Preferences::exists(name) {
        return 0;
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `preferences` documented above.
    let PrefValue::Array(current) = unsafe { &*preferences }.get_value(name) else {
        return 0;
    };
    // Validate every element before writing so a malformed array never
    // leaves the caller with a partially written buffer.
    if !current.iter().all(|value| matches!(value, PrefValue::Float(_))) {
        return 0;
    }
    for (index, value) in current.iter().take(capacity).enumerate() {
        if let PrefValue::Float(value) = value {
            // SAFETY: The caller is assumed to uphold the safety requirements
            // for `values` documented above, and `index` is below `capacity`.
            unsafe { values.add(index).write(*value) };
        }
    }
    current.len()
}
