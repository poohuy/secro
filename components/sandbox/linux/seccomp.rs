/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Minimal seccomp-bpf policy for Linux content processes.
//!
//! The filter defaults to allowing syscalls and denies operations that can
//! escape the process/network boundary. Filesystem access is enforced
//! separately by Landlock; the filter here provides defense in depth by
//! blocking process creation, ptrace, mount, bpf and socket creation for
//! families other than AF_UNIX (plus AF_INET/AF_INET6 when the profile allows
//! network access), restricting AF_UNIX sockets to SOCK_STREAM/SOCK_SEQPACKET
//! so unconnected datagram sockets cannot be created, and by denying truncation
//! and metadata-mutating syscalls that Landlock does not control for
//! already-open descriptors or metadata operations.

use std::io;

use crate::SandboxProfile;

macro_rules! supported_architectures {
    ($($item:item)*) => {
        $(
            #[cfg(any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "riscv64",
                target_arch = "powerpc64"
            ))]
            $item
        )*
    };
}

macro_rules! unsupported_architectures {
    ($($item:item)*) => {
        $(
            #[cfg(not(any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "riscv64",
                target_arch = "powerpc64"
            )))]
            $item
        )*
    };
}

// Linux UAPI constants from <linux/filter.h> and <linux/seccomp.h>.
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_ALU_AND_K: u16 = 0x54;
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
// `seccomp_data.args[4]` holds the `sendto(2)` destination pointer. Both
// 32-bit halves are checked to distinguish NULL (a connected socket) from an
// explicit destination address.
#[cfg(target_endian = "little")]
const SECCOMP_DATA_ARG4_LOW_OFFSET: u32 = 16 + 4 * 8;
#[cfg(target_endian = "little")]
const SECCOMP_DATA_ARG4_HIGH_OFFSET: u32 = 16 + 4 * 8 + 4;
#[cfg(target_endian = "big")]
const SECCOMP_DATA_ARG4_LOW_OFFSET: u32 = 16 + 4 * 8 + 4;
#[cfg(target_endian = "big")]
const SECCOMP_DATA_ARG4_HIGH_OFFSET: u32 = 16 + 4 * 8;
// `seccomp_data.args[1]` holds the `socket(2)`/`socketpair(2)` type word.
#[cfg(target_endian = "little")]
const SECCOMP_DATA_ARG1_LOW_OFFSET: u32 = 16 + 8;
#[cfg(target_endian = "big")]
const SECCOMP_DATA_ARG1_LOW_OFFSET: u32 = 16 + 8 + 4;

// Linux `SOCK_TYPE_MASK`; the remaining type bits are flags such as
// SOCK_CLOEXEC and SOCK_NONBLOCK.
const SOCK_TYPE_MASK: u32 = 0xf;

