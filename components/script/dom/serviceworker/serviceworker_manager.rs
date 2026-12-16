/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Manages registrations and running workers within one storage partition. An idle
//! worker can restart from its validated in-memory scripts. Registrations and
//! scripts currently live only for the lifetime of this manager.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, unbounded};
use fonts::{FontContext, SystemFontServiceProxy};
use parking_lot::Mutex;
use servo_base::generic_channel::{GenericCallback, GenericSender, RoutedReceiver};
use servo_base::id::{PipelineNamespace, ServiceWorkerId, ServiceWorkerRegistrationId};
use servo_constellation_traits::{
    DOMMessage, Job, JobError, JobResult, JobResultValue, JobType, SWManagerSenders, ScopeThings,
    ServiceWorkerAlgorithm, ServiceWorkerAlgorithmResult, ServiceWorkerInfo,
    ServiceWorkerLifecycleEvent, ServiceWorkerManagerFactory, ServiceWorkerManagerMsg,
    ServiceWorkerMsg, ServiceWorkerRegistrationInfo, ServiceWorkerState, WorkerUpdateCache,
};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::service_worker::{
    InstalledImport, InstalledWorker, REGISTRATION_WRITE_TIMEOUT, WorkerPolicyHeader,
    registration_write_deadline,
};

use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::serviceworkerglobalscope::{
    ServiceWorkerControlMsg, ServiceWorkerGlobalScope, ServiceWorkerScriptMsg,
};
use crate::dom::workerglobalscope::ClassicWorkerScript;
use crate::runtime::script_runtime::ThreadSafeJSContext;

/// <https://w3c.github.io/ServiceWorker/#dfn-service-worker>
#[derive(Clone)]
pub(crate) struct ServiceWorker {
    /// A unique identifer.
    pub(crate) id: ServiceWorkerId,
    /// <https://w3c.github.io/ServiceWorker/#dfn-script-url>
    pub(crate) script_url: ServoUrl,
    /// A sender to the running service worker scope.
    pub(crate) sender: Sender<ServiceWorkerScriptMsg>,
    /// <https://w3c.github.io/ServiceWorker/#dfn-state>
    pub(crate) state: ServiceWorkerState,
    pending: Arc<AtomicUsize>,
}

