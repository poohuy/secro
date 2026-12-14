/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Windows content-process sandbox placeholder.
//!
//! A real Windows backend needs AppContainer/Job Object setup before the
//! content process starts. Until that exists the sandbox must fail closed:
//! callers refuse to spawn a sandboxed content process instead of silently
//! running it unsandboxed.

use std::io;

use crate::SandboxProfile;

pub(crate) fn is_supported() -> bool {
    false
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    Some("content process sandbox is unavailable on Windows")
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    false
}

pub(crate) fn activate_in_child(_profile: &SandboxProfile) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "content process sandbox is unavailable on Windows",
    ))
}
