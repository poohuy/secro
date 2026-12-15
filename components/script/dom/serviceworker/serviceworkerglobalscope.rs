/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender};
#[cfg(feature = "devtools")]
use devtools_traits::DevtoolScriptControlMsg;
use dom_struct::dom_struct;
use fonts::FontContext;
use http::HeaderValue;
use js::context::{JSContext, RawJSContext};
use js::jsapi::JS_AddInterruptCallback;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use mime::Mime;
use net_traits::NetworkError;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::fetch::headers::service_worker_scope_allowed;
use net_traits::request::{
    CredentialsMode, Destination, InsecureRequestsPolicy, ParserMetadata, RedirectMode, Referrer,
    RequestBuilder, RequestMode, ServiceWorkersMode,
};
use rand::random;
use script_bindings::interfaces::HasOrigin;
use servo_base::generic_channel::{
    GenericCallback, GenericReceiver, GenericSend, GenericSender, RoutedReceiver,
};
use servo_base::id::{
    PipelineId, ScriptEventLoopId, ServiceWorkerId, ServiceWorkerRegistrationId, WebViewId,
};
use servo_constellation_traits::{
    JobError, ScopeThings, ServiceWorkerMsg, WorkerGlobalScopeInit, WorkerScriptLoadOrigin,
};
use servo_url::{MutableOrigin, ServoUrl};
use style::thread_state::{self, ThreadState};

use crate::dom::CookieStore;
use crate::dom::abstractworkerglobalscope::{WorkerEventLoopMethods, run_worker_event_loop};
use crate::dom::bindings::codegen::Bindings::ServiceWorkerGlobalScopeBinding;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerGlobalScopeBinding::ServiceWorkerGlobalScopeMethods;
use crate::dom::bindings::codegen::Bindings::WorkerBinding::WorkerType;
use crate::dom::bindings::codegen::UnionTypes::ClientOrServiceWorkerOrMessagePort;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::CustomTraceable;
use crate::dom::bindings::utils::define_all_exposed_interfaces;
use crate::dom::client::Client;
use crate::dom::csp::Violation;
#[cfg(feature = "devtools")]
use crate::dom::debugger::debuggerglobalscope::DebuggerGlobalScope;
use crate::dom::dedicatedworkerglobalscope::AutoWorkerReset;
use crate::dom::extendableevent::ExtendableEvent;
use crate::dom::extendablemessageevent::ExtendableMessageEvent;
use crate::dom::globalscope::GlobalScope;
use crate::dom::htmlscriptelement::SCRIPT_JS_MIMES;
use crate::dom::serviceworker::serviceworkerregistration::ServiceWorkerRegistration;
#[cfg(feature = "webgpu")]
use crate::dom::webgpu::identityhub::IdentityHub;
use crate::dom::worker::TrustedWorkerAddress;
use crate::dom::workerglobalscope::{
    ClassicWorkerScript, WorkerDebuggerGlobalScope, WorkerDevtoolsControlMsg, WorkerGlobalScope,
};
use crate::fetch::fetch::{CspViolationsProcessor, load_whole_resource};
use crate::messaging::{CommonScriptMsg, ScriptEventLoopSender};
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::{IntroductionType, Runtime, ThreadSafeJSContext};
use crate::scripting::fetching_options::ScriptFetchOptions;
use crate::scripting::script_execution::{RethrowErrors, ScriptOptions};
use crate::tasks::task_queue::{QueuedTask, QueuedTaskConversion, TaskQueue};

/// Messages used to control service worker event loop
#[derive(MallocSizeOf)]
pub(crate) enum ServiceWorkerScriptMsg {
    /// Message common to all workers
    Common(CommonScriptMsg),
    ClientMessage(Box<servo_constellation_traits::DOMMessage>),
    Lifecycle(super::serviceworker_manager::WorkerLifecycleTask),
    CookieChanged(Vec<net_traits::CookieChange>),
    Fetch(Box<net_traits::service_worker::WorkerFetch>),
    /// Wake-up call from the task queue.
    WakeUp,
    /// Message to set online state on service worker
    SetNetworkOnlineState(bool),
}

impl QueuedTaskConversion for ServiceWorkerScriptMsg {
    fn pipeline_id(&self) -> Option<PipelineId> {
        // Workers always return None, since the pipeline_id is only used to check for document activity,
        // and this check does not apply to worker event-loops.
        None
    }

