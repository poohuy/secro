/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod child;
mod monitor;

pub use child::Process;
use background_hang_monitor_api::HangAlert;
use crossbeam_channel::{Receiver, Select};
use log::debug;
use servo_base::generic_channel::{GenericSender, SendError};
use servo_base::id::ScriptEventLoopId;

use self::monitor::{ResourceLimits, ResourceMonitor};

type ProcessReceiver = Receiver<Result<(), SendError>>;

struct ProcessEntry {
    process: Process,
    receiver: ProcessReceiver,
    event_loop_id: Option<ScriptEventLoopId>,
}

struct NamedProcessEntry {
    id: ScriptEventLoopId,
    process: Process,
    killed: bool,
}

pub(crate) struct ProcessManager {
    processes: Vec<ProcessEntry>,
    named_processes: Vec<NamedProcessEntry>,
    monitor: ResourceMonitor,
}

impl ProcessManager {
    pub fn new(alert_sender: GenericSender<HangAlert>) -> Self {
        Self {
            processes: vec![],
            named_processes: vec![],
            monitor: ResourceMonitor::start(alert_sender),
        }
    }

    pub fn has_capacity(&self) -> bool {
        if !self.monitor.is_active() {
            return false;
        }
        let limits = ResourceLimits::from_prefs();
        self.processes
            .len()
            .saturating_add(self.named_processes.len()) <
            limits.max_process_count
    }

    pub fn add_event_loop(
        &mut self,
        event_loop_id: ScriptEventLoopId,
        receiver: ProcessReceiver,
        process: Process,
    ) {
        debug!("Adding process pid={}", process.pid());
        self.monitor.register(event_loop_id, process.pid());
        self.processes.push(ProcessEntry {
            process,
            receiver,
            event_loop_id: Some(event_loop_id),
        });
    }

    /// Register a content process that is owned and reaped by another manager
    /// (for example a shared worker manager), while still including it in
    /// resource accounting and event-loop-id based termination.
    pub fn add_named(&mut self, id: ScriptEventLoopId, process: Process) {
        debug!("Adding named process pid={} id={:?}", process.pid(), id);
        self.monitor.register(id, process.pid());
        self.named_processes.push(NamedProcessEntry {
            id,
            process,
            killed: false,
        });
    }

    pub fn remove_named(&mut self, id: ScriptEventLoopId) -> Option<Process> {
        let index = self
            .named_processes
            .iter()
            .position(|entry| entry.id == id)?;
        let entry = self.named_processes.swap_remove(index);
        self.monitor.unregister(id);
        Some(entry.process)
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for entry in &self.processes {
            select.recv(&entry.receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        &self.processes[index].receiver
    }

    /// Kill the content process owning the given script event loop or worker
    /// manager id, if any.
    pub fn kill_event_loop(&mut self, event_loop_id: ScriptEventLoopId) -> bool {
        if let Some(entry) = self
            .processes
            .iter_mut()
            .find(|entry| entry.event_loop_id == Some(event_loop_id))
        {
            if !entry.process.kill() {
                return false;
            }
            entry.event_loop_id = None;
            self.monitor.unregister(event_loop_id);
            return true;
        }
        if let Some(entry) = self
            .named_processes
            .iter_mut()
            .find(|entry| entry.id == event_loop_id && !entry.killed)
        {
            if !entry.process.kill() {
                return false;
            }
            entry.killed = true;
            self.monitor.unregister(event_loop_id);
            return true;
        }
        false
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove(&mut self, index: usize) {
        let entry = self.processes.swap_remove(index);
        if let Some(event_loop_id) = entry.event_loop_id {
            self.monitor.unregister(event_loop_id);
        }
        self.reap(entry.process);
    }

    pub(crate) fn reap(&self, process: Process) {
        debug!("Removing process pid={}", process.pid());
        drop(process);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;

    fn test_manager() -> ProcessManager {
        let (alert_sender, _alert_receiver) =
            servo_base::generic_channel::channel::<HangAlert>().expect("create alert channel");
        ProcessManager::new(alert_sender)
    }

    #[test]
    fn kill_event_loop_targets_only_the_mapped_process() {
        let (sender, receiver) = crossbeam_channel::unbounded();
        drop(sender);
        let mut command = Command::new("sleep");
        command.arg("30");
        let process = Process::spawn(&mut command).expect("spawn test process");
        let id = ScriptEventLoopId::new();
        let other_id = ScriptEventLoopId::new();
        let mut manager = test_manager();
        manager.add_event_loop(id, receiver, process);
        assert!(!manager.kill_event_loop(other_id));
        assert!(manager.kill_event_loop(id));
        assert!(!manager.kill_event_loop(id));
    }

    #[test]
    fn named_process_is_registered_and_killed_by_id() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let process = Process::spawn(&mut command).expect("spawn test process");
        let id = ScriptEventLoopId::new();
        let mut manager = test_manager();
        assert!(manager.has_capacity());
        manager.add_named(id, process);
        assert!(manager.kill_event_loop(id));
        assert!(!manager.kill_event_loop(id));
        assert!(manager.remove_named(id).is_some());
        assert!(manager.remove_named(id).is_none());
    }

    #[test]
    fn capacity_respects_configured_process_limit() {
        let (alert_sender, _alert_receiver) =
            servo_base::generic_channel::channel::<HangAlert>().expect("create alert channel");
        let mut manager = ProcessManager::new(alert_sender);
        let limits = ResourceLimits::from_prefs();
        assert!(limits.max_process_count > 0);
        assert!(manager.has_capacity());
        let (sender, receiver) = crossbeam_channel::unbounded();
        drop(sender);
        for _ in 0..limits.max_process_count {
            let mut command = Command::new("sleep");
            command.arg("0");
            let process = Process::spawn(&mut command).expect("spawn test process");
            manager.add_event_loop(
                ScriptEventLoopId::new(),
                receiver.clone(),
                process,
            );
        }
        assert!(!manager.has_capacity());
    }
}
