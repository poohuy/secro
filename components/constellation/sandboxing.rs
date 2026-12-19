/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::{env, io, process};

use serde::{Deserialize, Serialize};
use servo_config::opts::Opts;
use servo_config::prefs::Preferences;

use crate::dedicatedworker::DedicatedWorkerUnprivilegedContent;
use crate::event_loop::NewScriptEventLoopProcessInfo;
use crate::serviceworker::ServiceWorkerUnprivilegedContent;
use crate::sharedworker::SharedWorkerUnprivilegedContent;

#[derive(Deserialize, Serialize)]
#[expect(clippy::large_enum_variant)]
pub enum UnprivilegedContent {
    ScriptEventLoop(NewScriptEventLoopProcessInfo),
    ServiceWorker(ServiceWorkerUnprivilegedContent),
    SharedWorker(SharedWorkerUnprivilegedContent),
    DedicatedWorker(DedicatedWorkerUnprivilegedContent),
}

impl UnprivilegedContent {
    pub fn opts(&self) -> Opts {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => content.opts.clone(),
            UnprivilegedContent::ServiceWorker(content) => content.opts.clone(),
            UnprivilegedContent::SharedWorker(content) => content.opts.clone(),
            UnprivilegedContent::DedicatedWorker(content) => content.opts.clone(),
        }
    }

    pub fn sandbox_requested(&self) -> bool {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => content.opts.sandbox,
            UnprivilegedContent::ServiceWorker(content) => content.opts.sandbox,
            UnprivilegedContent::SharedWorker(content) => content.opts.sandbox,
            UnprivilegedContent::DedicatedWorker(content) => content.opts.sandbox,
        }
    }

    pub fn prefs(&self) -> &Preferences {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => &content.prefs,
            UnprivilegedContent::ServiceWorker(content) => &content.prefs,
            UnprivilegedContent::SharedWorker(content) => &content.prefs,
            UnprivilegedContent::DedicatedWorker(content) => &content.prefs,
        }
    }
}

/// The sandbox policy applied to every content process before the script
/// engine starts.
///
/// Platform backends already allow the system files needed by the runtime
/// (fonts, shared libraries, random device); this adds the read-only files and
/// directories supplied by the embedder's resource reader.
pub fn content_process_sandbox_profile() -> servo_sandbox::SandboxProfile {
    let mut profile = servo_sandbox::SandboxProfile::new();
    for path in embedder_traits::resources::sandbox_access_files() {
        profile.add_read_only_file(path);
    }
    for path in embedder_traits::resources::sandbox_access_files_dirs() {
        profile.add_read_only_dir(path);
    }
    profile
}

#[cfg(target_os = "ios")]
pub fn spawn_multiprocess(
    _content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "multiprocess is unavailable on iOS",
    )
    .into())
}

#[cfg(not(target_os = "ios"))]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

    let sandbox_requested = content.sandbox_requested();
    if sandbox_requested && !servo_sandbox::is_supported() {
        let reason = servo_sandbox::unsupported_reason()
            .unwrap_or("content process sandbox is unavailable on this platform");
        return Err(io::Error::new(io::ErrorKind::Unsupported, reason).into());
    }

    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()?;

    let path_to_self = env::current_exe()?;
    let child = spawn_content_process(&path_to_self, token, sandbox_requested)?;
    bootstrap_with_timeout(server, child, content, BOOTSTRAP_TIMEOUT)
}

#[cfg(not(target_os = "ios"))]
const BOOTSTRAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(not(target_os = "ios"))]
fn bootstrap_with_timeout<T: serde::Serialize>(
    server: ipc_channel::ipc::IpcOneShotServer<ipc_channel::ipc::IpcSender<T>>,
    child: crate::process_manager::Process,
    content: T,
    timeout: std::time::Duration,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use std::time::Instant;

    let Some(deadline) = Instant::now().checked_add(timeout) else {
        let mut child = child;
        let _ = child.kill();
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bootstrap timeout is too large",
        )
        .into());
    };
    let (sender, mut child) = accept_bootstrap_with_deadline(server, child, deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        let _ = child.kill();
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "content process bootstrap IPC timed out before content delivery",
        )
        .into());
    }
    if let Err(error) = sender.send_with_timeout(content, remaining) {
        let _ = child.kill();
        return Err(error);
    }
    Ok(child)
}

#[cfg(all(test, not(target_os = "ios")))]
fn accept_bootstrap(
    server: ipc_channel::ipc::IpcOneShotServer<ipc_channel::ipc::IpcSender<UnprivilegedContent>>,
    child: crate::process_manager::Process,
) -> Result<
    (
        ipc_channel::ipc::IpcSender<UnprivilegedContent>,
        crate::process_manager::Process,
    ),
    ipc_channel::IpcError,