    fn into_queued_task(self) -> Option<QueuedTask> {
        let script_msg = match self {
            ServiceWorkerScriptMsg::Common(script_msg) => script_msg,
            _ => return None,
        };
        let (event_category, task, pipeline_id, task_source) = match script_msg {
            CommonScriptMsg::Task(category, boxed, pipeline_id, task_source) => {
                (category, boxed, pipeline_id, task_source)
            },
            _ => return None,
        };
        Some(QueuedTask {
            worker: None,
            event_category,
            task,
            pipeline_id,
            task_source,
        })
    }

    fn from_queued_task(queued_task: QueuedTask) -> Self {
        let script_msg = CommonScriptMsg::Task(
            queued_task.event_category,
            queued_task.task,
            queued_task.pipeline_id,
            queued_task.task_source,
        );
        ServiceWorkerScriptMsg::Common(script_msg)
    }

    fn inactive_msg() -> Self {
        // Inactive is only relevant in the context of a browsing-context event-loop.
        panic!("Workers should never receive messages marked as inactive");
    }

    fn wake_up_msg() -> Self {
        ServiceWorkerScriptMsg::WakeUp
    }

    fn is_wake_up(&self) -> bool {
        matches!(self, ServiceWorkerScriptMsg::WakeUp)
    }
}

/// Messages sent from the owning registration.
pub(crate) enum ServiceWorkerControlMsg {
    /// Shutdown.
    Exit,
}

pub(crate) enum MixedMessage {
    ServiceWorker(ServiceWorkerScriptMsg),
    #[cfg(feature = "devtools")]
    Devtools(DevtoolScriptControlMsg),
    Control(ServiceWorkerControlMsg),
    Timer,
}

struct ServiceWorkerCspProcessor(Option<GenericCallback<Vec<Violation>>>);

impl CspViolationsProcessor for ServiceWorkerCspProcessor {
    fn process_csp_violations(&self, _cx: &mut JSContext, violations: Vec<Violation>) {
        if let Some(client) = &self.0 {
            let _ = client.send(violations);
        }
    }
}

#[dom_struct]
pub(crate) struct ServiceWorkerGlobalScope {
    workerglobalscope: WorkerGlobalScope,
    #[no_trace]
    #[ignore_malloc_size_of = "Shared with the worker registration"]
    scripts: super::serviceworker_manager::InstalledScript,
    /// Owner in the envelope expected by the worker's authenticated IPC endpoint.
    #[no_trace]
    ipc_owner_view: WebViewId,

    #[no_trace]
    task_queue: TaskQueue<ServiceWorkerScriptMsg>,

    own_sender: Sender<ServiceWorkerScriptMsg>,
    #[no_trace]
    registration_manager: GenericSender<ServiceWorkerMsg>,
    operations: MutNullableDom<crate::dom::serviceworkercontainer::ServiceWorkerContainer>,

    /// Queued functional events and unresolved promises passed to waitUntil().
    #[no_trace]
    #[ignore_malloc_size_of = "Shared atomic event counter"]
    pending_events: Arc<AtomicUsize>,

    #[no_trace]
    scope_url: ServoUrl,

    /// A receiver of control messages,
    /// currently only used to signal shutdown.
    #[no_trace]
    control_receiver: Receiver<ServiceWorkerControlMsg>,

    #[no_trace]
    worker_id: ServiceWorkerId,

    /// Used to mimic the intent of
    /// <https://w3c.github.io/ServiceWorker/#dfn-containing-service-worker-registration>
    #[no_trace]
    registration_id: ServiceWorkerRegistrationId,

    /// <https://cookiestore.spec.whatwg.org/#globals>
    cookie_store: MutNullableDom<CookieStore>,
}

impl WorkerEventLoopMethods for ServiceWorkerGlobalScope {
    type WorkerMsg = ServiceWorkerScriptMsg;
    type ControlMsg = ServiceWorkerControlMsg;
    type Event = MixedMessage;

    fn task_queue(&self) -> &TaskQueue<ServiceWorkerScriptMsg> {
        &self.task_queue
    }

    fn handle_event(&self, event: MixedMessage, cx: &mut JSContext) -> bool {
        self.handle_mixed_message(event, cx)
    }

