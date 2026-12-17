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

/// Closes every inherited file descriptor above stdio in a forked child.
///
/// This is intended for a Unix `CommandExt::pre_exec` hook, so it only uses
/// async-signal-safe primitives and fails closed on errors. Secro content
/// processes receive their bootstrap token through argv and create IPC
/// sockets after `exec`, so no inherited descriptor is required. Closing
/// descriptors above stdio before `exec` prevents an embedder or browser
/// process from accidentally leaking a writable file, pipe, or pre-opened
/// AF_UNIX datagram socket into the sandboxed content process.
#[cfg(unix)]
pub fn close_inherited_fds() -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // Linux 5.9+ / Android 16+ kernels provide close_range(2). Sandboxed
        // content requires Linux 6.7+ or Android 16+, so this is the fast and
        // complete path; fall back to a bounded close loop only on ENOSYS.
        let result = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOSYS) {
            return Err(error);
        }
        close_fd_range_loop()
    }
    #[cfg(target_os = "macos")]
    {
        close_fd_range_loop()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "closing inherited file descriptors is unsupported on this platform",
        ))
    }
}

/// Installs [`close_inherited_fds`] as a `pre_exec` hook on a Unix
/// [`std::process::Command`](std::process::Command).
///
/// This encapsulates the `CommandExt::pre_exec` unsafe contract in one place
/// so callers (such as the constellation content-process spawner) do not need
/// an `unsafe` block.
#[cfg(unix)]
pub fn close_inherited_fds_on_spawn(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `close_inherited_fds` only calls async-signal-safe close/close_range
    // primitives, uses no allocation or locks, and returns an error so the
    // child exec fails closed if closing descriptors fails.
    unsafe {
        command.pre_exec(close_inherited_fds);
    }
}

#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android", target_os = "macos")
))]
fn close_fd_range_loop() -> std::io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit structure.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // macOS caps open files per process at kern.maxfilesperproc (61440 by
    // default), and Linux only reaches this fallback on kernels without
    // close_range(2); 65536 covers the default descriptor tables while
    // keeping the pre-exec loop bounded.
    let max_fd = if limit.rlim_cur == libc::RLIM_INFINITY {
        65_536
    } else {
        limit.rlim_cur.min(65_536)
    } as i32;
    for fd in 3..max_fd {
        // SAFETY: closing every descriptor above stdio; EBADF for unused fds is
        // intentionally ignored.
        unsafe {
            libc::close(fd);
        }
    }
    Ok(())
}
