/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Unsupported FreeBSD content-process sandbox backend.
//!
//! Capsicum capability mode (`cap_enter`) denies all global namespace access.
//! The content process opens absolute paths after sandbox activation: FreeType
//! opens font files, the embedder resource reader may use `std::fs::read`,
//! the SharedWorker branch reads resources, and GStreamer scans plugins and
//! may execute a plugin scanner. Pre-opened descriptors alone cannot make
//! those callers work without converting fonts/resources/media startup to
//! capability-relative `openat` or fd-based access. Until that capability
//! abstraction and a parent-to-child descriptor-passing protocol exist, report
//! the platform as unsupported so callers fail closed when sandboxing is
//! requested; FreeBSD is outside the supported sandbox matrix and embedders
//! must use jail(8), a VM, or another external boundary.

use std::io;

use crate::SandboxProfile;

pub(crate) fn is_supported() -> bool {
    false
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    Some(
        "content process sandbox is unsupported on FreeBSD (Capsicum requires pre-opened capability descriptors and fd-based resource/font access)",
    )
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    false
}

pub(crate) fn activate_in_child(_profile: &SandboxProfile) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "content process sandbox is unsupported on FreeBSD",
    ))
}
