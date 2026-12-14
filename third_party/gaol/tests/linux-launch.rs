// Any copyright is dedicated to the Public Domain.
// http://creativecommons.org/publicdomain/zero/1.0/

#[cfg(target_os = "linux")]
extern crate gaol;
#[cfg(target_os = "linux")]
extern crate libc;

// Run in a dedicated executable so other tests cannot open FDs or reap children
// during the ownership checks.
#[cfg(target_os = "linux")]
fn main() {
    use gaol::profile::Profile;
    use gaol::sandbox::{Command, Sandbox, SandboxMethods};
    use std::{fs, io};

    let open_fds = || {
        fs::read_dir("/proc/self/fd")
            .expect("list open descriptors")
            .count()
    };
    let sandbox = Sandbox::new(Profile::new(Vec::new()).expect("empty profile"));
    let mut sibling = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 23"])
        .spawn()
        .expect("spawn independent child");
    let subreaper = || {
        let mut value = -1i32;
        assert_eq!(
            unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &mut value, 0, 0, 0) },
            0
        );
        value
    };
    let original_subreaper = subreaper();
    let before = open_fds();
    for _ in 0..4 {
        // /dev/null is a regular device, so this path cannot resolve to an executable.
        let mut command = Command::new("/dev/null/missing-executable");
        let error = match sandbox.start(&mut command) {
            Ok(child) => {
                let _ = child.wait();
                panic!("unexpected executable");
            },
            Err(error) => error,
        };
        assert!(
            matches!(
                error.raw_os_error(),
                Some(libc::EPERM | libc::EACCES | libc::ENOTDIR)
            ),
            "namespace setup or exec returned an unexpected error: {}",
            error
        );
    }
    assert_eq!(
        sibling.wait().expect("sibling exit status").code(),
        Some(23)
    );
    assert_eq!(open_fds(), before);
    assert_eq!(subreaper(), original_subreaper);
    let result = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(result, -1, "launcher left a live or unreaped child");
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[cfg(not(target_os = "linux"))]
fn main() {}
