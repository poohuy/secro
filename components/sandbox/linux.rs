/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Linux/Android sandbox backend. OpenHarmony and other Unix targets use the
//! `unsupported` fallback and fail closed when sandboxing is requested.
//!
//! The backend combines:
//! * Landlock ABI v1+ for filesystem allow-listing (unprivileged, available
//!   since Linux 5.13) and
//! * a seccomp-bpf filter that denies process creation, ptrace, mount and
//!   other dangerous syscalls, and prevents creation of non-UNIX sockets.
//!
//! Landlock ABI v3 (Linux 6.2) added `LANDLOCK_ACCESS_FS_TRUNCATE`, but Landlock
//! only governs paths opened after enforcement and does not mediate metadata
//! changes. The seccomp filter therefore always denies `truncate`,
//! `ftruncate` (including 32-bit `truncate64`/`ftruncate64`), `fallocate` and
//! metadata-mutating syscalls. `open(..., O_TRUNC)` requires Landlock's
//! `WRITE_FILE` right on every ABI (and `TRUNCATE` when ABI v3+ handles it);
//! neither right is granted to read-only allowlist entries.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::SandboxProfile;

mod seccomp;

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
// Landlock ABI v1 is sufficient for the read-only filesystem boundary because
// the seccomp filter independently denies truncation and metadata mutation on
// every ABI. REFER control arrived in ABI v2 and is included in the ruleset
// when available; read-only profiles do not grant any write, remove or
// directory-creation rights, so lacking REFER on ABI v1 does not allow writes
// outside the allowlist.
const MIN_LANDLOCK_ABI: u32 = 1;

const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

// Linux ABI syscalls are identical on every supported architecture.
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = libc::SYS_landlock_create_ruleset;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = libc::SYS_landlock_add_rule;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = libc::SYS_landlock_restrict_self;

#[repr(C)]
struct RulesetAttrV1 {
    handled_access_fs: u64,
}

#[repr(C)]
struct RulesetAttrV4 {
    handled_access_fs: u64,
    handled_access_net: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}
const _: () = assert!(std::mem::size_of::<PathBeneathAttr>() == 12);

pub(crate) fn is_supported() -> bool {
    if !seccomp::supported_architecture() {
        return false;
    }
    // Android kernels generally do not enable Landlock; there the sandbox
    // applies seccomp and relies on the Android application sandbox for
    // filesystem isolation. On Linux, filesystem isolation is mandatory.
    cfg!(target_os = "android") || landlock_abi().is_some_and(|abi| abi >= MIN_LANDLOCK_ABI)
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    if !seccomp::supported_architecture() {
        return Some("seccomp sandboxing is unavailable on this architecture");
    }
    if !cfg!(target_os = "android") && !landlock_abi().is_some_and(|abi| abi >= MIN_LANDLOCK_ABI) {
        return Some("Linux Landlock is unavailable (requires kernel 5.13+ with Landlock enabled)");
    }
    None
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    landlock_abi().is_some_and(|abi| abi >= MIN_LANDLOCK_ABI)
}

fn landlock_abi() -> Option<u32> {
    // SAFETY: `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)`
    // is the documented ABI version probe and does not dereference pointers.
    let version = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    (version > 0).then_some(version as u32)
}

pub(crate) fn activate_in_child(profile: &SandboxProfile) -> io::Result<()> {
    let landlock_abi = landlock_abi().filter(|abi| *abi >= MIN_LANDLOCK_ABI);
    #[cfg(not(target_os = "android"))]
    let landlock_abi = landlock_abi.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "Linux Landlock (kernel 5.13+) is unavailable on this kernel",
        )
    })?;

    // Disable core dumps and debugging of the content process. Failing to
    // apply either restriction must abort sandbox activation (fail closed).
    let zero_limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `zero_limit` is a valid rlimit structure.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero_limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: prctl with PR_SET_DUMPABLE takes integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // `no_new_privs` is required for both Landlock and seccomp filters applied
    // by an unprivileged process.
    // SAFETY: prctl with PR_SET_NO_NEW_PRIVS takes integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }

    #[cfg(not(target_os = "android"))]
    apply_landlock(profile, landlock_abi)?;
    #[cfg(target_os = "android")]
    if let Some(landlock_abi) = landlock_abi {
        apply_landlock(profile, landlock_abi)?;
    }
    seccomp::apply(profile)?;
    Ok(())
}

fn handled_filesystem_access(abi: u32) -> u64 {
    let mut access = LANDLOCK_ACCESS_FS_EXECUTE
        | LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_READ_FILE
        | LANDLOCK_ACCESS_FS_READ_DIR
        | (1 << 4) // REMOVE_DIR
        | (1 << 5) // REMOVE_FILE
        | (1 << 6) // MAKE_CHAR
        | (1 << 7) // MAKE_DIR
        | (1 << 8) // MAKE_REG
        | (1 << 9) // MAKE_SOCK
        | (1 << 10) // MAKE_FIFO
        | (1 << 11) // MAKE_BLOCK
        | (1 << 12); // MAKE_SYM
    if abi >= 2 {
        access |= LANDLOCK_ACCESS_FS_REFER;
    }
    if abi >= 3 {
        access |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }
    access
}

