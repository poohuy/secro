/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! FreeBSD content-process sandbox placeholder.
//!
//! Capsicum capability mode (`cap_enter`) would deny all global namespace
//! access, including the system font and resource files that the content
//! process needs after startup. Until those resources can be passed as
//! pre-opened descriptors, report the platform as unsupported so that callers
//! fail closed when sandboxing is requested.

use std::io;

use crate::SandboxProfile;

pub(crate) fn is_supported() -> bool {
    false
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    Some(
        "content process sandbox is unavailable on FreeBSD without a pre-opened resource descriptor implementation",
    )
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    false
}

pub(crate) fn activate_in_child(_profile: &SandboxProfile) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "content process sandbox is unavailable on FreeBSD",
    ))
}
