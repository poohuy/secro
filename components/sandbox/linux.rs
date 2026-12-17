/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Linux/Android sandbox backend. Supported targets are Linux 6.7+ with
//! Landlock ABI v4+ and GrapheneOS/Android 16+ with a Landlock-enabled
//! kernel and permitted Landlock syscalls; legacy kernels and all other
//! targets fail closed when sandboxing is requested. OpenHarmony and other
//! Unix targets use the `unsupported` fallback.
//!
//! The backend combines:
//! * Landlock ABI v4+ for filesystem and TCP allow-listing (unprivileged,
//!   available since Linux 6.7 for Linux and in Landlock-enabled Android
//!   kernels). When the running kernel supports Landlock ABI v6+, the ruleset
//!   additionally scopes abstract UNIX domain sockets; ABI v9+ also handles
//!   `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` so content processes cannot connect to
//!   pathname UNIX sockets outside their own domain, and
//! * a seccomp-bpf filter that denies process creation, ptrace, mount and
//!   other dangerous syscalls, and allows only socket families in the policy
//!   (`AF_UNIX`, plus `AF_INET`/`AF_INET6` when network access is enabled).
//!   AF_UNIX `socket(2)` is restricted to `SOCK_STREAM`, and `socketpair(2)` is
//!   restricted to `SOCK_STREAM`/`SOCK_SEQPACKET`, so no new unconnected or
//!   connected datagram socket can be created for `sendmsg(2)` with an explicit
//!   destination. Without network access, outbound AF_UNIX `connect`,
//!   `sendmmsg`, and `sendto` with an explicit destination address are denied
//!   as defense in depth so the content process cannot reach user services
//!   (D-Bus, Wayland, X11, systemd). On ARM and powerpc64 `socketcall(2)` is
//!   denied entirely; 32-bit x86 is unsupported and fails closed because its
//!   libc may route `socketpair(2)` through `socketcall(2)`. Enabling
//!   `allow_network` requires Landlock ABI v9+ so pathname AF_UNIX
//!   connect/sendmsg remains restricted, and fails closed on older kernels.
//!
//! On Android the allowlist includes the platform fonts, APEX/system
//! libraries, linker configuration and timezone data required by an app
//! process. Embedder-supplied resources and native libraries must be returned
//! through [`SandboxProfile`].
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
// Landlock ABI v4 (Linux 6.7) includes filesystem REFER/TRUNCATE and TCP
// bind/connect rights. Older ABI versions are legacy and rejected: the
// sandbox only supports current kernels. The seccomp filter still denies
// truncation and metadata mutation because even ABI v4 does not control
// pre-opened descriptors or chmod/chown/utimensat/xattr operations.
const MIN_LANDLOCK_ABI: u32 = 4;

const LINUX_DEFAULT_FILES: &[&str] = &[
    "/dev/urandom",
    "/dev/null",
    "/etc/ld.so.cache",
    "/etc/localtime",
];
const LINUX_DEFAULT_DIRS: &[&str] = &[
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

// Android system paths used by a content process after sandbox activation:
// native linker configuration, platform fonts/font config, APEX and system
// libraries, and timezone data. Only explicit read-only files/directories are
// listed; never the whole `/system`, `/apex`, or `/data` trees.
const ANDROID_DEFAULT_FILES: &[&str] = &[
    "/dev/urandom",
    "/dev/null",
    "/linkerconfig/ld.config.txt",
    "/system/etc/fonts.xml",
    "/system/etc/font_fallback.xml",
    "/system/etc/ld.config.txt",
    "/system/usr/share/zoneinfo/tzdata",
    "/apex/com.android.runtime/etc/tz/tzdata",
];
const ANDROID_DEFAULT_DIRS: &[&str] = &[
    "/system/fonts",
    "/product/fonts",
    "/system_ext/fonts",
    "/vendor/fonts",
    "/data/fonts",
    "/system/etc/fonts",
    "/product/etc/fonts",
    "/system_ext/etc/fonts",
    "/vendor/etc/fonts",
    "/system/lib",
    "/system/lib64",
    "/system_ext/lib",
    "/system_ext/lib64",
    "/product/lib",
    "/product/lib64",
    "/vendor/lib",
    "/vendor/lib64",
    "/apex/com.android.runtime/lib",
    "/apex/com.android.runtime/lib64",
    "/apex/com.android.art/lib",
    "/apex/com.android.art/lib64",
    "/apex/com.android.conscrypt/lib",
    "/apex/com.android.conscrypt/lib64",
    "/apex/com.android.media/lib",
    "/apex/com.android.media/lib64",
    "/proc/self",
];

fn default_files() -> &'static [&'static str] {
    if cfg!(target_os = "android") {
        ANDROID_DEFAULT_FILES
    } else {
        LINUX_DEFAULT_FILES
    }
}

