/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use crossbeam_channel::Sender;
use servo_base::generic_channel::GenericSender;
use servo_base::id::WorkerId;
use servo_constellation_traits::{
    DedicatedWorkerChildMsg, ScriptToConstellationChan, ScriptToConstellationMessage,
};

use crate::sharedworker_host::SharedWorkerThreadControl;

#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct AutoCloseWorker {
    /// Identifier of the dedicated worker owned by this global.
    #[no_trace]
    pub(super) worker_id: WorkerId,
    /// Constellation channel used to notify the browser when the worker
    /// should be terminated and removed.
    #[no_trace = "Constellation channel does not contain JS-managed values"]
    #[ignore_malloc_size_of = "constellation channel"]
    pub(super) script_to_constellation: ScriptToConstellationChan,
    /// Proxy sender to the dedicated worker runtime.
    #[no_trace]
    #[ignore_malloc_size_of = "generic channel sender"]
    pub(super) parent_sender: GenericSender<DedicatedWorkerChildMsg>,
    #[conditional_malloc_size_of]
    pub(super) animation_frame_provider_supported: Arc<AtomicBool>,
    /// A handle to join on the in-process worker runtime thread.
    #[no_trace = "JoinHandle does not contain JS-managed values"]
    #[ignore_malloc_size_of = "JoinHandle"]
    pub(super) runtime_thread: Option<JoinHandle<()>>,
    /// Stops the parent-side relay thread that dispatches worker messages.
    #[no_trace]
    #[ignore_malloc_size_of = "control sender"]
    pub(super) relay_stop_sender: Option<Sender<()>>,
    #[ignore_malloc_size_of = "JoinHandle"]
    #[no_trace = "JoinHandle does not contain JS-managed values"]
    pub(super) relay_handle: Option<JoinHandle<()>>,
    #[no_trace]
    #[ignore_malloc_size_of = "Shared worker execution control"]
    pub(super) shared_worker_control: Option<Arc<SharedWorkerThreadControl>>,
}

impl Drop for AutoCloseWorker {
    /// <https://html.spec.whatwg.org/multipage/#terminate-a-worker>
    fn drop(&mut self) {
        // Step 1. Set the worker's `WorkerGlobalScope` object's closing flag to true.
        self.animation_frame_provider_supported
            .store(false, Ordering::SeqCst);
        if let Some(control) = &self.shared_worker_control {
            control.wake_waiters();
        }

        let _ = self
            .parent_sender
            .send(DedicatedWorkerChildMsg::Terminate);
        let _ = self
            .script_to_constellation
            .send(ScriptToConstellationMessage::TerminateDedicatedWorker(
                self.worker_id,
            ));

        if let Some(stop_sender) = self.relay_stop_sender.take() {
            let _ = stop_sender.send(());
        }
        if let Some(handle) = self.runtime_thread.take() &&
            handle.join().is_err()
        {
            warn!("Failed to join on dedicated worker runtime thread.");
        }
        if let Some(handle) = self.relay_handle.take() &&
            handle.join().is_err()
        {
            warn!("Failed to join on dedicated worker relay thread.");
        }
    }
}
