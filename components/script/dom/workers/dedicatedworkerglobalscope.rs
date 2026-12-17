/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Select, Sender, unbounded};
#[cfg(feature = "devtools")]
use devtools_traits::DevtoolScriptControlMsg;
use dom_struct::dom_struct;
use fonts::{FontContext, SystemFontServiceProxy};
use js::context::JSContext;
use js::jsapi::JSObject;
use js::jsval::UndefinedValue;
use js::rust::{CustomAutoRooterGuard, HandleValue};
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::image_cache::{ImageCache, ImageCacheFactory};
use net_traits::request::{
    CredentialsMode, Destination, InsecureRequestsPolicy, Origin, ParserMetadata,
    PreloadedResources, Referrer, RequestBuilder, RequestClient, RequestMode,
};
use parking_lot::Mutex;
use script_bindings::cell::DomRefCell;
use script_bindings::interfaces::HasOrigin;
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, RoutedReceiver};
use servo_base::id::{
    BrowsingContextId, PipelineId, PipelineNamespace, ScriptEventLoopId, WebViewId,
};
use servo_constellation_traits::{
    DedicatedWorkerBootstrapStatus, DedicatedWorkerChildMsg, DedicatedWorkerErrorInfo,
    DedicatedWorkerNetworkIdentity, DedicatedWorkerParentMsg, DedicatedWorkerProcessControlMsg,
    DedicatedWorkerProcessInit, ScriptToConstellationMessage, WorkerAnimationFrameTick,
    WorkerGlobalScopeInit,
};
use servo_url::{ImmutableOrigin, MutableOrigin, ServoUrl};
use style::thread_state::{self, ThreadState};

