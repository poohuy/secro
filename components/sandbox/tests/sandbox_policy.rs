/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Runtime probes for the platform content-process sandbox.
//!
//! The parent test re-executes this test binary with a filter selecting the
//! child probe. The child verifies accessible resources before activation,
//! activates the sandbox, and then checks that unauthorized file/network/
//! process operations are denied while the operations required by a content
//! process keep working. The child exits the process directly so the test
//! harness performs no post-sandbox file access on its behalf.

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]
mod policy {
    use std::io::Read;
    #[cfg(target_os = "linux")]
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    use servo_sandbox::{
        SandboxProfile, activate_in_child, filesystem_isolation_supported, is_supported,
        unsupported_reason,
    };

    const CHILD_ENV: &str = "SECRO_SANDBOX_PROBE_CHILD";
    const DIR_ENV: &str = "SECRO_SANDBOX_PROBE_DIR";
    const OK_MARKER: &str = "SECRO_SANDBOX_PROBE_OK";

    fn child_mode() -> bool {
        std::env::var_os(CHILD_ENV).is_some()
    }

    fn unique_probe_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        // On Android an app process cannot create directories under
        // /data/local/tmp; an instrumented test can point this at an
        // app-writable directory (for example the app cache directory).
        let root = std::env::var_os("SECRO_SANDBOX_PROBE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        root.join(format!(
            "secro-sandbox-probe-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn sandbox_enforces_policy() {
        if child_mode() {
            return;
        }
        if !is_supported() {
            // Unsupported kernels/platforms must fail closed instead of
            // silently activating a partial sandbox.
            assert!(unsupported_reason().is_some());
            assert!(!filesystem_isolation_supported());
            let error = activate_in_child(&SandboxProfile::new())
                .expect_err("unsupported backend must reject activation");
            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
            eprintln!("skipped: {:?}", unsupported_reason());
            return;
        }
        assert!(unsupported_reason().is_none());

        let dir = unique_probe_dir();
        std::fs::create_dir_all(&dir).expect("create probe dir");
        // Resolve symlinks (for example `/var` on macOS) before passing paths
        // to the child; Seatbelt path rules match the canonical path.
        let dir = std::fs::canonicalize(&dir).expect("canonicalize probe dir");
        let allowed_dir = dir.join("allowed");
        std::fs::create_dir_all(&allowed_dir).expect("create allowed dir");
        let allowed_file = dir.join("allowed.txt");
        let allowed_nested = allowed_dir.join("nested.txt");
        let secret_file = dir.join("secret.txt");
        std::fs::write(&allowed_file, b"allowed").expect("write allowed file");
        std::fs::write(&allowed_nested, b"nested").expect("write nested allowed file");
        std::fs::write(&secret_file, b"secret").expect("write secret file");

        let output = Command::new(std::env::current_exe().expect("current test exe"))
            .args([
                "--exact",
                "policy::child_probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .env(DIR_ENV, &dir)
            .output()
            .expect("run sandbox child probe");

        let _ = std::fs::remove_dir_all(&dir);

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child probe failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            stdout.contains(OK_MARKER),
            "child probe did not finish all checks\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    fn child_probe() {
        if !child_mode() {
            return;
        }
        let dir = PathBuf::from(std::env::var_os(DIR_ENV).expect("probe directory"));
        let allowed_file = dir.join("allowed.txt");
        let allowed_dir = dir.join("allowed");
        let allowed_nested = allowed_dir.join("nested.txt");
        let secret_file = dir.join("secret.txt");

        // Everything is readable before the sandbox is activated.
        assert_eq!(std::fs::read(&allowed_file).unwrap(), b"allowed");
        assert_eq!(std::fs::read(&allowed_nested).unwrap(), b"nested");
        assert_eq!(std::fs::read(&secret_file).unwrap(), b"secret");
        #[cfg(target_os = "linux")]
        assert!(std::fs::read(Path::new("/etc/passwd")).is_ok());

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let preopened_writable = std::fs::OpenOptions::new()
            .write(true)
            .open(&secret_file)
            .expect("open writable probe file before sandbox");

        let mut profile = SandboxProfile::new();
        profile.add_read_only_file(&allowed_file);
        profile.add_read_only_dir(&allowed_dir);

        activate_in_child(&profile).expect("activate sandbox");

        // The explicitly allowed resources remain readable.
        assert_eq!(std::fs::read(&allowed_file).unwrap(), b"allowed");
        assert_eq!(std::fs::read(&allowed_nested).unwrap(), b"nested");

        // Arbitrary host files must not be readable once the sandbox is
        // active; every supported backend provides filesystem isolation.
        assert!(filesystem_isolation_supported());
        let error = std::fs::read(&secret_file).expect_err("secret file must be denied");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        #[cfg(target_os = "linux")]
        assert!(std::fs::read("/etc/passwd").is_err());
        // Writing outside the read-only allowlist is denied.
        assert!(std::fs::write(dir.join("created.txt"), b"x").is_err());
        // Opening an existing file with O_TRUNC requires write access and
        // must be denied even for paths in the read-only allowlist.
        let truncate_open = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&allowed_file);
        assert!(truncate_open.is_err(), "O_TRUNC open must be denied");

        // The random device required by the runtime is readable.
        let mut random = [0u8; 1];
        std::fs::File::open("/dev/urandom")
            .expect("open /dev/urandom")
            .read_exact(&mut random)
            .expect("read /dev/urandom");

        // Thread creation (CLONE_THREAD) must keep working for layout/style
        // and script worker threads.
        assert_eq!(std::thread::spawn(|| 42).join().unwrap(), 42);

        #[cfg(target_os = "macos")]
        {
            // Seatbelt must not allow outbound or binding network operations.
            assert!(std::net::TcpListener::bind("127.0.0.1:0").is_err());
            assert!(std::net::TcpStream::connect("127.0.0.1:9").is_err());
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // Seccomp blocks creation of non-UNIX sockets, while ipc-channel's
            // AF_UNIX SEQPACKET socketpairs must remain usable.
            let error = std::net::UdpSocket::bind("127.0.0.1:0")
                .expect_err("AF_INET socket creation must be denied");
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(std::os::unix::net::UnixStream::pair().is_ok());
            let message = b"probe";

            // Outbound AF_UNIX connect must be denied so a compromised content
            // process cannot reach user services (D-Bus, Wayland, X11, systemd).
            let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let name = b"\0secro-sandbox-probe";
            for (index, byte) in name.iter().enumerate() {
                address.sun_path[index] = *byte as libc::c_char;
            }
            let length =
                (std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len()) as libc::socklen_t;

            let stream_fd =
                unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
            assert!(stream_fd >= 0, "AF_UNIX stream socket creation must work");
            let connect_result = unsafe {
                libc::connect(
                    stream_fd,
                    &address as *const _ as *const libc::sockaddr,
                    length,
                )
            };
            assert_eq!(connect_result, -1, "AF_UNIX connect must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );
            let mut stream_iov = libc::iovec {
                iov_base: message.as_ptr() as *mut libc::c_void,
                iov_len: message.len(),
            };
            let mut stream_msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
            stream_msghdr.msg_name = &address as *const _ as *mut libc::c_void;
            stream_msghdr.msg_namelen = length;
            stream_msghdr.msg_iov = &mut stream_iov;
            stream_msghdr.msg_iovlen = 1;
            let stream_sendmsg = unsafe { libc::sendmsg(stream_fd, &stream_msghdr, 0) };
            assert_eq!(
                stream_sendmsg, -1,
                "unconnected AF_UNIX stream sendmsg to an explicit destination must fail"
            );
            unsafe { libc::close(stream_fd) };

            // Both socket(2) and socketpair(2) must refuse AF_UNIX datagram
            // sockets: a connected or unconnected SOCK_DGRAM socket can use
            // sendmsg(2) with an explicit destination, which seccomp cannot
            // inspect.
            let datagram_fd = unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)
            };
            assert_eq!(datagram_fd, -1, "AF_UNIX datagram socket creation must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );
            let datagram_pair_error = std::os::unix::net::UnixDatagram::pair()
                .expect_err("AF_UNIX datagram socketpair must be denied");
            assert_eq!(datagram_pair_error.raw_os_error(), Some(libc::EPERM));
            let mut datagram_pair = [-1; 2];
            let datagram_pair_result = unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                    0,
                    datagram_pair.as_mut_ptr(),
                )
            };
            if datagram_pair_result == 0 {
                unsafe {
                    libc::close(datagram_pair[0]);
                    libc::close(datagram_pair[1]);
                }
            }
            assert_eq!(
                datagram_pair_result, -1,
                "raw AF_UNIX datagram socketpair must be denied"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            // AF_UNIX SEQPACKET is reserved for connected socketpair(2) IPC
            // endpoints; an unconnected socket(2) creation is denied.
            let seqpacket_socket = unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
            };
            assert_eq!(
                seqpacket_socket, -1,
                "AF_UNIX seqpacket socket(2) creation must be denied"
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            // ipc-channel uses AF_UNIX SOCK_SEQPACKET socketpairs; connected
            // sendto(2)/sendmsg(2) with a NULL destination must remain usable.
            let mut seqpacket_pair = [-1; 2];
            let seqpacket_result = unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    0,
                    seqpacket_pair.as_mut_ptr(),
                )
            };
            assert_eq!(
                seqpacket_result, 0,
                "AF_UNIX seqpacket socketpair must work"
            );
            let connected_send = unsafe {
                libc::sendto(
                    seqpacket_pair[0],
                    message.as_ptr() as *const libc::c_void,
                    message.len(),
                    0,
                    std::ptr::null(),
                    0,
                )
            };
            assert_eq!(
                connected_send,
                message.len() as isize,
                "connected AF_UNIX sendto must remain usable"
            );
            let mut iov = libc::iovec {
                iov_base: message.as_ptr() as *mut libc::c_void,
                iov_len: message.len(),
            };
            let mut msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
            msghdr.msg_iov = &mut iov;
            msghdr.msg_iovlen = 1;
            let connected_sendmsg = unsafe { libc::sendmsg(seqpacket_pair[0], &msghdr, 0) };
            assert_eq!(
                connected_sendmsg,
                message.len() as isize,
                "connected AF_UNIX sendmsg must remain usable"
            );
            unsafe {
                libc::close(seqpacket_pair[0]);
                libc::close(seqpacket_pair[1]);
            }

