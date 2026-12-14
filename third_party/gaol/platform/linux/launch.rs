// Copyright 2015 The Rust Project Developers. Licensed under Apache-2.0 or MIT.
// See LICENSE-APACHE and LICENSE-MIT.

//! Launch a namespace child and transfer its exit status to the caller only after exec.

use libc::{self, c_int};
use platform::unix::process::{PreparedCommand, Process};
use profile::{Operation, Profile};
use sandbox::Command;
use std::io::{self, Read};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

fn errno() -> c_int {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

// These helpers run between fork and exec. Use only preallocated buffers and
// async-signal-safe system calls, and never unwind into the parent's Rust code.
fn write_mapping(path: &[u8], value: &[u8]) -> Result<(), c_int> {
    let fd = unsafe { libc::open(path.as_ptr().cast(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(errno());
    }
    let result = loop {
        let written = unsafe { libc::write(fd, value.as_ptr().cast(), value.len()) };
        if written == value.len() as isize {
            break Ok(());
        }
        if written >= 0 {
            break Err(libc::EIO);
        }
        let error = errno();
        if error != libc::EINTR {
            break Err(error);
        }
    };
    unsafe { libc::close(fd) };
    result
}

fn send_number(fd: RawFd, number: c_int) -> bool {
    let bytes = number.to_ne_bytes();
    let mut sent = 0;
    while sent < bytes.len() {
        let result = unsafe {
            libc::send(
                fd,
                bytes.as_ptr().add(sent).cast(),
                bytes.len() - sent,
                libc::MSG_NOSIGNAL,
            )
        };
        if result > 0 {
            sent += result as usize;
        } else if result == 0 || errno() != libc::EINTR {
            return false;
        }
    }
    true
}

fn fail_child(fd: RawFd, error: c_int) -> ! {
    send_number(fd, -error);
    unsafe { libc::_exit(126) }
}

struct Bootstrap<'a> {
    command: PreparedCommand<'a>,
    uid_map: String,
    gid_map: String,
    flags: c_int,
    parent_fd: RawFd,
    child_fd: RawFd,
}

impl Bootstrap<'_> {
    fn run(&self) -> ! {
        unsafe { libc::close(self.parent_fd) };
        for (path, value) in [
            (&b"/proc/self/setgroups\0"[..], &b"deny"[..]),
            (&b"/proc/self/gid_map\0"[..], self.gid_map.as_bytes()),
            (&b"/proc/self/uid_map\0"[..], self.uid_map.as_bytes()),
        ] {
            if let Err(error) = write_mapping(path, value) {
                fail_child(self.child_fd, error);
            }
        }
        if unsafe { libc::unshare(self.flags) } != 0 {
            fail_child(self.child_fd, errno());
        }
        if !send_number(self.child_fd, 0) {
            unsafe { libc::_exit(126) }
        }
        fail_child(
            self.child_fd,
            self.command.execute().raw_os_error().unwrap_or(libc::EIO),
        )
    }
}

extern "C" fn enter_namespace(context: *mut libc::c_void) -> c_int {
    // clone() made a private copy of the parent's VM and FD table. The callback
    // uses this prepared state until execve or _exit, and never returns.
    let bootstrap = unsafe { &*context.cast::<Bootstrap<'_>>() };
    bootstrap.run()
}

fn receive_number(socket: &mut UnixStream) -> io::Result<Option<c_int>> {
    let mut bytes = [0; 4];
    loop {
        match socket.read(&mut bytes[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    socket.read_exact(&mut bytes[1..])?;
    Ok(Some(c_int::from_ne_bytes(bytes)))
}

pub fn start(profile: &Profile, command: &mut Command) -> io::Result<Process> {
    let mut flags = libc::CLONE_NEWIPC | libc::CLONE_NEWNS | libc::CLONE_NEWUTS;
    if !profile
        .allowed_operations()
        .iter()
        .any(|op| matches!(*op, Operation::NetworkOutbound(_)))
    {
        flags |= libc::CLONE_NEWNET;
    }
    // Both endpoints are close-on-exec. The child sends zero after namespace
    // setup. A subsequent EOF means exec, a negative errno means launch failed.
    let (mut parent_socket, child_socket) = UnixStream::pair()?;
    let mut bootstrap = Bootstrap {
        command: PreparedCommand::new(command)?,
        uid_map: format!("0 {} 1", unsafe { libc::getuid() }),
        gid_map: format!("0 {} 1", unsafe { libc::getgid() }),
        flags,
        parent_fd: parent_socket.as_raw_fd(),
        child_fd: child_socket.as_raw_fd(),
    };

    // The Linux architectures supported by this backend have downward-growing
    // stacks. clone() requires an aligned stack top for its C callback.
    #[repr(align(16))]
    struct ChildStack([u8; 64 * 1024]);
    let mut stack = Box::new(ChildStack([0; 64 * 1024]));
    let top = stack.0.as_mut_ptr_range().end;
    // No CLONE_VM, CLONE_FILES, CLONE_THREAD or CLONE_PARENT. The kernel
    // returns the content process's PID directly to its actual parent.
    let pid = unsafe {
        libc::clone(
            enter_namespace,
            top.cast(),
            libc::CLONE_NEWUSER | libc::CLONE_NEWPID | libc::SIGCHLD,
            (&mut bootstrap as *mut Bootstrap<'_>).cast(),
        )
    };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    let child = Process { pid };
    drop(child_socket);
    let status = receive_number(&mut parent_socket).and_then(|setup| match setup {
        Some(0) => receive_number(&mut parent_socket),
        Some(code) => Ok(Some(code)),
        None => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "sandbox setup was interrupted",
        )),
    });
    let failure = match status {
        Ok(None) => return Ok(child),
        Ok(Some(code)) if code < 0 => io::Error::from_raw_os_error(-code),
        Ok(Some(_)) => io::Error::new(io::ErrorKind::InvalidData, "invalid sandbox startup status"),
        Err(error) => error,
    };
    child.wait()?;
    Err(failure)
}