    fn handle_worker_post_event(
        &self,
        _worker: &TrustedWorkerAddress,
    ) -> Option<AutoWorkerReset<'_>> {
        None
    }

    fn from_control_msg(msg: ServiceWorkerControlMsg) -> MixedMessage {
        MixedMessage::Control(msg)
    }

    fn from_worker_msg(msg: ServiceWorkerScriptMsg) -> MixedMessage {
        MixedMessage::ServiceWorker(msg)
    }

    #[cfg(feature = "devtools")]
    fn from_devtools_msg(msg: DevtoolScriptControlMsg) -> MixedMessage {
        MixedMessage::Devtools(msg)
    }

    fn from_timer_msg() -> MixedMessage {
        MixedMessage::Timer
    }

    fn control_receiver(&self) -> &Receiver<ServiceWorkerControlMsg> {
        &self.control_receiver
    }
}

impl ServiceWorkerGlobalScope {
    #[allow(clippy::too_many_arguments)]
    fn new_inherited(
        init: WorkerGlobalScopeInit,
        ipc_owner_view: WebViewId,
        registration_id: ServiceWorkerRegistrationId,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        registration_manager: GenericSender<ServiceWorkerMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        pending_events: Arc<AtomicUsize>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        worker_id: ServiceWorkerId,
        scripts: super::serviceworker_manager::InstalledScript,
    ) -> ServiceWorkerGlobalScope {
        ServiceWorkerGlobalScope {
            operations: Default::default(),
            registration_manager,
            workerglobalscope: WorkerGlobalScope::new_inherited(
                init,
                DOMString::new(),
                WorkerType::Classic, // FIXME(cybai): Should be provided from `Run Service Worker`
                worker_url,
                runtime,
                from_devtools_receiver,
                closing,
                #[cfg(feature = "webgpu")]
                Arc::new(IdentityHub::default()),
                // FIXME: investigate what environment this value comes from for service workers.
                InsecureRequestsPolicy::DoNotUpgrade,
                font_context,
                Some(ScriptEventLoopSender::ServiceWorker(own_sender.clone())),
            ),
            ipc_owner_view,
            scripts,
            task_queue: TaskQueue::new(receiver),
            own_sender,
            pending_events,
            scope_url,
            control_receiver,
            worker_id,
            registration_id,
            cookie_store: Default::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        init: WorkerGlobalScopeInit,
        ipc_owner_view: WebViewId,
        registration_id: ServiceWorkerRegistrationId,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        registration_manager: GenericSender<ServiceWorkerMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        pending_events: Arc<AtomicUsize>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        _debugger_global: Option<&WorkerDebuggerGlobalScope>,
        worker_id: ServiceWorkerId,
        scripts: super::serviceworker_manager::InstalledScript,
        cx: &mut JSContext,
    ) -> DomRoot<ServiceWorkerGlobalScope> {
        let scope = Box::new(ServiceWorkerGlobalScope::new_inherited(
            init,
            ipc_owner_view,
            registration_id,
            worker_url,
            from_devtools_receiver,
            runtime,
            own_sender,
            registration_manager,
            receiver,
            pending_events,
            scope_url,
            control_receiver,
            closing,
            font_context,
            worker_id,
            scripts,
        ));
        let scope = ServiceWorkerGlobalScopeBinding::Wrap::<crate::DomTypeHolder>(
            cx,
            &scope.origin(),
            scope,
        );
        crate::realms::apply_realm_intl_overrides(&*scope);
        #[cfg(feature = "devtools")]
        scope
            .upcast::<WorkerGlobalScope>()
            .init_debugger_global(_debugger_global, cx);

        scope
    }

    /// <https://w3c.github.io/ServiceWorker/#run-service-worker-algorithm>
    #[expect(unsafe_code)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_serviceworker_scope(
        registration_id: ServiceWorkerRegistrationId,
        scope_things: ScopeThings,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        _devtools_receiver: Option<GenericReceiver<WorkerDevtoolsControlMsg>>,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        context_sender: Sender<ThreadSafeJSContext>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        worker_id: ServiceWorkerId,
        installed: super::serviceworker_manager::InstalledScript,
        pending_events: Arc<AtomicUsize>,
    ) -> std::io::Result<JoinHandle<()>> {
        let ScopeThings {
            webview_id,
            script_url,
            creator_client,
            creator_csp_reports,
            init,
            worker_load_origin,
            ..
        } = scope_things;

        let origin = scope_url.origin();
        thread::Builder::new()
            .name(format!("SW:{}", script_url.debug_compact()))
            .spawn(move || {
                thread_state::initialize(ThreadState::SCRIPT | ThreadState::IN_WORKER);
                // There is no parent event loop to inherit from:
                // the service worker manager thread has none installed,
                // so each service worker gets its own, like shared workers do.
                ScriptEventLoopId::install(ScriptEventLoopId::new());
                let script_event_loop_sender =
                    ScriptEventLoopSender::ServiceWorker(own_sender.clone());
                let runtime = Runtime::new(Some(script_event_loop_sender.clone()));
                // SAFETY: We are in a new thread, so this first cx.
                // It is OK to have it separated of runtime here,
                // because it will never outlive it (runtime destruction happens at the end of this function
                let mut cx = unsafe { runtime.cx() };
                let cx = &mut cx;
                let context_for_interrupt = runtime.thread_safe_js_context();
                if context_sender.send(context_for_interrupt).is_err() {
                    return;
                }

                let WorkerScriptLoadOrigin {
                    referrer_url,
                    referrer_policy,
                    pipeline_id,
                } = worker_load_origin;

                #[cfg(feature = "devtools")]
                let debugger_global = DebuggerGlobalScope::new_if_needed(
                    cx,
                    pipeline_id,
                    &init.to_devtools_sender,
                    &init.from_devtools_sender,
                    &init.mem_profiler_chan,
                    &init.time_profiler_chan,
                    &init.script_to_constellation_chan,
                    &init.script_to_embedder_chan,
                    &init.resource_threads,
                    #[cfg(feature = "webgpu")]
                    &Arc::new(IdentityHub::default()),
                );

                // Service workers are time limited
                // https://w3c.github.io/ServiceWorker/#service-worker-lifetime

                #[cfg(feature = "devtools")]
                let devtools_mpsc_port =
                    _devtools_receiver.map(|receiver| receiver.route_preserving_errors());
                #[cfg(not(feature = "devtools"))]
                let devtools_mpsc_port = None;
                #[cfg(feature = "devtools")]
                let debugger_global_for_scope = debugger_global.as_deref();
                #[cfg(not(feature = "devtools"))]
                let debugger_global_for_scope: Option<&WorkerDebuggerGlobalScope> = None;

                let resource_threads_sender = init.resource_threads.sender();
                #[cfg(feature = "devtools")]
                let devtools_enabled = init.to_devtools_sender.is_some();
                let report_script_start = |result| {
                    swmanager_sender.send(ServiceWorkerMsg::ScriptStarted {
                        scope: scope_url.clone(),
                        worker_id,
                        result,
                    })
                };
                let service_worker_global_scope = ServiceWorkerGlobalScope::new(
                    init,
                    webview_id,
                    registration_id,
                    script_url.clone(),
                    devtools_mpsc_port,
                    runtime,
                    own_sender,
                    swmanager_sender.clone(),
                    receiver,
                    pending_events,
                    scope_url.clone(),
                    control_receiver,
                    closing,
                    font_context,
                    debugger_global_for_scope,
                    worker_id,
                    installed.clone(),
                    cx,
                );

                let worker_global_scope = service_worker_global_scope.upcast::<WorkerGlobalScope>();
                let global_scope = service_worker_global_scope.upcast::<GlobalScope>();

                #[cfg(feature = "devtools")]
                if devtools_enabled && let Some(debugger_global) = &debugger_global {
                    debugger_global.fire_add_debuggee(
                        cx,
                        global_scope,
                        pipeline_id,
                        Some(worker_global_scope.worker_id()),
                    );
                }

                let referrer = referrer_url
                    .map(Referrer::ReferrerUrl)
                    .unwrap_or_else(|| global_scope.get_referrer());

                let creator_policy = creator_client.policy_container.clone();
                // This fetch belongs to the registering document. Local-network policy
                // checks its tab, active pipeline and document token before granting access.
                let mut request = RequestBuilder::new(
                    Some(webview_id),
                    UrlWithBlobClaim::for_url(script_url.clone())
                        .expect("blob URLs are rejected during registration"),
                    referrer,
                )
                .client(creator_client)
                .destination(Destination::ServiceWorker)
                .service_workers_mode(ServiceWorkersMode::None)
                .mode(RequestMode::SameOrigin)
                .redirect_mode(RedirectMode::Error)
                .credentials_mode(CredentialsMode::Include)
                .parser_metadata(ParserMetadata::NotParserInserted)
                .use_url_credentials(true)
                .pipeline_id(Some(pipeline_id))
                .referrer_policy(referrer_policy)
                .policy_container(creator_policy.clone())
                .origin(origin);
                request
                    .headers
                    .insert("service-worker", HeaderValue::from_static("script"));

                let previous = installed.previous.lock().take();
                if installed.revalidate_main {
                    request.cache_mode = net_traits::request::CacheMode::NoCache;
                }
                let resumed = installed.main.get().is_some();
                let (metadata, script_resource) = if let Some(main) = installed.main.get() {
                    main.clone()
                } else {
                    match load_whole_resource(
                        request,
                        &resource_threads_sender,
                        service_worker_global_scope.upcast(),
                        &ServiceWorkerCspProcessor(creator_csp_reports),
                        cx,
                    ) {
                        Err(load_error) => {
                            error!("Failed to load Service Worker script");
                            let error = match load_error {
                                NetworkError::ContentSecurityPolicy => JobError::SecurityError,
                                _ => JobError::TypeError,
                            };
                            let _ = report_script_start(Err(error));
                            worker_global_scope.clear_js_runtime();
                            return;
                        },
                        Ok((metadata, bytes, muted_errors)) => {
                            let script = Arc::new(ClassicWorkerScript {
                                final_url: metadata.final_url.clone(),
                                bytes,
                                muted_errors,
                            });
                            (metadata, script)
                        },
                    }
                };

                let javascript_mime =
                    metadata
                        .content_type
                        .as_deref()
                        .is_some_and(|content_type| {
                            let mime: Mime = content_type.clone().into();
                            SCRIPT_JS_MIMES.contains(&mime.essence_str())
                        });
                if !metadata.status.is_success() || !javascript_mime {
                    error!("Invalid HTTP status or MIME type for Service Worker script");
                    let error = if metadata.status.is_success() {
                        JobError::SecurityError
                    } else {
                        JobError::TypeError
                    };
                    let _ = report_script_start(Err(error));
                    worker_global_scope.clear_js_runtime();
                    return;
                }

                let scope_error = match service_worker_scope_allowed(
                    &script_url,
                    &scope_url,
                    metadata.headers.as_deref(),
                ) {
                    Ok(true) => None,
                    Ok(false) => Some(JobError::SecurityError),
                    Err(_) => Some(JobError::TypeError),
                };
                if let Some(error) = scope_error {
                    let _ = report_script_start(Err(error));
                    worker_global_scope.clear_js_runtime();
                    return;
                }

                if worker_global_scope.is_closing() {
                    worker_global_scope.clear_js_runtime();
                    return;
                }

                unsafe {
                    // Handle interrupt requests
                    JS_AddInterruptCallback(cx.raw_cx(), Some(interrupt_callback));
                }

                worker_global_scope.process_response_for_workerscope(&metadata, &creator_policy);
                if let Some(previous) = previous {
                    let changed =
                        installed.has_changed(&previous, &script_url, &script_resource, |url| {
                            let url = crate::url::ensure_blob_referenced_by_url_is_kept_alive(
                                global_scope,
                                url,
                            );
                            worker_global_scope.fetch_classic_import(
                                cx,
                                url,
                                installed.import_cache_mode(),
                            )
                        });
                    let result = match changed {
                        Ok(true) => None,
                        Ok(false) => Some(Ok(
                            servo_constellation_traits::WorkerScriptUpdate::Unchanged,
                        )),
                        Err(_) => Some(Err(JobError::TypeError)),
                    };
                    if let Some(result) = result {
                        let _ = report_script_start(result);
                        worker_global_scope.clear_js_runtime();
                        return;
                    }
                }
                if !resumed {
                    installed.remember(script_url, script_resource.clone());
                }

                let started = {
                    let _script_budget = worker_global_scope.begin_script_execution_budget();
                    // TODO: use AutoWorkerReset as in dedicated worker?
                    let mut realm = enter_auto_realm(cx, worker_global_scope);
                    let mut realm = realm.current_realm();
                    define_all_exposed_interfaces(&mut realm, global_scope);

                    let script = global_scope.create_a_classic_script(
                        &mut realm,
                        String::from_utf8_lossy(&script_resource.bytes),
                        metadata.final_url.clone(),
                        ScriptOptions::External,
                        ScriptFetchOptions::default_classic_script(),
                        Some(IntroductionType::WORKER),
                        1,
                    );
                    let result = global_scope.run_a_classic_script(
                        &mut realm,
                        script,
                        RethrowErrors::No,
                        None, // return_value
                    );
                    let evaluated = result.is_ok();
                    if evaluated && !resumed {
                        let _ = installed.main.set((metadata, script_resource));
                    }
                    let reported = resumed ||
                        report_script_start(
                            result
                                .map(|()| servo_constellation_traits::WorkerScriptUpdate::Evaluated)
                                .map_err(|_| JobError::TypeError),
                        )
                        .is_ok();
                    evaluated && reported
                };
                if !started {
                    global_scope.tear_down();
                    worker_global_scope.clear_js_runtime();
                    return;
                }

                let reporter_name = format!("service-worker-reporter-{}", random::<u64>());
                global_scope.mem_profiler_chan().run_with_memory_reporting(
                    || {
                        // Step 18, Run the responsible event loop specified
                        // by inside settings until it is destroyed.
                        // The worker processing model remains on this step
                        // until the event loop is destroyed,
                        // which happens after the closing flag is set to true,
                        // or until the worker has run beyond its allocated time.
                        while !worker_global_scope.is_closing() {
                            run_worker_event_loop(&*service_worker_global_scope, None, cx);
                        }
                    },
                    reporter_name,
                    script_event_loop_sender,
                    CommonScriptMsg::CollectReports,
                );

                global_scope.tear_down();
                worker_global_scope.clear_js_runtime();
            })
    }