use crate::dom::abstractworker::MessageData;
use crate::dom::abstractworkerglobalscope::{WorkerEventLoopMethods, run_worker_event_loop};
use crate::dom::bindings::callback::{ExceptionHandling, RootedCallback, TracedCallback};
use crate::dom::bindings::codegen::Bindings::AnimationFrameProviderBinding::FrameRequestCallback;
use crate::dom::bindings::codegen::Bindings::DedicatedWorkerGlobalScopeBinding;
use crate::dom::bindings::codegen::Bindings::DedicatedWorkerGlobalScopeBinding::DedicatedWorkerGlobalScopeMethods;
use crate::dom::bindings::codegen::Bindings::MessagePortBinding::StructuredSerializeOptions;
use crate::dom::bindings::codegen::Bindings::PerformanceBinding::PerformanceMethods;
use crate::dom::bindings::codegen::Bindings::WorkerBinding::WorkerType;
use crate::dom::bindings::error::{Error, ErrorInfo, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::{CustomTraceable, RootedTraceableBox};
use crate::dom::csp::Violation;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlscriptelement::Script;
use crate::dom::messageevent::MessageEvent;
#[cfg(feature = "devtools")]
use crate::dom::types::DebuggerGlobalScope;
#[cfg(feature = "webgpu")]
use crate::dom::webgpu::identityhub::IdentityHub;
use crate::dom::workerglobalscope::{
    ScriptFetchContext, WorkerDevtoolsControlMsg, WorkerGlobalScope,
};
use crate::event_loop::svg_font::SvgFontResolver;
use crate::messaging::{CommonScriptMsg, ScriptEventLoopReceiver, ScriptEventLoopSender};
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::{IntroductionType, Runtime, ThreadSafeJSContext};
use crate::scripting::script_module::fetch_a_module_script_graph;
use crate::tasks::task_queue::{QueuedTask, QueuedTaskConversion, TaskQueue};

/// Messages sent from the owning global.
pub(crate) enum DedicatedWorkerControlMsg {
    /// Shutdown the worker.
    Exit,
    AnimationFrameProviderUnsupported,
    SetNetworkOnlineState(bool),
}

#[derive(MallocSizeOf)]
pub(crate) enum DedicatedWorkerScriptMsg {
    /// Message sent through `Worker.postMessage`.
    DOMMessage(MessageData),
    /// Common script task queued on this worker's own task queue.
    Common(CommonScriptMsg),
    /// Wake-up call from the task queue.
    WakeUp,
}

pub(crate) enum MixedMessage {
    Worker(DedicatedWorkerScriptMsg),
    #[cfg(feature = "devtools")]
    Devtools(DevtoolScriptControlMsg),
    Control(DedicatedWorkerControlMsg),
    AnimationFrameTick(WorkerAnimationFrameTick),
    Timer,
}

impl QueuedTaskConversion for DedicatedWorkerScriptMsg {
    fn pipeline_id(&self) -> Option<PipelineId> {
        // Workers always return None, since the pipeline_id is only used to check for document activity,
        // and this check does not apply to worker event-loops.
        None
    }

    fn into_queued_task(self) -> Option<QueuedTask> {
        let DedicatedWorkerScriptMsg::Common(CommonScriptMsg::Task(
            event_category,
            task,
            pipeline_id,
            task_source,
        )) = self
        else {
            return None;
        };
        Some(QueuedTask {
            event_category,
            task,
            pipeline_id,
            task_source,
        })
    }

    fn from_queued_task(queued_task: QueuedTask) -> Self {
        DedicatedWorkerScriptMsg::Common(CommonScriptMsg::Task(
            queued_task.event_category,
            queued_task.task,
            queued_task.pipeline_id,
            queued_task.task_source,
        ))
    }

    fn inactive_msg() -> Self {
        // Inactive is only relevant in the context of a browsing-context event-loop.
        panic!("Workers should never receive messages marked as inactive");
    }

    fn wake_up_msg() -> Self {
        DedicatedWorkerScriptMsg::WakeUp
    }

    fn is_wake_up(&self) -> bool {
        matches!(self, DedicatedWorkerScriptMsg::WakeUp)
    }
}

unsafe_no_jsmanaged_fields!(TaskQueue<DedicatedWorkerScriptMsg>);

/// Force a process-isolated worker process to exit if its runtime does not
/// terminate within a bounded grace period after the browser requested
/// termination or the control channel closed. In-process fallback workers
/// never arm this watchdog because exiting the process would terminate the
/// browser.
fn spawn_force_exit_watchdog(process_isolated: bool) {
    if !process_isolated {
        return;
    }
    let _ = thread::Builder::new()
        .name("DedicatedWorkerForceExit".to_owned())
        .spawn(|| {
            thread::sleep(std::time::Duration::from_secs(2));
            std::process::exit(0);
        });
}

pub(crate) struct DedicatedWorkerRuntimeHandles {
    pub runtime: JoinHandle<()>,
}

struct DedicatedWorkerRuntimeControl {
    closing: Arc<AtomicBool>,
    context: Mutex<Option<ThreadSafeJSContext>>,
}

impl DedicatedWorkerRuntimeControl {
    fn set_context(&self, context: ThreadSafeJSContext) {
        *self.context.lock() = Some(context);
    }

    fn terminate(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(context) = self.context.lock().as_ref() {
            context.request_interrupt_callback();
        }
    }
}

/// <https://html.spec.whatwg.org/multipage/#dedicatedworkerglobalscope>
#[dom_struct]
pub(crate) struct DedicatedWorkerGlobalScope {
    workerglobalscope: WorkerGlobalScope,
    /// The [`WebViewId`] of the `WebView` that this worker is associated with.
    #[no_trace]
    webview_id: WebViewId,
    task_queue: TaskQueue<DedicatedWorkerScriptMsg>,
    own_sender: Sender<DedicatedWorkerScriptMsg>,
    /// Proxy sender to the parent content process.
    #[no_trace]
    parent_sender: GenericSender<DedicatedWorkerParentMsg>,
    /// Optional one-shot bootstrap completion status receiver.
    #[no_trace]
    bootstrap_status: Option<GenericSender<DedicatedWorkerBootstrapStatus>>,
    #[ignore_malloc_size_of = "ImageCache"]
    #[no_trace]
    image_cache: Arc<dyn ImageCache>,
    #[no_trace]
    browsing_context: Option<BrowsingContextId>,
    #[conditional_malloc_size_of]
    animation_frame_provider_supported: Arc<AtomicBool>,
    animation_frame_provider_registered: Cell<bool>,
    /// <https://html.spec.whatwg.org/multipage/#animation-frame-callback-identifier>
    animation_frame_ident: Cell<u32>,
    /// Pending animation frame callbacks for a later worker rendering update.
    animation_frame_list: DomRefCell<VecDeque<(u32, TracedCallback<FrameRequestCallback>)>>,
    /// Callbacks snapshotted for the current worker rendering update.s
    current_animation_frame_list: DomRefCell<VecDeque<(u32, TracedCallback<FrameRequestCallback>)>>,
    /// Whether we're in the process of running animation callbacks.
    running_animation_callbacks: Cell<bool>,
    /// Whether Constellation currently treats this worker as having callbacks.
    animation_frame_callbacks_active: Cell<bool>,
    /// A sender for animation frame ticks.
    #[no_trace]
    animation_frame_tick_sender: Option<GenericSender<WorkerAnimationFrameTick>>,
    /// A receiver for animation frame ticks.
    #[no_trace]
    animation_frame_tick_receiver: Option<RoutedReceiver<WorkerAnimationFrameTick>>,
    /// A receiver of control messages.
    #[no_trace]
    control_receiver: Receiver<DedicatedWorkerControlMsg>,
    #[no_trace]
    queued_worker_tasks: DomRefCell<Vec<MessageData>>,
}

impl WorkerEventLoopMethods for DedicatedWorkerGlobalScope {
    type WorkerMsg = DedicatedWorkerScriptMsg;
    type ControlMsg = DedicatedWorkerControlMsg;
    type Event = MixedMessage;

    fn task_queue(&self) -> &TaskQueue<DedicatedWorkerScriptMsg> {
        &self.task_queue
    }

    fn handle_event(&self, event: MixedMessage, cx: &mut JSContext) -> bool {
        self.handle_mixed_message(event, cx)
    }

    fn from_control_msg(msg: DedicatedWorkerControlMsg) -> MixedMessage {
        MixedMessage::Control(msg)
    }

    fn from_worker_msg(msg: DedicatedWorkerScriptMsg) -> MixedMessage {
        MixedMessage::Worker(msg)
    }

    #[cfg(feature = "devtools")]
    fn from_devtools_msg(msg: DevtoolScriptControlMsg) -> MixedMessage {
        MixedMessage::Devtools(msg)
    }

    fn from_timer_msg() -> MixedMessage {
        MixedMessage::Timer
    }

    fn from_animation_frame_tick_msg(msg: WorkerAnimationFrameTick) -> Option<MixedMessage> {
        Some(MixedMessage::AnimationFrameTick(msg))
    }

    fn animation_frame_tick_receiver(&self) -> Option<&RoutedReceiver<WorkerAnimationFrameTick>> {
        self.animation_frame_tick_receiver.as_ref()
    }

    fn control_receiver(&self) -> &Receiver<DedicatedWorkerControlMsg> {
        &self.control_receiver
    }
}

impl DedicatedWorkerGlobalScope {
    #[allow(clippy::too_many_arguments)]
    fn new_inherited(
        init: WorkerGlobalScopeInit,
        webview_id: WebViewId,
        worker_name: DOMString,
        worker_type: WorkerType,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        parent_sender: GenericSender<DedicatedWorkerParentMsg>,
        bootstrap_status: Option<GenericSender<DedicatedWorkerBootstrapStatus>>,
        own_sender: Sender<DedicatedWorkerScriptMsg>,
        receiver: Receiver<DedicatedWorkerScriptMsg>,
        closing: Arc<AtomicBool>,
        animation_frame_provider_supported: Arc<AtomicBool>,
        image_cache: Arc<dyn ImageCache>,
        browsing_context: Option<BrowsingContextId>,
        animation_frame_tick_sender: Option<GenericSender<WorkerAnimationFrameTick>>,
        animation_frame_tick_receiver: Option<RoutedReceiver<WorkerAnimationFrameTick>>,
        #[cfg(feature = "webgpu")] gpu_id_hub: Arc<IdentityHub>,
        control_receiver: Receiver<DedicatedWorkerControlMsg>,
        insecure_requests_policy: InsecureRequestsPolicy,
        font_context: Arc<FontContext>,
    ) -> DedicatedWorkerGlobalScope {
        DedicatedWorkerGlobalScope {
            workerglobalscope: WorkerGlobalScope::new_inherited(
                init,
                worker_name,
                worker_type,
                worker_url,
                runtime,
                from_devtools_receiver,
                closing,
                #[cfg(feature = "webgpu")]
                gpu_id_hub,
                insecure_requests_policy,
                font_context,
                Some(ScriptEventLoopSender::DedicatedWorker(own_sender.clone())),
            ),
            webview_id,
            task_queue: TaskQueue::new(receiver),
            own_sender,
            parent_sender,
            bootstrap_status,
            image_cache,
            browsing_context,
            animation_frame_provider_supported,
            animation_frame_provider_registered: Cell::new(false),
            animation_frame_ident: Cell::new(0),
            animation_frame_list: DomRefCell::new(VecDeque::new()),
            current_animation_frame_list: DomRefCell::new(VecDeque::new()),
            running_animation_callbacks: Cell::new(false),
            animation_frame_callbacks_active: Cell::new(false),
            animation_frame_tick_sender,
            animation_frame_tick_receiver,
            control_receiver,
            queued_worker_tasks: Default::default(),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        init: WorkerGlobalScopeInit,
        webview_id: WebViewId,
        worker_name: DOMString,
        worker_type: WorkerType,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        parent_sender: GenericSender<DedicatedWorkerParentMsg>,
        bootstrap_status: Option<GenericSender<DedicatedWorkerBootstrapStatus>>,
        own_sender: Sender<DedicatedWorkerScriptMsg>,
        receiver: Receiver<DedicatedWorkerScriptMsg>,
        closing: Arc<AtomicBool>,
        animation_frame_provider_supported: Arc<AtomicBool>,
        image_cache: Arc<dyn ImageCache>,
        browsing_context: Option<BrowsingContextId>,
        animation_frame_tick_sender: Option<GenericSender<WorkerAnimationFrameTick>>,
        animation_frame_tick_receiver: Option<RoutedReceiver<WorkerAnimationFrameTick>>,
        #[cfg(feature = "webgpu")] gpu_id_hub: Arc<IdentityHub>,
        control_receiver: Receiver<DedicatedWorkerControlMsg>,
        insecure_requests_policy: InsecureRequestsPolicy,
        font_context: Arc<FontContext>,
        #[cfg(feature = "devtools")] debugger_global: Option<&DebuggerGlobalScope>,
        cx: &mut js::context::JSContext,
    ) -> DomRoot<DedicatedWorkerGlobalScope> {
        let scope = Box::new(DedicatedWorkerGlobalScope::new_inherited(
            init,
            webview_id,
            worker_name,
            worker_type,
            worker_url,
            from_devtools_receiver,
            runtime,
            parent_sender,
            bootstrap_status,
            own_sender,
            receiver,
            closing,
            animation_frame_provider_supported,
            image_cache,
            browsing_context,
            animation_frame_tick_sender,
            animation_frame_tick_receiver,
            #[cfg(feature = "webgpu")]
            gpu_id_hub,
            control_receiver,
            insecure_requests_policy,
            font_context,
        ));
        let scope = DedicatedWorkerGlobalScopeBinding::Wrap::<crate::DomTypeHolder>(
            cx,
            &scope.origin(),
            scope,
        );
        crate::realms::apply_realm_intl_overrides(&*scope);
        #[cfg(feature = "devtools")]
        scope
            .upcast::<WorkerGlobalScope>()
            .init_debugger_global(debugger_global, cx);

        scope
    }

    /// Install the dedicated worker runtime from a browser-built init payload.
    pub fn run_dedicated_worker_process(
        init: DedicatedWorkerProcessInit,
        image_cache_factory: Arc<dyn ImageCacheFactory>,
    ) {
        let Some(paint_api) = init.paint_api.clone() else {
            log::error!("Dedicated worker process init is missing paint_api");
            return;
        };
        let Some(font_sender) = init.system_font_service_sender.as_ref() else {
            log::error!("Dedicated worker process init is missing system font service");
            return;
        };
        let font_context = FontContext::new(
            SystemFontServiceProxy::new(font_sender),
            paint_api.clone(),
            init.resource_threads.clone(),
        );
        let font_context = Arc::new(font_context.new_for_worker());
        let image_cache = image_cache_factory.create(
            init.webview_id,
            init.pipeline_id,
            &paint_api,
            Arc::new(SvgFontResolver::new(font_context.clone())),
        );
        match Self::spawn_dedicated_worker_runtime(init, image_cache, font_context) {
            Ok(handles) => {
                let _ = handles.runtime.join();
            },
            Err(error) => log::error!("Failed to spawn dedicated worker runtime: {error}"),
        }
    }

    pub(crate) fn spawn_dedicated_worker_runtime(
        init: DedicatedWorkerProcessInit,
        image_cache: Arc<dyn ImageCache>,
        font_context: Arc<FontContext>,
    ) -> io::Result<DedicatedWorkerRuntimeHandles> {
        let (own_sender, receiver) = unbounded();
        let (control_sender, control_receiver) = unbounded();
        let closing = Arc::new(AtomicBool::new(false));
        let runtime_control = Arc::new(DedicatedWorkerRuntimeControl {
            closing: closing.clone(),
            context: Mutex::new(None),
        });
        let runtime_handle = thread::Builder::new()
            .name(format!("WW:{}", init.worker_url.url().debug_compact()))
            .spawn(move || {
                Self::run_dedicated_worker_runtime_thread(
                    init,
                    own_sender,
                    receiver,
                    control_sender,
                    control_receiver,
                    closing,
                    runtime_control,
                    image_cache,
                    font_context,
                );
            })?;
        Ok(DedicatedWorkerRuntimeHandles {
            runtime: runtime_handle,
        })
    }

    #[expect(unsafe_code)]
    #[allow(clippy::too_many_arguments)]
    fn run_dedicated_worker_runtime_thread(
        init: DedicatedWorkerProcessInit,
        own_sender: Sender<DedicatedWorkerScriptMsg>,
        receiver: Receiver<DedicatedWorkerScriptMsg>,
        control_sender: Sender<DedicatedWorkerControlMsg>,
        control_receiver: Receiver<DedicatedWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        runtime_control: Arc<DedicatedWorkerRuntimeControl>,
        image_cache: Arc<dyn ImageCache>,
        font_context: Arc<FontContext>,
    ) {
        thread_state::initialize(ThreadState::SCRIPT | ThreadState::IN_WORKER);
        let event_loop_id = ScriptEventLoopId::new();
        ScriptEventLoopId::install(event_loop_id);

        let DedicatedWorkerProcessInit {
            worker_url,
            origin,
            network_identity,
            network_partition_key,
            policy_container,
            insecure_requests_policy,
            has_trustworthy_ancestor_origin,
            is_nested_browsing_context,
            is_module,
            worker_name,
            credentials,
            webview_id,
            pipeline_id,
            worker_id,
            mut resource_threads,
            parent_to_worker,
            worker_to_parent,
            process_control_receiver,
            bootstrap_status,
            worker_load_origin,
            referrer,
            browsing_context,
            inherited_secure_context,
            upgrade_insecure_navigations_set,
            unminify_js,
            online,
            animation_frame_provider_supported,
            script_to_constellation_chan,
            script_to_embedder_chan,
            mem_profiler_chan,
            time_profiler_chan,
            paint_api: _,
            system_font_service_sender: _,
            namespace_request_sender,
            #[cfg(feature = "devtools")]
            to_devtools_sender,
            #[cfg(feature = "devtools")]
            from_devtools_sender,
            #[cfg(feature = "devtools")]
            devtools_receiver,
            #[cfg(feature = "webgl")]
            webgl_chan,
        } = init;

        if let Some(namespace_request_sender) = namespace_request_sender {
            PipelineNamespace::set_installer_sender(namespace_request_sender);
        }

        let parent_sender = worker_to_parent;
        let _ = Self::spawn_dedicated_worker_control_thread(
            parent_to_worker,
            process_control_receiver,
            own_sender.clone(),
            control_sender,
            runtime_control.clone(),
        );

        let (worker_token, document_token, worker_context_token, creator_worker_token) =
            match network_identity {
                DedicatedWorkerNetworkIdentity::ProcessBound(token) => (token, None, None, None),
                DedicatedWorkerNetworkIdentity::Legacy {
                    worker_token,
                    document_token,
                    worker_context_token,
                    creator_worker_token,
                } => (
                    worker_token,
                    document_token,
                    worker_context_token,
                    creator_worker_token,
                ),
            };
        resource_threads.worker_token = Some(worker_token);

        let worker_url_claim = worker_url.into_url();
        let worker_url_servo = worker_url_claim.url();
        let is_secure_context = inherited_secure_context.unwrap_or(false);
        let creator_origin = origin;
        let scope_origin = if worker_url_servo.scheme() == "data" {
            if is_secure_context {
                ImmutableOrigin::new_opaque_data_url_worker()
            } else {
                ImmutableOrigin::new_opaque()
            }
        } else {
            creator_origin.clone()
        };

        let referrer = worker_load_origin
            .referrer_url
            .clone()
            .map(Referrer::ReferrerUrl)
            .unwrap_or(referrer);

        let request_client = RequestClient {
            network_worker_token: Some(worker_token),
            network_document_token: document_token,
            network_worker_context_token: worker_context_token,
            network_creator_worker_token: creator_worker_token,
            preloaded_resources: PreloadedResources::default(),
            policy_container,
            origin: Origin::Origin(creator_origin),
            is_nested_browsing_context,
            insecure_requests_policy,
            upgrade_insecure_navigations_set: upgrade_insecure_navigations_set.clone(),
            has_trustworthy_ancestor_origin,
            network_partition_key: network_partition_key.clone(),
        };

        let animation_frame_provider_supported_flag =
            Arc::new(AtomicBool::new(animation_frame_provider_supported));
        let worker_scope_init = WorkerGlobalScopeInit {
            network_document_token: document_token,
            network_worker_context_token: worker_context_token,
            network_creator_worker_token: creator_worker_token,
            resource_threads,
            mem_profiler_chan,
            time_profiler_chan,
            #[cfg(feature = "devtools")]
            to_devtools_sender,
            #[cfg(feature = "devtools")]
            from_devtools_sender,
            script_to_constellation_chan,
            script_to_embedder_chan,
            worker_id,
            animation_frame_provider_supported,
            pipeline_id,
            origin: scope_origin,
            network_partition_key,
            inherited_secure_context,
            inherited_upgrade_insecure_navigations_set: upgrade_insecure_navigations_set,
            unminify_js,
            #[cfg(feature = "webgl")]
            webgl_chan,
            online,
        };

        #[cfg(feature = "webgpu")]
        let gpu_id_hub = Arc::new(IdentityHub::default());

        let event_loop_sender = ScriptEventLoopSender::DedicatedWorker(own_sender.clone());
        let runtime = Runtime::new(Some(event_loop_sender.clone()));
        // SAFETY: We are in a new thread, so this is the first cx.
        // It is OK to have it separated from runtime here,
        // because it will never outlive it (runtime destruction happens in the scope).
        let mut cx = unsafe { runtime.cx() };
        let cx = &mut cx;
        runtime_control.set_context(runtime.thread_safe_js_context());

        #[cfg(feature = "devtools")]
        let debugger_global = DebuggerGlobalScope::new_if_needed(
            cx,
            pipeline_id,
            &worker_scope_init.to_devtools_sender,
            &worker_scope_init.from_devtools_sender,
            &worker_scope_init.mem_profiler_chan,
            &worker_scope_init.time_profiler_chan,
            &worker_scope_init.script_to_constellation_chan,
            &worker_scope_init.script_to_embedder_chan,
            &worker_scope_init.resource_threads,
            #[cfg(feature = "webgpu")]
            &gpu_id_hub,
        );

        #[cfg(feature = "devtools")]
        let devtools_mpsc_port =
            devtools_receiver.map(|receiver| receiver.route_preserving_errors());
        #[cfg(not(feature = "devtools"))]
        let devtools_mpsc_port = None;

        let animation_frame_channel = animation_frame_provider_supported
            .then(|| generic_channel::channel().expect("Failed to create generic channel"));
        let (animation_frame_tick_sender, animation_frame_tick_receiver) =
            match animation_frame_channel {
                Some((sender, receiver)) => {
                    (Some(sender), Some(receiver.route_preserving_errors()))
                },
                None => (None, None),
            };

        let worker_type = if is_module {
            WorkerType::Module
        } else {
            WorkerType::Classic
        };
        #[cfg(feature = "devtools")]
        let devtools_enabled = worker_scope_init.to_devtools_sender.is_some();
        #[cfg(feature = "devtools")]
        let debugger_global_ref = debugger_global.as_deref();
        #[cfg(not(feature = "devtools"))]
        let debugger_global_ref = ();
        let dedicated_worker_global_scope = DedicatedWorkerGlobalScope::new(
            worker_scope_init,
            webview_id,
            worker_name.into(),
            worker_type,
            worker_url_servo,
            devtools_mpsc_port,
            runtime,
            parent_sender,
            bootstrap_status,
            own_sender,
            receiver,
            closing,
            animation_frame_provider_supported_flag,
            image_cache,
            browsing_context,
            animation_frame_tick_sender,
            animation_frame_tick_receiver,
            #[cfg(feature = "webgpu")]
            gpu_id_hub,
            control_receiver,
            insecure_requests_policy,
            font_context,
            #[cfg(feature = "devtools")]
            debugger_global_ref,
            cx,
        );
        #[cfg(not(feature = "devtools"))]
        let _ = debugger_global_ref;

        #[cfg(feature = "devtools")]
        if devtools_enabled && let Some(debugger_global) = &debugger_global {
            debugger_global.fire_add_debuggee(
                cx,
                dedicated_worker_global_scope.upcast(),
                pipeline_id,
                Some(worker_id),
            );
        }
        let worker_global_scope = dedicated_worker_global_scope.upcast::<WorkerGlobalScope>();
        let global_scope = dedicated_worker_global_scope.upcast::<GlobalScope>();

        match worker_type {
            WorkerType::Classic => {
                fetch_a_classic_worker_script(
                    worker_global_scope,
                    worker_url_claim,
                    request_client,
                    Destination::Worker,
                    Some(webview_id),
                    referrer,
                );
            },
            WorkerType::Module => {
                let worker_scope = DomRoot::from_ref(worker_global_scope);
                fetch_a_module_script_graph(
                    cx,
                    global_scope,
                    worker_url_claim,
                    request_client,
                    Destination::Worker,
                    referrer,
                    credentials,
                    Some(IntroductionType::WORKER),
                    move |cx, module_tree| {
                        let module_script = module_tree
                            .map(|module| Script::Module(RootedTraceableBox::new(module)));
                        worker_scope.on_complete(cx, module_script);
                    },
                );
            },
        }

        let reporter_name = format!("dedicated-worker-reporter-{}", worker_id);
        global_scope.mem_profiler_chan().run_with_memory_reporting(
            || {
                // Step 27: run the worker event loop until the closing flag is set.
                while !worker_global_scope.is_closing() {
                    run_worker_event_loop(&*dedicated_worker_global_scope, cx);
                }
            },
            reporter_name,
            event_loop_sender,
            CommonScriptMsg::CollectReports,
        );

        dedicated_worker_global_scope.clear_animation_frame_callbacks_and_unregister();
        global_scope.tear_down();
        worker_global_scope.clear_js_runtime();
    }

    fn spawn_dedicated_worker_control_thread(
        parent_to_worker: GenericReceiver<DedicatedWorkerChildMsg>,
        process_control_receiver: Option<GenericReceiver<DedicatedWorkerProcessControlMsg>>,
        task_sender: Sender<DedicatedWorkerScriptMsg>,
        control_sender: Sender<DedicatedWorkerControlMsg>,
        runtime_control: Arc<DedicatedWorkerRuntimeControl>,
    ) -> io::Result<JoinHandle<()>> {
        let process_isolated = process_control_receiver.is_some();
        let parent_receiver = parent_to_worker.route_preserving_errors();
        let process_receiver =
            process_control_receiver.map(|receiver| receiver.route_preserving_errors());
        thread::Builder::new()
            .name("DedicatedWorkerProxy".to_owned())
            .spawn(move || {
                let mut select = Select::new();
                let parent_index = select.recv(&parent_receiver);
                let process_index = process_receiver
                    .as_ref()
                    .map(|receiver| select.recv(receiver));
                loop {
                    if runtime_control.closing.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(operation) = select.select_timeout(std::time::Duration::from_millis(100))
                    else {
                        continue;
                    };
                    let index = operation.index();
                    if index == parent_index {
                        match operation.recv(&parent_receiver) {
                            Ok(Ok(DedicatedWorkerChildMsg::PostMessage {
                                origin,
                                data,
                                pipeline_id,
                            })) => {
                                let _ = task_sender.send(DedicatedWorkerScriptMsg::DOMMessage(
                                    MessageData {
                                        origin,
                                        data,
                                        pipeline_id,
                                    },
                                ));
                            },
                            Ok(Ok(DedicatedWorkerChildMsg::SetNetworkOnlineState(online))) => {
                                let _ = control_sender
                                    .send(DedicatedWorkerControlMsg::SetNetworkOnlineState(online));
                            },
                            Ok(Ok(DedicatedWorkerChildMsg::AnimationFrameProviderUnsupported)) => {
                                let _ = control_sender.send(
                                    DedicatedWorkerControlMsg::AnimationFrameProviderUnsupported,
                                );
                            },
                            Ok(Ok(DedicatedWorkerChildMsg::Terminate)) | Ok(Err(_)) | Err(_) => {
                                runtime_control.terminate();
                                let _ = control_sender.send(DedicatedWorkerControlMsg::Exit);
                                spawn_force_exit_watchdog(process_isolated);
                                break;
                            },
                        }
                    } else if Some(index) == process_index {
                        let Some(process_receiver) = process_receiver.as_ref() else {
                            continue;
                        };
                        match operation.recv(process_receiver) {
                            Ok(Ok(
                                DedicatedWorkerProcessControlMsg::Exit |
                                DedicatedWorkerProcessControlMsg::Terminate,
                            ))
                            | Ok(Err(_))
                            | Err(_) => {
                                runtime_control.terminate();
                                let _ = control_sender.send(DedicatedWorkerControlMsg::Exit);
                                spawn_force_exit_watchdog(process_isolated);
                                break;
                            },
                        }
                    }
                }
            })
    }

    pub(crate) fn webview_id(&self) -> WebViewId {
        self.webview_id
    }

    pub(crate) fn animation_frame_provider_supported(&self) -> bool {
        self.animation_frame_provider_supported
            .load(Ordering::SeqCst)
    }

    fn register_animation_frame_provider(&self) {
        if !self.animation_frame_provider_supported() {
            return;
        }

        let Some(sender) = self.animation_frame_tick_sender.clone() else {
            return;
        };

        if self.animation_frame_provider_registered.replace(true) {
            return;
        }

        let worker_id = self.upcast::<WorkerGlobalScope>().worker_id();
        log::debug!(
            "Registering dedicated worker animation frame provider: worker={worker_id:?} ---->"
        );
        let _ = self
            .upcast::<GlobalScope>()
            .script_to_constellation_chan()
            .send(
                ScriptToConstellationMessage::RegisterWorkerAnimationFrameProvider(
                    worker_id, sender,
                ),
            );
    }

    fn unregister_animation_frame_provider(&self) {
        if !self.animation_frame_provider_registered.replace(false) {
            return;
        }

        self.animation_frame_callbacks_active.set(false);
        let worker_id = self.upcast::<WorkerGlobalScope>().worker_id();
        log::debug!(
            "Unregistering dedicated worker animation frame provider: worker={worker_id:?} ---->"
        );
        let _ = self
            .upcast::<GlobalScope>()
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::UnregisterWorkerAnimationFrameProvider(worker_id));
    }

    fn send_animation_frame_callbacks_state(&self, active: bool) {
        if !self.animation_frame_provider_supported() {
            return;
        }

        let worker_id = self.upcast::<WorkerGlobalScope>().worker_id();
        log::debug!(
            "Sending dedicated worker animation frame state: worker={worker_id:?}, active={active} ---->",
        );
        let _ = self
            .upcast::<GlobalScope>()
            .script_to_constellation_chan()
            .send(
                ScriptToConstellationMessage::ChangeWorkerAnimationFrameProviderState(
                    worker_id, active,
                ),
            );
    }

    fn set_animation_frame_callbacks_active(&self, active: bool) {
        if self.animation_frame_callbacks_active.replace(active) == active {
            return;
        }

        self.send_animation_frame_callbacks_state(active);
    }

    fn remove_animation_frame_callback_from(
        list: &DomRefCell<VecDeque<(u32, TracedCallback<FrameRequestCallback>)>>,
        ident: u32,
    ) {
        let mut list = list.borrow_mut();
        if let Some(position) = list.iter().position(|(handle, _)| *handle == ident) {
            list.remove(position);
        }
    }

    fn has_animation_frame_callbacks(&self) -> bool {
        !self.animation_frame_list.borrow().is_empty()
            || !self.current_animation_frame_list.borrow().is_empty()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-animationframeprovider-requestanimationframe>
    pub(crate) fn request_animation_frame(
        &self,
        callback: RootedCallback<FrameRequestCallback>,
    ) -> Fallible<u32> {
        // Step 1. If this is not supported, then throw a "NotSupportedError" DOMException.
        if !self.animation_frame_provider_supported() {
            return Err(Error::NotSupported(Some(
                "Animation frame callbacks are not supported for this worker".to_owned(),
            )));
        }

        self.register_animation_frame_provider();

        // Step 2. Let target be this's target object.
        // Step 3. Increment target's animation frame callback identifier by one,
        // and let handle be the result.
        let ident = self.animation_frame_ident.get() + 1;
        self.animation_frame_ident.set(ident);

        // Step 4. Let callbacks be target's map of animation frame callbacks.
        // Step 5. Set callbacks[handle] to callback.
        self.animation_frame_list
            .borrow_mut()
            .push_back((ident, callback.to_traced()));
        log::debug!("Queued dedicated worker animation frame callback: handle={ident} ---->");
        self.set_animation_frame_callbacks_active(true);

        // Step 6. Return handle.
        Ok(ident)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-animationframeprovider-cancelanimationframe>
    pub(crate) fn cancel_animation_frame(&self, ident: u32) -> ErrorResult {
        // Step 1. If this is not supported, then throw a "NotSupportedError" DOMException.
        if !self.animation_frame_provider_supported() {
            return Err(Error::NotSupported(Some(
                "Animation frame callbacks are not supported for this worker".to_owned(),
            )));
        }

        // Step 2. Let callbacks be this's target object's map of animation frame callbacks.
        // Step 3. Remove callbacks[handle].
        Self::remove_animation_frame_callback_from(&self.animation_frame_list, ident);

        Self::remove_animation_frame_callback_from(&self.current_animation_frame_list, ident);
        log::debug!("Cancelled dedicated worker animation frame callback: handle={ident} ---->");

        if !self.running_animation_callbacks.get() && !self.has_animation_frame_callbacks() {
            self.set_animation_frame_callbacks_active(false);
        }

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#run-the-animation-frame-callbacks>
    pub(crate) fn run_the_animation_frame_callbacks(&self, cx: &mut JSContext) {
        if !self.animation_frame_provider_supported()
            || self.upcast::<WorkerGlobalScope>().is_closing()
        {
            return;
        }

        // Step 1. Let callbacks be target's map of animation frame callbacks.
        // Step 2. Let callbackHandles be the result of getting the keys of callbacks.
        let callback_count = self.animation_frame_list.borrow().len();
        log::debug!("Running dedicated worker animation frame callbacks: count={callback_count}");
        {
            let mut pending = self.animation_frame_list.borrow_mut();
            let mut current = self.current_animation_frame_list.borrow_mut();
            for _ in 0..callback_count {
                if let Some(ref callback) = pending.pop_front() {
                    current.push_back(callback.clone());
                }
            }
        }

        self.running_animation_callbacks.set(true);
        let timing = self.upcast::<GlobalScope>().performance(cx).Now();

        // Step 3. For each handle in callbackHandles, if handle exists in callbacks:
        for _ in 0..callback_count {
            // Step 3.1. Let callback be callbacks[handle].
            // Step 3.2. Remove callbacks[handle].
            rooted!(&in(cx) let callback = self
                .current_animation_frame_list
                .borrow_mut()
                .pop_front()
                .map(|(_, callback)| callback));

            if let Some(ref callback) = *callback {
                // Step 3.3. Invoke callback with « now » and "`report`".
                let _ = callback.Call__(cx, Finite::wrap(*timing), ExceptionHandling::Report);
            }
        }

        self.current_animation_frame_list.borrow_mut().clear();
        self.running_animation_callbacks.set(false);

        if !self.has_animation_frame_callbacks() {
            self.set_animation_frame_callbacks_active(false);
        } else {
            // Acknowledge the consumed worker tick while staying active; Paint
            // will drive the next refresh tick.
            self.send_animation_frame_callbacks_state(true);
        }
    }

    pub(crate) fn clear_animation_frame_callbacks_and_unregister(&self) {
        // Worker shutdown drops pending rAF callbacks and unregisters the tick target.
        let worker_id = self.upcast::<WorkerGlobalScope>().worker_id();
        log::debug!(
            "Clearing dedicated worker animation frame callbacks: worker={worker_id:?} ---->"
        );
        self.animation_frame_list.borrow_mut().clear();
        self.current_animation_frame_list.borrow_mut().clear();
        self.running_animation_callbacks.set(false);
        self.animation_frame_callbacks_active.set(false);
        self.unregister_animation_frame_provider();
    }

    pub(crate) fn image_cache(&self) -> Arc<dyn ImageCache> {
        self.image_cache.clone()
    }

    pub(crate) fn event_loop_sender(&self) -> Option<ScriptEventLoopSender> {
        Some(ScriptEventLoopSender::DedicatedWorker(self.own_sender.clone()))
    }

    pub(crate) fn new_script_pair(&self) -> (ScriptEventLoopSender, ScriptEventLoopReceiver) {
        let (sender, receiver) = unbounded();
        (
            ScriptEventLoopSender::DedicatedWorker(sender),
            ScriptEventLoopReceiver::DedicatedWorker(receiver),
        )
    }

    pub(crate) fn report_bootstrap_status(&self, status: DedicatedWorkerBootstrapStatus) {
        if let Some(sender) = &self.bootstrap_status {
            let _ = sender.send(status);
        }
    }

    pub(crate) fn fire_queued_messages(&self, cx: &mut JSContext) {
        let queue: Vec<_> = self.queued_worker_tasks.borrow_mut().drain(..).collect();
        for msg in queue {
            if self.upcast::<WorkerGlobalScope>().is_closing() {
                return;
            }
            self.dispatch_message_event(cx, msg);
        }
    }

    fn dispatch_message_event(&self, cx: &mut JSContext, msg: MessageData) {
        let scope = self.upcast::<WorkerGlobalScope>();
        let target = self.upcast();
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm;
        rooted!(&in(cx) let mut message = UndefinedValue());
        if let Ok(ports) =
            structuredclone::read(cx, scope.upcast(), *msg.data, message.handle_mut())
        {
            MessageEvent::dispatch_jsval(
                cx,
                target,
                scope.upcast(),
                message.handle(),
                None,
                None,
                ports,
            );
        } else {
            MessageEvent::dispatch_error(cx, target, scope.upcast());
        }
    }

    fn handle_script_event(&self, msg: DedicatedWorkerScriptMsg, cx: &mut JSContext) {
        match msg {
            DedicatedWorkerScriptMsg::DOMMessage(message_data) => {
                if self.upcast::<WorkerGlobalScope>().is_execution_ready() {
                    self.dispatch_message_event(cx, message_data);
                } else {
                    self.queued_worker_tasks.borrow_mut().push(message_data);
                }
            },
            DedicatedWorkerScriptMsg::Common(msg) => {
                self.upcast::<WorkerGlobalScope>().process_event(msg, cx);
            },
            DedicatedWorkerScriptMsg::WakeUp => {},
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#event-loop-processing-model>
    fn handle_mixed_message(&self, msg: MixedMessage, cx: &mut JSContext) -> bool {
        if self.upcast::<WorkerGlobalScope>().is_closing() {
            return false;
        }
        // FIXME(#26324): worker messages are handled by the worker global itself.
        match msg {
            #[cfg(feature = "devtools")]
            MixedMessage::Devtools(msg) => self
                .upcast::<WorkerGlobalScope>()
                .handle_devtools_message(msg, cx),
            MixedMessage::Worker(msg) => {
                self.handle_script_event(msg, cx);
            },
            MixedMessage::Control(DedicatedWorkerControlMsg::Exit) => {
                return false;
            },
            MixedMessage::Control(DedicatedWorkerControlMsg::AnimationFrameProviderUnsupported) => {
                self.clear_animation_frame_callbacks_and_unregister();
                self.upcast::<GlobalScope>()
                    .disable_owned_worker_animation_frame_providers();
            },
            MixedMessage::Control(DedicatedWorkerControlMsg::SetNetworkOnlineState(online)) => {
                if self
                    .upcast::<WorkerGlobalScope>()
                    .set_network_online_state(online)
                {
                    self.upcast::<GlobalScope>()
                        .set_network_online_state_on_dedicated_workers(online);
                }
            },
            MixedMessage::AnimationFrameTick(_) => {
                // Step 6.1.2. Run the animation frame callbacks for that
                // DedicatedWorkerGlobalScope, passing in now as the timestamp.
                self.run_the_animation_frame_callbacks(cx);
            },
            MixedMessage::Timer => {},
        }
        true
    }

    /// Step 7.2 of <https://html.spec.whatwg.org/multipage/#report-an-exception>
    pub(crate) fn forward_error_to_worker_object(&self, error_info: ErrorInfo) {
        let _ = self
            .parent_sender
            .send(DedicatedWorkerParentMsg::ForwardError(DedicatedWorkerErrorInfo {
                message: error_info.message,
                filename: error_info.filename,
                lineno: error_info.lineno,
                column: error_info.column,
            }));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dedicatedworkerglobalscope-postmessage>
    fn post_message_impl(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        let data = structuredclone::write(cx, message, Some(transfer))?;
        let global_scope = self.upcast::<GlobalScope>();
        let _ = self
            .parent_sender
            .send(DedicatedWorkerParentMsg::PostMessage {
                origin: global_scope.origin().immutable().clone(),
                data: Box::new(data),
                pipeline_id: global_scope.pipeline_id(),
            });
        Ok(())
    }

    pub(crate) fn browsing_context(&self) -> Option<BrowsingContextId> {
        self.browsing_context
    }

    pub(crate) fn report_csp_violations(&self, violations: Vec<Violation>) {
        let _ = self
            .parent_sender
            .send(DedicatedWorkerParentMsg::ReportCspViolations(violations));
    }

    pub(crate) fn forward_simple_error_at_worker(&self) {
        let _ = self
            .parent_sender
            .send(DedicatedWorkerParentMsg::ForwardSimpleError);
    }
}

/// <https://html.spec.whatwg.org/multipage/#fetch-a-classic-worker-script>
pub(crate) fn fetch_a_classic_worker_script(
    workerscope: &WorkerGlobalScope,
    url_with_blob_lock: UrlWithBlobClaim,
    fetch_client: RequestClient,
    destination: Destination,
    webview_id: Option<WebViewId>,
    referrer: Referrer,
) {
    let policy_container = fetch_client.policy_container.clone();

    // Step 1. Let request be a new request whose URL is url,
    let request = RequestBuilder::new(webview_id, url_with_blob_lock.clone(), referrer)
        // client is fetchClient,
        .client(fetch_client)
        .pipeline_id(Some(workerscope.pipeline_id()))
        // destination is destination,
        .destination(destination)
        // TODO initiator type is "other",
        // mode is "same-origin",
        .mode(RequestMode::SameOrigin)
        // credentials mode is "same-origin",
        .credentials_mode(CredentialsMode::CredentialsSameOrigin)
        // parser metadata is "not parser-inserted",
        .parser_metadata(ParserMetadata::NotParserInserted)
        // and whose use-URL-credentials flag is set.
        .use_url_credentials(true);

    let context = ScriptFetchContext::new(url_with_blob_lock.url(), policy_container);
    let global = workerscope.upcast::<GlobalScope>();
    let task_source = global.task_manager().networking_task_source().to_sendable();
    global.fetch(request, context, task_source);
}

impl DedicatedWorkerGlobalScopeMethods<crate::DomTypeHolder> for DedicatedWorkerGlobalScope {
    /// <https://html.spec.whatwg.org/multipage/#dom-dedicatedworkerglobalscope-name>
    fn Name(&self) -> DOMString {
        self.workerglobalscope.worker_name()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dedicatedworkerglobalscope-postmessage>
    fn PostMessage(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        self.post_message_impl(cx, message, transfer)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dedicatedworkerglobalscope-postmessage>
    fn PostMessage_(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        options: &StructuredSerializeOptions,
    ) -> ErrorResult {
        auto_root!(&in(cx) let guard =
            options
                .transfer
                .iter()
                .map(|js| js.get())
                .collect::<Vec<_>>());
        self.post_message_impl(cx, message, guard)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dedicatedworkerglobalscope-close>
    fn Close(&self) {
        // Step 2
        self.upcast::<WorkerGlobalScope>().close();
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-animationframeprovider-requestanimationframe>
    fn RequestAnimationFrame(
        &self,
        callback: RootedCallback<FrameRequestCallback>,
    ) -> Fallible<u32> {
        self.request_animation_frame(callback)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-animationframeprovider-cancelanimationframe>
    fn CancelAnimationFrame(&self, ident: u32) -> ErrorResult {
        self.cancel_animation_frame(ident)
    }

    // https://html.spec.whatwg.org/multipage/#handler-dedicatedworkerglobalscope-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    // https://html.spec.whatwg.org/multipage/#handler-dedicatedworkerglobalscope-onmessageerror
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);
}

impl HasOrigin for DedicatedWorkerGlobalScope {
    fn origin(&self) -> MutableOrigin {
        self.upcast::<WorkerGlobalScope>().origin()
    }
}
