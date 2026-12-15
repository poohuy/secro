/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Minimal seccomp-bpf policy for Linux content processes.
//!
//! The filter defaults to allowing syscalls and denies operations that can
//! escape the process/network boundary. Filesystem access is enforced
//! separately by Landlock; the filter here provides defense in depth by
//! blocking process creation, ptrace, mount, bpf and IP socket creation, and
//! by denying truncation and metadata-mutating syscalls that Landlock does not
//! control for already-open descriptors or metadata operations.

use std::io;

use crate::SandboxProfile;

// Linux UAPI constants from <linux/filter.h> and <linux/seccomp.h>.
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

const SECCOMP_DATA_NR_OFFSET: u32 = 0;
const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
// `seccomp_data.args[0]` is a 64-bit word at offset 16. The BPF filter loads
// 32-bit words with native endianness, so the low half of the argument is at
// a different offset on big-endian targets.
#[cfg(target_endian = "little")]
const SECCOMP_DATA_ARG0_OFFSET: u32 = 16;
#[cfg(target_endian = "big")]
const SECCOMP_DATA_ARG0_OFFSET: u32 = 20;

const PR_SET_SECCOMP: libc::c_int = 22;
// Linux 6.6+ fchmodat2. The syscall number 452 is shared across all
// supported Linux syscall tables (x86/x86_64, arm, aarch64, riscv64 and
// powerpc64).
const SYS_FCHMODAT2: libc::c_long = 452;
const PR_SET_DUMPABLE: u32 = 4;
const PR_SET_PTRACER: u32 = 0x5961_6d61;

// Android bionic targets built from the asm-generic syscall table omit these
// libc constants even though the kernel still exposes the syscalls at the
// standard numbers (45/46 for truncate/ftruncate on aarch64 and riscv64).
#[cfg(all(
    target_os = "android",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
const SYS_TRUNCATE: libc::c_long = 45;
#[cfg(not(all(
    target_os = "android",
    any(target_arch = "aarch64", target_arch = "riscv64")
)))]
const SYS_TRUNCATE: libc::c_long = libc::SYS_truncate;

#[cfg(all(
    target_os = "android",
    any(target_arch = "aarch64", target_arch = "riscv64")
))]
const SYS_FTRUNCATE: libc::c_long = 46;
#[cfg(not(all(
    target_os = "android",
    any(target_arch = "aarch64", target_arch = "riscv64")
)))]
const SYS_FTRUNCATE: libc::c_long = libc::SYS_ftruncate;
const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

/// Linux limits classic BPF seccomp programs to BPF_MAXINSNS instructions.
const BPF_MAXINSNS: usize = 4096;

const CLONE_THREAD: u32 = 0x0001_0000;
const CLONE_NEWTIME: u32 = 0x0000_0080;
const CLONE_NEWNS: u32 = 0x0002_0000;
const CLONE_NEWCGROUP: u32 = 0x0200_0000;
const CLONE_NEWUTS: u32 = 0x0400_0000;
const CLONE_NEWIPC: u32 = 0x0800_0000;
const CLONE_NEWUSER: u32 = 0x1000_0000;
const CLONE_NEWPID: u32 = 0x2000_0000;
const CLONE_NEWNET: u32 = 0x4000_0000;
const FORBIDDEN_CLONE_FLAGS: u32 = CLONE_NEWTIME
    | CLONE_NEWNS
    | CLONE_NEWCGROUP
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNET;

#[cfg(target_arch = "x86")]
const ARCH_NR: u32 = 0x4000_0003;
#[cfg(target_arch = "x86_64")]
const ARCH_NR: u32 = 0xc000_003e;
#[cfg(target_arch = "arm")]
const ARCH_NR: u32 = 0x4000_0028;
#[cfg(target_arch = "aarch64")]
const ARCH_NR: u32 = 0xc000_00b7;
#[cfg(target_arch = "riscv64")]
const ARCH_NR: u32 = 0xc000_00f3;
#[cfg(all(target_arch = "powerpc64", target_endian = "little"))]
const ARCH_NR: u32 = 0xc000_0015;
#[cfg(all(target_arch = "powerpc64", target_endian = "big"))]
const ARCH_NR: u32 = 0x8000_0015;
// Keep the crate buildable on unsupported architectures; `supported_architecture`
// rejects them before the filter can be installed.
#[cfg(not(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "powerpc64"
)))]
const ARCH_NR: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