    fn handle_mixed_message(&self, msg: MixedMessage, cx: &mut JSContext) -> bool {
        match msg {
            #[cfg(feature = "devtools")]
            MixedMessage::Devtools(msg) => self
                .upcast::<WorkerGlobalScope>()
                .handle_devtools_message(msg, cx),
            MixedMessage::ServiceWorker(msg) => {
                self.handle_script_event(msg, cx);
            },
            MixedMessage::Control(ServiceWorkerControlMsg::Exit) => {
                return false;
            },
            MixedMessage::Timer => {},
        }
        true
    }

    pub(crate) fn registration_operations(
        &self,
        cx: &mut JSContext,
    ) -> DomRoot<crate::dom::serviceworkercontainer::ServiceWorkerContainer> {
        self.operations.or_init(|| {
            crate::dom::serviceworkercontainer::ServiceWorkerContainer::new(cx, self.upcast())
        })
    }

    pub(crate) fn send_registration_job(
        &self,
        job: servo_constellation_traits::Job,
        client: net_traits::request::RequestClient,
    ) -> bool {
        self.registration_manager
            .send(ServiceWorkerMsg::WorkerRegistrationJob {
                registration: self.registration_id,
                worker: self.worker_id,
                job: Box::new(job),
                client: Box::new(client),
            })
            .is_ok()
    }

