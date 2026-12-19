/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

#![cfg(unix)]

use std::process::Command;

const CHILD_ENV: &str = "SECRO_SANDBOX_FD_HYGIENE_CHILD";
const OK_MARKER: &str = "SECRO_SANDBOX_FD_HYGIENE_OK";
const INHERITED_FD: libc::c_int = 99;

#[test]
fn close_inherited_fds_closes_inherited_descriptors() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return;
    }
    let mut pipe = [-1; 2];
    assert_eq!(
        unsafe { libc::pipe(pipe.as_mut_ptr()) },
        0,
        "create inherited pipe"
    );
    let inherited_fd = if pipe[0] == INHERITED_FD {
        pipe[0]
    } else {
        let result = unsafe { libc::dup2(pipe[0], INHERITED_FD) };
        assert_eq!(result, INHERITED_FD, "duplicate pipe fd to {INHERITED_FD}");
        unsafe { libc::close(pipe[0]) };
        INHERITED_FD
    };
    // dup2 clears FD_CLOEXEC; explicitly clear it as well so the pipe survives
    // exec and must be closed by the child startup hygiene call.
    assert_eq!(
        unsafe { libc::fcntl(inherited_fd, libc::F_SETFD, 0) },
        0,
        "clear close-on-exec on inherited pipe"
    );

    let exe = std::env::current_exe().expect("current test binary");
    let mut command = Command::new(exe);
    command
        .args([
            "--exact",
            "close_inherited_fds_child_probe",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, inherited_fd.to_string());
    let output = command.output().expect("run fd hygiene child probe");
    unsafe {
        libc::close(inherited_fd);
        libc::close(pipe[1]);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "fd hygiene child failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains(OK_MARKER),
        "fd hygiene child did not report success\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn close_inherited_fds_child_probe() {
    let Ok(fd_text) = std::env::var(CHILD_ENV) else {
        return;
    };
    let fd: libc::c_int = fd_text.parse().expect("parse inherited fd");
    // Keep a descriptor opened after exec with FD_CLOEXEC set; startup hygiene
    // must leave it intact while closing the inherited non-CLOEXEC pipe.
    let mut cloexec_pipe = [-1; 2];
    if unsafe { libc::pipe(cloexec_pipe.as_mut_ptr()) } != 0 {
        eprintln!("failed to create post-exec pipe");
        std::process::exit(1);
    }
    if unsafe { libc::fcntl(cloexec_pipe[0], libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        eprintln!("failed to set FD_CLOEXEC on post-exec pipe");
        std::process::exit(1);
    }
    if let Err(error) = servo_sandbox::close_inherited_fds() {
        eprintln!("close_inherited_fds failed: {error}");
        std::process::exit(1);
    }
    let result = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if result != -1 {
        eprintln!("inherited fd {fd} is still open");
        std::process::exit(1);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::EBADF) {
        eprintln!("unexpected fcntl error for inherited fd {fd}: {error}");
        std::process::exit(1);
    }
    if unsafe { libc::fcntl(cloexec_pipe[0], libc::F_GETFD) } < 0 {
        eprintln!("post-exec FD_CLOEXEC descriptor was closed");
        std::process::exit(1);
    }
    unsafe {
        libc::close(cloexec_pipe[0]);
        libc::close(cloexec_pipe[1]);
    }
    println!("{OK_MARKER}");
    std::process::exit(0);
}