const fn load_absolute(offset: u32) -> SockFilter {
    SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: offset,
    }
}

const fn jump_eq(value: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter {
        code: BPF_JMP_JEQ_K,
        jt,
        jf,
        k: value,
    }
}

const fn jump_set(value: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter {
        code: BPF_JMP_JSET_K,
        jt,
        jf,
        k: value,
    }
}

const fn ret(value: u32) -> SockFilter {
    SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: value,
    }
}

const fn ret_errno(errno: i32) -> SockFilter {
    ret(SECCOMP_RET_ERRNO | (errno as u32 & 0xffff))
}

/// Whether this architecture has a seccomp filter program below.
pub(crate) const fn supported_architecture() -> bool {
    cfg!(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc64"
    ))
}

/// Applies a seccomp filter that blocks process creation, ptrace, mount,
/// kernel module loading, bpf, io_uring, creation of IP sockets, truncation
/// and filesystem metadata mutation.
///
/// Truncation syscalls are denied on every Landlock ABI version. Landlock
/// only governs paths opened after enforcement, so a descriptor opened before
/// sandbox activation could otherwise truncate a host file; other write
/// operations on inherited writable descriptors still require the embedder
/// not to pass them. Likewise Landlock does not mediate metadata operations
/// such as chmod, chown, utimensat or xattr writes, so those syscalls are
/// denied here. `prctl(PR_SET_DUMPABLE/PR_SET_PTRACER)` is also denied so the
/// content process cannot re-enable tracing after activation.
pub(crate) fn apply(profile: &SandboxProfile) -> io::Result<()> {
    if !supported_architecture() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "seccomp sandboxing is unavailable on this architecture",
        ));
    }

    let program = build_program(profile)?;
    let fprog = SockFprog {
        len: u16::try_from(program.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "seccomp filter is too large")
        })?,
        filter: program.as_ptr(),
    };

    // SAFETY: `fprog` points to the filter program stored in `program`, which
    // remains alive for the duration of the prctl call. PR_SET_NO_NEW_PRIVS was
    // set by the caller before this function.
    let result = unsafe {
        libc::prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &fprog as *const SockFprog as usize as libc::c_ulong,
            0,
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Builds the BPF program without installing it so it can be inspected in tests.
fn build_program(profile: &SandboxProfile) -> io::Result<Vec<SockFilter>> {
    if !supported_architecture() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "seccomp sandboxing is unavailable on this architecture",
        ));
    }

    let mut program = Vec::new();
    let self_pid = std::process::id();

    // Validate the syscall architecture; a process using an unexpected ABI is
    // killed rather than evaluated against the wrong syscall table.
    program.push(load_absolute(SECCOMP_DATA_ARCH_OFFSET));
    program.push(jump_eq(ARCH_NR, 1, 0));
    program.push(ret(SECCOMP_RET_KILL_PROCESS));

    // On x86_64, reject x32 ABI syscalls (same arch value, nr has bit 30 set).
    #[cfg(target_arch = "x86_64")]
    {
        program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
        program.push(jump_set(0x4000_0000, 0, 1));
        program.push(ret_errno(libc::EPERM));
    }

    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    for (syscall, errno) in denied_syscalls() {
        program.push(jump_eq(syscall, 0, 1));
        program.push(ret_errno(errno));
    }

    // clone3 is used by newer glibc as a fast path for thread creation.
    // Returning ENOSYS forces the fallback to clone, which is checked below.
    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    program.push(jump_eq(libc::SYS_clone3 as u32, 0, 1));
    program.push(ret_errno(libc::ENOSYS));

    // Allow clone only when it creates a thread (CLONE_THREAD) and no new
    // namespace flags are requested.
    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    let skip_clone = program.len();
    program.push(jump_eq(libc::SYS_clone as u32, 0, 0));
    program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
    program.push(jump_set(FORBIDDEN_CLONE_FLAGS, 0, 1));
    program.push(ret_errno(libc::EPERM));
    program.push(jump_set(CLONE_THREAD, 1, 0));
    program.push(ret_errno(libc::EPERM));
    let clone_block_end = program.len();
    program[skip_clone].jf = jump_distance(skip_clone, clone_block_end)?;

    // A content process may only signal threads in its own thread group.
    // `kill`, `tkill` and `pidfd_send_signal` are denied in the syscall list;
    // `tgkill` is allowed only when its tgid argument matches this process.
    // (glibc uses tgkill for abort/raise and pthread cancellation.)
    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    let skip_tgkill = program.len();
    program.push(jump_eq(libc::SYS_tgkill as u32, 0, 0));
    program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
    program.push(jump_eq(self_pid, 1, 0));
    program.push(ret_errno(libc::EPERM));
    let tgkill_block_end = program.len();
    program[skip_tgkill].jf = jump_distance(skip_tgkill, tgkill_block_end)?;

    // Keep the process non-dumpable and reject PR_SET_PTRACER so the content
    // process cannot re-enable same-user ptrace/debugging after activation.
    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    let skip_prctl = program.len();
    program.push(jump_eq(libc::SYS_prctl as u32, 0, 0));
    program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
    program.push(jump_eq(PR_SET_DUMPABLE, 0, 1));
    program.push(ret_errno(libc::EPERM));
    program.push(jump_eq(PR_SET_PTRACER, 0, 1));
    program.push(ret_errno(libc::EPERM));
    let prctl_block_end = program.len();
    program[skip_prctl].jf = jump_distance(skip_prctl, prctl_block_end)?;

    // Do not allow creation of non-UNIX sockets. Unix domain sockets are still
    // allowed because ipc-channel uses them for local IPC; this covers IP,
    // packet, netlink, vsock and any other network-capable family.
    if !profile.allows_network() {
        program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
        let skip_socket = program.len();
        program.push(jump_eq(libc::SYS_socket as u32, 0, 0));
        program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
        program.push(jump_eq(libc::AF_UNIX as u32, 1, 0));
        program.push(ret_errno(libc::EPERM));
        let socket_block_end = program.len();
        program[skip_socket].jf = jump_distance(skip_socket, socket_block_end)?;

        #[cfg(target_arch = "x86")]
        {
            // 32-bit x86 multiplexes socket(2) through socketcall(2). Seccomp
            // cannot read the socket domain from the userspace argument pointer,
            // so deny every socketcall subcall except socketpair, which Linux
            // only implements for AF_UNIX. This keeps ipc-channel's local
            // socketpair IPC working while blocking AF_INET/AF_INET6 socket
            // creation through the multiplexor.
            const SOCKETCALL_SOCKETPAIR: u32 = 8;
            program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
            let skip_socketcall = program.len();
            program.push(jump_eq(libc::SYS_socketcall as u32, 0, 0));
            program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
            program.push(jump_eq(SOCKETCALL_SOCKETPAIR, 1, 0));
            program.push(ret_errno(libc::EPERM));
            let socketcall_block_end = program.len();
            program[skip_socketcall].jf =
                jump_distance(skip_socketcall, socketcall_block_end)?;
        }
    }

    program.push(ret(SECCOMP_RET_ALLOW));

    if program.len() > BPF_MAXINSNS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "seccomp filter exceeds BPF_MAXINSNS",
        ));
    }
    Ok(program)
}

