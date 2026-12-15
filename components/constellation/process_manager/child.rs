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
            Ok(Self {
                child: Some(command.spawn()?),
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
            reaper,
        })
    }

    pub(super) fn pid(&self) -> u32 {
        let child = self.child.as_ref().expect("live process handle");
        #[cfg(unix)]
        return child.as_raw() as u32;
        #[cfg(not(unix))]
        return child.id();
    }

    /// Forcibly terminate the content process, for example after a permanent hang.
    /// Returns true when the process was signalled or had already exited.
    pub(crate) fn kill(&mut self) -> bool {
        #[cfg(unix)]
        {
            if let Some(child) = self.child.as_ref() {
                use nix::errno::Errno;
                use nix::sys::signal::{Signal, kill};
                if let Err(error) = kill(*child, Signal::SIGKILL) &&
                    error != Errno::ESRCH
                {
                    log::warn!("Failed to kill hung content process pid={}: {error}", self.pid());
                    return false;
                }
                return true;
            }
            false
        }
        #[cfg(not(unix))]
        {
            if let Some(child) = self.child.as_mut() {
                if let Err(error) = child.kill() {
                    log::warn!("Failed to kill hung content process pid={}: {error}", self.pid());
                    return false;
                }
                return true;
            }
            false
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() &&
            let Err(error) = self.reaper.send(child)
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
    use std::io::Read;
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
}