    pub(crate) fn event_activity(&self) -> &Arc<AtomicUsize> {
        &self.pending_events
    }

    fn handle_script_event(&self, msg: ServiceWorkerScriptMsg, cx: &mut JSContext) {
        use self::ServiceWorkerScriptMsg::*;

        match msg {
            Lifecycle(task) => ExtendableEvent::fire_lifecycle(cx, self, task),
            Fetch(fetch) => {
                super::fetchevent::FetchEvent::dispatch(cx, self, *fetch);
                self.pending_events.fetch_sub(1, Ordering::AcqRel);
            },
            CookieChanged(changes) => {
                let mut realm = enter_auto_realm(cx, self);
                CookieStore::fire_a_cookiechange_event(
                    &mut realm.current_realm(),
                    atom!("cookiechange"),
                    changes,
                    self,
                );
                self.pending_events.fetch_sub(1, Ordering::AcqRel);
            },
            ClientMessage(msg) => {
                let scope = self.upcast::<WorkerGlobalScope>();
                let target = self.upcast();

                let mut realm = enter_auto_realm(cx, scope);
                let cx = &mut realm.current_realm();

                rooted!(&in(cx) let mut message = UndefinedValue());
                use servo_constellation_traits::ServiceWorkerMessageSource;
                let source = msg.source.map(|source| match source {
                    ServiceWorkerMessageSource::Window(endpoint) => {
                        ClientOrServiceWorkerOrMessagePort::Client(Client::new(
                            cx,
                            scope.upcast(),
                            endpoint,
                        ))
                    },
                    ServiceWorkerMessageSource::Worker(id, url, scope_url) => {
                        ClientOrServiceWorkerOrMessagePort::ServiceWorker(
                            scope
                                .upcast::<GlobalScope>()
                                .get_serviceworker(cx, &url, &scope_url, id),
                        )
                    },
                });
                if let Ok(ports) =
                    structuredclone::read(cx, scope.upcast(), msg.data, message.handle_mut())
                {
                    ExtendableMessageEvent::dispatch_jsval(
                        cx,
                        target,
                        scope.upcast(),
                        message.handle(),
                        msg.origin.ascii_serialization().into(),
                        source.as_ref(),
                        ports,
                    );
                } else {
                    ExtendableMessageEvent::dispatch_error(cx, target, scope.upcast());
                }
                self.pending_events.fetch_sub(1, Ordering::AcqRel);
            },
            Common(msg) => {
                self.upcast::<WorkerGlobalScope>().process_event(msg, cx);
            },
            WakeUp => {},
            SetNetworkOnlineState(online) => {
                self.upcast::<WorkerGlobalScope>()
                    .set_network_online_state(online);
            },
        }
    }