fn default_dirs() -> &'static [&'static str] {
    if cfg!(target_os = "android") {
        ANDROID_DEFAULT_DIRS
    } else {
        LINUX_DEFAULT_DIRS
    }
}

fn landlock_unavailable_reason() -> &'static str {
    if cfg!(target_os = "android") {
        "Android Landlock ABI v4+ is unavailable (requires Android 16+ with a Landlock-enabled kernel and permitted Landlock syscalls)"
    } else {
        "Linux Landlock ABI v4+ is unavailable (requires kernel 6.7+ with Landlock enabled)"
    }
}

const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;
// ABI v9 (Linux 7.1+): connect/sendmsg to pathname UNIX sockets outside the
// Landlock domain are denied when this right is handled without a grant.
const LANDLOCK_ACCESS_FS_RESOLVE_UNIX: u64 = 1 << 16;
const LANDLOCK_ABI_SCOPED_ABSTRACT_UNIX: u32 = 6;
const LANDLOCK_ABI_RESOLVE_UNIX: u32 = 9;
// `scoped` bit from ABI v6 restricting connections to abstract UNIX sockets.
const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;

const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

// Linux ABI syscalls are identical on every supported architecture.
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = libc::SYS_landlock_create_ruleset;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = libc::SYS_landlock_add_rule;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = libc::SYS_landlock_restrict_self;

#[repr(C)]
struct RulesetAttrV4 {
    handled_access_fs: u64,
    handled_access_net: u64,
}

#[repr(C)]
struct RulesetAttrV6 {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}
const _: () = assert!(std::mem::size_of::<PathBeneathAttr>() == 12);

pub(crate) fn is_supported() -> bool {
    seccomp::supported_architecture() && landlock_abi().is_some_and(|abi| abi >= MIN_LANDLOCK_ABI)
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    if !seccomp::supported_architecture() {
        return Some("seccomp sandboxing is unavailable on this architecture");
    }
    if !landlock_abi().is_some_and(|abi| abi >= MIN_LANDLOCK_ABI) {
        return Some(landlock_unavailable_reason());
    }
    None
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    is_supported()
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
    let abi = landlock_abi()
        .filter(|abi| *abi >= MIN_LANDLOCK_ABI)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, landlock_unavailable_reason()))?;
    validate_landlock_profile(profile, abi)?;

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

    apply_landlock(profile, abi)?;
    seccomp::apply(profile)?;
    Ok(())
}

fn validate_landlock_profile(profile: &SandboxProfile, abi: u32) -> io::Result<()> {
    // Enabling TCP access also removes the seccomp connect/sendto/sendmmsg
    // denials. On Linux/Android, only Landlock ABI v9+ mediates pathname
    // AF_UNIX connect/sendmsg (LANDLOCK_ACCESS_FS_RESOLVE_UNIX) and ABI v6+
    // scopes abstract UNIX sockets, so older kernels would reopen local user
    // service egress. Fail closed for network profiles there.
    if profile.allows_network() && abi < LANDLOCK_ABI_RESOLVE_UNIX {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "allow_network requires Landlock ABI v9+ so AF_UNIX pathname connect/sendmsg remains restricted",
        ));
    }
    Ok(())
}

fn handled_filesystem_access() -> u64 {
    LANDLOCK_ACCESS_FS_EXECUTE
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
        | (1 << 12) // MAKE_SYM
        | LANDLOCK_ACCESS_FS_REFER
        | LANDLOCK_ACCESS_FS_TRUNCATE
}