const PR_SET_SECCOMP: libc::c_int = 22;
// Linux 6.6+ fchmodat2. The syscall number 452 is shared across all
// supported Linux syscall tables (x86/x86_64, arm, aarch64, riscv64 and
// powerpc64).
const SYS_FCHMODAT2: libc::c_long = 452;
// socketcall(2) multiplexor number on ARM OABI compatibility and powerpc64;
// the subcall number is passed in arg0. 32-bit x86 is unsupported because its
// libc can route socketpair(2) through socketcall(2), hiding the socket type
// behind a userspace pointer.
#[cfg(any(target_arch = "arm", target_arch = "powerpc64"))]
const SYS_SOCKETCALL: libc::c_long = 102;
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
unsupported_architectures! {
    const ARCH_NR: u32 = 0;
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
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

const fn and_mask(mask: u32) -> SockFilter {
    SockFilter {
        code: BPF_ALU_AND_K,
        jt: 0,
        jf: 0,
        k: mask,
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
    // 32-bit x86 can route socket()/socketpair() through socketcall(2), whose
    // arguments (including the socket type) live behind a userspace pointer
    // seccomp cannot inspect. Refuse the backend instead of permitting an
    // unchecked AF_UNIX datagram socket type.
    ARCH_NR != 0 && !cfg!(target_arch = "x86")
}

/// Applies a seccomp filter that blocks process creation, ptrace, mount,
/// kernel module loading, bpf, io_uring, socket creation outside the allowed
/// address families, truncation and filesystem metadata mutation.
///
/// `AF_UNIX` is always allowed for local IPC, restricted to `SOCK_STREAM` and
/// `SOCK_SEQPACKET` (the types ipc-channel needs), so no new unconnected
/// AF_UNIX `SOCK_DGRAM` socket can be created for `sendmsg(2)` with an explicit
/// destination; when the profile allows network access, `AF_INET` and
/// `AF_INET6` are additionally permitted. All other socket families (including
/// `AF_PACKET`, `AF_NETLINK`, `AF_VSOCK` and `AF_ALG`) remain denied. Direct
/// `socketpair(2)` calls are filtered by family and type as well. On
/// powerpc64 `socketcall(2)` is denied entirely because its arguments cannot be
/// inspected and current ppc64 libc implementations use direct socket syscalls;
/// 32-bit x86 is unsupported and fails closed because its libc may route
/// socketpair(2) through socketcall(2). The direct `socketpair(2)` syscall is
/// allowed only for AF_UNIX stream/seqpacket pairs: it cannot create IP,
/// packet or netlink sockets. When the profile does not allow network access,
/// outbound `connect(2)`, `sendmmsg(2)` and `sendto(2)` with a non-NULL
/// destination address are denied as defense in depth; connected IPC
/// socketpairs continue to work.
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

fn push_socket_family_filter(
    program: &mut Vec<SockFilter>,
    allowed_families: &[u32],
) -> io::Result<()> {
    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    let skip_socket = program.len();
    program.push(jump_eq(libc::SYS_socket as u32, 0, 0));
    program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
    let first_family = program.len();
    for family in allowed_families {
        program.push(jump_eq(*family, 0, 0));
    }
    program.push(ret_errno(libc::EPERM));
    let socket_block_end = program.len();

    // Each family check jumps over the EPERM return to the end of the block.
    for index in 0..allowed_families.len() {
        let filter_index = first_family + index;
        program[filter_index].jt = jump_distance(filter_index, socket_block_end)?;
    }
    program[skip_socket].jf = jump_distance(skip_socket, socket_block_end)?;
    Ok(())
}

/// Restricts AF_UNIX socket types at `socket(2)` and `socketpair(2)`.
///
/// Seccomp cannot inspect the `msghdr` passed to `sendmsg(2)`, so an attacker
/// that can create an unconnected or connected AF_UNIX `SOCK_DGRAM` socket can
/// retarget a datagram to an arbitrary abstract or pathname destination even
/// when `connect(2)`, `sendto(2)` and `sendmmsg(2)` are denied. Blocking
/// `SOCK_DGRAM`/`SOCK_RAW`/other types at both `socket(2)` and `socketpair(2)`
/// closes that egress path; `socket(2)` permits only `SOCK_STREAM` (an
/// unconnected stream socket cannot send to an explicit destination and cannot
/// be connected because `connect(2)` is denied), while `socketpair(2)` permits
/// `SOCK_STREAM` and `SOCK_SEQPACKET` (ipc-channel's connected IPC pairs). When
/// `allow_non_unix_family` is true, a non-AF_UNIX call skips this type check
/// because its family was already restricted by `push_socket_family_filter`;
/// otherwise non-AF_UNIX families are denied here as well.
fn push_unix_socket_type_filter(
    program: &mut Vec<SockFilter>,
    syscall: u32,
    allow_non_unix_family: bool,
    allowed_types: &[u32],
) -> io::Result<()> {
    program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
    let skip_syscall = program.len();
    program.push(jump_eq(syscall, 0, 0));
    program.push(load_absolute(SECCOMP_DATA_ARG0_OFFSET));
    let family_check = program.len();
    program.push(jump_eq(libc::AF_UNIX as u32, 0, 0));
    if !allow_non_unix_family {
        // Non-AF_UNIX families are denied; AF_UNIX skips this return.
        program.push(ret_errno(libc::EPERM));
        program[family_check].jt = 1;
        program[family_check].jf = 0;
    }
    program.push(load_absolute(SECCOMP_DATA_ARG1_LOW_OFFSET));
    program.push(and_mask(SOCK_TYPE_MASK));
    let first_type_check = program.len();
    for socket_type in allowed_types {
        program.push(jump_eq(*socket_type, 0, 0));
    }
    program.push(ret_errno(libc::EPERM));
    let block_end = program.len();
    program[skip_syscall].jf = jump_distance(skip_syscall, block_end)?;
    if allow_non_unix_family {
        program[family_check].jf = jump_distance(family_check, block_end)?;
    }
    for index in 0..allowed_types.len() {
        let check = first_type_check + index;
        program[check].jt = jump_distance(check, block_end)?;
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
    // The accumulator holds the syscall number through the linear checks
    // below. Blocks that load `args[0]` reload the number explicitly.
    for (syscall, errno) in denied_syscalls() {
        program.push(jump_eq(syscall, 0, 1));
        program.push(ret_errno(errno));
    }

    // clone3 is used by newer glibc as a fast path for thread creation.
    // Returning ENOSYS forces the fallback to clone, which is checked below.
    program.push(jump_eq(libc::SYS_clone3 as u32, 0, 1));
    program.push(ret_errno(libc::ENOSYS));

    // Allow clone only when it creates a thread (CLONE_THREAD) and no new
    // namespace flags are requested.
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

    // Always filter the socket address family. AF_UNIX is required by
    // ipc-channel for local IPC; networking profiles additionally allow IP
    // sockets, while packet, netlink, vsock, alg and other families remain
    // denied regardless of the network permission.
    let allowed_families: &[u32] = if profile.allows_network() {
        &[
            libc::AF_UNIX as u32,
            libc::AF_INET as u32,
            libc::AF_INET6 as u32,
        ]
    } else {
        &[libc::AF_UNIX as u32]
    };
    push_socket_family_filter(&mut program, allowed_families)?;
    push_unix_socket_type_filter(
        &mut program,
        libc::SYS_socket as u32,
        true,
        &[libc::SOCK_STREAM as u32],
    )?;
    push_unix_socket_type_filter(
        &mut program,
        libc::SYS_socketpair as u32,
        false,
        &[libc::SOCK_STREAM as u32, libc::SOCK_SEQPACKET as u32],
    )?;

    if !profile.allows_network() {
        // Content processes communicate over inherited connected IPC channels
        // (ipc-channel socketpairs). Outbound UNIX socket connections and
        // datagrams with explicit destinations must not reach user services.
        program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
        let skip_connect = program.len();
        program.push(jump_eq(libc::SYS_connect as u32, 0, 0));
        program.push(ret_errno(libc::EPERM));
        let connect_block_end = program.len();
        program[skip_connect].jf = jump_distance(skip_connect, connect_block_end)?;

        let skip_sendmmsg = program.len();
        program.push(jump_eq(libc::SYS_sendmmsg as u32, 0, 0));
        program.push(ret_errno(libc::EPERM));
        let sendmmsg_block_end = program.len();
        program[skip_sendmmsg].jf = jump_distance(skip_sendmmsg, sendmmsg_block_end)?;

        let skip_sendto = program.len();
        program.push(jump_eq(libc::SYS_sendto as u32, 0, 0));
        program.push(load_absolute(SECCOMP_DATA_ARG4_LOW_OFFSET));
        program.push(jump_eq(0, 1, 0));
        program.push(ret_errno(libc::EPERM));
        program.push(load_absolute(SECCOMP_DATA_ARG4_HIGH_OFFSET));
        program.push(jump_eq(0, 1, 0));
        program.push(ret_errno(libc::EPERM));
        let sendto_block_end = program.len();
        program[skip_sendto].jf = jump_distance(skip_sendto, sendto_block_end)?;
    }

    #[cfg(any(target_arch = "arm", target_arch = "powerpc64"))]
    {
        // ARM EABI kernels can expose the legacy OABI socketcall(2) multiplexor
        // at number 102, and ppc64 exposes socketcall(2) as well; both hide the
        // subcall arguments (including the AF_UNIX socket type) behind a
        // userspace pointer. Current ARM and ppc64 glibc/musl use the direct
        // socket syscalls filtered above, so deny the multiplexor entirely
        // instead of leaving a socketpair(SOCK_DGRAM) bypass.
        program.push(load_absolute(SECCOMP_DATA_NR_OFFSET));
        let skip_socketcall = program.len();
        program.push(jump_eq(SYS_SOCKETCALL as u32, 0, 0));
        program.push(ret_errno(libc::EPERM));
        let socketcall_block_end = program.len();
        program[skip_socketcall].jf = jump_distance(skip_socketcall, socketcall_block_end)?;
    }

    program.push(ret(SECCOMP_RET_ALLOW));

    validate_program_length(program.len())?;
    Ok(program)
}

fn validate_program_length(len: usize) -> io::Result<()> {
    if len > BPF_MAXINSNS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "seccomp filter exceeds BPF_MAXINSNS",
        ));
    }
    Ok(())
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

supported_architectures! {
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
    // Adjusting the clock is not controlled by Landlock.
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
}

unsupported_architectures! {
fn denied_syscalls() -> Vec<(u32, i32)> {
    Vec::new()
}
}

supported_architectures! {
#[cfg(all(test, not(target_arch = "x86")))]
mod tests {
    use super::*;

    const ALLOW: u32 = SECCOMP_RET_ALLOW;

    fn errno(errno: i32) -> u32 {
        SECCOMP_RET_ERRNO | (errno as u32 & 0xffff)
    }

    fn eval_filter(program: &[SockFilter], nr: u32, arch: u32, args: [u64; 6]) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_ne_bytes());
        data[4..8].copy_from_slice(&arch.to_ne_bytes());
        for (index, arg) in args.iter().enumerate() {
            let offset = 16 + index * 8;
            data[offset..offset + 8].copy_from_slice(&arg.to_ne_bytes());
        }
        let mut pc = 0usize;
        let mut accumulator = 0u32;
        loop {
            let instruction = program.get(pc).expect("BPF program must terminate");
            match instruction.code {
                BPF_LD_W_ABS => {
                    let offset = instruction.k as usize;
                    accumulator = u32::from_ne_bytes(
                        data[offset..offset + 4]
                            .try_into()
                            .expect("seccomp data load must be in range"),
                    );
                    pc += 1;
                }
                BPF_ALU_AND_K => {
                    accumulator &= instruction.k;
                    pc += 1;
                },
                BPF_JMP_JEQ_K => {
                    pc += 1 + if accumulator == instruction.k {
                        instruction.jt as usize
                    } else {
                        instruction.jf as usize
                    };
                },
                BPF_JMP_JSET_K => {
                    pc += 1 + if accumulator & instruction.k != 0 {
                        instruction.jt as usize
                    } else {
                        instruction.jf as usize
                    };
                },
                BPF_RET_K => return instruction.k,
                other => panic!("unsupported BPF opcode {other:#x}"),
            }
        }
    }

    fn eval_syscall(program: &[SockFilter], nr: u32, args: [u64; 6]) -> u32 {
        eval_filter(program, nr, ARCH_NR, args)
    }

    #[test]
    fn filter_ends_with_allow() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        assert_eq!(program.last().unwrap().code, BPF_RET_K);
        assert_eq!(program.last().unwrap().k, SECCOMP_RET_ALLOW);
    }

    #[test]
    fn filter_size_limit_is_enforced() {
        assert!(validate_program_length(BPF_MAXINSNS).is_ok());
        let error = validate_program_length(BPF_MAXINSNS + 1)
            .expect_err("oversized programs must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn seccomp_data_arg0_offset_uses_native_endianness() {
        assert_eq!(
            SECCOMP_DATA_ARG0_OFFSET,
            if cfg!(target_endian = "little") { 16 } else { 20 }
        );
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

    #[test]
    fn filter_enforces_dynamic_blocks() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        assert_eq!(
            eval_filter(
                &program,
                libc::SYS_getpid as u32,
                ARCH_NR.wrapping_add(1),
                [0; 6]
            ),
            SECCOMP_RET_KILL_PROCESS
        );
        assert_eq!(eval_syscall(&program, libc::SYS_getpid as u32, [0; 6]), ALLOW);
        assert_eq!(
            eval_syscall(&program, libc::SYS_execve as u32, [0; 6]),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(&program, libc::SYS_clone3 as u32, [0; 6]),
            errno(libc::ENOSYS)
        );

        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_clone as u32,
                [CLONE_THREAD as u64, 0, 0, 0, 0, 0]
            ),
            ALLOW
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_clone as u32,
                [(CLONE_THREAD | CLONE_NEWUSER) as u64, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(&program, libc::SYS_clone as u32, [0; 6]),
            errno(libc::EPERM)
        );

        let self_pid = u64::from(std::process::id());
        assert_eq!(
            eval_syscall(&program, libc::SYS_tgkill as u32, [self_pid, 0, 0, 0, 0, 0]),
            ALLOW
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_tgkill as u32,
                [self_pid + 1, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );

        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_prctl as u32,
                [PR_SET_DUMPABLE as u64, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_prctl as u32,
                [PR_SET_PTRACER as u64, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(&program, libc::SYS_prctl as u32, [1, 0, 0, 0, 0, 0]),
            ALLOW
        );

        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_socket as u32,
                [
                    libc::AF_UNIX as u64,
                    (libc::SOCK_STREAM | libc::SOCK_CLOEXEC) as u64,
                    0,
                    0,
                    0,
                    0,
                ]
            ),
            ALLOW
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_socket as u32,
                [libc::AF_PACKET as u64, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_socket as u32,
                [libc::AF_NETLINK as u64, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(&program, libc::SYS_connect as u32, [0; 6]),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(&program, libc::SYS_sendmmsg as u32, [0; 6]),
            errno(libc::EPERM)
        );
        // sendto is allowed only for connected sockets (NULL destination).
        assert_eq!(
            eval_syscall(&program, libc::SYS_sendto as u32, [0, 0, 0, 0, 0, 0]),
            ALLOW
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_sendto as u32,
                [0, 0, 0, 0, 0x1000, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_sendto as u32,
                [0, 0, 0, 0, 1u64 << 32, 0]
            ),
            errno(libc::EPERM)
        );

        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            eval_syscall(&program, libc::SYS_getpid as u32 | 0x4000_0000, [0; 6]),
            errno(libc::EPERM)
        );

        #[cfg(not(target_arch = "x86"))]
        {
            let mut network_profile = SandboxProfile::new();
            network_profile.allow_network(true);
            let network_program = build_program(&network_profile).unwrap();
            for (family, socket_type) in [
                (libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC),
                (libc::AF_INET, libc::SOCK_STREAM),
                (libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC),
            ] {
                assert_eq!(
                    eval_syscall(
                        &network_program,
                        libc::SYS_socket as u32,
                        [family as u64, socket_type as u64, 0, 0, 0, 0]
                    ),
                    ALLOW
                );
            }
            assert_eq!(
                eval_syscall(
                    &network_program,
                    libc::SYS_socket as u32,
                    [libc::AF_PACKET as u64, 0, 0, 0, 0, 0]
                ),
                errno(libc::EPERM)
            );
            assert_eq!(
                eval_syscall(&network_program, libc::SYS_connect as u32, [0; 6]),
                ALLOW
            );
        }
    }

    #[test]
    fn unix_socket_types_are_restricted() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        let unix_socket = |socket_type: u32| {
            eval_syscall(
                &program,
                libc::SYS_socket as u32,
                [libc::AF_UNIX as u64, u64::from(socket_type), 0, 0, 0, 0],
            )
        };
        let unix_socketpair = |socket_type: u32| {
            eval_syscall(
                &program,
                libc::SYS_socketpair as u32,
                [libc::AF_UNIX as u64, u64::from(socket_type), 0, 0, 0, 0],
            )
        };
        for allowed in [
            libc::SOCK_STREAM,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
        ] {
            assert_eq!(unix_socket(allowed as u32), ALLOW);
            assert_eq!(unix_socketpair(allowed as u32), ALLOW);
        }
        // socket(2) only allows STREAM for AF_UNIX; SEQPACKET is reserved for
        // connected socketpair(2) IPC endpoints.
        for pair_only in [
            libc::SOCK_SEQPACKET,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        ] {
            assert_eq!(unix_socket(pair_only as u32), errno(libc::EPERM));
            assert_eq!(unix_socketpair(pair_only as u32), ALLOW);
        }
        for denied in [
            0,
            libc::SOCK_DGRAM,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK,
            libc::SOCK_RAW,
            libc::SOCK_RDM,
        ] {
            assert_eq!(unix_socket(denied as u32), errno(libc::EPERM));
            assert_eq!(unix_socketpair(denied as u32), errno(libc::EPERM));
        }
        // socketpair only supports AF_UNIX here; other families are denied.
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_socketpair as u32,
                [libc::AF_INET as u64, libc::SOCK_STREAM as u64, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );

        let mut network_profile = SandboxProfile::new();
        network_profile.allow_network(true);
        let network_program = build_program(&network_profile).unwrap();
        assert_eq!(
            eval_syscall(
                &network_program,
                libc::SYS_socket as u32,
                [libc::AF_INET as u64, libc::SOCK_DGRAM as u64, 0, 0, 0, 0]
            ),
            ALLOW
        );
        assert_eq!(
            eval_syscall(
                &network_program,
                libc::SYS_socket as u32,
                [libc::AF_UNIX as u64, libc::SOCK_DGRAM as u64, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &network_program,
                libc::SYS_socket as u32,
                [
                    libc::AF_UNIX as u64,
                    libc::SOCK_SEQPACKET as u64,
                    0,
                    0,
                    0,
                    0,
                ]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &network_program,
                libc::SYS_socketpair as u32,
                [libc::AF_UNIX as u64, libc::SOCK_DGRAM as u64, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &network_program,
                libc::SYS_socketpair as u32,
                [
                    libc::AF_UNIX as u64,
                    libc::SOCK_SEQPACKET as u64,
                    0,
                    0,
                    0,
                    0,
                ]
            ),
            ALLOW
        );
    }

    #[test]
    fn unix_socket_egress_is_denied_without_network_access() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        assert_eq!(
            eval_syscall(&program, libc::SYS_connect as u32, [0; 6]),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(&program, libc::SYS_sendmmsg as u32, [0; 6]),
            errno(libc::EPERM)
        );
        // sendto with a NULL destination (a connected IPC socket) is allowed,
        // while any explicit destination address is denied.
        assert_eq!(
            eval_syscall(&program, libc::SYS_sendto as u32, [0, 0, 0, 0, 0, 0]),
            ALLOW
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_sendto as u32,
                [0, 0, 0, 0, 0x1000, 0]
            ),
            errno(libc::EPERM)
        );
        assert_eq!(
            eval_syscall(
                &program,
                libc::SYS_sendto as u32,
                [0, 0, 0, 0, 1u64 << 32, 0]
            ),
            errno(libc::EPERM)
        );
    }

    #[cfg(any(target_arch = "arm", target_arch = "powerpc64"))]
    #[test]
    fn socketcall_is_denied() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        for subcall in [0u64, 1, 2, 8] {
            assert_eq!(
                eval_syscall(
                    &program,
                    SYS_SOCKETCALL as u32,
                    [subcall, 0, 0, 0, 0, 0]
                ),
                errno(libc::EPERM)
            );
        }

        let mut network_profile = SandboxProfile::new();
        network_profile.allow_network(true);
        let program = build_program(&network_profile).unwrap();
        assert_eq!(
            eval_syscall(
                &program,
                SYS_SOCKETCALL as u32,
                [8, 0, 0, 0, 0, 0]
            ),
            errno(libc::EPERM)
        );
    }

    #[test]
    fn socket_family_filter_uses_the_expected_allowlist() {
        let program = build_program(&SandboxProfile::new()).unwrap();
        let socket_index = program
            .windows(3)
            .position(|window| {
                window[0].code == BPF_JMP_JEQ_K
                    && window[0].k == libc::SYS_socket as u32
                    && window[1].code == BPF_LD_W_ABS
                    && window[1].k == SECCOMP_DATA_ARG0_OFFSET
                    && window[2].code == BPF_JMP_JEQ_K
                    && window[2].k == libc::AF_UNIX as u32
            })
            .expect("socket family filter must be present");
        assert_eq!(program[socket_index].jf, 3);
        assert_eq!(program[socket_index + 2].code, BPF_JMP_JEQ_K);
        assert_eq!(program[socket_index + 2].k, libc::AF_UNIX as u32);
        assert_eq!(program[socket_index + 2].jt, 1);
        assert_eq!(program[socket_index + 3].code, BPF_RET_K);
        assert_eq!(program[socket_index + 3].k, ret_errno(libc::EPERM).k);

        #[cfg(not(target_arch = "x86"))]
        {
            let mut network_profile = SandboxProfile::new();
            network_profile.allow_network(true);
            let program = build_program(&network_profile).unwrap();
            let socket_index = program
                .windows(3)
                .position(|window| {
                    window[0].code == BPF_JMP_JEQ_K
                        && window[0].k == libc::SYS_socket as u32
                        && window[1].code == BPF_LD_W_ABS
                        && window[1].k == SECCOMP_DATA_ARG0_OFFSET
                        && window[2].code == BPF_JMP_JEQ_K
                        && window[2].k == libc::AF_UNIX as u32
                })
                .expect("socket family filter must be present");
            assert_eq!(program[socket_index].jf, 5);
            for (offset, (family, jump)) in [
                (libc::AF_UNIX as u32, 3u8),
                (libc::AF_INET as u32, 2u8),
                (libc::AF_INET6 as u32, 1u8),
            ]
            .into_iter()
            .enumerate()
            {
                let filter = program[socket_index + 2 + offset];
                assert_eq!(filter.code, BPF_JMP_JEQ_K);
                assert_eq!(filter.k, family);
                assert_eq!(filter.jt, jump);
                assert_eq!(filter.jf, 0);
            }
            assert_eq!(program[socket_index + 5].code, BPF_RET_K);
            assert_eq!(
                program[socket_index + 5].k,
                ret_errno(libc::EPERM).k
            );
        }
    }
}
}
