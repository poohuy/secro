// Copyright 2015 The Rust Project Developers. See the COPYRIGHT
// file at the top-level directory of this distribution and at
// http://rust-lang.org/COPYRIGHT.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

//! Child process management on POSIX systems.

use sandbox::Command;

use libc::{self, c_char, pid_t};
use std::ffi::{CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::ptr;

/// Build argv and envp before fork. Neither allocation nor formatting is safe in a
/// child of a multithreaded process before exec.
pub(crate) struct PreparedCommand<'a> {
    command: &'a Command,
    argv: Vec<*const c_char>,
    _environment: Vec<CString>,
    envp: Vec<*const c_char>,
}

impl<'a> PreparedCommand<'a> {
    pub(crate) fn new(command: &'a Command) -> io::Result<Self> {
        let mut argv = Vec::with_capacity(command.args.len() + 2);
        argv.push(command.module_path.as_ptr());
        argv.extend(command.args.iter().map(|arg| arg.as_ptr()));
        argv.push(ptr::null());

        let mut environment = Vec::with_capacity(command.env.len());
        for (key, value) in &command.env {
            if key.as_bytes().is_empty() || key.as_bytes().contains(&b'=') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid environment key",
                ));
            }
            let mut entry = key.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            environment.push(CString::new(entry)?);
        }
        let mut envp: Vec<_> = environment.iter().map(|entry| entry.as_ptr()).collect();
        envp.push(ptr::null());
        Ok(Self {
            command,
            argv,
            _environment: environment,
            envp,
        })
    }

    pub(crate) fn execute(&self) -> io::Error {
        unsafe {
            libc::execve(
                self.command.module_path.as_ptr(),
                self.argv.as_ptr(),
                self.envp.as_ptr(),
            )
        };
        io::Error::last_os_error()
    }
}

pub fn exec(command: &Command) -> io::Error {
    match PreparedCommand::new(command) {
        Ok(prepared) => prepared.execute(),
        Err(error) => error,
    }
}

pub fn spawn(command: &Command) -> io::Result<Process> {
    let mut child = std::process::Command::new(OsStr::from_bytes(command.module_path.as_bytes()));
    child.env_clear();
    child.args(
        command
            .args
            .iter()
            .map(|arg| OsStr::from_bytes(arg.as_bytes())),
    );
    for (key, value) in &command.env {
        child.env(
            OsStr::from_bytes(key.as_bytes()),
            OsStr::from_bytes(value.as_bytes()),
        );
    }
    let child = child.spawn()?;
    Ok(Process {
        pid: child.id() as pid_t,
    })
}

#[allow(missing_copy_implementations)]
pub struct Process {
    pub pid: pid_t,
}

impl Process {
    pub fn wait(&self) -> io::Result<ExitStatus> {
        if self.pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid child PID",
            ));
        }
        let mut stat = 0;
        loop {
            if unsafe { libc::waitpid(self.pid, &mut stat, 0) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if libc::WIFEXITED(stat) {
                return Ok(ExitStatus::Code(libc::WEXITSTATUS(stat)));
            }
            if libc::WIFSIGNALED(stat) {
                return Ok(ExitStatus::Signal(libc::WTERMSIG(stat)));
            }
        }
    }
}

pub enum ExitStatus {
    Code(i32),
    Signal(i32),
}

impl ExitStatus {
    #[inline]
    pub fn success(&self) -> bool {
        match *self {
            ExitStatus::Code(0) => true,
            _ => false,
        }
    }
}
