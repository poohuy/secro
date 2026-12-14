/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fallback for platforms without a content-process sandbox backend (for
//! example iOS, where the operating system does not permit spawning custom
//! content processes).

use std::io;

use crate::SandboxProfile;

pub(crate) fn is_supported() -> bool {
    false
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    Some("content process sandbox is unavailable on this platform")
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    false
}

pub(crate) fn activate_in_child(_profile: &SandboxProfile) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "content process sandbox is unavailable on this platform",
    ))
}
