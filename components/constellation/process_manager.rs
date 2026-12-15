/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod child;

pub use child::Process;
use crossbeam_channel::{Receiver, Select};
use log::debug;
use servo_base::generic_channel::SendError;

use servo_base::id::ScriptEventLoopId;

type ProcessReceiver = Receiver<Result<(), SendError>>;

struct ProcessEntry {
    process: Process,
    receiver: ProcessReceiver,
    event_loop_id: Option<ScriptEventLoopId>,
}

pub(crate) struct ProcessManager {
    processes: Vec<ProcessEntry>,
}

impl ProcessManager {
    pub fn new() -> Self {
        Self { processes: vec![] }
    }

    pub fn add(&mut self, receiver: ProcessReceiver, process: Process) {
        self.add_with_event_loop(None, receiver, process);
    }

    pub fn add_event_loop(
        &mut self,
        event_loop_id: ScriptEventLoopId,
        receiver: ProcessReceiver,
        process: Process,
    ) {
        self.add_with_event_loop(Some(event_loop_id), receiver, process);
    }

    fn add_with_event_loop(
        &mut self,
        event_loop_id: Option<ScriptEventLoopId>,
        receiver: ProcessReceiver,
        process: Process,
    ) {
        debug!("Adding process pid={}", process.pid());
        self.processes.push(ProcessEntry {
            process,
            receiver,
            event_loop_id,
        });
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for entry in &self.processes {
            select.recv(&entry.receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        &self.processes[index].receiver
    }

    /// Kill the content process hosting the given script event loop, if any.
    pub fn kill_event_loop(&mut self, event_loop_id: ScriptEventLoopId) -> bool {
        let Some(entry) = self
            .processes
            .iter_mut()
            .find(|entry| entry.event_loop_id == Some(event_loop_id))
        else {
            return false;
        };
        entry.process.kill();
        entry.event_loop_id = None;
        true
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove(&mut self, index: usize) {
        let entry = self.processes.swap_remove(index);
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

    #[test]
    fn kill_event_loop_targets_only_the_mapped_process() {
        let (sender, receiver) = crossbeam_channel::unbounded();
        drop(sender);
        let mut command = Command::new("sleep");
        command.arg("30");
        let process = Process::spawn(&mut command).expect("spawn test process");
        let id = ScriptEventLoopId::new();
        let other_id = ScriptEventLoopId::new();
        let mut manager = ProcessManager::new();
        manager.add_event_loop(id, receiver, process);
        assert!(!manager.kill_event_loop(other_id));
        assert!(manager.kill_event_loop(id));
        assert!(!manager.kill_event_loop(id));
    }
}