    pub(crate) fn event_loop_sender(&self) -> ScriptEventLoopSender {
        ScriptEventLoopSender::ServiceWorker(self.own_sender.clone())
    }

    pub(crate) fn ipc_owner_view(&self) -> WebViewId {
        self.ipc_owner_view
    }

    pub(crate) fn script_resources(&self) -> &super::serviceworker_manager::WorkerScriptResources {
        &self.scripts
    }

    pub(crate) fn service_worker_id(&self) -> ServiceWorkerId {
        self.worker_id
    }

    pub(crate) fn scope_url(&self) -> ServoUrl {
        self.scope_url.clone()
    }
}

#[expect(unsafe_code)]
unsafe extern "C" fn interrupt_callback(cx: *mut RawJSContext) -> bool {
    // SAFETY: it is safe to construct a JSContext from engine hook.
    let mut cx = unsafe { JSContext::from_ptr(std::ptr::NonNull::new(cx).unwrap()) };
    let mut realm = CurrentRealm::assert(&mut cx);

    let global = GlobalScope::from_current_realm(&mut realm);
    let Some(worker) = DomRoot::downcast::<WorkerGlobalScope>(global) else {
        return false;
    };
    if !worker.is::<ServiceWorkerGlobalScope>() {
        return false;
    }

    if worker.check_script_execution_timeout() {
        return false;
    }

    // A false response causes the script to terminate
    !worker.is_closing()
}

