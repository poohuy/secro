/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Operating system level sandboxing for unprivileged content processes.
//!
//! The parent process never relies on a compile-time platform assumption alone:
//! [`is_supported`] reports whether the current kernel can enforce the
//! sandbox, and the child applies or verifies the policy in
//! [`activate_in_child`] before the JavaScript engine starts.
//!
//! Backends whose isolation must be established by the parent before process
//! creation (for example Windows AppContainer) must fail closed until a
//! parent-side launch API and the corresponding IPC boundary exist; writing
//! such a backend as a child-only hook would not enforce the policy.

use std::path::PathBuf;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
use linux as platform;

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
use freebsd as platform;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as platform;

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "windows"
)))]
mod unsupported;
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "windows"
)))]
use unsupported as platform;

/// The set of operations permitted to a sandboxed content process.
///
/// Everything that is not listed is denied. The profile is intentionally
/// read-only: content processes communicate over already-open IPC handles and
/// must not open files for writing or connect to the network directly.
#[derive(Clone, Debug, Default)]
pub struct SandboxProfile {
    read_only_files: Vec<PathBuf>,
    read_only_dirs: Vec<PathBuf>,
    allow_network: bool,
}

impl SandboxProfile {
    /// Creates an empty (most restrictive) profile.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allows read-only access to a single file.
    pub fn add_read_only_file(&mut self, path: impl Into<PathBuf>) {
        self.read_only_files.push(path.into());
    }

    /// Allows read-only access to a single file.
    pub fn with_read_only_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.add_read_only_file(path);
        self
    }

    /// Allows read-only access to every file inside a directory.
    pub fn add_read_only_dir(&mut self, path: impl Into<PathBuf>) {
        self.read_only_dirs.push(path.into());
    }

    /// Allows read-only access to every file inside a directory.
    pub fn with_read_only_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.add_read_only_dir(path);
        self
    }

    /// Allows outbound IP network access. When enabled on Linux/Android, the
    /// seccomp filter still permits only `AF_UNIX`, `AF_INET` and `AF_INET6`
    /// sockets; `AF_PACKET`, `AF_NETLINK`, `AF_VSOCK`, `AF_ALG` and other
    /// families remain denied. AF_UNIX `socket(2)` remains restricted to
    /// `SOCK_STREAM` and `socketpair(2)` to `SOCK_STREAM`/`SOCK_SEQPACKET`, so
    /// local datagram services cannot be reached through `sendmsg(2)`; on ARM
    /// and powerpc64 `socketcall(2)` is denied entirely, and 32-bit x86 is
    /// unsupported and fails closed because its libc may route socket calls
    /// through `socketcall(2)` with the socket type hidden behind a userspace
    /// pointer. Because enabling TCP also removes the seccomp
    /// connect/sendto/sendmmsg denials on Linux/Android, this option requires
    /// Landlock ABI v9+ (which mediates pathname AF_UNIX connect/sendmsg) and
    /// fails closed with `Unsupported` on older kernels. Content processes do
    /// not need this option by default: all network requests go through the
    /// trusted network process.
    pub fn allow_network(&mut self, allow: bool) {
        self.allow_network = allow;
    }

    pub fn read_only_files(&self) -> &[PathBuf] {
        &self.read_only_files
    }

    pub fn read_only_dirs(&self) -> &[PathBuf] {
        &self.read_only_dirs
    }

    pub fn allows_network(&self) -> bool {
        self.allow_network
    }
}

/// Whether the current platform and kernel can enforce a content-process sandbox.
///
/// Supported platforms are macOS (Seatbelt), Linux 6.7+ with Landlock ABI v4+,
/// and GrapheneOS/Android 16+ with a Landlock-enabled kernel. Legacy kernels
/// and every other platform or kernel configuration fail closed.
pub fn is_supported() -> bool {
    platform::is_supported()
}

/// A human-readable reason why [`is_supported`] returned `false`.
pub fn unsupported_reason() -> Option<&'static str> {
    platform::unsupported_reason()
}

/// Whether the active sandbox backend isolates the filesystem.
///
/// This is true on macOS (Seatbelt), Linux with Landlock ABI v4+ (kernel 6.7+),
/// and GrapheneOS/Android 16+ with a Landlock-enabled kernel. Android is only
/// considered supported when Landlock ABI v4+ is available; without it the
/// backend fails closed instead of relying on the application sandbox alone.
/// Linux and Android additionally deny truncation and metadata mutation through
/// seccomp on every supported Landlock ABI.
pub fn filesystem_isolation_supported() -> bool {
    platform::filesystem_isolation_supported()
}

/// Applies the sandbox to the current (content) process.
///
/// This must be called before initializing the JavaScript engine. On failure
/// the caller must terminate the process: continuing without the sandbox
/// would silently weaken the security boundary.
pub fn activate_in_child(profile: &SandboxProfile) -> std::io::Result<()> {
    platform::activate_in_child(profile)
}
