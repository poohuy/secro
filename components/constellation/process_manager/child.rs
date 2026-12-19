/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use std::{io, thread};

#[cfg(unix)]
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
#[cfg(unix)]
use nix::unistd::Pid;
use parking_lot::Mutex;

#[cfg(unix)]
type ChildHandle = Pid;
#[cfg(not(unix))]
type ChildHandle = std::process::Child;

fn try_reap(child: &mut ChildHandle) -> io::Result<bool> {
    #[cfg(unix)]
    {
        match waitpid(*child, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => Ok(true),
            Ok(_) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(unix))]
    {
        child.try_wait().map(|status| status.is_some())
    }
}

fn still_running(child: &mut ChildHandle) -> bool {
    match try_reap(child) {
        Ok(reaped) => !reaped,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => true,
        Err(error) => {
            log::warn!("Failed to collect content process exit status: {error}");
            false
        },
    }
}

fn run_reaper(receiver: Receiver<ChildHandle>) {
    let mut pending = Vec::new();
    while let Ok(child) = receiver.recv() {
        pending.push(child);
        while !pending.is_empty() {
            pending.extend(receiver.try_iter().take(256));
            pending.retain_mut(still_running);
            if !pending.is_empty() {
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn reaper() -> io::Result<Sender<ChildHandle>> {
    static REAPER: Mutex<Option<Sender<ChildHandle>>> = Mutex::new(None);
    let mut reaper = REAPER.lock();
    if let Some(sender) = reaper.as_ref() {
        return Ok(sender.clone());
    }
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("ContentProcessReaper".into())
        .spawn(move || run_reaper(receiver))?;
    *reaper = Some(sender.clone());
    Ok(sender)
}

/// Owns the exit status through IPC bootstrap and the lifetime of the content process.
pub struct Process {
    child: Option<ChildHandle>,
    /// PID retained for logging and monitoring even after ownership ends.
    /// Never use this PID for signaling once `child` is `None`.
    pid: u32,
    /// True once this handle has collected or observed the child's exit.
    reaped: bool,
    reaper: Sender<ChildHandle>,
}

impl Process {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Self::spawn_with_pid(|| {
                // Content commands inherit standard streams. The reaper owns the wait for this PID.
                let child = command.spawn()?;
                i32::try_from(child.id()).map_err(io::Error::other)
            })
        }
        #[cfg(not(unix))]
        {
            let reaper = reaper()?;
            let child = command.spawn()?;
            let pid = child.id();
            Ok(Self {
                child: Some(child),
                pid,
                reaped: false,
                reaper,
            })
        }
    }

    #[cfg(unix)]
    pub(crate) fn spawn_with_pid(start: impl FnOnce() -> io::Result<i32>) -> io::Result<Self> {
        let reaper = reaper()?;
        let raw = start()?;
        if raw <= 0 {
            return Err(io::Error::other("invalid content process PID"));
        }
        Ok(Self {
            child: Some(Pid::from_raw(raw)),
            pid: raw as u32,
            reaped: false,
            reaper,
        })
    }

    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    /// Check whether the content process has already exited without blocking.
    /// The exit status is reaped here so the process is not handed to the reaper
    /// again after it has been observed as exited.
    pub(crate) fn has_exited(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            let Some(child) = self.child else {
                return Ok(true);
            };
            match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => {
                    self.child = None;
                    self.reaped = true;
                    Ok(true)
                },
                Ok(_) => Ok(false),
                Err(nix::errno::Errno::EINTR) => Ok(false),
                Err(nix::errno::Errno::ECHILD) => {
                    // The process is no longer our waitable child: it exited and
                    // was auto-reaped or collected elsewhere. The PID may already
                    // belong to another process, so clear ownership and never
                    // signal it. Keep the PID only for logging/monitoring.
                    self.child = None;
                    self.reaped = true;
                    Ok(true)
                },
                Err(error) => Err(error.into()),
            }
        }
        #[cfg(not(unix))]
        {
            let Some(child) = self.child.as_mut() else {
                return Ok(true);
            };
            let exited = child.try_wait()?.is_some();
            if exited {
                self.child = None;
                self.reaped = true;
            }
            Ok(exited)
        }
    }

    /// Forcibly terminate the content process, for example after a permanent hang.
    /// Returns true when the process was signalled or had already exited.
    pub(crate) fn kill(&mut self) -> bool {
        #[cfg(unix)]
        {
            if let Some(child) = self.child {
                use nix::errno::Errno;
                use nix::sys::signal::{Signal, kill};
                if let Err(error) = kill(child, Signal::SIGKILL) {
                    if error == Errno::ESRCH {
                        self.child = None;
                        self.reaped = true;
                        return true;
                    }
                    log::warn!(
                        "Failed to kill hung content process pid={}: {error}",
                        child.as_raw()
                    );
                    return false;
                }
                return true;
            }
            self.reaped
        }
        #[cfg(not(unix))]
        {
            if self.child.is_some() {
                let pid = self.child.as_ref().map(|child| child.id()).unwrap_or(0);
                let result = self.child.as_mut().unwrap().kill();
                if result.is_ok() {
                    return true;
                }
                let error = result.unwrap_err();
                if matches!(self.child.as_mut().unwrap().try_wait(), Ok(Some(_))) {
                    self.child = None;
                    self.reaped = true;
                    return true;
                }
                log::warn!("Failed to kill hung content process pid={pid}: {error}");
                return false;
            }
            self.reaped
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = self.child.take()
            && let Err(error) = self.reaper.send(child)
        {
            // Keep ownership if the reaper unexpectedly terminated.
            let mut child = error.0;
            while still_running(&mut child) {
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;

    use nix::errno::Errno;

    use super::*;

    #[test]
    fn retiring_children_collects_only_their_exit_status_without_blocking() -> io::Result<()> {
        let mut sibling = Command::new("/bin/sh")
            .args(["-c", "exit 23"])
            .stdout(Stdio::piped())
            .spawn()?;
        sibling
            .stdout
            .take()
            .expect("piped stdout")
            .read_to_end(&mut Vec::new())?;

        let mut slow = Command::new("/bin/sh")
            .args(["-c", "read input"])
            .stdin(Stdio::piped())
            .spawn()?;
        let gate = slow.stdin.take().expect("piped stdin");
        let slow_pid = Pid::from_raw(i32::try_from(slow.id()).map_err(io::Error::other)?);
        // Joining this private copy of the production reaper is a deterministic barrier.
        // Observing a PID disappear is not sufficient to prove its exit status was collected.
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || run_reaper(receiver));
        let mut process = Process::spawn_with_pid(|| Ok(slow_pid.as_raw()))?;
        process.reaper = sender.clone();
        drop(process);

        let mut fast = Process::spawn(Command::new("/bin/sh").args(["-c", "exit 17"]))?;
        let fast_pid = Pid::from_raw(i32::try_from(fast.pid()).map_err(io::Error::other)?);
        fast.reaper = sender;
        drop(fast);
        assert_eq!(
            waitpid(slow_pid, Some(WaitPidFlag::WNOHANG))?,
            WaitStatus::StillAlive
        );
        assert_eq!(sibling.wait()?.code(), Some(23));
        drop(gate);
        worker.join().expect("reaper terminated normally");
        for pid in [slow_pid, fast_pid] {
            assert_eq!(waitpid(pid, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
        }
        Ok(())
    }

    #[test]
    fn rejects_process_group_and_wildcard_wait_targets() {
        for pid in [0, -1, -42] {
            assert!(Process::spawn_with_pid(|| Ok(pid)).is_err());
        }
    }

    #[test]
    fn echild_marks_process_reaped_without_signaling_non_child() -> io::Result<()> {
        let mut shell = Command::new("/bin/sh")
            .args(["-c", "sleep 30 & echo $!"])
            .stdout(Stdio::piped())
            .spawn()?;
        let mut line = String::new();
        {
            let mut reader = BufReader::new(shell.stdout.take().expect("piped stdout"));
            reader.read_line(&mut line)?;
        }
        assert!(shell.wait()?.success());
        let pid: i32 = line.trim().parse().expect("child PID");

        let mut process = Process::spawn_with_pid(|| Ok(pid))?;
        assert!(
            process
                .has_exited()
                .expect("ECHILD means the child is no longer waitable"),
            "ECHILD must be treated as an already reaped child"
        );
        assert!(
            process.kill(),
            "kill must report success for an already reaped process"
        );
        drop(process);

        assert!(
            matches!(
                nix::sys::signal::kill(Pid::from_raw(pid), None),
                Ok(()) | Err(Errno::EPERM)
            ),
            "ECHILD must not cause a signal to be sent to a reused or unrelated PID"
        );

        // Clean up the unrelated process spawned for this test.
        let _ = nix::sys::signal::kill(Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let alive = matches!(
                nix::sys::signal::kill(Pid::from_raw(pid), None),
                Ok(()) | Err(Errno::EPERM)
            );
            if !alive {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "test background process did not exit"
            );
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    #[test]
    fn kill_reports_observed_exit_as_success() -> io::Result<()> {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut process = Process::spawn(&mut command)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !process.has_exited()? {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            process.kill(),
            "kill must report success for an already reaped process"
        );
        Ok(())
    }
}