impl ServiceWorkerGlobalScopeMethods<crate::DomTypeHolder> for ServiceWorkerGlobalScope {
    event_handler!(fetch, GetOnfetch, SetOnfetch);
    event_handler!(install, GetOninstall, SetOninstall);
    event_handler!(activate, GetOnactivate, SetOnactivate);
    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onmessageerror
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-registration>
    fn Registration(&self, cx: &mut JSContext) -> DomRoot<ServiceWorkerRegistration> {
        // > The registration getter steps are to return the result of
        // > getting the service worker registration object representing
        // > this’s service worker’s containing service worker registration
        // > in this’s relevant settings object.
        let registration = self
            .upcast::<GlobalScope>()
            .ensure_serviceworker_registration(cx, &self.scope_url, self.registration_id);
        registration.set_update_via_cache(self.script_resources().registration_cache);
        registration
    }

    /// <https://cookiestore.spec.whatwg.org/#ServiceWorkerGlobalScope>
    fn CookieStore(&self, cx: &mut JSContext) -> DomRoot<CookieStore> {
        self.cookie_store
            .or_init(|| CookieStore::new(cx, self.upcast::<GlobalScope>()))
    }

    // https://cookiestore.spec.whatwg.org/#dom-serviceworkerglobalscope-oncookiechange
    event_handler!(cookiechange, GetOncookiechange, SetOncookiechange);
}

impl HasOrigin for ServiceWorkerGlobalScope {
    fn origin(&self) -> MutableOrigin {
        self.upcast::<WorkerGlobalScope>().origin()
    }
}
