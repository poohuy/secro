/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! C bindings for `UserContentManager`, `SiteDataManager`, `NetworkManager`
//! and memory reporting.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use servo_api::profile_traits::mem::MemoryReportResult;
use servo_api::{
    CacheClearError, CookieSource, NetworkManager, Servo, SiteDataError, SiteDataListing,
    SiteDataProfile, StorageType, UserContentManager, UserScript, user_contents::UserStyleSheet,
};
use servo_base::generic_channel::GenericCallback;

use crate::types::{ServoMemoryReportResult, ServoStorageProfile, create_c_string, to_cstring};

// ---------------------------------------------------------------------------
// User content manager
// ---------------------------------------------------------------------------

/// Opaque handle to a `UserContentManager`.
// cbindgen:opaque
pub struct ServoUserContentManager {
    pub(crate) inner: Rc<UserContentManager>,
}

impl ServoUserContentManager {
    pub(crate) fn clone_inner(&self) -> Rc<UserContentManager> {
        self.inner.clone()
    }
}

/// Opaque handle to a user script.
// cbindgen:opaque
pub struct ServoUserScript {
    inner: Rc<UserScript>,
}

/// Opaque handle to a user stylesheet.
// cbindgen:opaque
pub struct ServoUserStyleSheet {
    inner: Rc<UserStyleSheet>,
}