> {
    let Some(deadline) = std::time::Instant::now().checked_add(BOOTSTRAP_TIMEOUT) else {
        return abort_bootstrap(
            child,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "bootstrap timeout is too large",
            )
            .into(),
        );
    };
    accept_bootstrap_with_deadline(server, child, deadline)
}

#[cfg(all(test, not(target_os = "ios")))]
fn accept_bootstrap_with_timeout(
    server: ipc_channel::ipc::IpcOneShotServer<ipc_channel::ipc::IpcSender<UnprivilegedContent>>,
    child: crate::process_manager::Process,
    timeout: std::time::Duration,
) -> Result<
    (
        ipc_channel::ipc::IpcSender<UnprivilegedContent>,
        crate::process_manager::Process,
    ),
    ipc_channel::IpcError,
> {
    let Some(deadline) = std::time::Instant::now().checked_add(timeout) else {
        return abort_bootstrap(
            child,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "bootstrap timeout is too large",
            )
            .into(),
        );
    };
    accept_bootstrap_with_deadline(server, child, deadline)
}

#[cfg(not(target_os = "ios"))]
fn accept_bootstrap_with_deadline<T>(
    mut server: ipc_channel::ipc::IpcOneShotServer<ipc_channel::ipc::IpcSender<T>>,
    mut child: crate::process_manager::Process,
    deadline: std::time::Instant,
) -> Result<
    (
        ipc_channel::ipc::IpcSender<T>,
        crate::process_manager::Process,
    ),
    ipc_channel::IpcError,
> {
    use std::time::{Duration, Instant};

    let accepted = loop {
        let now = Instant::now();
        if now >= deadline {
            return abort_bootstrap(
                child,
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "content process did not connect bootstrap IPC before timeout",
                )
                .into(),
            );
        }
        let slice = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(25));
        match server.accept_with_timeout(slice) {
            Ok(Some(accepted)) => break accepted,
            Ok(None) => match child.has_exited() {
                Ok(false) => {},
                Ok(true) => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "content process exited before bootstrap IPC connection",
                    )
                    .into());
                },
                Err(error) => return abort_bootstrap(child, error.into()),
            },
            Err(error) => return abort_bootstrap(child, error),
        }
    };
    let (_receiver, sender) = accepted;
    match child.has_exited() {
        Ok(false) => Ok((sender, child)),
        Ok(true) => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "content process exited before bootstrap IPC connection",
        )
        .into()),
        Err(error) => {
            let mut child = child;
            let _ = child.kill();
            Err(error.into())
        },
    }
}

#[cfg(not(target_os = "ios"))]
fn abort_bootstrap<T>(
    mut child: crate::process_manager::Process,
    error: ipc_channel::IpcError,
) -> Result<
    (
        ipc_channel::ipc::IpcSender<T>,
        crate::process_manager::Process,
    ),
    ipc_channel::IpcError,
> {
    let _ = child.kill();
    Err(error)
}

#[cfg(not(target_os = "ios"))]
fn spawn_content_process(
    path_to_self: &std::path::Path,
    token: String,
    sandbox_requested: bool,
) -> io::Result<crate::process_manager::Process> {
    let mut child_process = process::Command::new(path_to_self);
    if sandbox_requested {
        // Never leak the host environment into a sandboxed content process.
        // `setup_common` re-adds only the explicitly allowed variables. The
        // bootstrap token is passed through argv and the child closes inherited
        // descriptors at startup before connecting IPC, so no pre_exec hook is
        // needed and Command::spawn can report exec failures normally.
        child_process.env_clear();
    }
    setup_common(&mut child_process, token);

    crate::process_manager::Process::spawn(&mut child_process)
}

fn setup_common(command: &mut process::Command, token: String) {
    command.arg("--content-process");
    command.arg(token);

    if let Ok(value) = env::var("RUST_BACKTRACE") {
        command.env("RUST_BACKTRACE", value);
    }

    if let Ok(value) = env::var("RUST_LOG") {
        command.env("RUST_LOG", value);
    }
}