fn apply_landlock(profile: &SandboxProfile, abi: u32) -> io::Result<()> {
    let mut handled_access_fs = handled_filesystem_access();
    if abi >= LANDLOCK_ABI_RESOLVE_UNIX {
        handled_access_fs |= LANDLOCK_ACCESS_FS_RESOLVE_UNIX;
    }
    let handled_access_net = if !profile.allows_network() {
        LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP
    } else {
        0
    };

    // Kernels with Landlock ABI v6+ accept the extended ruleset attribute and
    // restrict connections to abstract UNIX sockets created outside this
    // domain. Older ABI v4/v5 kernels use the smaller attribute and rely on
    // the seccomp syscall filters for outbound Unix socket restrictions.
    let ruleset_fd = if abi >= LANDLOCK_ABI_SCOPED_ABSTRACT_UNIX {
        let attr = RulesetAttrV6 {
            handled_access_fs,
            handled_access_net,
            scoped: LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET,
        };
        // SAFETY: The attribute structure is initialized and its size matches
        // the ABI v6+ ruleset attribute passed to `landlock_create_ruleset`.
        unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const _ as *const libc::c_void,
                std::mem::size_of::<RulesetAttrV6>(),
                0u32,
            )
        }
    } else {
        let attr = RulesetAttrV4 {
            handled_access_fs,
            handled_access_net,
        };
        // SAFETY: The attribute structure is initialized and its size matches
        // the ABI v4+ passed to `landlock_create_ruleset`.
        unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const _ as *const libc::c_void,
                std::mem::size_of::<RulesetAttrV4>(),
                0u32,
            )
        }
    };
    if ruleset_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ruleset_fd = ruleset_fd as i32;
    let ruleset = OwnedFdGuard(ruleset_fd);

    // Files that are required by the runtime or the embedder. Missing or
    // inaccessible optional system paths are skipped; embedder-supplied paths
    // fail hard because the embedder declared them required.
    let mut files: Vec<(std::path::PathBuf, bool)> = default_files()
        .iter()
        .map(|path| (std::path::PathBuf::from(path), true))
        .collect();
    files.extend(
        profile
            .read_only_files()
            .iter()
            .map(|path| (path.clone(), false)),
    );
    let mut dirs: Vec<(std::path::PathBuf, bool)> = default_dirs()
        .iter()
        .map(|path| (std::path::PathBuf::from(path), true))
        .collect();
    dirs.extend(
        profile
            .read_only_dirs()
            .iter()
            .map(|path| (path.clone(), false)),
    );

    for (path, optional) in &files {
        let mut allowed = LANDLOCK_ACCESS_FS_READ_FILE;
        if path == Path::new("/dev/null") {
            allowed |= LANDLOCK_ACCESS_FS_WRITE_FILE;
        }
        add_path_rule(ruleset.0, path, allowed, false, *optional)?;
    }
    for (path, optional) in &dirs {
        add_path_rule(
            ruleset.0,
            path,
            LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR,
            true,
            *optional,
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
    optional_default: bool,
) -> io::Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || (optional_default && error.kind() == io::ErrorKind::PermissionDenied) =>
        {
            return Ok(());
        },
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
        if error.kind() == io::ErrorKind::NotFound
            || (optional_default && error.kind() == io::ErrorKind::PermissionDenied)
        {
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
    fn landlock_v4_rules_include_required_rights() {
        assert_eq!(MIN_LANDLOCK_ABI, 4);
        let v4 = handled_filesystem_access();
        assert_ne!(v4 & LANDLOCK_ACCESS_FS_REFER, 0);
        assert_ne!(v4 & LANDLOCK_ACCESS_FS_TRUNCATE, 0);
        assert_ne!(v4 & LANDLOCK_ACCESS_FS_WRITE_FILE, 0);
        assert_ne!(v4 & LANDLOCK_ACCESS_FS_READ_FILE, 0);
    }

    #[test]
    fn network_profiles_require_landlock_resolve_unix_abi() {
        let mut network_profile = SandboxProfile::new();
        network_profile.allow_network(true);
        let error = validate_landlock_profile(&network_profile, LANDLOCK_ABI_RESOLVE_UNIX - 1)
            .expect_err("network profiles must fail closed before ABI v9");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(validate_landlock_profile(&network_profile, LANDLOCK_ABI_RESOLVE_UNIX).is_ok());
        assert!(validate_landlock_profile(&SandboxProfile::new(), MIN_LANDLOCK_ABI).is_ok());
    }

    #[test]
    fn android_allowlist_covers_runtime_paths_without_whole_trees() {
        for file in [
            "/dev/urandom",
            "/dev/null",
            "/linkerconfig/ld.config.txt",
            "/system/etc/fonts.xml",
            "/system/etc/font_fallback.xml",
            "/system/usr/share/zoneinfo/tzdata",
        ] {
            assert!(
                ANDROID_DEFAULT_FILES.contains(&file),
                "missing file: {file}"
            );
        }
        for dir in [
            "/system/fonts",
            "/system/lib64",
            "/apex/com.android.runtime/lib64",
            "/apex/com.android.art/lib64",
            "/apex/com.android.conscrypt/lib64",
            "/apex/com.android.media/lib64",
            "/proc/self",
        ] {
            assert!(ANDROID_DEFAULT_DIRS.contains(&dir), "missing dir: {dir}");
        }
        for broad in ["/", "/system", "/apex", "/data"] {
            assert!(!ANDROID_DEFAULT_DIRS.contains(&broad));
        }
        assert!(!ANDROID_DEFAULT_FILES.contains(&"/system/etc/passwd"));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn linux_default_allowlist_is_selected_on_desktop() {
        assert!(default_files().contains(&"/etc/ld.so.cache"));
        assert!(default_dirs().contains(&"/usr/lib"));
        assert!(!default_files().contains(&"/linkerconfig/ld.config.txt"));
    }

    #[cfg(target_os = "android")]
    #[test]
    fn android_default_allowlist_is_selected_on_android() {
        assert!(default_files().contains(&"/system/etc/fonts.xml"));
        assert!(default_dirs().contains(&"/system/fonts"));
        assert!(!default_dirs().contains(&"/usr/lib"));
    }
}
