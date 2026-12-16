/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CStr, CString, c_char, c_void};
use std::future::Future;
use std::pin::Pin;

use http::{HeaderName, HeaderValue, StatusCode};

/// Maximum accepted protocol response body size (32 MiB).
pub(crate) const MAX_PROTOCOL_RESPONSE_BODY_LENGTH: usize = 32 * 1024 * 1024;
use servo_api::protocol_handler::{
    DoneChannel, FetchContext, HttpStatus, NetworkError, ProtocolHandler, Request,
    ResourceFetchTiming, Response, ResponseBody,
};

/// An opaque struct representing a request for a resource of a scheme
/// registered with `servo_builder_add_protocol_handler`.
///
/// Handles to requests are only passed to a `ServoProtocolHandlerCallback`
/// and are valid only for the duration of that callback, as are all
/// strings reached from them.
// cbindgen:opaque
pub struct ServoProtocolRequest {
    url: CString,
    method: CString,
}

/// An opaque struct representing the response to a `ServoProtocolRequest`,
/// which the `ServoProtocolHandlerCallback` it is passed to fills in.
///
/// Unless set, the status is 200 and the body is empty.
///
/// Handles to responses are only passed to a `ServoProtocolHandlerCallback`
/// and are valid only for the duration of that callback.
// cbindgen:opaque
pub struct ServoProtocolResponse {
    response: Response,
    body: Vec<u8>,
}

/// A callback used by Servo to load a resource of a scheme registered with
/// `servo_builder_add_protocol_handler`.
///
/// The callback receives:
/// - `request`: a handle to the request. Inspect it with the
///   `servo_protocol_request_*` functions.
/// - `response`: a handle to the response. Fill it in with the
///   `servo_protocol_response_*` functions before returning.
/// - `user_data`: the user data pointer that was passed to
///   `servo_builder_add_protocol_handler`.
///
/// The callback is invoked on one of Servo's internal threads, not on the
/// embedder thread that runs `servo_spin_event_loop`.
pub type ServoProtocolHandlerCallback = unsafe extern "C" fn(
    request: *const ServoProtocolRequest,
    response: *mut ServoProtocolResponse,
    user_data: *mut c_void,
);

/// Gets the URL of `request`.
///
/// Returns a NUL terminated UTF-8 string, which is owned by `request` and
/// valid for as long as it is.
///
/// # Safety
///
/// The caller must ensure that `request` is a non-null pointer to a
/// `ServoProtocolRequest` that is still valid, as documented on
/// `ServoProtocolRequest`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_protocol_request_url(
    request: *const ServoProtocolRequest,
) -> *const c_char {
    if request.is_null() {
        return std::ptr::null();
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `request` documented above.
    unsafe { &*request }.url.as_ptr()
}

/// Gets the method of `request`, such as `GET`.
///
/// Returns a NUL terminated UTF-8 string, which is owned by `request` and
/// valid for as long as it is.
///
/// # Safety
///
/// The caller must ensure that `request` is a non-null pointer to a
/// `ServoProtocolRequest` that is still valid, as documented on
/// `ServoProtocolRequest`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_protocol_request_method(
    request: *const ServoProtocolRequest,
) -> *const c_char {
    if request.is_null() {
        return std::ptr::null();
    }

    // SAFETY: The caller is assumed to uphold the safety requirements
    // for `request` documented above.
    unsafe { &*request }.method.as_ptr()
}

/// Sets the HTTP status code of `response`.
///
/// `status` must be in the valid HTTP range `100..=599`. Invalid values are
/// rejected without modifying the response and are recorded in
/// [`crate::servo_last_error`].
///
/// # Safety
///
/// The caller must ensure that `response` is a non-null pointer to a
/// `ServoProtocolResponse` that is still valid, as documented on
/// `ServoProtocolResponse`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_protocol_response_set_status(
    response: *mut ServoProtocolResponse,
    status: u16,
) {
    if response.is_null() {
        crate::set_last_error("servo_protocol_response_set_status: null response");
        return;
    }
    if !(100..=599).contains(&status) {
        crate::set_last_error_args(format_args!(
            "servo_protocol_response_set_status: invalid status code {status} (must be 100-599)"
        ));
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `response` documented above.
        let response = unsafe { &mut *response };

        let reason = StatusCode::from_u16(status)
            .ok()
            .and_then(|code| code.canonical_reason())
            .unwrap_or_default();
        response.response.status = HttpStatus::new_raw(status, reason.as_bytes().to_vec());
    });
}