#[cfg(all(test, not(target_os = "ios")))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn failed_exec_returns_an_error_instead_of_aborting_or_hanging() {
        let started = Instant::now();
        let result = spawn_content_process(
            std::path::Path::new("/definitely/not/exist/secro-content-process"),
            "missing-process-token".to_owned(),
            true,
        );
        let error = result
            .err()
            .expect("spawning a missing executable must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "exec failure should be reported promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_exiting_before_bootstrap_returns_error_instead_of_hanging() {
        use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

        let (server, _token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new().unwrap();
        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", "exit 42"]);
        let child = crate::process_manager::Process::spawn(&mut command).unwrap();
        let started = Instant::now();
        let result = accept_bootstrap(server, child);
        assert!(
            result.is_err(),
            "a child that exits before connecting must fail bootstrap"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "early child exit should be reported promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_accept_timeout_keeps_server_usable() {
        use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

        let (mut server, token) = IpcOneShotServer::<IpcSender<u8>>::new().unwrap();
        assert!(
            server
                .accept_with_timeout(Duration::from_millis(10))
                .unwrap()
                .is_none(),
            "a server with no client must time out without being consumed"
        );

        let (sender, receiver) = ipc_channel::ipc::channel::<u8>().unwrap();
        let connection = IpcSender::<IpcSender<u8>>::connect(token).unwrap();
        connection.send(sender).unwrap();
        let (_bootstrap_receiver, accepted_sender) = server
            .accept_with_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("the server must accept a client after an earlier timeout");
        accepted_sender.send(7).unwrap();
        assert_eq!(receiver.recv().unwrap(), 7);
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_accept_survives_delayed_client_send() {
        use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
        use std::sync::mpsc;

        let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new().unwrap();
        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", "exec sleep 30"]);
        let child = crate::process_manager::Process::spawn(&mut command).unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let client = std::thread::spawn(move || {
            let connection = IpcSender::<IpcSender<UnprivilegedContent>>::connect(token).unwrap();
            ready_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(75));
            let (sender, _receiver) = ipc_channel::ipc::channel::<UnprivilegedContent>().unwrap();
            connection.send(sender).unwrap();
            // Keep the transferred sender and its channel alive until the
            // parent has accepted the bootstrap connection.
            std::thread::sleep(Duration::from_millis(200));
        });
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client must connect before sending");
        let started = Instant::now();
        let (bootstrap_sender, mut child) =
            accept_bootstrap_with_timeout(server, child, Duration::from_secs(2))
                .expect("a connection accepted before its first message must not be discarded");
        assert!(started.elapsed() < Duration::from_secs(1));
        let _ = child.kill();
        drop(bootstrap_sender);
        client.join().unwrap();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[allow(unsafe_code)]
    fn raw_seqpacket_socket(path: &str) -> std::os::fd::OwnedFd {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;

        unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0);
            assert!(fd >= 0, "socket: {}", io::Error::last_os_error());
            let mut address: libc::sockaddr_un = std::mem::zeroed();
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            let path = CString::new(path).unwrap();
            let bytes = path.as_bytes();
            assert!(bytes.len() < address.sun_path.len());
            for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
                *slot = *byte as libc::c_char;
            }
            let result = libc::connect(
                fd,
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            );
            if result != 0 {
                let error = io::Error::last_os_error();
                libc::close(fd);
                panic!("connect to bootstrap socket failed: {error}");
            }
            std::os::fd::OwnedFd::from_raw_fd(fd)
        }
    }

    #[cfg(unix)]
    #[test]
    #[allow(unsafe_code)]
    fn stalled_bootstrap_client_times_out_and_kills_child() {
        use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
        use std::sync::mpsc;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_path =
            std::env::temp_dir().join(format!("secro-bootstrap-pid-{}-{unique}", process::id()));
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_path.display());
        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", &script]);
        let child = crate::process_manager::Process::spawn(&mut command).unwrap();
        let mut pid = None;
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&pid_path)
                && let Ok(value) = text.trim().parse::<i32>()
            {
                pid = Some(value);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = pid.expect("child must publish its PID");

        let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let client = std::thread::spawn(move || {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                use std::os::fd::AsRawFd;

                let fd = raw_seqpacket_socket(&token);
                // Valid first-fragment header that claims more bytes than sent.
                let header: [usize; 2] = [64, 48];
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        header.as_ptr() as *const u8,
                        std::mem::size_of_val(&header),
                    )
                };
                let sent = unsafe {
                    libc::send(
                        fd.as_raw_fd(),
                        bytes.as_ptr() as *const libc::c_void,
                        bytes.len(),
                        0,
                    )
                };
                assert_eq!(sent, bytes.len() as isize);
                ready_tx.send(()).unwrap();
                let _ = stop_rx.recv_timeout(Duration::from_secs(5));
                drop(fd);
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            {
                let _connection =
                    IpcSender::<IpcSender<UnprivilegedContent>>::connect(token).unwrap();
                ready_tx.send(()).unwrap();
                let _ = stop_rx.recv_timeout(Duration::from_secs(5));
            }
        });
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stalled client must connect");

        let started = Instant::now();
        let result = accept_bootstrap_with_timeout(server, child, Duration::from_millis(150));
        assert!(
            result.is_err(),
            "a client that stalls inside the first message must time out"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "bootstrap must not wait for the complete first message"
        );
        drop(stop_tx);
        client.join().unwrap();
        let _ = std::fs::remove_file(&pid_path);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let alive = matches!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                Ok(()) | Err(nix::errno::Errno::EPERM)
            );
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "stalled content process was not killed after bootstrap timeout"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn bootstrap_content_send_times_out_for_unreading_client() {
        let (sender, receiver) = ipc_channel::ipc::channel::<Vec<u8>>().unwrap();
        let payload = vec![0u8; 4 * 1024];
        let started = Instant::now();
        let mut timed_out = false;
        // macOS allows up to 1024 queued Mach messages; Unix and Windows pipe
        // buffers fill much sooner.
        for _ in 0..1100 {
            match sender.send_with_timeout(payload.clone(), Duration::from_millis(100)) {
                Ok(()) => {},
                Err(ipc_channel::IpcError::Io(error)) => {
                    #[cfg(not(target_os = "windows"))]
                    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
                    timed_out = true;
                    break;
                },
                Err(error) => panic!("unexpected send error: {error:?}"),
            }
        }
        assert!(timed_out, "an unread bootstrap channel must time out");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(receiver);
    }

    #[cfg(unix)]
    #[test]
    fn hung_child_before_bootstrap_times_out_instead_of_hanging() {
        use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

        let (server, _token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new().unwrap();
        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", "exec sleep 30"]);
        let child = crate::process_manager::Process::spawn(&mut command).unwrap();
        let started = Instant::now();
        let result = accept_bootstrap_with_timeout(server, child, Duration::from_millis(100));
        assert!(
            result.is_err(),
            "a child that never connects must time out bootstrap"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "bootstrap timeout should be reported promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_timeout_is_shared_between_accept_and_send() {
        use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
        use std::sync::mpsc;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let pid_path = std::env::temp_dir().join(format!(
            "secro-bootstrap-total-pid-{}-{unique}",
            process::id()
        ));
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_path.display());
        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", &script]);
        let child = crate::process_manager::Process::spawn(&mut command).unwrap();
        let mut pid = None;
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&pid_path)
                && let Ok(value) = text.trim().parse::<i32>()
            {
                pid = Some(value);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = pid.expect("child must publish its PID");

        let (payload_sender, payload_receiver) = ipc_channel::ipc::channel::<Vec<u8>>().unwrap();
        let payload = vec![0u8; 4 * 1024];
        let mut queue_full = false;
        for _ in 0..1200 {
            match payload_sender.send_with_timeout(payload.clone(), Duration::from_millis(5)) {
                Ok(()) => {},
                Err(ipc_channel::IpcError::Io(error)) => {
                    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
                    queue_full = true;
                    break;
                },
                Err(error) => panic!("unexpected queue fill error: {error:?}"),
            }
        }
        assert!(
            queue_full,
            "the unread IPC queue must fill before bootstrap"
        );

        let (server, token) = IpcOneShotServer::<IpcSender<Vec<u8>>>::new().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel::<()>();
        let (start_tx, start_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let client = std::thread::spawn(move || {
            let connection = IpcSender::<IpcSender<Vec<u8>>>::connect(token).unwrap();
            ready_tx.send(()).unwrap();
            // Wait until the parent has started the shared bootstrap budget
            // before delaying the handshake, so scheduling of connect() cannot
            // shift the accept phase relative to that budget.
            start_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("parent must start the bootstrap budget");
            std::thread::sleep(Duration::from_millis(1500));
            connection.send(payload_sender).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(payload_receiver);
        });

        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client must connect before the delayed handshake");
        let started = Instant::now();
        start_tx.send(()).unwrap();
        let result = bootstrap_with_timeout(server, child, payload, Duration::from_millis(2500));
        let elapsed = started.elapsed();
        let error_message = match &result {
            Err(ipc_channel::IpcError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
                error.to_string()
            },
            Err(error) => panic!("unexpected bootstrap error: {error:?}"),
            Ok(_) => panic!("bootstrap must fail when the shared deadline is exhausted"),
        };
        assert_ne!(
            error_message, "content process did not connect bootstrap IPC before timeout",
            "accept must finish before the shared deadline so the failure comes from the send path"
        );
        assert!(
            elapsed >= Duration::from_millis(1200),
            "accept must wait for the delayed handshake before timing out send: {elapsed:?}"
        );
        // A shared deadline returns around the 2500 ms budget; a fresh per-send
        // budget would take about 1500 ms + 2500 ms = 4000 ms. The upper bound
        // leaves scheduling slack while still distinguishing the two cases.
        assert!(
            elapsed < Duration::from_millis(3400),
            "accept and content delivery must share one total deadline: {elapsed:?}"
        );
        let _ = release_tx.send(());
        client.join().unwrap();
        let _ = std::fs::remove_file(&pid_path);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let alive = matches!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                Ok(()) | Err(nix::errno::Errno::EPERM)
            );
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "content process was not killed after the shared bootstrap timeout"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
