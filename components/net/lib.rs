/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]

pub mod async_runtime;
pub mod connector;
pub mod cookie;
pub mod cookie_storage;
mod decoder;
mod devtools;
mod disk_cache;
mod disk_cache_db;
pub mod embedder;
pub mod filemanager_thread;
mod hosts;
pub mod hsts;
pub mod http_cache;
pub mod http_loader;
pub mod image_cache;
pub mod local_directory_listing;
mod local_network;
pub mod protocols;
pub mod request_interceptor;
pub mod resource_thread;
pub mod subresource_integrity;
#[cfg(not(target_env = "ohos"))]
pub mod system_resolver;
#[cfg(feature = "test-util")]
pub mod test_util;
mod websocket_loader;

/// An implementation of the [Fetch specification](https://fetch.spec.whatwg.org/)
pub mod fetch {
    pub mod cors_cache;
    pub mod fetch_params;
    pub mod headers;
    pub mod methods;
}

/// Whether certificate errors may be ignored in this build.
///
/// Ignoring certificate validation is a test-only escape hatch (used by WPT).
/// Builds without debug assertions (release and production) always enforce
/// certificate validation and only log the ignored request. The
/// `checked-release` test profile keeps debug assertions enabled, so it keeps
/// the test escape hatch.
pub fn effective_ignore_certificate_errors(requested: bool) -> bool {
    if requested && !cfg!(debug_assertions) {
        log::warn!(
            "ignore_certificate_errors is not supported in release builds; keeping certificate validation enabled"
        );
        false
    } else {
        requested
    }
}

/// A module for re-exports of items used in unit tests.
pub mod test {
    pub use crate::decoder::{BodyStreamError, DECODER_BUFFER_SIZE, map_decode_error};
    pub use crate::hosts::parse_hostsfile;
    pub use crate::http_loader::HttpState;
}