fn apply_landlock(profile: &SandboxProfile, abi: u32) -> io::Result<()> {
    let handled_access_fs = handled_filesystem_access(abi);
    let handled_access_net = if !profile.allows_network() && abi >= 4 {
        LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP
    } else {
        0
    };

    // SAFETY: The attribute structures are initialized and their size matches
    // the ABI version passed to `landlock_create_ruleset`.
    let ruleset_fd = unsafe {
        if abi >= 4 {
            let attr = RulesetAttrV4 {
                handled_access_fs,
                handled_access_net,
            };
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const _ as *const libc::c_void,
                std::mem::size_of::<RulesetAttrV4>(),
                0u32,
            )
        } else {
            let attr = RulesetAttrV1 { handled_access_fs };
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const _ as *const libc::c_void,
                std::mem::size_of::<RulesetAttrV1>(),
                0u32,
            )
        }
    };
    if ruleset_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ruleset_fd = ruleset_fd as i32;
    let ruleset = OwnedFdGuard(ruleset_fd);

    // Files that are required by the runtime or the embedder. Missing optional
    // paths are skipped; the filesystem is still restricted to these rules.
    let default_files: &[&str] = &[
        "/dev/urandom",
        "/dev/null",
        "/etc/ld.so.cache",
        "/etc/localtime",
    ];
    let default_dirs: &[&str] = &[
        "/lib",
        "/lib64",
        "/usr/lib",
        "/usr/lib64",
        "/usr/libexec",
        "/usr/share",
        "/usr/local/lib",
        "/usr/local/share",
        "/etc/fonts",
        "/proc/self",
    ];

    let mut files: Vec<std::path::PathBuf> =
        default_files.iter().map(std::path::PathBuf::from).collect();
    files.extend(profile.read_only_files().iter().cloned());
    let mut dirs: Vec<std::path::PathBuf> =
        default_dirs.iter().map(std::path::PathBuf::from).collect();
    dirs.extend(profile.read_only_dirs().iter().cloned());

    for path in &files {
        let mut allowed = LANDLOCK_ACCESS_FS_READ_FILE;
        if path == Path::new("/dev/null") {
            allowed |= LANDLOCK_ACCESS_FS_WRITE_FILE;
        }
        add_path_rule(ruleset.0, path, allowed, false)?;
    }
    for path in &dirs {
        add_path_rule(
            ruleset.0,
            path,
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR,
            true,
        )?;
    }

    // SAFETY: `ruleset_fd` is a valid Landlock ruleset descriptor. The call
    // restricts only the calling thread and its future children.
    let result = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset.0, 0u32) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn add_path_rule(
    ruleset_fd: i32,
    path: &Path,
    allowed_access: u64,
    directory: bool,
) -> io::Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if directory && !metadata.is_dir() {
        return Ok(());
    }
    if !directory && metadata.is_dir() {
        return Ok(());
    }

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sandbox path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path. O_PATH|O_CLOEXEC opens
    // the inode without granting read access to the process.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(error);
    }
    let fd_guard = OwnedFdGuard(fd);

    let attr = PathBeneathAttr {
        allowed_access,
        parent_fd: fd_guard.0,
    };
    // SAFETY: `attr` is a valid LANDLOCK_RULE_PATH_BENEATH attribute and
    // `ruleset_fd` is a valid ruleset descriptor.
    let result = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const _ as *const libc::c_void,
            0u32,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct OwnedFdGuard(i32);

impl Drop for OwnedFdGuard {
    fn drop(&mut self) {
        // SAFETY: The descriptor is owned by this guard and closed exactly once.
        unsafe {
            let _ = libc::close(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handled_filesystem_access_tracks_landlock_abi() {
        let v1 = handled_filesystem_access(1);
        assert_eq!(v1 & LANDLOCK_ACCESS_FS_REFER, 0);
        assert_eq!(v1 & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
        assert_ne!(v1 & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);

        let v2 = handled_filesystem_access(2);
        assert_ne!(v2 & LANDLOCK_ACCESS_FS_REFER, 0);
        assert_eq!(v2 & LANDLOCK_ACCESS_FS_TRUNCATE, 0);

        let v3 = handled_filesystem_access(3);
        assert_ne!(v3 & LANDLOCK_ACCESS_FS_REFER, 0);
        assert_ne!(v3 & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
    }

    #[test]
    fn abi_v1_rules_do_not_include_v2_or_v3_rights() {
        let v1 = handled_filesystem_access(1);
        assert_eq!(v1 & LANDLOCK_ACCESS_FS_REFER, 0);
        assert_eq!(v1 & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
    }
}