/// Adds a header to `response`.
///
/// `name` and `value` are NUL terminated byte strings. Header values are raw
/// HTTP bytes and may contain non-UTF-8 obs-text octets (`0x80..=0xFF`).
/// Invalid header names or values are ignored.
/// The ownership of `name` and `value` remains with the caller after the
/// call.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `response` is a non-null pointer to a `ServoProtocolResponse` that is
///   still valid, as documented on `ServoProtocolResponse`.
/// - `name` and `value` are non-null pointers to C strings that remain
///   unmodified for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_protocol_response_add_header(
    response: *mut ServoProtocolResponse,
    name: *const c_char,
    value: *const c_char,
) {
    if response.is_null() {
        return;
    }
    if name.is_null() || value.is_null() {
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `response` documented above.
        let response = unsafe { &mut *response };

        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `name` and `value` documented above.
        let (name, value) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(value)) };
        let Ok(name) = HeaderName::from_bytes(name.to_bytes()) else {
            return;
        };
        let Ok(value) = HeaderValue::from_bytes(value.to_bytes()) else {
            return;
        };
        response.response.headers.append(name, value);
    });
}

/// Sets the body of `response` to `length` bytes from `data`, which are
/// copied.
///
/// Bodies larger than 32 MiB are rejected (the previous body is kept and an
/// error is recorded in [`crate::servo_last_error`]).
///
/// # Safety
///
/// The caller must ensure that:
///
/// - `response` is a non-null pointer to a `ServoProtocolResponse` that is
///   still valid, as documented on `ServoProtocolResponse`.
/// - `data` is a pointer to `length` bytes that remain unmodified for the
///   duration of the call, and is only `NULL` if `length` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn servo_protocol_response_set_body(
    response: *mut ServoProtocolResponse,
    data: *const u8,
    length: usize,
) {
    if response.is_null() {
        return;
    }
    if data.is_null() && length != 0 {
        crate::set_last_error("servo_protocol_response_set_body: null data with non-zero length");
        return;
    }
    if length > MAX_PROTOCOL_RESPONSE_BODY_LENGTH {
        crate::set_last_error("servo_protocol_response_set_body: body exceeds 32 MiB limit");
        return;
    }

    crate::catch_unwind_or((), || {
        // SAFETY: The caller is assumed to uphold the safety requirements
        // for `response` documented above.
        let response = unsafe { &mut *response };

        response.body = if length == 0 {
            Vec::new()
        } else {
            // SAFETY: The caller is assumed to uphold the safety requirements
            // for `data` documented above.
            unsafe { std::slice::from_raw_parts(data, length) }.to_vec()
        };
    });
}

pub(crate) struct CallbackProtocolHandler {
    callback: ServoProtocolHandlerCallback,
    user_data: *mut c_void,
    is_fetchable: bool,
}

// SAFETY: The embedder guarantees, as documented on
// `servo_builder_add_protocol_handler`, that the callback and its user data
// can be used from any thread.
unsafe impl Send for CallbackProtocolHandler {}
// SAFETY: See above.
unsafe impl Sync for CallbackProtocolHandler {}

impl CallbackProtocolHandler {
    pub(crate) fn new(
        callback: ServoProtocolHandlerCallback,
        user_data: *mut c_void,
        is_fetchable: bool,
    ) -> Self {
        Self {
            callback,
            user_data,
            is_fetchable,
        }
    }
}

impl ProtocolHandler for CallbackProtocolHandler {
    fn load(
        &self,
        request: &mut Request,
        _done_chan: &mut DoneChannel,
        _context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let url = request.current_url();
        let (Ok(url_string), Ok(method)) = (
            CString::new(url.as_str()),
            CString::new(request.method.as_str()),
        ) else {
            return Box::pin(std::future::ready(Response::network_error(
                NetworkError::ResourceLoadError("Invalid URL or method".to_owned()),
            )));
        };
        let callback_request = ServoProtocolRequest {
            url: url_string,
            method,
        };
        let mut callback_response = ServoProtocolResponse {
            response: Response::new(url, ResourceFetchTiming::new(request.timing_type())),
            body: Vec::new(),
        };

        // SAFETY: The embedder is assumed to uphold the safety requirements
        // for `callback` and `user_data` documented on
        // `servo_builder_add_protocol_handler`. `callback_request` and
        // `callback_response` are valid for the call as they are dropped
        // only after `callback` returns.
        unsafe { (self.callback)(&callback_request, &mut callback_response, self.user_data) };

        let ServoProtocolResponse { response, body } = callback_response;
        *response.body.lock() = ResponseBody::Done(body);
        Box::pin(std::future::ready(response))
    }

    fn is_fetchable(&self) -> bool {
        self.is_fetchable
    }
}