fn jump_distance(from: usize, to: usize) -> io::Result<u8> {
    let distance = to.checked_sub(from + 1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "seccomp jump target precedes the jump",
        )
    })?;
    u8::try_from(distance).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "seccomp jump offset does not fit in the BPF jump field",
        )
    })
}

#[cfg(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "powerpc64"
))]
fn denied_syscalls() -> Vec<(u32, i32)> {
    let mut syscalls = vec![
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_kexec_load,
        libc::SYS_reboot,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_open_by_handle_at,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        libc::SYS_syslog,
        libc::SYS_quotactl,
        libc::SYS_lookup_dcookie,
        libc::SYS_vhangup,
        libc::SYS_kcmp,
        libc::SYS_pidfd_getfd,
        libc::SYS_pidfd_open,
        libc::SYS_process_madvise,
        libc::SYS_kill,
        libc::SYS_tkill,
        libc::SYS_pidfd_send_signal,
        libc::SYS_rt_sigqueueinfo,
        libc::SYS_rt_tgsigqueueinfo,
    ]
    .into_iter()
    .map(|syscall| (syscall as u32, libc::EPERM))
    .collect::<Vec<_>>();

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        syscalls.extend([
            (libc::SYS_ioperm as u32, libc::EPERM),
            (libc::SYS_iopl as u32, libc::EPERM),
            (libc::SYS_modify_ldt as u32, libc::EPERM),
            (libc::SYS_fork as u32, libc::EPERM),
            (libc::SYS_vfork as u32, libc::EPERM),
        ]);
    }
    #[cfg(any(target_arch = "arm", target_arch = "powerpc64"))]
    {
        syscalls.extend([
            (libc::SYS_fork as u32, libc::EPERM),
            (libc::SYS_vfork as u32, libc::EPERM),
        ]);
    }
    #[cfg(not(target_os = "android"))]
    {
        // Some musl libc targets omit this constant; the Linux syscall table
        // numbers are stable (asm-generic for aarch64/riscv64, ARM EABI for
        // arm).
        #[cfg(all(target_env = "musl", target_arch = "aarch64"))]
        const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;
        #[cfg(all(target_env = "musl", target_arch = "riscv64"))]
        const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;
        #[cfg(all(target_env = "musl", target_arch = "arm"))]
        const SYS_KEXEC_FILE_LOAD: libc::c_long = 401;
        #[cfg(not(any(
            all(target_env = "musl", target_arch = "aarch64"),
            all(target_env = "musl", target_arch = "riscv64"),
            all(target_env = "musl", target_arch = "arm")
        )))]
        const SYS_KEXEC_FILE_LOAD: libc::c_long = libc::SYS_kexec_file_load;
        syscalls.push((SYS_KEXEC_FILE_LOAD as u32, libc::EPERM));
    }
    // `socketpair(AF_UNIX, SOCK_SEQPACKET, ...)` is used by ipc-channel for
    // local IPC and does not grant access to IP or packet networks, so it is
    // intentionally not denied here. AF_UNIX sockets (including abstract
    // namespace sockets used by local services) remain reachable unless the
    // embedder adds another boundary. On 32-bit x86, when network access is
    // disabled, `build_program` restricts `socketcall` to socketpair: seccomp
    // cannot validate the domain behind its userspace argument pointer, so
    // other socketcall operations (including AF_UNIX socket creation through
    // glibc's socketcall path) are denied fail-closed there.
    syscalls.push((libc::SYS_clock_adjtime as u32, libc::EPERM));

    // Truncation and allocation changes are denied independently of the
    // Landlock ABI: Landlock only checks newly opened descriptors, while a
    // descriptor inherited or opened before activation could otherwise
    // truncate a host file.
    syscalls.extend([
        (SYS_TRUNCATE as u32, libc::EPERM),
        (SYS_FTRUNCATE as u32, libc::EPERM),
        (libc::SYS_fallocate as u32, libc::EPERM),
    ]);
    // 32-bit ABIs may use the LFS-64 syscall variants; deny both forms so a
    // compat or glibc/bionic 64-bit off_t path cannot bypass the rule.
    #[cfg(target_pointer_width = "32")]
    syscalls.extend([
        (libc::SYS_truncate64 as u32, libc::EPERM),
        (libc::SYS_ftruncate64 as u32, libc::EPERM),
    ]);

    // Landlock does not mediate vfs metadata changes (chmod/chown/xattr/utime).
    syscalls.extend([
        (libc::SYS_fchmod as u32, libc::EPERM),
        (libc::SYS_fchmodat as u32, libc::EPERM),
        (libc::SYS_fchown as u32, libc::EPERM),
        (libc::SYS_fchownat as u32, libc::EPERM),
        (libc::SYS_utimensat as u32, libc::EPERM),
        (libc::SYS_setxattr as u32, libc::EPERM),
        (libc::SYS_lsetxattr as u32, libc::EPERM),
        (libc::SYS_fsetxattr as u32, libc::EPERM),
        (libc::SYS_removexattr as u32, libc::EPERM),
        (libc::SYS_lremovexattr as u32, libc::EPERM),
        (libc::SYS_fremovexattr as u32, libc::EPERM),
        // fchmodat2 (Linux 6.6+) has a shared number on all supported tables;
        // denying it on older kernels is harmless (ENOSYS anyway).
        (SYS_FCHMODAT2 as u32, libc::EPERM),
    ]);
    #[cfg(any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "powerpc64"
    ))]
    {
        syscalls.extend([
            (libc::SYS_chmod as u32, libc::EPERM),
            (libc::SYS_chown as u32, libc::EPERM),
            (libc::SYS_lchown as u32, libc::EPERM),
            (libc::SYS_utimes as u32, libc::EPERM),
            (libc::SYS_futimesat as u32, libc::EPERM),
        ]);
        #[cfg(not(target_arch = "arm"))]
        syscalls.push((libc::SYS_utime as u32, libc::EPERM));
    }

    syscalls
}