/// Creates a new user content manager associated with `servo`. Returns NULL
/// for a null Servo handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_content_manager_create(
    servo: *mut Servo,
) -> *mut ServoUserContentManager {
    if servo.is_null() {
        crate::set_last_error("servo_user_content_manager_create: null servo");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        Box::into_raw(Box::new(ServoUserContentManager {
            inner: Rc::new(UserContentManager::new(servo)),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_content_manager_free(manager: *mut ServoUserContentManager) {
    crate::catch_unwind_or((), || {
        if manager.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(manager) });
    });
}

/// Creates a user script from UTF-8 `script` and an optional `source_file`
/// used for debugging. Returns NULL on invalid UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_script_create(
    script: *const c_char,
    source_file: *const c_char,
) -> *mut ServoUserScript {
    if script.is_null() {
        crate::set_last_error("servo_user_script_create: null script");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees valid C strings.
        let Some(script) = (unsafe { CStr::from_ptr(script) }).to_str().ok() else {
            crate::set_last_error("servo_user_script_create: invalid UTF-8 script");
            return std::ptr::null_mut();
        };
        let source_file = if source_file.is_null() {
            None
        } else {
            let Some(path) = (unsafe { CStr::from_ptr(source_file) }).to_str().ok() else {
                crate::set_last_error("servo_user_script_create: invalid UTF-8 source file");
                return std::ptr::null_mut();
            };
            Some(PathBuf::from(path))
        };
        Box::into_raw(Box::new(ServoUserScript {
            inner: Rc::new(UserScript::new(script.to_owned(), source_file)),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_script_free(script: *mut ServoUserScript) {
    crate::catch_unwind_or((), || {
        if script.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(script) });
    });
}

/// Creates a user stylesheet from UTF-8 `source` and a valid URL string.
/// Returns NULL on invalid UTF-8 or URL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_style_sheet_create(
    source: *const c_char,
    url: *const c_char,
) -> *mut ServoUserStyleSheet {
    if source.is_null() || url.is_null() {
        crate::set_last_error("servo_user_style_sheet_create: null argument");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees valid C strings.
        let Some(source) = (unsafe { CStr::from_ptr(source) }).to_str().ok() else {
            crate::set_last_error("servo_user_style_sheet_create: invalid UTF-8 source");
            return std::ptr::null_mut();
        };
        let Some(url) = (unsafe { CStr::from_ptr(url) }).to_str().ok() else {
            crate::set_last_error("servo_user_style_sheet_create: invalid UTF-8 URL");
            return std::ptr::null_mut();
        };
        let Ok(url) = url::Url::parse(url) else {
            crate::set_last_error("servo_user_style_sheet_create: invalid URL");
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(ServoUserStyleSheet {
            inner: Rc::new(UserStyleSheet::new(source.to_owned(), url)),
        }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_style_sheet_free(style_sheet: *mut ServoUserStyleSheet) {
    crate::catch_unwind_or((), || {
        if style_sheet.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(style_sheet) });
    });
}

/// Adds a script to the manager. The manager keeps its own reference to the
/// script, so the caller may free its handle afterwards. Returns 0 on
/// success, or -1 for null arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_content_manager_add_script(
    manager: *mut ServoUserContentManager,
    script: *const ServoUserScript,
) -> i32 {
    if manager.is_null() || script.is_null() {
        crate::set_last_error("servo_user_content_manager_add_script: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid handles.
        let manager = unsafe { &*manager };
        let script = unsafe { &*script };
        manager.inner.add_script(script.inner.clone());
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_content_manager_remove_script(
    manager: *mut ServoUserContentManager,
    script: *const ServoUserScript,
) -> i32 {
    if manager.is_null() || script.is_null() {
        crate::set_last_error("servo_user_content_manager_remove_script: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid handles.
        let manager = unsafe { &*manager };
        let script = unsafe { &*script };
        manager.inner.remove_script(script.inner.clone());
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_content_manager_add_style_sheet(
    manager: *mut ServoUserContentManager,
    style_sheet: *const ServoUserStyleSheet,
) -> i32 {
    if manager.is_null() || style_sheet.is_null() {
        crate::set_last_error("servo_user_content_manager_add_style_sheet: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid handles.
        let manager = unsafe { &*manager };
        let style_sheet = unsafe { &*style_sheet };
        manager.inner.add_stylesheet(style_sheet.inner.clone());
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_user_content_manager_remove_style_sheet(
    manager: *mut ServoUserContentManager,
    style_sheet: *const ServoUserStyleSheet,
) -> i32 {
    if manager.is_null() || style_sheet.is_null() {
        crate::set_last_error("servo_user_content_manager_remove_style_sheet: null argument");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees valid handles.
        let manager = unsafe { &*manager };
        let style_sheet = unsafe { &*style_sheet };
        manager.inner.remove_stylesheet(style_sheet.inner.clone());
        0
    })
}

// ---------------------------------------------------------------------------
// String lists
// ---------------------------------------------------------------------------

/// An opaque list of NUL-terminated UTF-8 strings.
// cbindgen:opaque
pub struct ServoStringList {
    items: Vec<CString>,
}

impl ServoStringList {
    fn from_strings(items: impl IntoIterator<Item = String>) -> Box<Self> {
        Box::new(Self {
            items: items.into_iter().map(|item| to_cstring(&item)).collect(),
        })
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_string_list_count(list: *const ServoStringList) -> usize {
    if list.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*list }.items.len()
    })
}

/// Returns a borrowed string valid until the list is freed. Returns NULL for
/// an invalid index or null list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_string_list_get(
    list: *const ServoStringList,
    index: usize,
) -> *const c_char {
    if list.is_null() {
        return std::ptr::null();
    }
    crate::catch_unwind_or(std::ptr::null(), || {
        // SAFETY: The caller guarantees a valid handle.
        let list = unsafe { &*list };
        list.items
            .get(index)
            .map_or(std::ptr::null(), |item| item.as_ptr())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_string_list_free(list: *mut ServoStringList) {
    crate::catch_unwind_or((), || {
        if list.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(list) });
    });
}

// ---------------------------------------------------------------------------
// Site data
// ---------------------------------------------------------------------------

/// Bitmask values for `StorageType` parameters.
#[allow(dead_code)]
pub const SERVO_STORAGE_TYPE_COOKIES: u32 = 1;
#[allow(dead_code)]
pub const SERVO_STORAGE_TYPE_LOCAL: u32 = 2;
#[allow(dead_code)]
pub const SERVO_STORAGE_TYPE_SESSION: u32 = 4;
#[allow(dead_code)]
pub const SERVO_STORAGE_TYPE_SERVICE_WORKERS: u32 = 8;

/// Values for the `source` parameter of `servo_site_data_cookies_for_url`.
#[allow(dead_code)]
pub const SERVO_COOKIE_SOURCE_HTTP: i32 = 0;
#[allow(dead_code)]
pub const SERVO_COOKIE_SOURCE_NON_HTTP: i32 = 1;

/// Result/error codes for synchronous site data operations.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServoSiteDataError {
    Success = 0,
    Unavailable = 1,
    TimedOut = 2,
    Storage = 3,
    InvalidArgument = 4,
}

fn site_data_error_to_c(error: SiteDataError) -> ServoSiteDataError {
    match error {
        SiteDataError::Unavailable => ServoSiteDataError::Unavailable,
        SiteDataError::TimedOut => ServoSiteDataError::TimedOut,
        SiteDataError::Storage => ServoSiteDataError::Storage,
    }
}

fn storage_profile_to_c(profile: SiteDataProfile) -> ServoStorageProfile {
    match profile {
        SiteDataProfile::Public => ServoStorageProfile::Public,
        SiteDataProfile::Private => ServoStorageProfile::Private,
        SiteDataProfile::Both => ServoStorageProfile::Both,
    }
}

fn parse_storage_types(mask: u32) -> Option<StorageType> {
    u8::try_from(mask).ok().and_then(StorageType::from_bits)
}

/// An opaque snapshot of `SiteDataListing`.
// cbindgen:opaque
pub struct ServoSiteDataListing {
    listing: SiteDataListing,
}

/// Lists stored site data for the given storage type bitmask
/// (`SERVO_STORAGE_TYPE_*`). Returns NULL on null/panic or invalid mask.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_list(
    servo: *mut Servo,
    storage_types: u32,
) -> *mut ServoSiteDataListing {
    if servo.is_null() {
        crate::set_last_error("servo_site_data_list: null servo");
        return std::ptr::null_mut();
    }
    let Some(storage_types) = parse_storage_types(storage_types) else {
        crate::set_last_error("servo_site_data_list: invalid storage type mask");
        return std::ptr::null_mut();
    };
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        let listing = servo
            .site_data_manager()
            .site_data_with_status(storage_types);
        Box::into_raw(Box::new(ServoSiteDataListing { listing }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_site_count(
    listing: *const ServoSiteDataListing,
) -> usize {
    if listing.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*listing }.listing.sites.len()
    })
}

/// Returns the allocated site name at `index`, or `NULL`. The caller must free
/// the returned string with `servo_string_free()` or `free()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_site_name(
    listing: *const ServoSiteDataListing,
    index: usize,
) -> *mut c_char {
    if listing.is_null() {
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let listing = unsafe { &*listing };
        listing
            .listing
            .sites
            .get(index)
            .map_or(std::ptr::null_mut(), |site| create_c_string(&site.name()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_site_storage_types(
    listing: *const ServoSiteDataListing,
    index: usize,
) -> u32 {
    if listing.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let listing = unsafe { &*listing };
        listing
            .listing
            .sites
            .get(index)
            .map_or(0, |site| u32::from(site.storage_types().bits()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_failure_count(
    listing: *const ServoSiteDataListing,
) -> usize {
    if listing.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        unsafe { &*listing }.listing.failures.len()
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_failure_storage_type(
    listing: *const ServoSiteDataListing,
    index: usize,
) -> u32 {
    if listing.is_null() {
        return 0;
    }
    crate::catch_unwind_or(0, || {
        // SAFETY: The caller guarantees a valid handle.
        let listing = unsafe { &*listing };
        listing
            .listing
            .failures
            .get(index)
            .map_or(0, |failure| u32::from(failure.storage_type.bits()))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_failure_profile(
    listing: *const ServoSiteDataListing,
    index: usize,
) -> ServoStorageProfile {
    if listing.is_null() {
        return ServoStorageProfile::Public;
    }
    crate::catch_unwind_or(ServoStorageProfile::Public, || {
        // SAFETY: The caller guarantees a valid handle.
        let listing = unsafe { &*listing };
        listing
            .listing
            .failures
            .get(index)
            .map_or(ServoStorageProfile::Public, |failure| {
                storage_profile_to_c(failure.profile)
            })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_failure_error(
    listing: *const ServoSiteDataListing,
    index: usize,
) -> ServoSiteDataError {
    if listing.is_null() {
        return ServoSiteDataError::InvalidArgument;
    }
    crate::catch_unwind_or(ServoSiteDataError::InvalidArgument, || {
        // SAFETY: The caller guarantees a valid handle.
        let listing = unsafe { &*listing };
        listing
            .listing
            .failures
            .get(index)
            .map_or(ServoSiteDataError::InvalidArgument, |failure| {
                site_data_error_to_c(failure.error)
            })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_listing_free(listing: *mut ServoSiteDataListing) {
    crate::catch_unwind_or((), || {
        if listing.is_null() {
            return;
        }
        // SAFETY: The handle is consumed exactly once by contract.
        drop(unsafe { Box::from_raw(listing) });
    });
}

/// Clears site data for the given site names and storage type mask. If
/// `site_count` is zero, an empty site list is passed to Servo. Returns 0 on
/// success, or -1 on failure (see `servo_last_error()` for failure details).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_clear(
    servo: *mut Servo,
    sites: *const *const c_char,
    site_count: usize,
    storage_types: u32,
) -> i32 {
    if servo.is_null() {
        crate::set_last_error("servo_site_data_clear: null servo");
        return -1;
    }
    if site_count > 0 && sites.is_null() {
        crate::set_last_error("servo_site_data_clear: null sites array");
        return -1;
    }
    let Some(storage_types) = parse_storage_types(storage_types) else {
        crate::set_last_error("servo_site_data_clear: invalid storage type mask");
        return -1;
    };
    crate::catch_unwind_or(-1, || {
        // Do not pre-allocate based on an untrusted C count; grow only as
        // validated entries are actually collected.
        let mut site_names = Vec::new();
        for index in 0..site_count {
            // SAFETY: The caller guarantees an array of `site_count` valid
            // C string pointers.
            let site = unsafe { *sites.add(index) };
            if site.is_null() {
                crate::set_last_error_args(format_args!(
                    "servo_site_data_clear: null site at index {index}"
                ));
                return -1;
            }
            let Some(site) = (unsafe { CStr::from_ptr(site) }).to_str().ok() else {
                crate::set_last_error_args(format_args!(
                    "servo_site_data_clear: invalid UTF-8 site at index {index}"
                ));
                return -1;
            };
            site_names.push(site);
        }
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        match servo
            .site_data_manager()
            .clear_site_data(&site_names, storage_types)
        {
            Ok(()) => 0,
            Err(failures) => {
                let summary = failures
                    .iter()
                    .map(|failure| format!("{failure:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                crate::set_last_error_args(format_args!(
                    "servo_site_data_clear: {} storage failure(s): {summary}",
                    failures.len()
                ));
                -1
            },
        }
    })
}

/// Synchronously clears HTTP cookies, blocking up to the Servo site data
/// timeout. Must not be called re-entrantly from a Servo callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_clear_cookies(servo: *mut Servo) -> ServoSiteDataError {
    if servo.is_null() {
        crate::set_last_error("servo_site_data_clear_cookies: null servo");
        return ServoSiteDataError::InvalidArgument;
    }
    crate::catch_unwind_or(ServoSiteDataError::Storage, || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        match servo.site_data_manager().try_clear_cookies() {
            Ok(()) => ServoSiteDataError::Success,
            Err(error) => {
                crate::set_last_error_args(format_args!("servo_site_data_clear_cookies: {error}"));
                site_data_error_to_c(error)
            },
        }
    })
}

/// Schedules clearing HTTP cookies. `callback` is invoked at most once on the
/// embedder thread while `servo_spin_event_loop` is running. Returns 0 when
/// scheduled, or -1 for null arguments/panic. A null `callback` is allowed and
/// drops the result; `user_data` is then ignored.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `callback`, if non-null, is a valid C ABI function matching the exact
///   signature shown and does not unwind across the FFI boundary.
/// - `user_data` is either null or remains valid until `callback` is invoked
///   or the `Servo` instance is freed, whichever comes first.
/// - The callback may be deferred until a later `servo_spin_event_loop` call
///   and is not invoked if the `Servo` instance is freed before the operation
///   is dispatched. Pending callbacks are cancelled without invocation by
///   `servo_free` and during shutdown, even when other handles keep the
///   internal engine state alive.
/// - Calls on `servo` and its managers are made from the thread that created
///   the `Servo` instance and are not made concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_clear_cookies_async(
    servo: *mut Servo,
    callback: Option<unsafe extern "C" fn(ServoSiteDataError, *mut c_void)>,
    user_data: *mut c_void,
) -> i32 {
    if servo.is_null() {
        crate::set_last_error("servo_site_data_clear_cookies_async: null servo");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        servo
            .site_data_manager()
            .clear_cookies_with_result(move |result| {
                let code = match result {
                    Ok(()) => ServoSiteDataError::Success,
                    Err(error) => site_data_error_to_c(error),
                };
                if let Some(callback) = callback {
                    crate::catch_unwind_or((), || {
                        // SAFETY: The caller guarantees the callback and
                        // user_data remain valid until invocation.
                        unsafe { callback(code, user_data) };
                    });
                }
            });
        0
    })
}

/// Schedules clearing session cookies. `callback` is invoked at most once on
/// the embedder thread while `servo_spin_event_loop` is running. Returns 0
/// when scheduled, or -1 for null arguments/panic. A null `callback` is
/// allowed and drops the result; `user_data` is then ignored.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `callback`, if non-null, is a valid C ABI function matching the exact
///   signature shown and does not unwind across the FFI boundary.
/// - `user_data` is either null or remains valid until `callback` is invoked
///   or the `Servo` instance is freed, whichever comes first.
/// - The callback may be deferred until a later `servo_spin_event_loop` call
///   and is not invoked if the `Servo` instance is freed before the operation
///   is dispatched. Pending callbacks are cancelled without invocation by
///   `servo_free` and during shutdown, even when other handles keep the
///   internal engine state alive.
/// - Calls on `servo` and its managers are made from the thread that created
///   the `Servo` instance and are not made concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_clear_session_cookies_async(
    servo: *mut Servo,
    callback: Option<unsafe extern "C" fn(ServoSiteDataError, *mut c_void)>,
    user_data: *mut c_void,
) -> i32 {
    if servo.is_null() {
        crate::set_last_error("servo_site_data_clear_session_cookies_async: null servo");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        servo
            .site_data_manager()
            .clear_session_cookies_with_result(move |result| {
                let code = match result {
                    Ok(()) => ServoSiteDataError::Success,
                    Err(error) => site_data_error_to_c(error),
                };
                if let Some(callback) = callback {
                    crate::catch_unwind_or((), || {
                        // SAFETY: The caller guarantees the callback and
                        // user_data remain valid until invocation.
                        unsafe { callback(code, user_data) };
                    });
                }
            });
        0
    })
}

/// Returns cookies visible to `url` as a string list of `name=value` pairs.
/// `source`: 0 for HTTP, 1 for non-HTTP. Returns NULL for invalid arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_cookies_for_url(
    servo: *mut Servo,
    url: *const c_char,
    source: i32,
) -> *mut ServoStringList {
    if servo.is_null() || url.is_null() {
        crate::set_last_error("servo_site_data_cookies_for_url: null argument");
        return std::ptr::null_mut();
    }
    let source = match source {
        0 => CookieSource::HTTP,
        1 => CookieSource::NonHTTP,
        _ => {
            crate::set_last_error("servo_site_data_cookies_for_url: invalid cookie source");
            return std::ptr::null_mut();
        },
    };
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees valid input pointers.
        let Some(url) = (unsafe { CStr::from_ptr(url) }).to_str().ok() else {
            crate::set_last_error("servo_site_data_cookies_for_url: invalid UTF-8 URL");
            return std::ptr::null_mut();
        };
        let Ok(url) = url::Url::parse(url) else {
            crate::set_last_error("servo_site_data_cookies_for_url: invalid URL");
            return std::ptr::null_mut();
        };
        let servo = unsafe { &*servo };
        let cookies = servo.site_data_manager().cookies_for_url(url, source);
        let strings = cookies
            .iter()
            .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
            .collect::<Vec<_>>();
        Box::into_raw(ServoStringList::from_strings(strings))
    })
}

/// Parses and queues a cookie string for `url`. Returns a status code; the
/// write itself is asynchronous and handled by the network thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_site_data_set_cookie(
    servo: *mut Servo,
    url: *const c_char,
    cookie: *const c_char,
) -> ServoSiteDataError {
    if servo.is_null() || url.is_null() || cookie.is_null() {
        crate::set_last_error("servo_site_data_set_cookie: null argument");
        return ServoSiteDataError::InvalidArgument;
    }
    crate::catch_unwind_or(ServoSiteDataError::InvalidArgument, || {
        // SAFETY: The caller guarantees valid C strings.
        let Some(url) = (unsafe { CStr::from_ptr(url) }).to_str().ok() else {
            crate::set_last_error("servo_site_data_set_cookie: invalid UTF-8 URL");
            return ServoSiteDataError::InvalidArgument;
        };
        let Ok(url) = url::Url::parse(url) else {
            crate::set_last_error("servo_site_data_set_cookie: invalid URL");
            return ServoSiteDataError::InvalidArgument;
        };
        let Some(cookie) = (unsafe { CStr::from_ptr(cookie) }).to_str().ok() else {
            crate::set_last_error("servo_site_data_set_cookie: invalid UTF-8 cookie");
            return ServoSiteDataError::InvalidArgument;
        };
        let Ok(cookie) = cookie::Cookie::parse(cookie.to_owned()) else {
            crate::set_last_error("servo_site_data_set_cookie: invalid cookie");
            return ServoSiteDataError::InvalidArgument;
        };
        let servo = unsafe { &*servo };
        servo
            .site_data_manager()
            .set_cookie_for_url(url, cookie.into_owned(), None);
        ServoSiteDataError::Success
    })
}

// ---------------------------------------------------------------------------
// Network manager
// ---------------------------------------------------------------------------

/// Sets the online state used by the network stack. Returns 0 on success, or
/// -1 for a null Servo handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_network_set_online_state(servo: *mut Servo, online: bool) -> i32 {
    if servo.is_null() {
        crate::set_last_error("servo_network_set_online_state: null servo");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        let network_manager: std::cell::Ref<'_, NetworkManager> = servo.network_manager();
        network_manager.set_online_state(online);
        0
    })
}

/// Returns the in-memory HTTP cache keys as a string list. Returns NULL on a
/// null Servo handle or panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_network_cache_entries(servo: *mut Servo) -> *mut ServoStringList {
    if servo.is_null() {
        crate::set_last_error("servo_network_cache_entries: null servo");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        let network_manager = servo.network_manager();
        let entries = network_manager
            .cache_entries()
            .into_iter()
            .map(|entry| entry.key().to_owned())
            .collect::<Vec<_>>();
        Box::into_raw(ServoStringList::from_strings(entries))
    })
}

/// Clears the HTTP cache. Returns 0 on success, 1 if the resource thread is
/// unavailable, 2 on disk cache failure, or -1 for invalid input/panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_network_clear_cache(servo: *mut Servo) -> i32 {
    if servo.is_null() {
        crate::set_last_error("servo_network_clear_cache: null servo");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        let network_manager = servo.network_manager();
        match network_manager.clear_cache() {
            Ok(()) => 0,
            Err(CacheClearError::ResourceThreadUnavailable) => {
                crate::set_last_error("servo_network_clear_cache: resource thread unavailable");
                1
            },
            Err(CacheClearError::DiskCache) => {
                crate::set_last_error("servo_network_clear_cache: disk cache failure");
                2
            },
        }
    })
}

/// Stores the HTTP cache to disk, blocking until the constellation responds.
/// Returns 0 on completion, or -1 for a null Servo handle/panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_network_store_http_cache_to_disk(servo: *mut Servo) -> i32 {
    if servo.is_null() {
        crate::set_last_error("servo_network_store_http_cache_to_disk: null servo");
        return -1;
    }
    crate::catch_unwind_or(-1, || {
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        let network_manager = servo.network_manager();
        network_manager.store_http_cache_to_disk();
        0
    })
}

// ---------------------------------------------------------------------------
// Memory reports
// ---------------------------------------------------------------------------

/// Synchronously requests a memory report, blocking up to 30 seconds. Returns
/// a newly allocated result, or NULL on failure/timeout/panic.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_create_memory_report(
    servo: *mut Servo,
) -> *mut ServoMemoryReportResult {
    if servo.is_null() {
        crate::set_last_error("servo_create_memory_report: null servo");
        return std::ptr::null_mut();
    }
    crate::catch_unwind_or(std::ptr::null_mut(), || {
        let (sender, receiver) = std::sync::mpsc::channel();
        let callback = match GenericCallback::<MemoryReportResult>::new_once(move |result| {
            let _ = sender.send(result);
        }) {
            Ok(callback) => callback,
            Err(error) => {
                crate::set_last_error_args(format_args!(
                    "servo_create_memory_report: failed to create callback: {error:?}"
                ));
                return std::ptr::null_mut();
            },
        };
        // SAFETY: The caller guarantees a valid handle.
        let servo = unsafe { &*servo };
        servo.create_memory_report(callback);
        match receiver.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(result)) => Box::into_raw(Box::new(ServoMemoryReportResult { inner: result })),
            Ok(Err(error)) => {
                crate::set_last_error_args(format_args!(
                    "servo_create_memory_report: report failed: {error:?}"
                ));
                std::ptr::null_mut()
            },
            Err(_) => {
                crate::set_last_error("servo_create_memory_report: timed out waiting for report");
                std::ptr::null_mut()
            },
        }
    })
}
