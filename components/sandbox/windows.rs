/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Unsupported Windows content-process sandbox backend.
//!
//! AppContainer isolation must be established by the parent in
//! `CreateProcessW` via `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, together
//! with AppContainer-SID ACLs, a Job Object and restricted handle inheritance;
//! it cannot be applied retroactively in the child. In addition, the vendored
//! `ipc-channel` Windows transport creates named pipes without an AppContainer
//! DACL and transfers handles by opening the peer process with
//! `PROCESS_DUP_HANDLE`, which an AppContainer child cannot do to the browser
//! process. Until a parent-side launch API, an AppContainer-compatible IPC
//! handle-transfer/DACL design and Windows runtime tests exist, the sandbox
//! must fail closed: callers refuse to spawn a sandboxed content process
//! instead of silently running it unsandboxed. Windows is outside the
//! supported sandbox matrix.

use std::io;

use crate::SandboxProfile;

pub(crate) fn is_supported() -> bool {
    false
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    Some(
        "content process sandbox is unsupported on Windows (AppContainer launch and IPC handle transfer are not implemented)",
    )
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    false
}

pub(crate) fn activate_in_child(_profile: &SandboxProfile) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "content process sandbox is unsupported on Windows (AppContainer launch and IPC handle transfer are not implemented)",
    ))
}