            // Process creation/exec must be denied.
            let true_binary = if cfg!(target_os = "android") {
                "/system/bin/true"
            } else {
                "/bin/true"
            };
            assert!(std::fs::metadata(true_binary).is_ok());
            let exec_error = std::process::Command::new(true_binary)
                .status()
                .expect_err("exec must be denied");
            assert_eq!(exec_error.kind(), std::io::ErrorKind::PermissionDenied);
            let pid = unsafe { libc::fork() };
            if pid == 0 {
                // Defensive: if the filter failed to deny fork, do not run the
                // rest of the probe twice in the child.
                unsafe { libc::_exit(0) };
            }
            assert_eq!(pid, -1, "fork must be denied");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM)
            );

            // Truncation must be denied both through open(O_TRUNC) and through
            // an already-open writable descriptor. Even Landlock ABI v4 does
            // not control pre-opened descriptors, so seccomp must deny
            // ftruncate.
            assert!(
                std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&secret_file)
                    .is_err()
            );
            assert!(
                preopened_writable.set_len(0).is_err(),
                "ftruncate must be denied"
            );
            // Landlock does not mediate chmod/utimensat on Linux; seccomp must
            // deny metadata mutation as part of the read-only profile.
            let metadata = std::fs::metadata(&allowed_file).expect("allowed metadata");
            assert!(
                std::fs::set_permissions(&allowed_file, metadata.permissions()).is_err(),
                "metadata changes must be denied"
            );
            // The content process must not be able to re-enable dumpability or
            // declare a ptracer through prctl.
            unsafe {
                assert_eq!(libc::prctl(libc::PR_SET_DUMPABLE, 1, 0, 0, 0), -1);
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EPERM)
                );
            }

            // A content process may not signal its parent, but may use tgkill
            // within its own thread group (glibc abort/cancellation path).
            unsafe {
                assert_eq!(libc::kill(libc::getppid(), 0), -1);
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::EPERM)
                );
                let pid = libc::getpid();
                let tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;
                assert_eq!(libc::syscall(libc::SYS_tgkill, pid, tid, 0), 0);
            }

            #[cfg(any(target_arch = "arm", target_arch = "powerpc64"))]
            {
                // The legacy socketcall multiplexor hides socket arguments
                // behind a userspace pointer, so seccomp denies it entirely.
                let socketcall_args = [0usize; 6];
                for subcall in [1usize, 8] {
                    let result = unsafe {
                        libc::syscall(102, subcall, socketcall_args.as_ptr())
                    };
                    assert_eq!(result, -1, "socketcall({subcall}) must be denied");
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::EPERM)
                    );
                }
            }
        }

        println!("{OK_MARKER}");
        std::process::exit(0);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NETWORK_CHILD_ENV: &str = "SECRO_SANDBOX_NETWORK_PROBE_CHILD";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NETWORK_DIR_ENV: &str = "SECRO_SANDBOX_NETWORK_PROBE_DIR";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NETWORK_OK_MARKER: &str = "SECRO_SANDBOX_NETWORK_PROBE_OK";
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NETWORK_UNSUPPORTED_MARKER: &str = "SECRO_SANDBOX_NETWORK_PROBE_UNSUPPORTED";

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn network_profile_blocks_af_unix_on_abi9() {
        if std::env::var_os(NETWORK_CHILD_ENV).is_some() {
            return;
        }
        if !is_supported() {
            return;
        }
        let dir = unique_probe_dir();
        std::fs::create_dir_all(&dir).expect("create network probe dir");
        let dir = std::fs::canonicalize(&dir).expect("canonicalize network probe dir");
        let output = Command::new(std::env::current_exe().expect("current test exe"))
            .args([
                "--exact",
                "policy::network_profile_child_probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(NETWORK_CHILD_ENV, "1")
            .env(NETWORK_DIR_ENV, &dir)
            .output()
            .expect("run network profile child probe");
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "network profile child failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            stdout.contains(NETWORK_OK_MARKER) || stdout.contains(NETWORK_UNSUPPORTED_MARKER),
            "network profile child did not finish\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn network_profile_child_probe() {
        if std::env::var_os(NETWORK_CHILD_ENV).is_none() {
            return;
        }
        let dir = PathBuf::from(std::env::var_os(NETWORK_DIR_ENV).expect("network probe dir"));
        let path = dir.join("probe.sock");

        fn bind_unix_listener(address: &libc::sockaddr_un, length: libc::socklen_t) -> i32 {
            let fd = unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
            };
            assert!(fd >= 0, "create AF_UNIX listener");
            assert_eq!(
                unsafe {
                    libc::bind(
                        fd,
                        address as *const _ as *const libc::sockaddr,
                        length,
                    )
                },
                0,
                "bind AF_UNIX listener: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(unsafe { libc::listen(fd, 8) }, 0, "listen AF_UNIX listener");
            fd
        }

        fn connect_unix(address: &libc::sockaddr_un, length: libc::socklen_t) -> i32 {
            let fd = unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
            };
            assert!(fd >= 0, "create AF_UNIX client");
            let result = unsafe {
                libc::connect(
                    fd,
                    address as *const _ as *const libc::sockaddr,
                    length,
                )
            };
            let error = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            if result == 0 {
                0
            } else {
                error.raw_os_error().unwrap_or(libc::EIO)
            }
        }

        let mut abstract_address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        abstract_address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let abstract_name = format!("secro-network-probe-{}", std::process::id());
        abstract_address.sun_path[0] = 0;
        for (index, byte) in abstract_name.as_bytes().iter().enumerate() {
            abstract_address.sun_path[index + 1] = *byte as libc::c_char;
        }
        let abstract_length = (std::mem::offset_of!(libc::sockaddr_un, sun_path)
            + 1
            + abstract_name.len()) as libc::socklen_t;
        let abstract_listener = bind_unix_listener(&abstract_address, abstract_length);
        assert_eq!(
            connect_unix(&abstract_address, abstract_length),
            0,
            "abstract control connect"
        );

        let mut path_address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        path_address.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let path_bytes = path.as_os_str().as_encoded_bytes();
        for (index, byte) in path_bytes.iter().enumerate() {
            path_address.sun_path[index] = *byte as libc::c_char;
        }
        let path_length = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
            as libc::socklen_t;
        let path_listener = bind_unix_listener(&path_address, path_length);
        assert_eq!(connect_unix(&path_address, path_length), 0, "path control connect");

        let mut profile = SandboxProfile::new();
        profile.add_read_only_dir(&dir);
        profile.allow_network(true);
        if let Err(error) = activate_in_child(&profile) {
            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
            println!("{NETWORK_UNSUPPORTED_MARKER}");
            unsafe {
                libc::close(abstract_listener);
                libc::close(path_listener);
            }
            std::process::exit(0);
        }

        let abstract_result = connect_unix(&abstract_address, abstract_length);
        assert!(
            matches!(abstract_result, libc::EACCES | libc::EPERM),
            "allow_network profile must still deny abstract AF_UNIX connect, got errno {abstract_result}"
        );
        let path_result = connect_unix(&path_address, path_length);
        assert!(
            matches!(path_result, libc::EACCES | libc::EPERM),
            "allow_network profile must still deny pathname AF_UNIX connect on ABI v9+, got errno {path_result}"
        );
        let _ = (abstract_listener, path_listener);
        println!("{NETWORK_OK_MARKER}");
        std::process::exit(0);
    }
}

#[cfg(any(target_os = "windows", target_os = "freebsd"))]
mod unavailable_backend {
    use servo_sandbox::{
        SandboxProfile, activate_in_child, filesystem_isolation_supported, is_supported,
        unsupported_reason,
    };

    #[test]
    fn unavailable_backend_fails_closed() {
        assert!(!is_supported());
        assert!(unsupported_reason().is_some());
        assert!(!filesystem_isolation_supported());
        let error = activate_in_child(&SandboxProfile::new())
            .expect_err("unavailable backend must reject activation");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    target_os = "freebsd"
)))]
mod unsupported_platform {
    use servo_sandbox::{
        SandboxProfile, activate_in_child, filesystem_isolation_supported, is_supported,
        unsupported_reason,
    };

    #[test]
    fn unsupported_platform_fails_closed() {
        assert!(!is_supported());
        assert!(unsupported_reason().is_some());
        assert!(!filesystem_isolation_supported());
        let error = activate_in_child(&SandboxProfile::new())
            .expect_err("unsupported platform must reject activation");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }
}