#[cfg(not(any(
    target_arch = "x86",
    target_arch = "x86_64",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "powerpc64"
)))]
fn denied_syscalls() -> Vec<(u32, i32)> {
    Vec::new()
}

#[cfg(all(
    test,
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "powerpc64"
    )
))]
mod tests {
    use super::*;

    #[test]
    fn filter_is_bounded_and_allows_by_default() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        assert!(program.len() <= BPF_MAXINSNS);
        assert_eq!(program.last().unwrap().code, BPF_RET_K);
        assert_eq!(program.last().unwrap().k, SECCOMP_RET_ALLOW);
    }

    #[test]
    fn filter_has_no_duplicate_denied_syscalls() {
        let mut syscalls = denied_syscalls();
        let count = syscalls.len();
        syscalls.sort_by_key(|(syscall, _)| *syscall);
        syscalls.dedup_by_key(|(syscall, _)| *syscall);
        assert_eq!(syscalls.len(), count);
    }

    #[test]
    fn truncation_and_metadata_syscalls_are_denied() {
        #[allow(unused_mut)]
        let mut protected_syscalls = vec![
            SYS_TRUNCATE as u32,
            SYS_FTRUNCATE as u32,
            libc::SYS_fallocate as u32,
            libc::SYS_fchmod as u32,
            libc::SYS_fchmodat as u32,
            libc::SYS_fchown as u32,
            libc::SYS_fchownat as u32,
            libc::SYS_utimensat as u32,
            libc::SYS_setxattr as u32,
            libc::SYS_lsetxattr as u32,
            libc::SYS_fsetxattr as u32,
            libc::SYS_removexattr as u32,
            libc::SYS_lremovexattr as u32,
            libc::SYS_fremovexattr as u32,
            SYS_FCHMODAT2 as u32,
        ];
        #[cfg(target_pointer_width = "32")]
        protected_syscalls.extend([libc::SYS_truncate64 as u32, libc::SYS_ftruncate64 as u32]);

        let denied = denied_syscalls();
        assert!(protected_syscalls
            .iter()
            .all(|syscall| denied.iter().any(|(denied, _)| denied == syscall)));

        let program = build_program(&SandboxProfile::new()).unwrap();
        assert!(program.len() <= BPF_MAXINSNS);
        assert!(protected_syscalls.iter().all(|syscall| {
            program
                .iter()
                .any(|filter| filter.code == BPF_JMP_JEQ_K && filter.k == *syscall)
        }));
    }

    #[test]
    fn jump_distance_rejects_overflow_and_backwards_targets() {
        assert_eq!(jump_distance(10, 11).unwrap(), 0);
        assert!(jump_distance(10, 10).is_err());
        assert!(jump_distance(0, 300).is_err());
    }

    #[cfg(target_arch = "x86")]
    #[test]
    fn socketcall_is_filtered_only_without_network_permission() {
        assert!(
            !denied_syscalls()
                .iter()
                .any(|(syscall, _)| *syscall == libc::SYS_socketcall as u32)
        );
        let restricted = build_program(&SandboxProfile::new()).unwrap();
        assert!(
            restricted.iter().any(|filter| {
                filter.code == BPF_JMP_JEQ_K && filter.k == libc::SYS_socketcall as u32
            })
        );

        let mut network_profile = SandboxProfile::new();
        network_profile.allow_network(true);
        let unrestricted = build_program(&network_profile).unwrap();
        assert!(unrestricted.iter().all(|filter| {
            !(filter.code == BPF_JMP_JEQ_K && filter.k == libc::SYS_socketcall as u32)
        }));
    }
}