impl ServiceWorker {
    fn new(
        script_url: ServoUrl,
        sender: Sender<ServiceWorkerScriptMsg>,
        id: ServiceWorkerId,
    ) -> ServiceWorker {
        ServiceWorker {
            id,
            script_url,
            sender,
            state: ServiceWorkerState::Parsed,
            pending: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Forward a DOM message to the running service worker scope.
    fn forward_dom_message(&self, msg: DOMMessage) {
        self.send_functional_event(ServiceWorkerScriptMsg::ClientMessage(Box::new(msg)));
    }

    fn send_functional_event(&self, event: ServiceWorkerScriptMsg) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        if self.sender.send(event).is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Send a message to the running service worker scope.
    fn send_message(&self, msg: ServiceWorkerScriptMsg) {
        let _ = self.sender.send(msg);
    }

    fn dispatch_lifecycle(
        &self,
        scope: &ServoUrl,
        event: ServiceWorkerLifecycleEvent,
        manager: &GenericSender<ServiceWorkerMsg>,
    ) {
        let task = WorkerLifecycleTask {
            scope: scope.clone(),
            worker_id: self.id,
            event,
            manager: manager.clone(),
        };
        if let Err(error) = self.sender.send(ServiceWorkerScriptMsg::Lifecycle(task))
            && let ServiceWorkerScriptMsg::Lifecycle(task) = error.0
        {
            task.complete(false);
        }
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct WorkerLifecycleTask {
    scope: ServoUrl,
    worker_id: ServiceWorkerId,
    pub(crate) event: ServiceWorkerLifecycleEvent,
    manager: GenericSender<ServiceWorkerMsg>,
}

impl WorkerLifecycleTask {
    pub(crate) fn complete(self, success: bool) {
        let _ = self.manager.send(ServiceWorkerMsg::LifecycleFinished {
            scope: self.scope,
            worker_id: self.worker_id,
            event: self.event,
            success,
        });
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-registration-state-algorithm>
/// target, a string (one of "installing", "waiting", and "active").
#[derive(Debug)]
enum RegistrationUpdateTarget {
    Installing,
    Waiting,
    Active,
}

impl Drop for ServiceWorkerRegistration {
    /// <https://html.spec.whatwg.org/multipage/#terminate-a-worker>
    fn drop(&mut self) {
        if let Some((_, jobs)) = self.loading_worker.take() {
            for job in jobs {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
            }
        }
    }
}

/// <https://w3c.github.io/ServiceWorker/#service-worker-registration-concept>
struct ServiceWorkerRegistration {
    /// A unique identifer.
    id: ServiceWorkerRegistrationId,
    /// <https://w3c.github.io/ServiceWorker/#dfn-active-worker>
    active_worker: Option<ServiceWorker>,
    /// <https://w3c.github.io/ServiceWorker/#dfn-waiting-worker>
    waiting_worker: Option<ServiceWorker>,
    /// <https://w3c.github.io/ServiceWorker/#dfn-installing-worker>
    installing_worker: Option<ServiceWorker>,
    loading_worker: Option<(ServiceWorker, Vec<Job>)>,
    /// A subsequent update may run while clients still hold the active version.
    waiting_version: Option<CandidateVersion>,
    candidate: Option<CandidateVersion>,
    thread: Option<ServiceWorkerThread>,
    startup: Option<ScopeThings>,
    script: InstalledScript,
    activating_cookie_events: Vec<Vec<net_traits::CookieChange>>,
    activating_fetches: Vec<(
        Option<net_traits::request::NetworkDocumentToken>,
        Box<net_traits::service_worker::WorkerFetch>,
    )>,
    candidate_deadline: Option<Instant>,
    activation_deadline: Option<Instant>,
    last_event: Instant,
    update_via_cache: WorkerUpdateCache,
    last_revalidation: Option<Instant>,
    clients: HashSet<net_traits::request::NetworkDocumentToken>,
}

struct CandidateVersion {
    startup: ScopeThings,
    script: InstalledScript,
    thread: ServiceWorkerThread,
}

/// Responses accepted for this worker version. A suspended worker shares the
/// same resources with its next global scope.
#[derive(Default)]
pub(crate) struct WorkerScriptResources {
    /// Taken before evaluating an update. Never retain a chain of installed versions.
    pub(crate) previous: Mutex<Option<InstalledScript>>,
    pub(crate) registration_cache: WorkerUpdateCache,
    pub(crate) revalidate_main: bool,
    pub(crate) revalidate_imports: bool,
    refreshed_imports: Mutex<HashMap<ServoUrl, Arc<ClassicWorkerScript>>>,
    pub(crate) main: OnceLock<(net_traits::Metadata, Arc<ClassicWorkerScript>)>,
    imports: Mutex<HashMap<ServoUrl, Arc<ClassicWorkerScript>>>,
    pub(crate) installed: AtomicBool,
}

impl WorkerScriptResources {
    fn record(&self, scope: &ServoUrl, mode: WorkerUpdateCache) -> Option<InstalledWorker> {
        let (metadata, main) = self.main.get()?;
        let mut size = main.bytes.len();
        let mut imports = Vec::new();
        let scripts = self.imports.lock();
        if size > InstalledWorker::MAX_SIZE || scripts.len() > 1025 {
            return None;
        }
        for (url, script) in scripts
            .iter()
            .filter(|(url, _)| *url != &metadata.final_url)
        {
            size = size
                .checked_add(script.bytes.len())?
                .checked_add(url.as_str().len())?
                .checked_add(script.final_url.as_str().len())?;
            if size > InstalledWorker::MAX_SIZE {
                return None;
            }
            imports.push(InstalledImport {
                url: url.clone(),
                final_url: script.final_url.clone(),
                muted_errors: script.muted_errors,
                bytes: script.bytes.clone(),
            });
        }
        let mut headers = Vec::new();
        if let Some(source) = &metadata.headers {
            for field in WorkerPolicyHeader::ALL {
                for value in source.get_all(field.name()).iter() {
                    size = size.checked_add(value.as_bytes().len())?;
                    if size > InstalledWorker::MAX_SIZE || headers.len() >= 256 {
                        return None;
                    }
                    headers.push((field, value.as_bytes().to_vec()));
                }
            }
        }
        Some(InstalledWorker {
            scope: scope.clone(),
            script_url: metadata.final_url.clone(),
            bytes: main.bytes.clone(),
            headers,
            imports,
            update_via_cache: mode,
        })
    }

    fn restore(record: InstalledWorker) -> Option<InstalledScript> {
        let mut metadata = net_traits::Metadata::default(record.script_url.clone());
        metadata.set_content_type(Some(&"text/javascript".parse().ok()?));
        let headers = metadata.headers.as_mut()?;
        for (field, value) in record.headers {
            headers.append(field.name(), http::HeaderValue::from_bytes(&value).ok()?);
        }
        if !net_traits::fetch::headers::service_worker_scope_allowed(
            &record.script_url,
            &record.scope,
            metadata.headers.as_deref(),
        )
        .ok()?
        {
            return None;
        }
        let resources = Arc::new(Self {
            registration_cache: record.update_via_cache,
            ..Self::default()
        });
        let main = Arc::new(ClassicWorkerScript {
            bytes: record.bytes,
            final_url: record.script_url.clone(),
            muted_errors: false,
        });
        resources.remember(record.script_url, main.clone());
        resources.main.set((metadata, main)).ok()?;
        for import in record.imports {
            resources.remember(
                import.url,
                Arc::new(ClassicWorkerScript {
                    final_url: import.final_url,
                    bytes: import.bytes,
                    muted_errors: import.muted_errors,
                }),
            );
        }
        resources.finish_install();
        Some(resources)
    }

    pub(crate) fn import_cache_mode(&self) -> net_traits::request::CacheMode {
        if self.revalidate_imports {
            net_traits::request::CacheMode::NoCache
        } else {
            net_traits::request::CacheMode::Default
        }
    }

    pub(crate) fn remember(&self, url: ServoUrl, script: Arc<ClassicWorkerScript>) {
        self.imports.lock().insert(url, script);
    }

    /// Revalidate the previous import graph before running any candidate JavaScript.
    pub(crate) fn has_changed(
        &self,
        previous: &Self,
        main_url: &ServoUrl,
        main: &ClassicWorkerScript,
        mut fetch: impl FnMut(ServoUrl) -> Fallible<Arc<ClassicWorkerScript>>,
    ) -> Fallible<bool> {
        let same = |a: &ClassicWorkerScript, b: &ClassicWorkerScript| {
            a.final_url == b.final_url && a.bytes == b.bytes && a.muted_errors == b.muted_errors
        };
        if previous.main.get().is_none_or(|(_, old)| !same(old, main)) {
            return Ok(true);
        }
        // Snapshot only references, and release the lock before doing network I/O.
        let imports = previous.imports.lock().clone();
        let mut changed = false;
        for (url, old) in imports {
            if &url == main_url {
                continue;
            }
            let current = fetch(url.clone())?;
            changed |= !same(&old, &current);
            self.refreshed_imports.lock().insert(url, current);
        }
        Ok(changed)
    }

    pub(crate) fn finish_install(&self) {
        self.installed.store(true, Ordering::Release);
        self.refreshed_imports.lock().clear();
    }

    /// <https://w3c.github.io/ServiceWorker/#importscripts>
    pub(crate) fn import(
        &self,
        url: ServoUrl,
        fetch: impl FnOnce() -> Fallible<Arc<ClassicWorkerScript>>,
    ) -> Fallible<Arc<ClassicWorkerScript>> {
        if let Some(script) = self.imports.lock().get(&url).cloned() {
            return Ok(script);
        }
        if self.installed.load(Ordering::Acquire) {
            return Err(Error::Network(None));
        }
        let refreshed = self.refreshed_imports.lock().remove(&url);
        let script = match refreshed {
            Some(script) => script,
            None => fetch()?,
        };
        self.remember(url, script.clone());
        Ok(script)
    }
}

pub(crate) type InstalledScript = Arc<WorkerScriptResources>;

struct ServiceWorkerThread {
    /// A channel to send control message to the worker,
    /// currently only used to signal shutdown.
    control_sender: Sender<ServiceWorkerControlMsg>,
    /// A handle to join on the worker thread.
    join_handle: Option<JoinHandle<()>>,
    /// A context to request an interrupt.
    context: ThreadSafeJSContext,
    /// The closing flag for the worker.
    closing: Arc<AtomicBool>,
}

impl Drop for ServiceWorkerThread {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        if self
            .control_sender
            .send(ServiceWorkerControlMsg::Exit)
            .is_err()
        {
            warn!("Failed to send exit message to service worker scope.");
        }

        self.context.request_interrupt_callback();

        // TODO: Step 1, 2 and 3.
        if self
            .join_handle
            .take()
            .is_some_and(|handle| handle.join().is_err())
        {
            warn!("Failed to join service worker thread.");
        }
    }
}

impl ServiceWorkerRegistration {
    pub(crate) fn new() -> ServiceWorkerRegistration {
        ServiceWorkerRegistration {
            id: ServiceWorkerRegistrationId::new(),
            active_worker: None,
            waiting_worker: None,
            installing_worker: None,
            loading_worker: None,
            candidate: None,
            waiting_version: None,
            thread: None,
            startup: None,
            script: Default::default(),
            activating_cookie_events: Vec::new(),
            activating_fetches: Vec::new(),
            candidate_deadline: None,
            activation_deadline: None,
            last_event: Instant::now(),
            update_via_cache: WorkerUpdateCache::Imports,
            last_revalidation: Some(Instant::now()),
            clients: HashSet::new(),
        }
    }

    fn info(
        &self,
        scope: &ServoUrl,
        storage_key: &ImmutableOrigin,
    ) -> ServiceWorkerRegistrationInfo {
        let describe = |worker: &ServiceWorker| ServiceWorkerInfo {
            id: worker.id,
            state: worker.state.clone(),
            script_url: worker.script_url.clone(),
        };
        ServiceWorkerRegistrationInfo {
            update_via_cache: self.update_via_cache,
            id: self.id,
            scope_url: scope.clone(),
            storage_key: storage_key.clone(),
            installing_worker: self.installing_worker.as_ref().map(describe),
            waiting_worker: self.waiting_worker.as_ref().map(describe),
            active_worker: self.active_worker.as_ref().map(describe),
        }
    }

    fn has_pending_events(&self) -> bool {
        self.active_worker
            .iter()
            .chain(&self.waiting_worker)
            .chain(&self.installing_worker)
            .any(|worker| worker.pending.load(Ordering::Acquire) != 0)
    }

    fn clear_workers(&mut self, sender: &GenericCallback<ServiceWorkerManagerMsg>) {
        for worker in [
            &mut self.installing_worker,
            &mut self.waiting_worker,
            &mut self.active_worker,
        ]
        .into_iter()
        .flatten()
        {
            update_worker_state(worker, ServiceWorkerState::Redundant, sender.clone());
        }
    }

    fn can_suspend(&self) -> bool {
        self.thread.is_some()
            && self.loading_worker.is_none()
            && self.waiting_worker.is_none()
            && self.script.main.get().is_some()
            && self.active_worker.as_ref().is_some_and(|w| {
                w.state == ServiceWorkerState::Activated && w.pending.load(Ordering::Acquire) == 0
            })
    }

    // Client messages can keep an idle worker awake, but cannot extend installation or activation.
    fn lifecycle_deadline() -> Instant {
        let seconds = servo_config::pref!(dom_serviceworker_lifecycle_timeout_seconds);
        Instant::now() + Duration::from_secs(seconds.clamp(1, 86400))
    }

    fn worker_by_id(&self, id: ServiceWorkerId) -> Option<&ServiceWorker> {
        [
            &self.active_worker,
            &self.waiting_worker,
            &self.installing_worker,
        ]
        .into_iter()
        .filter_map(Option::as_ref)
        .find(|worker| worker.id == id)
    }

    /// Resume a suspended active worker using its installed script.
    fn wake(
        &mut self,
        scope: &ServoUrl,
        id: ServiceWorkerId,
        sender: &GenericSender<ServiceWorkerMsg>,
        fonts: &Arc<FontContext>,
    ) -> bool {
        if self
            .installing_worker
            .as_ref()
            .is_some_and(|worker| worker.id == id)
            || self
                .waiting_worker
                .as_ref()
                .is_some_and(|worker| worker.id == id)
        {
            return true;
        }
        let Some(active) = self.active_worker.as_ref().filter(|active| active.id == id) else {
            return false;
        };
        if self.thread.is_none() {
            let Some(startup) = self.startup.clone() else {
                return false;
            };
            let Some((mut worker, thread)) = update_serviceworker(
                self.id,
                sender.clone(),
                scope.clone(),
                startup,
                fonts.clone(),
                id,
                self.script.clone(),
            ) else {
                return false;
            };
            worker.state = active.state.clone();
            self.active_worker = Some(worker);
            self.thread = Some(thread);
        }
        if let Some(worker) = self
            .active_worker
            .as_ref()
            .filter(|w| w.state == ServiceWorkerState::Activated)
        {
            for (document, fetch) in self.activating_fetches.drain(..) {
                if document.is_none_or(|token| self.clients.contains(&token)) {
                    worker.send_functional_event(ServiceWorkerScriptMsg::Fetch(fetch));
                } else {
                    let _ = fetch
                        .reply
                        .send(net_traits::service_worker::WorkerFetchReply::Failed);
                }
            }
            for changes in self.activating_cookie_events.drain(..) {
                worker.send_functional_event(ServiceWorkerScriptMsg::CookieChanged(changes));
            }
        }
        self.last_event = Instant::now();
        true
    }

    fn forward_dom_message(&self, message: DOMMessage) {
        if let Some(worker) = self.worker_by_id(message.target) {
            worker.forward_dom_message(message);
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#get-newest-worker>
    fn get_newest_worker(&self) -> Option<&ServiceWorker> {
        self.installing_worker
            .as_ref()
            .or(self.waiting_worker.as_ref())
            .or(self.active_worker.as_ref())
    }

    /// <https://w3c.github.io/ServiceWorker/#update-registration-state>
    fn update_registration_state(
        &mut self,
        target: RegistrationUpdateTarget,
        worker: Option<ServiceWorker>,
    ) {
        match target {
            RegistrationUpdateTarget::Active => {
                self.active_worker = worker;
            },
            RegistrationUpdateTarget::Waiting => {
                self.waiting_worker = worker;
            },
            RegistrationUpdateTarget::Installing => {
                self.installing_worker = worker;
            },
        }

        // TODO: queue registration update tasks.
    }

    /// <https://w3c.github.io/ServiceWorker/#activate>
    fn activate(
        &mut self,
        scope: &ServoUrl,
        manager: &GenericSender<ServiceWorkerMsg>,
        constellation_sender: GenericCallback<ServiceWorkerManagerMsg>,
    ) {
        // Step 1: If registration’s waiting worker is null, abort these steps.
        let (Some(waiting_worker), Some(candidate)) =
            (self.waiting_worker.take(), self.waiting_version.take())
        else {
            return;
        };

        // Step 2: If registration’s active worker is not null, then:
        if let Some(active_worker) = self.active_worker.as_mut() {
            // Step 2.1: Terminate registration’s active worker.
            self.thread.take();

            // Step 2.2: Run the Update Worker State algorithm passing registration’s active worker and "redundant" as the arguments.
            update_worker_state(
                active_worker,
                ServiceWorkerState::Redundant,
                constellation_sender.clone(),
            );
        }

        // Step 3: Run the Update Registration State algorithm passing registration,
        // "active"
        // and registration’s waiting worker as the arguments.
        self.thread = Some(candidate.thread);
        self.script = candidate.script;
        self.startup = Some(candidate.startup);
        self.update_registration_state(RegistrationUpdateTarget::Active, Some(waiting_worker));

        // Step 4: Run the Update Registration State algorithm passing registration,
        // "waiting"
        // and null as the arguments.
        self.update_registration_state(RegistrationUpdateTarget::Waiting, None);

        // Step 5: Run the Update Worker State algorithm
        // passing registration’s active worker
        // and "activating" as the arguments.
        if let Some(active_worker) = self.active_worker.as_mut() {
            update_worker_state(
                active_worker,
                ServiceWorkerState::Activating,
                constellation_sender.clone(),
            );
        }

        // Step 6: Let matchedClients be a list of service worker clients
        // whose creation URL matches registration’s storage key
        // and registration’s scope url.
        // TODO.

        // Step 7: For each client of matchedClients,
        // queue a task on client’s responsible event loop,
        // using the DOM manipulation task source,
        // to run the following substeps:
        // TODO.

        // Step 8: For each service worker client client who is using registration:
        // TODO.

        self.activation_deadline = Some(Self::lifecycle_deadline());
        if let Some(worker) = &self.active_worker {
            worker.dispatch_lifecycle(scope, ServiceWorkerLifecycleEvent::Activate, manager);
        }
    }
}

/// Unregistration stops new clients from matching this registration. Existing
/// clients can still address their controller, even after the scope is reused.
struct RetiringRegistration {
    scope: ServoUrl,
    deadline: Instant,
    registration: ServiceWorkerRegistration,
}

enum RegistrationChange {
    Remove,
    CacheMode(WorkerUpdateCache),
    Install(ServiceWorkerId),
    /// An install write that timed out locally and was already settled as a
    /// failure. A late committed result must be rolled back in storage so it
    /// cannot diverge from the fail-closed in-memory state.
    Expired { rollback: ExpiredInstallRollback },
    /// Restores durable storage to the surviving in-memory worker record after a
    /// timed-out install was committed late by storage.
    Restore,
}

struct PendingRegistrationWrite {
    write_id: u64,
    change: RegistrationChange,
    jobs: Vec<Job>,
    deadline: Option<Instant>,
    /// Result of a completed install that was waiting for this write to settle.
    deferred_install: Option<(ServiceWorkerId, bool)>,
    /// Number of automatic rollback retries already attempted for this write.
    rollback_attempts: u8,
}

/// How to reconcile durable storage after a timed-out install was committed late.
enum ExpiredInstallRollback {
    /// No surviving worker record existed before the timed-out install.
    Remove,
    /// Restore the surviving active/waiting worker record.
    Restore(InstalledWorker),
    /// A surviving worker exists but its record could not be serialized; keep
    /// the durable state instead of deleting a live registration.
    Preserve,
}

struct ExpiredPendingWrite {
    write: PendingRegistrationWrite,
    /// The expired write is retained to reconcile a late storage result, but is
    /// dropped (after a best-effort rollback where possible) once this deadline
    /// passes so it cannot permanently block its scope or the pending-write cap.
    cleanup_deadline: Instant,
}

impl PendingRegistrationWrite {
    fn reject_jobs(&mut self) {
        self.deadline = None;
        for job in self.jobs.drain(..) {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
        }
    }

    /// Rejects pending jobs once when the deadline expires.
    fn expire(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|at| at <= now) {
            self.reject_jobs();
            true
        } else {
            false
        }
    }
}

/// Expires a pending write if its local deadline has passed, converting timed
/// out installs into [`RegistrationChange::Expired`] and returning the install
/// worker id that still needs to be settled as failed. Returns `None` when the
/// write has not expired or has no install to settle.
fn expire_pending_write(
    write: &mut PendingRegistrationWrite,
    registrations: &HashMap<ServoUrl, ServiceWorkerRegistration>,
    scope: &ServoUrl,
    now: Instant,
) -> Vec<ServiceWorkerId> {
    if !write.expire(now) {
        return Vec::new();
    }
    let mut ids = Vec::new();
    if let Some((id, _)) = write.deferred_install.take() {
        ids.push(id);
    }
    if let RegistrationChange::Install(change_id) = &write.change {
        let change_id = *change_id;
        let rollback = rollback_for_expired_install(registrations, scope);
        write.change = RegistrationChange::Expired { rollback };
        if !ids.contains(&change_id) {
            ids.push(change_id);
        }
    }
    ids
}

/// Computes the rollback action for a timed-out install: restore the newest
/// surviving worker record (waiting version if present, otherwise active
/// script), remove when no worker survived, or preserve when serialization
/// fails for a live worker.
fn rollback_for_expired_install(
    registrations: &HashMap<ServoUrl, ServiceWorkerRegistration>,
    scope: &ServoUrl,
) -> ExpiredInstallRollback {
    let Some(registration) = registrations.get(scope) else {
        return ExpiredInstallRollback::Remove;
    };
    if registration.active_worker.is_none() && registration.waiting_worker.is_none() {
        return ExpiredInstallRollback::Remove;
    }
    let script = registration
        .waiting_version
        .as_ref()
        .map_or(&registration.script, |version| &version.script);
    match script.record(scope, registration.update_via_cache) {
        Some(record) => ExpiredInstallRollback::Restore(record),
        None => {
            warn!(
                "Cannot serialize surviving service worker registration for late install rollback"
            );
            ExpiredInstallRollback::Preserve
        },
    }
}

/// A structure managing all registrations and workers for a given origin.
pub struct ServiceWorkerManager {
    persistent: bool,
    /// <https://w3c.github.io/ServiceWorker/#dfn-scope-to-registration-map>
    registrations: HashMap<ServoUrl, ServiceWorkerRegistration>,
    pending_jobs: VecDeque<Job>,
    pending_writes: HashMap<ServoUrl, PendingRegistrationWrite>,
    expired_writes: HashMap<ServoUrl, ExpiredPendingWrite>,
    next_write_id: u64,
    write_completed: Sender<(ServoUrl, u64, bool)>,
    write_results: crossbeam_channel::Receiver<(ServoUrl, u64, bool)>,
    retiring: Vec<RetiringRegistration>,
    // own sender to send messages here
    own_sender: GenericSender<ServiceWorkerMsg>,
    /// Sender of messages to the constellation.
    constellation_sender: GenericCallback<ServiceWorkerManagerMsg>,
    // receiver to receive messages from constellation
    own_port: RoutedReceiver<ServiceWorkerMsg>,
    /// A shared [`FontContext`] to use for all service workers spawned by this [`ServiceWorkerManager`].
    font_context: Arc<FontContext>,
}

impl ServiceWorkerManager {
    fn new(
        own_sender: GenericSender<ServiceWorkerMsg>,
        constellation_sender: GenericCallback<ServiceWorkerManagerMsg>,
        persistent: bool,
        from_constellation_receiver: RoutedReceiver<ServiceWorkerMsg>,
        font_context: Arc<FontContext>,
    ) -> ServiceWorkerManager {
        let (write_completed, write_results) = unbounded();
        ServiceWorkerManager {
            persistent,
            registrations: HashMap::new(),
            pending_jobs: VecDeque::new(),
            pending_writes: HashMap::new(),
            expired_writes: HashMap::new(),
            next_write_id: 0,
            write_completed,
            write_results,
            retiring: Vec::new(),
            own_sender,
            constellation_sender,
            own_port: from_constellation_receiver,
            font_context,
        }
    }

    fn matching_scope(&self, url: &ServoUrl) -> Option<&ServoUrl> {
        let origin = url.origin();
        self.registrations
            .iter()
            .filter(|(scope, registration)| {
                (registration.active_worker.is_some() || registration.loading_worker.is_none())
                    // Check the cheap string prefix before computing origins,
                    // which allocates for tuple origins.
                    && url.as_str().starts_with(scope.as_str())
                    && scope.origin() == origin
            })
            .map(|(scope, _)| scope)
            .max_by_key(|scope| scope.as_str().len())
    }

    fn handle_message(&mut self) {
        let idle = Duration::from_secs(
            servo_config::pref!(dom_serviceworker_timeout_seconds).clamp(1, 86400),
        );
        let tick = crossbeam_channel::tick(idle);
        let never = crossbeam_channel::never();
        loop {
            let mut has_active_worker = false;
            let mut next: Option<(Instant, &ServoUrl, ServiceWorkerLifecycleEvent)> = None;
            for (scope, registration) in &self.registrations {
                has_active_worker |= registration.thread.is_some() || registration.candidate.is_some();
                for (deadline, event) in [
                    (
                        registration.candidate_deadline,
                        ServiceWorkerLifecycleEvent::Install,
                    ),
                    (
                        registration.activation_deadline,
                        ServiceWorkerLifecycleEvent::Activate,
                    ),
                ] {
                    if let Some(at) = deadline &&
                        next.as_ref().is_none_or(|(current, _, _)| at < *current)
                    {
                        next = Some((at, scope, event));
                    }
                }
            }
            let mut retired_deadline: Option<Instant> = None;
            for retired in &self.retiring {
                has_active_worker |= retired.registration.thread.is_some()
                    || retired.registration.candidate.is_some();
                for at in [
                    retired.registration.activation_deadline,
                    retired
                        .registration
                        .clients
                        .is_empty()
                        .then_some(retired.deadline),
                ]
                .into_iter()
                .flatten()
                {
                    retired_deadline = Some(retired_deadline.map_or(at, |current| current.min(at)));
                }
            }
            let timer = if has_active_worker { &tick } else { &never };
            let next_deadline = next
                .map(|(at, _, _)| at)
                .into_iter()
                .chain(retired_deadline)
                .chain(
                    self.pending_writes
                        .values()
                        .filter_map(|write| write.deadline),
                )
                .chain(
                    self.expired_writes
                        .values()
                        .map(|expired| expired.cleanup_deadline),
                )
                .min();
            let lifecycle_timer = next_deadline.map(crossbeam_channel::at);
            crossbeam_channel::select_biased! {
                recv(self.write_results) -> result => {
                    if let Ok((scope, write_id, committed)) = result {
                        self.finish_write_result(&scope, write_id, committed);
                    }
                },
                recv(lifecycle_timer.as_ref().unwrap_or(&never)) -> _ => {
                    if let Some((at, scope, event)) = next && at <= Instant::now() {
                        let scope = scope.clone();
                        self.abort_lifecycle_event(&scope, event);
                    }
                },
                recv(timer) -> _ => {
                    let waiting: Vec<_> = self.registrations.iter()
                        .filter(|(_, registration)| registration.waiting_worker.is_some())
                        .map(|(scope, _)| scope.clone()).collect();
                    for scope in waiting {
                        self.try_activate_registration(scope);
                    }
                    for registration in self.registrations.values_mut()
                        .chain(self.retiring.iter_mut().map(|r| &mut r.registration)) {
                        if registration.last_event.elapsed() >= idle && registration.can_suspend() {
                            registration.thread.take();
                        }
                    }
                },
                recv(self.own_port) -> message => {
                    let Ok(Ok(message)) = message else { break; };
                    if !self.handle_message_from_constellation(message) { break; }
                }
            }
            // A write result may have arrived while another select arm was being
            // handled. Apply it before expiring writes on timeout so a committed
            // result is never discarded as late.
            while let Ok((scope, write_id, committed)) = self.write_results.try_recv() {
                self.finish_write_result(&scope, write_id, committed);
            }
            let now = Instant::now();
            let mut expired_installs = Vec::new();
            let mut expired_scopes = Vec::new();
            let registrations = &self.registrations;
            for (scope, write) in self.pending_writes.iter_mut() {
                let was_live = write.deadline.is_some();
                for id in expire_pending_write(write, registrations, scope, now) {
                    expired_installs.push((scope.clone(), id));
                }
                if was_live && write.deadline.is_none() {
                    expired_scopes.push(scope.clone());
                }
            }
            for scope in expired_scopes {
                if let Some(write) = self.pending_writes.remove(&scope) {
                    self.expired_writes.insert(
                        scope,
                        ExpiredPendingWrite {
                            write,
                            cleanup_deadline: now + REGISTRATION_WRITE_TIMEOUT,
                        },
                    );
                }
            }
            for (scope, id) in expired_installs {
                self.finish_storing_install(&scope, id, false);
            }
            let stale_rollbacks: Vec<_> = self
                .expired_writes
                .iter()
                .filter(|(_, expired)| expired.cleanup_deadline <= now)
                .map(|(scope, _)| scope.clone())
                .collect();
            for scope in stale_rollbacks {
                if let Some(expired) = self.expired_writes.remove(&scope) {
                    if let RegistrationChange::Expired { rollback } = expired.write.change {
                        self.rollback_expired_install(&scope, rollback);
                    }
                }
            }
            self.retiring.retain_mut(|retired| {
                let registration = &mut retired.registration;
                if registration.activation_deadline.is_some_and(|at| at <= now) {
                    registration.thread.take();
                    registration.activation_deadline = None;
                    if let Some(worker) = &mut registration.active_worker {
                        let id = worker.id;
                        update_worker_state(
                            worker,
                            ServiceWorkerState::Activated,
                            self.constellation_sender.clone(),
                        );
                        if !registration.activating_fetches.is_empty()
                            || !registration.activating_cookie_events.is_empty()
                        {
                            registration.wake(
                                &retired.scope,
                                id,
                                &self.own_sender,
                                &self.font_context,
                            );
                        }
                    }
                }
                if !registration.clients.is_empty()
                    || (retired.deadline > now && registration.has_pending_events())
                {
                    return true;
                }
                registration.clear_workers(&self.constellation_sender);
                false
            });
            self.run_ready_jobs();
        }
        for write in self.pending_writes.values_mut() {
            write.reject_jobs();
        }
        for job in self.pending_jobs.drain(..) {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
        }
        // Dropping registrations cancels and joins their workers on exit or disconnection.
        for (scope, registration) in self.registrations.drain() {
            let _ =
                self.constellation_sender
                    .send(ServiceWorkerManagerMsg::ForgetCookieSubscriptions(
                        scope,
                        registration.id,
                    ));
        }
    }

    fn enqueue_job(&mut self, mut job: Job, kind: JobType) {
        // Bound outstanding IPC callbacks and worker startup environments per manager.
        if self.pending_jobs.len() >= 256 {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
            return;
        }
        job.job_type = kind;
        self.pending_jobs.push_back(job);
    }

    fn worker_registration_job(
        &mut self,
        id: ServiceWorkerRegistrationId,
        source: ServiceWorkerId,
        mut job: Job,
        mut client: net_traits::request::RequestClient,
    ) {
        let reject = |error| {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(error),
            ));
        };
        let Some(registration) = self
            .registrations
            .get(&job.scope_url)
            .filter(|r| r.id == id && r.worker_by_id(source).is_some())
        else {
            reject(JobError::InvalidState);
            return;
        };
        let sender_startup = if registration
            .installing_worker
            .as_ref()
            .is_some_and(|w| w.id == source)
        {
            registration.candidate.as_ref().map(|v| &v.startup)
        } else if registration
            .waiting_worker
            .as_ref()
            .is_some_and(|w| w.id == source)
        {
            registration.waiting_version.as_ref().map(|v| &v.startup)
        } else {
            registration.startup.as_ref()
        };
        let sender_token = sender_startup.and_then(|s| s.init.resource_threads.worker_token);
        if sender_token.is_none()
            || client.network_worker_token != sender_token
            || client.network_document_token.is_some()
            || job.scope_things.is_some()
            || job.storage_key != job.scope_url.origin()
            || job.referrer.origin() != job.storage_key
            || !matches!(&client.origin, net_traits::request::Origin::Origin(origin) if origin == &job.storage_key)
        {
            reject(JobError::SecurityError);
            return;
        }
        let kind = job.job_type.clone();
        if kind == JobType::Unregister {
            self.enqueue_job(job, kind);
            return;
        }
        if kind != JobType::Update(id)
            || registration
                .installing_worker
                .as_ref()
                .is_some_and(|worker| worker.id == source)
        {
            reject(JobError::InvalidState);
            return;
        }
        let Some(mut startup) = registration
            .candidate
            .as_ref()
            .map(|candidate| &candidate.startup)
            .or_else(|| registration.waiting_version.as_ref().map(|v| &v.startup))
            .or(registration.startup.as_ref())
            .cloned()
        else {
            reject(JobError::InvalidState);
            return;
        };
        client.preloaded_resources.clear();
        startup.worker_load_origin.referrer_url = Some(job.referrer.clone());
        startup.worker_load_origin.referrer_policy = client.policy_container.get_referrer_policy();
        startup.creator_client = client;
        startup.creator_csp_reports = None;
        job.scope_things = Some(Box::new(startup));
        self.enqueue_job(job, kind);
    }

    fn run_ready_jobs(&mut self) {
        // Retain FIFO order for each scope. Other scopes can make progress independently.
        for _ in 0..self.pending_jobs.len() {
            let Some(job) = self.pending_jobs.pop_front() else {
                break;
            };
            if let Some(write) = self.pending_writes.get(&job.scope_url) {
                if write.deadline.is_some() {
                    self.pending_jobs.push_back(job);
                } else {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        job.request_id,
                        JobResult::RejectPromise(JobError::TypeError),
                    ));
                }
                continue;
            }
            if self.expired_writes.contains_key(&job.scope_url) {
                // The previous write for this scope has already been settled as
                // failed and is only waiting for late-result reconciliation.
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
                continue;
            }
            if self
                .registrations
                .get(&job.scope_url)
                .is_some_and(|registration| registration.candidate.is_some())
            {
                self.pending_jobs.push_back(job);
            } else if job.job_type == JobType::Unregister {
                self.handle_unregister_job(job);
            } else {
                self.handle_register_job(job);
            }
        }
    }

    fn remove_registration(&mut self, scope: &ServoUrl) -> bool {
        let Some(mut registration) = self.registrations.remove(scope) else {
            return false;
        };
        let _ = self
            .constellation_sender
            .send(ServiceWorkerManagerMsg::ForgetCookieSubscriptions(
                scope.clone(),
                registration.id,
            ));
        if !registration.clients.is_empty() || registration.has_pending_events() {
            self.retiring.push(RetiringRegistration {
                scope: scope.clone(),
                deadline: ServiceWorkerRegistration::lifecycle_deadline(),
                registration,
            });
        } else {
            registration.clear_workers(&self.constellation_sender);
        }
        true
    }

    fn handle_message_from_constellation(&mut self, msg: ServiceWorkerMsg) -> bool {
        match msg {
            ServiceWorkerMsg::RestoreRegistration(startup, record) => {
                let scope = record.scope.clone();
                let script_url = record.script_url.clone();
                if !self.registrations.contains_key(&scope)
                    && startup.script_url == script_url
                    && record.valid_for(&startup.init.origin)
                    && let Some(script) = WorkerScriptResources::restore(*record)
                {
                    let mut registration = ServiceWorkerRegistration::new();
                    registration.last_revalidation = None;
                    registration.update_via_cache = script.registration_cache;
                    registration.script = script;
                    registration.startup = Some(*startup);
                    let mut worker =
                        ServiceWorker::new(script_url, unbounded().0, ServiceWorkerId::new());
                    worker.state = ServiceWorkerState::Activated;
                    registration.active_worker = Some(worker);
                    let _ = self.constellation_sender.send(
                        ServiceWorkerManagerMsg::RegistrationPresent(
                            scope.clone(),
                            registration.id,
                        ),
                    );
                    self.registrations.insert(scope, registration);
                }
            },
            ServiceWorkerMsg::ControlClient {
                url,
                document,
                reply,
            } => {
                let scope = self.matching_scope(&url).cloned();
                if let Some(scope) = scope
                    && let Some(registration) = self.registrations.get_mut(&scope)
                    && let Some(worker) = &registration.active_worker
                {
                    let info = servo_constellation_traits::ServiceWorkerController {
                        scope,
                        worker: ServiceWorkerInfo {
                            id: worker.id,
                            script_url: worker.script_url.clone(),
                            state: worker.state.clone(),
                        },
                    };
                    if reply.send(Some(info)).is_ok() {
                        registration.clients.insert(document);
                    }
                } else {
                    let _ = reply.send(None);
                }
            },
            ServiceWorkerMsg::Fetch(document, fetch) => {
                let entry = if let Some(token) = document {
                    self.registrations
                        .iter_mut()
                        .chain(
                            self.retiring
                                .iter_mut()
                                .map(|r| (&r.scope, &mut r.registration)),
                        )
                        .find(|(_, r)| r.clients.contains(&token))
                        .map(|(scope, r)| (scope.clone(), r))
                } else {
                    self.matching_scope(&fetch.url).cloned().and_then(|scope| {
                        self.registrations
                            .get_mut(&scope)
                            .filter(|r| r.active_worker.is_some())
                            .map(|r| (scope, r))
                    })
                };
                let Some((scope, registration)) = entry else {
                    let _ = fetch
                        .reply
                        .send(net_traits::service_worker::WorkerFetchReply::Network);
                    return true;
                };
                if let Some(id) = registration.active_worker.as_ref().map(|w| w.id)
                    && registration.wake(&scope, id, &self.own_sender, &self.font_context)
                    && let Some(worker) = &registration.active_worker
                {
                    if worker.state == ServiceWorkerState::Activated {
                        worker.send_functional_event(ServiceWorkerScriptMsg::Fetch(fetch));
                        return true;
                    }
                    if worker.state == ServiceWorkerState::Activating
                        && registration.activating_fetches.len() < 64
                    {
                        registration.activating_fetches.push((document, fetch));
                        return true;
                    }
                }
                let _ = fetch
                    .reply
                    .send(net_traits::service_worker::WorkerFetchReply::Failed);
            },
            ServiceWorkerMsg::ReleaseClient(document) => {
                if let Some((scope, registration)) = self
                    .registrations
                    .iter_mut()
                    .find(|(_, r)| r.clients.contains(&document))
                {
                    registration.clients.remove(&document);
                    let scope = scope.clone();
                    self.try_activate_registration(scope);
                } else {
                    for retired in &mut self.retiring {
                        if retired.registration.clients.remove(&document)
                            && retired.registration.clients.is_empty()
                        {
                            retired.deadline = ServiceWorkerRegistration::lifecycle_deadline();
                        }
                    }
                }
            },
            ServiceWorkerMsg::WorkerRegistrationJob {
                registration,
                worker,
                job,
                client,
            } => {
                self.worker_registration_job(registration, worker, *job, *client);
            },
            ServiceWorkerMsg::ForwardDOMMessage(msg, scope_url) => {
                if let Some(servo_constellation_traits::ServiceWorkerMessageSource::Worker(
                    id,
                    script,
                    scope,
                )) = &msg.source
                    && self
                        .registrations
                        .get(scope)
                        .into_iter()
                        .chain(
                            self.retiring
                                .iter()
                                .filter(|r| &r.scope == scope)
                                .map(|r| &r.registration),
                        )
                        .find_map(|r| r.worker_by_id(*id))
                        .is_none_or(|worker| &worker.script_url != script)
                {
                    return true;
                }
                if let Some(registration) = self
                    .registrations
                    .get_mut(&scope_url)
                    .into_iter()
                    .chain(
                        self.retiring
                            .iter_mut()
                            .filter(|r| r.scope == scope_url)
                            .map(|r| &mut r.registration),
                    )
                    .find(|r| r.worker_by_id(msg.target).is_some())
                    && registration.wake(
                        &scope_url,
                        msg.target,
                        &self.own_sender,
                        &self.font_context,
                    )
                {
                    registration.forward_dom_message(*msg);
                }
            },
            ServiceWorkerMsg::CookieSubscriptions(request) => {
                let reply = request.reply.clone();
                if self
                    .registrations
                    .get(&request.scope)
                    .is_none_or(|registration| registration.id != request.registration)
                    || self
                        .constellation_sender
                        .send(ServiceWorkerManagerMsg::CookieSubscriptions(request))
                        .is_err()
                {
                    let _ = reply.send(Err(()));
                }
            },
            ServiceWorkerMsg::CookieChanged(scope, id, changes) => {
                if changes.is_empty() {
                    return true;
                }
                // Each script-visible cookie has at most 4096 bytes of name and value.
                // Finish a stalled activation before retaining more than 256 changes.
                const MAX_DEFERRED_CHANGES: usize = 256;
                if let Some(registration) = self.registrations.get(&scope)
                    && registration.id == id
                    && registration
                        .active_worker
                        .as_ref()
                        .is_some_and(|w| w.state == ServiceWorkerState::Activating)
                    && registration
                        .activating_cookie_events
                        .iter()
                        .map(Vec::len)
                        .sum::<usize>()
                        .saturating_add(changes.len())
                        > MAX_DEFERRED_CHANGES
                {
                    self.abort_lifecycle_event(&scope, ServiceWorkerLifecycleEvent::Activate);
                }
                if let Some(registration) = self.registrations.get_mut(&scope)
                    && registration.id == id
                    && let Some(active_id) =
                        registration.active_worker.as_ref().map(|worker| worker.id)
                    && registration.wake(&scope, active_id, &self.own_sender, &self.font_context)
                    && let Some(worker) = &registration.active_worker
                {
                    if worker.state == ServiceWorkerState::Activating {
                        registration.activating_cookie_events.push(changes);
                    } else {
                        worker
                            .send_functional_event(ServiceWorkerScriptMsg::CookieChanged(changes));
                    }
                }
            },
            ServiceWorkerMsg::ScriptStarted {
                scope,
                worker_id,
                result,
            } => {
                if let Some(registration) = self.registrations.get_mut(&scope)
                    && registration
                        .loading_worker
                        .as_ref()
                        .is_some_and(|(worker, _)| worker.id == worker_id)
                {
                    let (worker, jobs) = registration.loading_worker.take().unwrap();
                    let previous_cache = registration.update_via_cache;
                    if result.is_ok()
                        && let Some(candidate) = &registration.candidate
                    {
                        if candidate.script.revalidate_main {
                            registration.last_revalidation = Some(Instant::now());
                        }
                        registration.update_via_cache = candidate.script.registration_cache;
                    }
                    match result {
                        Ok(servo_constellation_traits::WorkerScriptUpdate::Evaluated) => {
                            self.install(&scope, jobs, worker)
                        },
                        Ok(servo_constellation_traits::WorkerScriptUpdate::Unchanged) => {
                            registration.candidate.take();
                            registration.candidate_deadline = None;
                            let mode = registration.update_via_cache;
                            if self.persistent && previous_cache != mode {
                                registration.update_via_cache = previous_cache;
                                let record = registration
                                    .waiting_version
                                    .as_ref()
                                    .map_or(&registration.script, |v| &v.script)
                                    .record(&scope, mode);
                                self.store_registration(
                                    &scope,
                                    RegistrationChange::CacheMode(mode),
                                    jobs,
                                    record,
                                );
                            } else {
                                for job in jobs {
                                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                                        job.request_id,
                                        JobResult::ResolvePromise(JobResultValue::Register(
                                            registration.info(&scope, &job.storage_key),
                                        )),
                                    ));
                                }
                            }
                        },
                        Err(error) => {
                            registration.candidate.take();
                            registration.candidate_deadline = None;
                            if registration.get_newest_worker().is_none() {
                                self.remove_registration(&scope);
                            }
                            for job in jobs {
                                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                                    job.request_id,
                                    JobResult::RejectPromise(error.clone()),
                                ));
                            }
                        },
                    }
                }
            },
            ServiceWorkerMsg::LifecycleFinished {
                scope,
                worker_id,
                event,
                success,
            } => {
                self.lifecycle_finished(&scope, worker_id, event, success);
            },
            ServiceWorkerMsg::FinishInstall(worker_id) => {
                // Find the relevant worker in the registration map.
                let mut url = None;
                for (scope_url, registration) in self.registrations.iter() {
                    if let Some(worker) = &registration.waiting_worker
                        && worker.id == worker_id
                    {
                        url = Some(scope_url.clone());
                        break;
                    }
                }
                if let Some(url) = url {
                    // <https://w3c.github.io/ServiceWorker/#install>
                    // Now that the waiting condition of step 21 has been met,
                    // we can continue.
                    // Step 22: Invoke Try Activate with registration.
                    self.try_activate_registration(url);
                }
            },
            ServiceWorkerMsg::HandleAlgorithm(algorithm) => match algorithm {
                ServiceWorkerAlgorithm::StartRegister(job) => {
                    let kind = job.job_type.clone();
                    self.enqueue_job(job, kind);
                },
                ServiceWorkerAlgorithm::Unregister(job) => {
                    self.enqueue_job(job, JobType::Unregister);
                },
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistration {
                    request_id,
                    storage_key,
                    client_url,
                    result_handler,
                } => {
                    self.handle_match_registration(
                        request_id,
                        storage_key,
                        client_url,
                        result_handler,
                    );
                },
            },
            ServiceWorkerMsg::Exit => return false,
            ServiceWorkerMsg::SetNetworkOnlineState(online) => {
                for registration in self.registrations.values_mut() {
                    for candidate in registration
                        .candidate
                        .iter_mut()
                        .chain(&mut registration.waiting_version)
                    {
                        candidate.startup.init.online = online;
                    }
                    if let Some(startup) = &mut registration.startup {
                        startup.init.online = online;
                    }
                    for worker in [
                        &registration.active_worker,
                        &registration.waiting_worker,
                        &registration.installing_worker,
                    ] {
                        let Some(worker) = worker else { continue };
                        worker.send_message(ServiceWorkerScriptMsg::SetNetworkOnlineState(online));
                    }
                }
            },
        }
        true
    }

    /// <https://w3c.github.io/ServiceWorker/#try-activate>
    fn try_activate_registration(&mut self, url: ServoUrl) {
        if let Some(registration) = self.registrations.get_mut(&url) {
            // Step 1: If registration’s waiting worker is null, return.
            if registration.waiting_worker.is_none() || registration.candidate.is_some() {
                return;
            }

            // Step 2: If registration’s active worker is not null and registration’s active worker’s state is "activating", return.
            if let Some(active_worker) = registration.active_worker.as_ref()
                && active_worker.state == ServiceWorkerState::Activating
            {
                return;
            }

            // Step 3: Invoke Activate with registration if either of the following is true:
            // - registration’s active worker is null.
            // - The result of running Service Worker Has No Pending Events with registration’s active worker is true,
            // and no service worker client is using registration
            // or registration’s waiting worker’s skip waiting flag is set.
            if registration.clients.is_empty()
                && registration
                    .active_worker
                    .as_ref()
                    .is_none_or(|worker| worker.pending.load(Ordering::Acquire) == 0)
            {
                registration.activate(&url, &self.own_sender, self.constellation_sender.clone());
            }
        }
    }

    fn store_registration(
        &mut self,
        scope: &ServoUrl,
        change: RegistrationChange,
        jobs: Vec<Job>,
        record: Option<InstalledWorker>,
    ) {
        self.store_registration_with_rollback_attempts(scope, change, jobs, record, 0);
    }

    fn store_registration_with_rollback_attempts(
        &mut self,
        scope: &ServoUrl,
        change: RegistrationChange,
        jobs: Vec<Job>,
        record: Option<InstalledWorker>,
        rollback_attempts: u8,
    ) {
        // Keep at most one unsettled write per scope and bound live candidates while storage stalls.
        const MAX_PENDING_WRITES: usize = 8;
        let write_id = self.next_write_id;
        self.next_write_id = self.next_write_id.wrapping_add(1);
        let write = PendingRegistrationWrite {
            write_id,
            change,
            jobs,
            deadline: Some(Instant::now() + REGISTRATION_WRITE_TIMEOUT),
            deferred_install: None,
            rollback_attempts,
        };
        if self.pending_writes.len() >= MAX_PENDING_WRITES
            || self.pending_writes.contains_key(scope)
            || self.expired_writes.contains_key(scope)
            || (record.is_none() && !matches!(write.change, RegistrationChange::Remove))
        {
            self.finish_registration_write(scope, write, false);
            return;
        }
        let deadline = registration_write_deadline();
        let completed = self.write_completed.clone();
        let reply_scope = scope.clone();
        let Ok(reply) = GenericCallback::new_once(move |result| {
            let _ = completed.send((reply_scope, write_id, result.unwrap_or(false)));
        }) else {
            // No callback was created, so no write result can ever arrive.
            self.finish_registration_write(scope, write, false);
            return;
        };
        self.pending_writes.insert(scope.clone(), write);
        let _ = self
            .constellation_sender
            .send(ServiceWorkerManagerMsg::StoreRegistration(
                scope.clone(),
                record.map(Box::new),
                deadline,
                reply,
            ));
    }

    fn finish_write_result(&mut self, scope: &ServoUrl, write_id: u64, committed: bool) {
        if self
            .pending_writes
            .get(scope)
            .is_some_and(|write| write.write_id == write_id)
        {
            let Some(mut write) = self.pending_writes.remove(scope) else {
                return;
            };
            // A result may arrive after the local deadline but before the periodic
            // expiry sweep. Apply the same fail-closed expiry transition so jobs
            // already rejected at the local deadline are not resolved later and an
            // Install write cannot be committed after its timeout was already
            // reported as failed. If storage still reports a late commit, the
            // Expired + committed arm rolls the durable record back or restores
            // the surviving worker record.
            let expired_installs =
                expire_pending_write(&mut write, &self.registrations, scope, Instant::now());
            self.finish_registration_write(scope, write, committed);
            for id in expired_installs {
                self.finish_storing_install(scope, id, false);
            }
            return;
        }

        if self
            .expired_writes
            .get(scope)
            .is_some_and(|expired| expired.write.write_id == write_id)
        {
            let Some(expired) = self.expired_writes.remove(scope) else {
                return;
            };
            if committed {
                self.apply_expired_committed_write(scope, expired.write);
            }
        }
    }

    fn apply_expired_committed_write(&mut self, scope: &ServoUrl, write: PendingRegistrationWrite) {
        let PendingRegistrationWrite {
            write_id,
            change,
            jobs,
            deadline,
            deferred_install,
            rollback_attempts,
        } = write;
        match change {
            RegistrationChange::Expired { rollback } => {
                self.rollback_expired_install(scope, rollback);
            },
            change => {
                self.finish_registration_write(
                    scope,
                    PendingRegistrationWrite {
                        write_id,
                        change,
                        jobs,
                        deadline,
                        deferred_install,
                        rollback_attempts,
                    },
                    true,
                );
            },
        }
    }

    fn rollback_expired_install(&mut self, scope: &ServoUrl, rollback: ExpiredInstallRollback) {
        match rollback {
            ExpiredInstallRollback::Restore(record) => {
                self.store_registration(scope, RegistrationChange::Restore, Vec::new(), Some(record));
            },
            ExpiredInstallRollback::Remove => {
                self.store_registration(scope, RegistrationChange::Remove, Vec::new(), None);
            },
            ExpiredInstallRollback::Preserve => {},
        }
    }

    fn finish_registration_write(
        &mut self,
        scope: &ServoUrl,
        mut write: PendingRegistrationWrite,
        committed: bool,
    ) {
        let rollback_attempts = write.rollback_attempts;
        let rollback_remove = matches!(&write.change, RegistrationChange::Remove) && write.jobs.is_empty();
        if !committed {
            write.reject_jobs();
        }
        let deferred_install = write.deferred_install.take();
        match write.change {
            RegistrationChange::Install(id) => self.finish_storing_install(scope, id, committed),
            RegistrationChange::Remove if committed => {
                let removed = self.remove_registration(scope);
                for job in write.jobs {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        job.request_id,
                        JobResult::ResolvePromise(JobResultValue::Unregister(removed)),
                    ));
                }
            },
            RegistrationChange::Remove if rollback_remove => {
                if rollback_attempts == 0 {
                    self.store_registration_with_rollback_attempts(
                        scope,
                        RegistrationChange::Remove,
                        Vec::new(),
                        None,
                        1,
                    );
                } else {
                    warn!("Failed to remove service worker registration after a late install commit");
                }
            },
            RegistrationChange::CacheMode(mode) if committed => {
                let mut registration = self.registrations.get_mut(scope);
                if let Some(registration) = registration.as_deref_mut() {
                    registration.update_via_cache = mode;
                }
                for job in write.jobs {
                    let result = registration.as_ref().map_or(
                        JobResult::RejectPromise(JobError::TypeError),
                        |r| {
                            JobResult::ResolvePromise(JobResultValue::Register(
                                r.info(scope, &job.storage_key),
                            ))
                        },
                    );
                    let _ = job
                        .client
                        .send(ServiceWorkerAlgorithmResult::Job(job.request_id, result));
                }
            },
            RegistrationChange::Expired { rollback } if committed => {
                // The install was already settled as failed when its local write
                // deadline expired, but storage committed the record anyway (for
                // example, before its own slightly later deadline). Restore the
                // surviving worker record, or remove the durable record when
                // there was no previous worker, so storage matches the
                // fail-closed in-memory state.
                self.rollback_expired_install(scope, rollback);
            },
            RegistrationChange::Restore if committed => {
                // Durable storage was restored to the surviving in-memory record.
            },
            RegistrationChange::Restore => {
                if rollback_attempts == 0 {
                    match rollback_for_expired_install(&self.registrations, scope) {
                        ExpiredInstallRollback::Restore(record) => {
                            self.store_registration_with_rollback_attempts(
                                scope,
                                RegistrationChange::Restore,
                                Vec::new(),
                                Some(record),
                                1,
                            );
                        },
                        ExpiredInstallRollback::Remove => {
                            self.store_registration_with_rollback_attempts(
                                scope,
                                RegistrationChange::Remove,
                                Vec::new(),
                                None,
                                1,
                            );
                        },
                        ExpiredInstallRollback::Preserve => {
                            warn!("Failed to restore service worker registration after a late install commit");
                        },
                    }
                } else {
                    warn!("Failed to restore service worker registration after a late install commit");
                }
            },
            _ => {},
        }
        if let Some((id, success)) = deferred_install {
            self.complete_install(scope, id, success);
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#unregister>
    fn handle_unregister_job(&mut self, job: Job) {
        if job.scope_url.origin() != job.storage_key {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::SecurityError),
            ));
            return;
        }
        if self.persistent && self.registrations.contains_key(&job.scope_url) {
            let scope = job.scope_url.clone();
            self.store_registration(&scope, RegistrationChange::Remove, vec![job], None);
            return;
        }
        // Step 1: Let registration be the result of running Get Registration given job’s storage key and job’s scope url.
        if !self.remove_registration(&job.scope_url) {
            // Step 2: If registration is null, then:
            // Step 2.1: Invoke Resolve Job Promise with job and false.
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::ResolvePromise(JobResultValue::Unregister(false)),
                ))
                .is_err()
            {
                warn!("Failed to send unregister result to script.");
            }
            // Step 2.2: Invoke Finish Job with job and abort these steps.
            // TODO: Finish Job.
            return;
        };

        // Step 3: Remove registration map[(registration’s storage key, job’s scope url)].
        // Note: done by removing the registration from the map above.

        // Step 4: Invoke Resolve Job Promise with job and true.
        if job
            .client
            .send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::ResolvePromise(JobResultValue::Unregister(true)),
            ))
            .is_err()
        {
            warn!("Failed to send unregister result to script.");
        }

        // Step 5: Invoke Try Clear Registration with registration.
        // TODO: Try Clear Registration.

        // Step 6: Invoke Finish Job with job.
        // TODO: Finish Job.
    }

    /// <https://w3c.github.io/ServiceWorker/#match-service-worker-registration>
    fn handle_match_registration(
        &self,
        request_id: u64,
        storage_key: ImmutableOrigin,
        client_url: ServoUrl,
        result_handler: GenericCallback<ServiceWorkerAlgorithmResult>,
    ) {
        // Step 1: Run the following steps atomically.
        // Note: done using the channel from which this message was received.

        let info = self
            .matching_scope(&client_url)
            .filter(|_| client_url.origin() == storage_key)
            .and_then(|scope| {
                let registration = self.registrations.get(scope)?;
                registration.get_newest_worker()?;
                Some(registration.info(scope, &storage_key))
            });
        if result_handler
            .send(ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistration(request_id, info))
            .is_err()
        {
            warn!("Failed to send match registration result to script.");
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#register-algorithm>
    fn handle_register_job(&mut self, mut job: Job) {
        let Some(scope_things) = job.scope_things.take().map(|scope| *scope) else {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
            return;
        };
        // Step 1: If the result of running potentially trustworthy origin with the origin of job’s script url as the argument is Not Trusted, then:
        if !scope_things
            .script_url
            .origin()
            .is_potentially_trustworthy()
        {
            // Step 1.1: Invoke Reject Job Promise with job and "SecurityError" DOMException.
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::RejectPromise(JobError::SecurityError),
                ))
                .is_err()
            {
                warn!("Failed to send reject job promise result to script.");
            }

            // TODO Step 1.2: Invoke Finish Job with job and abort these steps.
            // TODO: Finish Job.
            return;
        }

        // Step 2: If job’s script url’s origin and job’s referrer’s origin are not same origin, then:
        // Step 3: If job’s scope url’s origin and job’s referrer’s origin are not same origin, then:
        // Note: both steps done in one conditional.
        if job.referrer.origin() != job.storage_key
            || scope_things.script_url.origin() != job.storage_key
            || job.scope_url.origin() != job.storage_key
        {
            // Step 2.1: Invoke Reject Job Promise with job and "SecurityError" DOMException
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::RejectPromise(JobError::SecurityError),
                ))
                .is_err()
            {
                warn!("Failed to send reject job promise result to script.");
            }

            // TODO Step 2.2: Invoke Finish Job with job and abort these steps.
            return;
        }

        if scope_things.init.origin != job.storage_key {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::SecurityError),
            ));
            return;
        }

        if let JobType::Update(id) = job.job_type {
            let current = self
                .registrations
                .get(&job.scope_url)
                .filter(|registration| registration.id == id)
                .and_then(ServiceWorkerRegistration::get_newest_worker);
            if current.is_none_or(|worker| worker.script_url != scope_things.script_url) {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
                return;
            }
            self.handle_update_job(job, scope_things);
            return;
        }

        // Step 4: Let registration be the result of running Get Registration given job’s storage key and job’s scope url.
        let JobType::Register(mode) = job.job_type else {
            return;
        };
        if let Some(registration) = self.registrations.get(&job.scope_url) {
            // Step 5: If registration is not null, then:

            // Step 5.1: Let newestWorker be the result of running the Get Newest Worker algorithm passing registration as the argument.
            // step 5.2: If newestWorker is not null,
            // job’s script url equals newestWorker’s script url,
            // job’s worker type equals newestWorker’s type,
            // and job’s update via cache mode’s value equals registration’s update via cache mode, then:
            if registration
                .get_newest_worker()
                .is_some_and(|worker| worker.script_url == scope_things.script_url)
                && registration.update_via_cache == mode
            {
                // Step 5.2.1: Invoke Resolve Job Promise with job and registration.
                let client = job.client.clone();
                let _ = client.send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::ResolvePromise(JobResultValue::Register(
                        registration.info(&job.scope_url, &job.storage_key),
                    )),
                ));

                // Step 5.2.2: Invoke Finish Job with job and abort these steps.
                // TODO: Finish Job.
                return;
            }
        } else {
            // Step 6: Else
            // Step 6.1: Invoke Set Registration algorithm with job’s storage key, job’s scope url, and job’s update via cache mode.
            let mut new_registration = ServiceWorkerRegistration::new();
            new_registration.update_via_cache = mode;
            self.registrations
                .insert(job.scope_url.clone(), new_registration);
        }
        // Step 7: Invoke Update algorithm passing job as the argument.
        self.handle_update_job(job, scope_things);
    }

    /// <https://www.w3.org/TR/service-workers/#install>
    fn install(&mut self, scope: &ServoUrl, jobs: Vec<Job>, mut new_worker: ServiceWorker) {
        // Step 5: Run the Update Worker State algorithm
        // passing registration’s installing worker and "installing" as the arguments.
        // Note: running now so that the worker passed to the registration below is in the right state.
        // TODO: review how workers are passed around and mutated in this module.
        update_worker_state(
            &mut new_worker,
            ServiceWorkerState::Installing,
            self.constellation_sender.clone(),
        );

        let Some(registration) = self.registrations.get_mut(scope) else {
            error!("Registration should exist when installing a worker.");
            return;
        };

        // Step 4: Run the Update Registration State algorithm passing registration, "installing" and worker as the arguments.
        registration.update_registration_state(
            RegistrationUpdateTarget::Installing,
            Some(new_worker.clone()),
        );
        registration.candidate_deadline = Some(ServiceWorkerRegistration::lifecycle_deadline());

        // Step 7: Invoke Resolve Job Promise with job and registration
        for job in jobs {
            if job
                .client
                .send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::ResolvePromise(JobResultValue::Register(
                        registration.info(scope, &job.storage_key),
                    )),
                ))
                .is_err()
            {
                warn!("Failed to send resolve job promise result to script.");
            }
        }

        new_worker.dispatch_lifecycle(
            scope,
            ServiceWorkerLifecycleEvent::Install,
            &self.own_sender,
        );
    }

    fn abort_lifecycle_event(&mut self, scope: &ServoUrl, event: ServiceWorkerLifecycleEvent) {
        let Some(registration) = self.registrations.get_mut(scope) else {
            return;
        };
        if event == ServiceWorkerLifecycleEvent::Activate {
            let activating = registration
                .active_worker
                .as_ref()
                .filter(|worker| worker.state == ServiceWorkerState::Activating)
                .map(|worker| worker.id);
            if let Some(id) = activating {
                registration.thread.take();
                self.lifecycle_finished(scope, id, event, false);
            } else {
                registration.activation_deadline = None;
            }
            return;
        }
        if let Some((_, jobs)) = registration.loading_worker.take() {
            registration.candidate.take();
            registration.candidate_deadline = None;
            for job in jobs {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.request_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
            }
            if registration.get_newest_worker().is_none() {
                self.remove_registration(scope);
            }
            return;
        }
        if let Some(worker) = &registration.installing_worker {
            let id = worker.id;
            self.lifecycle_finished(scope, id, ServiceWorkerLifecycleEvent::Install, false);
        } else {
            // Never leave an expired deadline armed when there is no worker
            // lifecycle left to consume it.
            registration.candidate_deadline = None;
        }
    }

    fn lifecycle_finished(
        &mut self,
        scope: &ServoUrl,
        id: ServiceWorkerId,
        event: ServiceWorkerLifecycleEvent,
        success: bool,
    ) {
        let Some(registration) = self
            .registrations
            .get_mut(scope)
            .into_iter()
            .chain(
                self.retiring
                    .iter_mut()
                    .filter(|r| &r.scope == scope)
                    .map(|r| &mut r.registration),
            )
            .find(|r| r.worker_by_id(id).is_some())
        else {
            return;
        };
        match event {
            ServiceWorkerLifecycleEvent::Install => {
                if registration
                    .installing_worker
                    .as_ref()
                    .is_none_or(|w| w.id != id)
                {
                    return;
                }
                registration.candidate_deadline = None;
                let mut timed_out = false;
                if let Some(write) = self.pending_writes.get_mut(scope) {
                    if write.deadline.is_some() {
                        // Finish the install once the pending write settles.
                        if write.deferred_install.is_none() {
                            write.deferred_install = Some((id, success));
                        }
                        return;
                    }
                    timed_out = true;
                }
                if timed_out {
                    // The pending write already timed out and may never produce
                    // another result; settle the install now.
                    self.finish_storing_install(scope, id, false);
                } else {
                    self.complete_install(scope, id, success);
                }
            },
            ServiceWorkerLifecycleEvent::Activate => {
                if let Some(worker) = registration
                    .active_worker
                    .as_mut()
                    .filter(|w| w.id == id && w.state == ServiceWorkerState::Activating)
                {
                    // Activation waits for all extensions and proceeds even when a promise rejects.
                    registration.activation_deadline = None;
                    update_worker_state(
                        worker,
                        ServiceWorkerState::Activated,
                        self.constellation_sender.clone(),
                    );
                    if !registration.activating_cookie_events.is_empty()
                        || !registration.activating_fetches.is_empty()
                    {
                        registration.wake(scope, id, &self.own_sender, &self.font_context);
                    }
                }
            },
        }
    }

    fn complete_install(&mut self, scope: &ServoUrl, id: ServiceWorkerId, success: bool) {
        let Some(registration) = self.registrations.get(scope) else {
            return;
        };
        if registration
            .installing_worker
            .as_ref()
            .is_none_or(|worker| worker.id != id)
        {
            return;
        }
        if success && self.persistent {
            let record = registration.candidate.as_ref().and_then(|candidate| {
                candidate
                    .script
                    .record(scope, registration.update_via_cache)
            });
            self.store_registration(scope, RegistrationChange::Install(id), Vec::new(), record);
        } else {
            self.finish_storing_install(scope, id, success);
        }
    }

    fn finish_storing_install(&mut self, scope: &ServoUrl, id: ServiceWorkerId, stored: bool) {
        let Some(registration) = self.registrations.get_mut(scope) else {
            return;
        };
        if registration
            .installing_worker
            .as_ref()
            .is_none_or(|worker| worker.id != id)
        {
            return;
        }
        let mut worker = registration.installing_worker.take().unwrap();
        if !stored {
            registration.candidate.take();
            update_worker_state(
                &mut worker,
                ServiceWorkerState::Redundant,
                self.constellation_sender.clone(),
            );
            if registration.get_newest_worker().is_none() {
                self.remove_registration(scope);
            }
            return;
        }
        update_worker_state(
            &mut worker,
            ServiceWorkerState::Installed,
            self.constellation_sender.clone(),
        );
        if let Some(mut old) = registration.waiting_worker.take() {
            update_worker_state(
                &mut old,
                ServiceWorkerState::Redundant,
                self.constellation_sender.clone(),
            );
        }
        let _ = self
            .constellation_sender
            .send(ServiceWorkerManagerMsg::RegistrationPresent(
                scope.clone(),
                registration.id,
            ));
        registration.waiting_version = registration.candidate.take();
        registration.update_registration_state(RegistrationUpdateTarget::Waiting, Some(worker));
    }

    /// <https://w3c.github.io/ServiceWorker/#update>
    fn handle_update_job(&mut self, job: Job, scope_things: ScopeThings) {
        let registration = self
            .registrations
            .get_mut(&job.scope_url)
            .expect("Registration was inserted before starting its worker");
        let stale = registration
            .last_revalidation
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(86400));
        let script = Arc::new(WorkerScriptResources {
            registration_cache: match job.job_type {
                JobType::Register(mode) => mode,
                _ => registration.update_via_cache,
            },
            revalidate_main: stale || registration.update_via_cache != WorkerUpdateCache::All,
            revalidate_imports: stale || registration.update_via_cache == WorkerUpdateCache::None,
            ..Default::default()
        });
        if registration
            .get_newest_worker()
            .is_some_and(|worker| worker.script_url == scope_things.script_url)
        {
            let previous = registration
                .waiting_version
                .as_ref()
                .map_or(&registration.script, |v| &v.script);
            *script.previous.lock() = Some(previous.clone());
        }
        let Some((worker, thread)) = update_serviceworker(
            registration.id,
            self.own_sender.clone(),
            job.scope_url.clone(),
            scope_things.clone(),
            self.font_context.clone(),
            ServiceWorkerId::new(),
            script.clone(),
        ) else {
            if registration.get_newest_worker().is_none() {
                self.remove_registration(&job.scope_url);
            }
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.request_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
            return;
        };

        registration.candidate = Some(CandidateVersion {
            startup: scope_things,
            script,
            thread,
        });
        let startup_seconds = servo_config::pref!(network_connection_timeout).saturating_add(
            servo_config::pref!(dom_serviceworker_lifecycle_timeout_seconds),
        );
        registration.candidate_deadline =
            Some(Instant::now() + Duration::from_secs(startup_seconds.clamp(1, 86400)));
        registration.loading_worker = Some((worker, vec![job]));
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-worker-state>
fn update_worker_state(
    worker: &mut ServiceWorker,
    state: ServiceWorkerState,
    constellation_sender: GenericCallback<ServiceWorkerManagerMsg>,
) {
    // Step 1: Assert: state is not "parsed".
    debug_assert!(!matches!(state, ServiceWorkerState::Parsed));

    // Step 2: Set worker’s state to state.
    worker.state = state.clone();

    // Step 3: Let settingsObjects be all environment settings objects whose origin is worker’s script url’s origin.
    // Step 4: For each settingsObject of settingsObjects, queue a task on settingsObject’s responsible event loop.
    // The constellation binds the notification channel to the registration partition.
    if constellation_sender
        .send(ServiceWorkerManagerMsg::UpdateWorkerState {
            worker_id: worker.id,
            state,
        })
        .is_err()
    {
        error!("Failed to send UpdateWorkerState message to constellation.");
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-algorithm>
fn update_serviceworker(
    registration_id: ServiceWorkerRegistrationId,
    own_sender: GenericSender<ServiceWorkerMsg>,
    scope_url: ServoUrl,
    scope_things: ScopeThings,
    font_context: Arc<FontContext>,
    worker_id: ServiceWorkerId,
    installed: InstalledScript,
) -> Option<(ServiceWorker, ServiceWorkerThread)> {
    let (sender, receiver) = unbounded();
    #[cfg(feature = "devtools")]
    let mut scope_things = scope_things;
    #[cfg(feature = "devtools")]
    let devtools_receiver = {
        use devtools_traits::{DevtoolsPageInfo, ScriptToDevtoolsControlMsg};

        let (devtools_sender, devtools_receiver) = servo_base::generic_channel::channel()?;

        scope_things.init.from_devtools_sender = Some(devtools_sender);

        if let Some(ref chan) = scope_things.devtools_chan
            && let Some(ref sender) = scope_things.init.from_devtools_sender
        {
            let page_info = DevtoolsPageInfo {
                title: format!("Service Worker for {}", scope_things.script_url),
                url: scope_things.script_url.clone(),
                is_top_level_global: false,
                is_service_worker: true,
            };
            let _ = chan.send(ScriptToDevtoolsControlMsg::NewGlobal(
                (
                    scope_things.browsing_context_id,
                    scope_things.init.pipeline_id,
                    Some(scope_things.worker_id),
                    scope_things.webview_id,
                ),
                sender.clone(),
                page_info,
            ));
        }

        Some(devtools_receiver)
    };

    #[cfg(not(feature = "devtools"))]
    let devtools_receiver = None;

    let worker = ServiceWorker::new(scope_things.script_url.clone(), sender.clone(), worker_id);

    let (control_sender, control_receiver) = unbounded();
    let (context_sender, context_receiver) = unbounded();
    let closing = Arc::new(AtomicBool::new(false));

    let join_handle = ServiceWorkerGlobalScope::run_serviceworker_scope(
        registration_id,
        scope_things.clone(),
        sender.clone(),
        receiver,
        devtools_receiver,
        own_sender,
        scope_url,
        control_receiver,
        context_sender,
        closing.clone(),
        font_context,
        worker_id,
        installed,
        worker.pending.clone(),
    )
    .ok()?;

    let context = match context_receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(context) => context,
        Err(_) => {
            closing.store(true, Ordering::SeqCst);
            let _ = control_sender.send(ServiceWorkerControlMsg::Exit);
            return None;
        },
    };

    Some((
        worker,
        ServiceWorkerThread {
            join_handle: Some(join_handle),
            control_sender,
            context,
            closing,
        },
    ))
}

impl ServiceWorkerManagerFactory for ServiceWorkerManager {
    fn create(sw_senders: SWManagerSenders) {
        let SWManagerSenders {
            namespace,
            namespace_request_sender,
            persistent,
            constellation_sender,
            resource_threads,
            own_sender,
            receiver,
            system_font_service_sender,
            paint_api,
        } = sw_senders;

        let from_constellation = receiver.route_preserving_errors();

        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&system_font_service_sender),
            paint_api,
            resource_threads,
        ));

        let swmanager_thread = move || {
            PipelineNamespace::set_installer_sender(namespace_request_sender);
            PipelineNamespace::install(namespace);
            ServiceWorkerManager::new(
                own_sender,
                constellation_sender,
                persistent,
                from_constellation,
                font_context,
            )
            .handle_message()
        };
        if thread::Builder::new()
            .name("SvcWorkerManager".to_owned())
            .spawn(swmanager_thread)
            .is_err()
        {
            warn!("ServiceWorkerManager thread spawning failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{PipelineId, PipelineNamespaceId};
    use servo_constellation_traits::{
        ServiceWorkerClientFrame, ServiceWorkerMessageClient, ServiceWorkerMessageSource,
        StructuredSerializedData,
    };

    use super::*;

    #[test]
    fn late_registration_commit_updates_only_its_scope_after_the_client_times_out() {
        use servo_base::generic_channel;

        let a = ServoUrl::parse("https://example.org/a/").unwrap();
        let b = a.join("/b/").unwrap();
        let (commands, incoming) = generic_channel::channel().unwrap();
        let (browser, requests) = GenericCallback::new_blocking().unwrap();
        let (client, results) = GenericCallback::new_blocking().unwrap();
        let (font_service, _fonts) = generic_channel::channel().unwrap();
        let (network, _network) = generic_channel::channel().unwrap();
        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&fonts_traits::SystemFontServiceProxySender(font_service)),
            paint_api::CrossProcessPaintApi::dummy(),
            net_traits::ResourceThreads::new(network),
        ));
        let own = commands.clone();
        let scopes = [a.clone(), b.clone()];
        let manager = thread::spawn(move || {
            PipelineNamespace::install(PipelineNamespaceId(43));
            let mut manager = ServiceWorkerManager::new(
                own,
                browser,
                true,
                incoming.route_preserving_errors(),
                font_context,
            );
            for scope in scopes {
                manager
                    .registrations
                    .insert(scope, ServiceWorkerRegistration::new());
            }
            manager.handle_message();
        });
        let remove = |id, scope: &ServoUrl| {
            let job = Job::create_job(
                id,
                JobType::Unregister,
                scope.clone(),
                client.clone(),
                scope.clone(),
                None,
                scope.origin(),
            );
            commands
                .send(ServiceWorkerMsg::HandleAlgorithm(
                    ServiceWorkerAlgorithm::Unregister(job),
                ))
                .unwrap();
        };
        let short = Duration::from_secs(2);
        remove(1, &a);
        let Ok(ServiceWorkerManagerMsg::StoreRegistration(scope, None, _, late)) =
            requests.try_recv_timeout(short)
        else {
            panic!("expected first deletion")
        };
        assert_eq!(scope, a);
        remove(2, &b);
        let Ok(ServiceWorkerManagerMsg::StoreRegistration(scope, None, _, failed)) =
            requests.try_recv_timeout(short)
        else {
            panic!("expected independent deletion")
        };
        assert_eq!(scope, b);
        failed.send(false).unwrap();
        assert!(matches!(
            results.try_recv_timeout(short),
            Ok(ServiceWorkerAlgorithmResult::Job(
                2,
                JobResult::RejectPromise(JobError::TypeError)
            ))
        ));
        assert!(matches!(
            results.try_recv_timeout(REGISTRATION_WRITE_TIMEOUT + short),
            Ok(ServiceWorkerAlgorithmResult::Job(
                1,
                JobResult::RejectPromise(JobError::TypeError)
            ))
        ));
        late.send(true).unwrap();
        let Ok(ServiceWorkerManagerMsg::ForgetCookieSubscriptions(removed, _)) =
            requests.try_recv_timeout(short)
        else {
            panic!("late deletion was not applied")
        };
        assert_eq!(removed, a);
        remove(3, &a);
        assert!(matches!(
            results.try_recv_timeout(short),
            Ok(ServiceWorkerAlgorithmResult::Job(
                3,
                JobResult::ResolvePromise(JobResultValue::Unregister(false))
            ))
        ));
        remove(4, &b);
        let Ok(ServiceWorkerManagerMsg::StoreRegistration(scope, None, _, retry)) =
            requests.try_recv_timeout(short)
        else {
            panic!("lost neighboring registration")
        };
        assert_eq!(scope, b);
        retry.send(true).unwrap();
        assert!(matches!(
            results.try_recv_timeout(short),
            Ok(ServiceWorkerAlgorithmResult::Job(
                4,
                JobResult::ResolvePromise(JobResultValue::Unregister(true))
            ))
        ));
        commands.send(ServiceWorkerMsg::Exit).unwrap();
        manager.join().unwrap();
        assert!(results.try_recv().is_err());
    }

    #[test]
    fn install_finished_during_pending_write_does_not_spin() {
        use std::sync::mpsc;

        use servo_base::generic_channel;

        let scope = ServoUrl::parse("https://example.org/a/").unwrap();
        let other_scope = scope.join("/b/").unwrap();
        let (commands, incoming) = generic_channel::channel().unwrap();
        let (browser, requests) = GenericCallback::new_blocking().unwrap();
        let (client, results) = GenericCallback::new_blocking().unwrap();
        let (font_service, _fonts) = generic_channel::channel().unwrap();
        let (network, _network) = generic_channel::channel().unwrap();
        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&fonts_traits::SystemFontServiceProxySender(font_service)),
            paint_api::CrossProcessPaintApi::dummy(),
            net_traits::ResourceThreads::new(network),
        ));
        let own = commands.clone();
        let manager_scope = scope.clone();
        let manager_other_scope = other_scope.clone();
        let (setup, setup_rx) = mpsc::channel();
        let (start, start_rx) = mpsc::channel();
        let manager = thread::spawn(move || {
            PipelineNamespace::install(PipelineNamespaceId(45));
            let mut manager = ServiceWorkerManager::new(
                own,
                browser,
                true,
                incoming.route_preserving_errors(),
                font_context,
            );
            let worker_id = ServiceWorkerId::new();
            let (worker_sender, _worker_receiver) = unbounded();
            let worker = ServiceWorker::new(manager_scope.clone(), worker_sender, worker_id);
            let mut registration = ServiceWorkerRegistration::new();
            registration.installing_worker = Some(worker);
            let other = ServiceWorkerRegistration::new();
            setup.send(worker_id).unwrap();
            start_rx.recv().unwrap();
            registration.candidate_deadline = Some(Instant::now() + Duration::from_millis(500));
            manager.registrations.insert(manager_scope, registration);
            manager.registrations.insert(manager_other_scope, other);
            manager.handle_message();
        });
        let short = Duration::from_secs(2);
        let unregister = |id, scope: &ServoUrl| {
            let job = Job::create_job(
                id,
                JobType::Unregister,
                scope.clone(),
                client.clone(),
                scope.clone(),
                None,
                scope.origin(),
            );
            commands
                .send(ServiceWorkerMsg::HandleAlgorithm(
                    ServiceWorkerAlgorithm::Unregister(job),
                ))
                .unwrap();
        };

        let worker_id = setup_rx.recv_timeout(short).unwrap();
        // Queue both messages before the manager arms the candidate deadline
        // and enters its event loop, so the deadline cannot race two round
        // trips through the test thread.
        unregister(1, &scope);
        commands
            .send(ServiceWorkerMsg::LifecycleFinished {
                scope: scope.clone(),
                worker_id,
                event: ServiceWorkerLifecycleEvent::Install,
                success: false,
            })
            .unwrap();
        start.send(()).unwrap();
        let Ok(ServiceWorkerManagerMsg::StoreRegistration(pending, None, _, reply)) =
            requests.try_recv_timeout(short)
        else {
            panic!("expected pending write for the installing scope");
        };
        assert_eq!(pending, scope);
        // Let the candidate deadline pass. Before the fix it stayed armed
        // after the LifecycleFinished message returned early for the pending
        // write, so it kept winning the biased select and starved the
        // manager's own message port.
        thread::sleep(Duration::from_millis(600));
        unregister(2, &other_scope);
        let Ok(ServiceWorkerManagerMsg::StoreRegistration(second, None, _, second_reply)) =
            requests.try_recv_timeout(short)
        else {
            panic!("manager is spinning on an expired candidate deadline");
        };
        assert_eq!(second, other_scope);

        // Settle both writes as failed. The deferred install must complete once.
        reply.send(false).unwrap();
        second_reply.send(false).unwrap();
        let mut redundant = 0usize;
        let mut other_worker_states = 0usize;
        let mut rejected = [0usize; 2];
        let deadline = Instant::now() + short;
        while Instant::now() < deadline &&
            (redundant == 0 || rejected[0] == 0 || rejected[1] == 0)
        {
            while let Ok(message) = requests.try_recv() {
                if let ServiceWorkerManagerMsg::UpdateWorkerState { worker_id: id, state } = message
                    && id == worker_id
                {
                    if state == ServiceWorkerState::Redundant {
                        redundant += 1;
                    } else {
                        other_worker_states += 1;
                    }
                }
            }
            while let Ok(result) = results.try_recv() {
                if let ServiceWorkerAlgorithmResult::Job(
                    id,
                    JobResult::RejectPromise(JobError::TypeError),
                ) = result
                {
                    if id == 1 {
                        rejected[0] += 1;
                    } else if id == 2 {
                        rejected[1] += 1;
                    }
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            redundant, 1,
            "deferred install must settle as redundant exactly once"
        );
        assert_eq!(other_worker_states, 0);
        assert_eq!(rejected, [1, 1]);

        commands.send(ServiceWorkerMsg::Exit).unwrap();
        let deadline = Instant::now() + short;
        while !manager.is_finished() {
            // The constellation callback channel is bounded; keep draining it
            // so shutdown cleanup cannot block while sending notifications.
            while let Ok(message) = requests.try_recv() {
                if let ServiceWorkerManagerMsg::UpdateWorkerState { worker_id: id, state } = message
                    && id == worker_id
                    && state == ServiceWorkerState::Redundant
                {
                    redundant += 1;
                }
            }
            while results.try_recv().is_ok() {}
            assert!(Instant::now() < deadline, "manager did not exit promptly");
            thread::sleep(Duration::from_millis(10));
        }
        manager.join().unwrap();
        assert_eq!(redundant, 1, "duplicate Redundant notification after settle");
    }

    #[test]
    fn expired_install_write_is_removed_when_storage_commits_late() {
        use std::sync::mpsc;

        use servo_base::generic_channel;

        let scope = ServoUrl::parse("https://example.org/late-install/").unwrap();
        let (commands, incoming) = generic_channel::channel().unwrap();
        let (browser, requests) = GenericCallback::new_blocking().unwrap();
        let (font_service, _fonts) = generic_channel::channel().unwrap();
        let (network, _network) = generic_channel::channel().unwrap();
        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&fonts_traits::SystemFontServiceProxySender(font_service)),
            paint_api::CrossProcessPaintApi::dummy(),
            net_traits::ResourceThreads::new(network),
        ));
        let own = commands.clone();
        let manager_scope = scope.clone();
        let (setup, setup_rx) = mpsc::channel();
        let manager = thread::spawn(move || {
            PipelineNamespace::install(PipelineNamespaceId(46));
            let mut manager = ServiceWorkerManager::new(
                own,
                browser,
                true,
                incoming.route_preserving_errors(),
                font_context,
            );
            let worker_id = ServiceWorkerId::new();
            let (worker_sender, _worker_receiver) = unbounded();
            let worker = ServiceWorker::new(manager_scope.clone(), worker_sender, worker_id);
            let mut registration = ServiceWorkerRegistration::new();
            registration.installing_worker = Some(worker);
            manager.registrations.insert(manager_scope.clone(), registration);
            manager.pending_writes.insert(
                manager_scope,
                PendingRegistrationWrite {
                    write_id: 1,
                    change: RegistrationChange::Install(worker_id),
                    jobs: Vec::new(),
                    deadline: Some(Instant::now() + Duration::from_millis(100)),
                    deferred_install: None,
                    rollback_attempts: 0,
                },
            );
            setup
                .send((worker_id, manager.write_completed.clone()))
                .unwrap();
            manager.handle_message();
        });
        let short = Duration::from_secs(2);
        let (worker_id, write_completed) = setup_rx.recv_timeout(short).unwrap();

        // Wait for the write deadline sweep to settle the install as failed.
        let mut saw_redundant = false;
        let deadline = Instant::now() + short;
        while Instant::now() < deadline && !saw_redundant {
            if let Ok(ServiceWorkerManagerMsg::UpdateWorkerState { worker_id: id, state }) =
                requests.try_recv_timeout(Duration::from_millis(50))
                && id == worker_id
                && state == ServiceWorkerState::Redundant
            {
                saw_redundant = true;
            }
        }
        assert!(saw_redundant, "expired install must be settled as redundant");

        // A result with a mismatched write id must not revoke the expired write.
        write_completed.send((scope.clone(), 999, true)).unwrap();
        let mismatch_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < mismatch_deadline {
            match requests.try_recv_timeout(Duration::from_millis(20)) {
                Ok(ServiceWorkerManagerMsg::StoreRegistration(..)) => {
                    panic!("mismatched write id must be ignored");
                },
                Ok(_) => {},
                Err(_) => {},
            }
        }

        // Storage reports a late commit for the expired write. The manager must
        // roll the durable record back so it matches the in-memory failure. If
        // the first rollback write fails, one idempotent retry must be issued.
        write_completed.send((scope.clone(), 1, true)).unwrap();
        let mut removal_attempts = 0usize;
        let deadline = Instant::now() + short;
        while Instant::now() < deadline && removal_attempts < 2 {
            match requests.try_recv_timeout(Duration::from_millis(50)) {
                Ok(ServiceWorkerManagerMsg::StoreRegistration(removed, None, _, reply)) => {
                    assert_eq!(removed, scope);
                    removal_attempts += 1;
                    reply.send(removal_attempts == 2).unwrap();
                },
                Ok(_) => {},
                Err(_) => {},
            }
        }
        assert_eq!(
            removal_attempts, 2,
            "late commit of an expired install must be rolled back and retried once on failure"
        );

        commands.send(ServiceWorkerMsg::Exit).unwrap();
        let deadline = Instant::now() + short;
        while !manager.is_finished() {
            while requests.try_recv().is_ok() {}
            assert!(Instant::now() < deadline, "manager did not exit promptly");
            thread::sleep(Duration::from_millis(10));
        }
        manager.join().unwrap();
    }

    #[test]
    fn expired_install_update_restores_surviving_worker_record() {
        use std::sync::mpsc;

        use servo_base::generic_channel;

        let scope = ServoUrl::parse("https://example.org/update-install/").unwrap();
        let (commands, incoming) = generic_channel::channel().unwrap();
        let (browser, requests) = GenericCallback::new_blocking().unwrap();
        let (font_service, _fonts) = generic_channel::channel().unwrap();
        let (network, _network) = generic_channel::channel().unwrap();
        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&fonts_traits::SystemFontServiceProxySender(font_service)),
            paint_api::CrossProcessPaintApi::dummy(),
            net_traits::ResourceThreads::new(network),
        ));
        let own = commands.clone();
        let manager_scope = scope.clone();
        let (setup, setup_rx) = mpsc::channel();
        let manager = thread::spawn(move || {
            PipelineNamespace::install(PipelineNamespaceId(47));
            let mut manager = ServiceWorkerManager::new(
                own,
                browser,
                true,
                incoming.route_preserving_errors(),
                font_context,
            );
            let old_resources = Arc::new(WorkerScriptResources::default());
            let old_url = ServoUrl::parse("https://example.org/update-install/old.js").unwrap();
            assert!(
                old_resources
                    .main
                    .set((
                        net_traits::Metadata::default(old_url.clone()),
                        Arc::new(ClassicWorkerScript {
                            final_url: old_url,
                            bytes: b"old worker".to_vec(),
                            muted_errors: true,
                        }),
                    ))
                    .is_ok()
            );
            let (old_sender, _old_receiver) = unbounded();
            let old_worker = ServiceWorker::new(
                manager_scope.clone(),
                old_sender,
                ServiceWorkerId::new(),
            );
            let worker_id = ServiceWorkerId::new();
            let (worker_sender, _worker_receiver) = unbounded();
            let worker = ServiceWorker::new(manager_scope.clone(), worker_sender, worker_id);
            let mut registration = ServiceWorkerRegistration::new();
            registration.active_worker = Some(old_worker);
            registration.script = old_resources;
            registration.installing_worker = Some(worker);
            manager.registrations.insert(manager_scope.clone(), registration);
            manager.pending_writes.insert(
                manager_scope,
                PendingRegistrationWrite {
                    write_id: 1,
                    change: RegistrationChange::Install(worker_id),
                    jobs: Vec::new(),
                    deadline: Some(Instant::now() + Duration::from_millis(100)),
                    deferred_install: None,
                    rollback_attempts: 0,
                },
            );
            setup
                .send((worker_id, manager.write_completed.clone()))
                .unwrap();
            manager.handle_message();
        });
        let short = Duration::from_secs(2);
        let (worker_id, write_completed) = setup_rx.recv_timeout(short).unwrap();

        let mut saw_redundant = false;
        let deadline = Instant::now() + short;
        while Instant::now() < deadline && !saw_redundant {
            if let Ok(ServiceWorkerManagerMsg::UpdateWorkerState { worker_id: id, state }) =
                requests.try_recv_timeout(Duration::from_millis(50))
                && id == worker_id
                && state == ServiceWorkerState::Redundant
            {
                saw_redundant = true;
            }
        }
        assert!(saw_redundant, "expired install must be settled as redundant");

        // Storage committed the new install late. The pre-existing active
        // worker record must be restored instead of deleting the registration.
        // A failed restore write is retried once with the same record.
        write_completed.send((scope.clone(), 1, true)).unwrap();
        let mut restore_attempts = 0usize;
        let deadline = Instant::now() + short;
        while Instant::now() < deadline && restore_attempts < 2 {
            match requests.try_recv_timeout(Duration::from_millis(50)) {
                Ok(ServiceWorkerManagerMsg::StoreRegistration(
                    restored_scope,
                    Some(record),
                    _,
                    reply,
                )) => {
                    assert_eq!(restored_scope, scope);
                    assert_eq!(record.bytes, b"old worker");
                    restore_attempts += 1;
                    reply.send(restore_attempts == 2).unwrap();
                },
                Ok(_) => {},
                Err(_) => {},
            }
        }
        assert_eq!(
            restore_attempts, 2,
            "late commit must restore the surviving record and retry once on failure"
        );

        commands.send(ServiceWorkerMsg::Exit).unwrap();
        let deadline = Instant::now() + short;
        while !manager.is_finished() {
            while requests.try_recv().is_ok() {}
            assert!(Instant::now() < deadline, "manager did not exit promptly");
            thread::sleep(Duration::from_millis(10));
        }
        manager.join().unwrap();
    }

    #[test]
    fn installed_worker_reuses_validated_imports_without_fetching_new_scripts() {
        let scripts = WorkerScriptResources::default();
        let main = ServoUrl::parse("https://worker.test/service.js").unwrap();
        let url = main.join("import.js").unwrap();
        let resource = Arc::new(ClassicWorkerScript {
            final_url: main.join("v1.js").unwrap(),
            bytes: b"version = 1".to_vec(),
            muted_errors: true,
        });
        assert!(
            scripts
                .import(url.clone(), || Err(Error::Network(None)))
                .is_err()
        );
        let first = scripts
            .import(url.clone(), || Ok(resource.clone()))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &resource));
        assert!(
            scripts
                .main
                .set((net_traits::Metadata::default(main.clone()), resource))
                .is_ok()
        );
        scripts.installed.store(true, Ordering::Release);
        let reused = scripts.import(url, || panic!("already installed")).unwrap();
        assert!(Arc::ptr_eq(&first, &reused));
        assert!(matches!(
            scripts.import(main.join("other.js").unwrap(), || panic!(
                "outside the script map"
            )),
            Err(Error::Network(_))
        ));
    }

    #[test]
    fn messages_follow_worker_identity_and_the_posting_clients_reply_channel() {
        // Install the namespace on a dedicated thread so the test also works
        // with `--test-threads=1`, where libtest reuses one thread for all tests.
        thread::spawn(|| {
            PipelineNamespace::install(PipelineNamespaceId(42));
            let mut registration = ServiceWorkerRegistration::new();
            let url = ServoUrl::parse("https://example.org/worker.js").unwrap();
            let worker = || {
                let (sender, receiver) = unbounded();
                (
                    ServiceWorker::new(url.clone(), sender, ServiceWorkerId::new()),
                    receiver,
                )
            };
            let (active, active_messages) = worker();
            let (waiting, waiting_messages) = worker();
            let waiting_id = waiting.id;
            registration.active_worker = Some(active);
            registration.waiting_worker = Some(waiting);
            let pipeline_id = PipelineId::new();
            let send = |target| {
                let (reply, replies) =
                    GenericCallback::<StructuredSerializedData>::new_blocking().unwrap();
                registration.forward_dom_message(DOMMessage {
                    target,
                    pipeline_id,
                    origin: url.origin(),
                    data: Default::default(),
                    source: Some(ServiceWorkerMessageSource::Window(
                        ServiceWorkerMessageClient {
                            id: uuid::Uuid::new_v4(),
                            url: url.clone(),
                            frame: ServiceWorkerClientFrame::Nested,
                            reply,
                        },
                    )),
                });
                replies
            };
            let first = send(waiting_id);
            let second = send(waiting_id);
            let _stale = send(ServiceWorkerId::new());
            for value in [1, 2] {
                let Ok(ServiceWorkerScriptMsg::ClientMessage(message)) = waiting_messages.try_recv()
                else {
                    panic!("waiting worker must receive each addressed message");
                };
                let Some(ServiceWorkerMessageSource::Window(client)) = message.source else {
                    panic!("missing message source");
                };
                client
                    .reply
                    .send(StructuredSerializedData {
                        serialized: vec![value].into(),
                        ..Default::default()
                    })
                    .unwrap();
            }
            let timeout = std::time::Duration::from_secs(5);
            let (Ok(first_reply), Ok(second_reply)) = (
                first.try_recv_timeout(timeout),
                second.try_recv_timeout(timeout),
            ) else {
                panic!("both senders must receive their replies");
            };
            assert_eq!(&*first_reply.serialized, &[1u8][..]);
            assert_eq!(&*second_reply.serialized, &[2u8][..]);
            assert!(waiting_messages.is_empty());
            assert!(active_messages.is_empty());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn expired_cleanup_rolls_back_and_rejects_jobs_until_reconciled() {
        use std::sync::mpsc;

        use servo_base::generic_channel;

        let scope = ServoUrl::parse("https://example.org/cleanup-install/").unwrap();
        let (commands, incoming) = generic_channel::channel().unwrap();
        let (browser, requests) = GenericCallback::new_blocking().unwrap();
        let (client, results) = GenericCallback::new_blocking().unwrap();
        let (font_service, _fonts) = generic_channel::channel().unwrap();
        let (network, _network) = generic_channel::channel().unwrap();
        let font_context = Arc::new(FontContext::new(
            SystemFontServiceProxy::new(&fonts_traits::SystemFontServiceProxySender(font_service)),
            paint_api::CrossProcessPaintApi::dummy(),
            net_traits::ResourceThreads::new(network),
        ));
        let own = commands.clone();
        let manager_scope = scope.clone();
        let (setup, setup_rx) = mpsc::channel();
        let manager = thread::spawn(move || {
            PipelineNamespace::install(PipelineNamespaceId(48));
            let mut manager = ServiceWorkerManager::new(
                own,
                browser,
                true,
                incoming.route_preserving_errors(),
                font_context,
            );
            let old_resources = Arc::new(WorkerScriptResources::default());
            let old_url = ServoUrl::parse("https://example.org/cleanup-install/old.js").unwrap();
            assert!(
                old_resources
                    .main
                    .set((
                        net_traits::Metadata::default(old_url.clone()),
                        Arc::new(ClassicWorkerScript {
                            final_url: old_url,
                            bytes: b"old worker".to_vec(),
                            muted_errors: true,
                        }),
                    ))
                    .is_ok()
            );
            let (old_sender, _old_receiver) = unbounded();
            let old_worker = ServiceWorker::new(
                manager_scope.clone(),
                old_sender,
                ServiceWorkerId::new(),
            );
            let mut registration = ServiceWorkerRegistration::new();
            registration.active_worker = Some(old_worker);
            registration.script = old_resources;
            manager.registrations.insert(manager_scope.clone(), registration);
            let rollback = match rollback_for_expired_install(&manager.registrations, &manager_scope)
            {
                ExpiredInstallRollback::Restore(record) => record,
                _ => panic!("expected surviving worker rollback"),
            };
            manager.expired_writes.insert(
                manager_scope,
                ExpiredPendingWrite {
                    write: PendingRegistrationWrite {
                        write_id: 7,
                        change: RegistrationChange::Expired {
                            rollback: ExpiredInstallRollback::Restore(rollback),
                        },
                        jobs: Vec::new(),
                        deadline: None,
                        deferred_install: None,
                        rollback_attempts: 0,
                    },
                    cleanup_deadline: Instant::now() + Duration::from_millis(600),
                },
            );
            setup.send(()).unwrap();
            manager.handle_message();
        });
        let short = Duration::from_secs(2);
        setup_rx.recv_timeout(short).unwrap();

        // Jobs for a scope waiting for expired-write reconciliation must fail
        // fast instead of starting workers or issuing competing storage writes.
        let job = Job::create_job(
            1,
            JobType::Unregister,
            scope.clone(),
            client,
            scope.clone(),
            None,
            scope.origin(),
        );
        commands
            .send(ServiceWorkerMsg::HandleAlgorithm(
                ServiceWorkerAlgorithm::Unregister(job),
            ))
            .unwrap();
        let Ok(result) = results.try_recv_timeout(short) else {
            panic!("job for a scope with an expired write must be rejected");
        };
        assert!(matches!(
            result,
            ServiceWorkerAlgorithmResult::Job(
                1,
                JobResult::RejectPromise(JobError::TypeError)
            )
        ));

        // Once the cleanup deadline passes, the manager issues a best-effort
        // rollback restoring the surviving worker record.
        let mut restored = None;
        let deadline = Instant::now() + short;
        while Instant::now() < deadline && restored.is_none() {
            match requests.try_recv_timeout(Duration::from_millis(50)) {
                Ok(ServiceWorkerManagerMsg::StoreRegistration(
                    restored_scope,
                    Some(record),
                    _,
                    reply,
                )) => {
                    assert_eq!(restored_scope, scope);
                    reply.send(true).unwrap();
                    restored = Some(record);
                },
                Ok(_) => {},
                Err(_) => {},
            }
        }
        let record = restored.expect("cleanup must roll back the surviving worker record");
        assert_eq!(record.bytes, b"old worker");

        commands.send(ServiceWorkerMsg::Exit).unwrap();
        let deadline = Instant::now() + short;
        while !manager.is_finished() {
            while requests.try_recv().is_ok() {}
            while results.try_recv().is_ok() {}
            assert!(Instant::now() < deadline, "manager did not exit promptly");
            thread::sleep(Duration::from_millis(10));
        }
        manager.join().unwrap();
    }
}
