/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Select, Sender, unbounded};
#[cfg(feature = "devtools")]
use devtools_traits::{DevtoolsPageInfo, ScriptToDevtoolsControlMsg};
use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::jsval::UndefinedValue;
use js::rust::{CustomAutoRooterGuard, HandleObject, HandleValue};
use net_traits::request::{DedicatedWorkerCreator, NetworkWorkerToken};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_base::id::{PipelineId, WorkerId};
use servo_config::opts;
use servo_constellation_traits::{
    DedicatedWorkerChildMsg, DedicatedWorkerCreationRequest, DedicatedWorkerNetworkIdentity,
    DedicatedWorkerParentMsg, DedicatedWorkerProcessInit, ScriptToConstellationChan,
    ScriptToConstellationMessage, StructuredSerializedData, WorkerScriptLoadOrigin,
};

use script_bindings::reflector::reflect_dom_object_with_proto;

use crate::conversions::Convert;
use crate::dom::abstractworker::SimpleWorkerErrorHandler;
use crate::dom::bindings::codegen::Bindings::MessagePortBinding::StructuredSerializeOptions;
use crate::dom::bindings::codegen::Bindings::WorkerBinding::{
    WorkerMethods, WorkerOptions, WorkerType,
};
use crate::dom::bindings::codegen::UnionTypes::TrustedScriptURLOrUSVString;
use crate::dom::bindings::error::{Error, ErrorInfo, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::dedicatedworkerglobalscope::DedicatedWorkerGlobalScope;
use crate::dom::errorevent::ErrorEvent;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::messageevent::MessageEvent;
use crate::dom::sharedworkerglobalscope::SharedWorkerGlobalScope;
use crate::dom::trustedtypes::trustedscripturl::TrustedScriptURL;
use crate::dom::window::Window;
use crate::dom::workerglobalscope::WorkerGlobalScope;
use crate::messaging::{CommonScriptMsg, ScriptEventLoopSender};
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::ScriptThreadEventCategory::WorkerEvent;
use crate::tasks::task::TaskOnce;
use crate::tasks::task_source::TaskSourceName;
use crate::url::ensure_blob_referenced_by_url_is_kept_alive;

pub(crate) type TrustedWorkerAddress = Trusted<Worker>;

/// <https://html.spec.whatwg.org/multipage/#worker>
#[dom_struct]
pub(crate) struct Worker {
    eventtarget: EventTarget,
    /// Identifier of the dedicated worker process created for this object.
    #[no_trace]
    #[ignore_malloc_size_of = "worker identifier"]
    worker_id: WorkerId,
    /// Constellation channel owned by the creating global.
    #[no_trace = "Constellation channel does not contain JS-managed values"]
    #[ignore_malloc_size_of = "constellation channel"]
    script_to_constellation: ScriptToConstellationChan,
    /// Proxy sender to the serialized dedicated worker runtime.
    #[no_trace]
    #[ignore_malloc_size_of = "generic channel sender"]
    sender: GenericSender<DedicatedWorkerChildMsg>,
    terminated: Cell<bool>,
}

impl Worker {
    fn new_inherited(
        worker_id: WorkerId,
        script_to_constellation: ScriptToConstellationChan,
        sender: GenericSender<DedicatedWorkerChildMsg>,
    ) -> Worker {
        Worker {
            eventtarget: EventTarget::new_inherited(),
            worker_id,
            script_to_constellation,
            sender,
            terminated: Cell::new(false),
        }
    }

    fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        worker_id: WorkerId,
        script_to_constellation: ScriptToConstellationChan,
        sender: GenericSender<DedicatedWorkerChildMsg>,
    ) -> DomRoot<Worker> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Worker::new_inherited(
                worker_id,
                script_to_constellation,
                sender,
            )),
            global,
            proto,
        )
    }

    pub(crate) fn is_terminated(&self) -> bool {
        self.terminated.get()
    }

    pub(crate) fn handle_message(
        address: TrustedWorkerAddress,
        data: StructuredSerializedData,
        cx: &mut JSContext,
    ) {
        let worker = address.root();

        if worker.is_terminated() {
            return;
        }

        let global = worker.global();
        let target = worker.upcast();
        let mut realm = enter_auto_realm(cx, target);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut message = UndefinedValue());
        if let Ok(ports) = structuredclone::read(cx, &global, data, message.handle_mut()) {
            MessageEvent::dispatch_jsval(cx, target, &global, message.handle(), None, None, ports);
        } else {
            // Step 4 of the "port post message steps" of the implicit messageport, fire messageerror.
            MessageEvent::dispatch_error(cx, target, &global);
        }
    }

    pub(crate) fn dispatch_simple_error(
        cx: &mut JSContext,
        address: TrustedWorkerAddress,
    ) {
        let worker = address.root();
        worker.upcast().fire_event(cx, atom!("error"));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dedicatedworkerglobalscope-postmessage>
    fn post_message_impl(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        let data = structuredclone::write(cx, message, Some(transfer))?;
        let global = self.global();

        // NOTE: step 9 of https://html.spec.whatwg.org/multipage/#dom-messageport-postmessage
        // indicates that a nonexistent communication channel should result in a silent error.
        let _ = self.sender.send(DedicatedWorkerChildMsg::PostMessage {
            origin: global.origin().immutable().clone(),
            data: Box::new(data),
            pipeline_id: global.pipeline_id(),
        });
        Ok(())
    }

    fn report_simple_error_to_relay(worker: TrustedWorkerAddress) -> Box<dyn crate::tasks::task::TaskBox> {
        Box::new(SimpleWorkerErrorHandler::new(worker))
    }
}

fn process_worker_creator(global: &GlobalScope) -> Option<DedicatedWorkerCreator> {
    if let Some(context) = global
        .downcast::<WorkerGlobalScope>()
        .and_then(WorkerGlobalScope::network_worker_context_token)
    {
        let manager = global.resource_threads().worker_token?;
        return Some(DedicatedWorkerCreator::Manager { manager, context });
    }
    if let Some(document_token) = global.network_document_token() {
        return Some(DedicatedWorkerCreator::Document(document_token));
    }
    if global.downcast::<DedicatedWorkerGlobalScope>().is_some() {
        return global
            .resource_threads()
            .worker_token
            .map(DedicatedWorkerCreator::Worker);
    }
    None
}

fn legacy_worker_identity(global: &GlobalScope) -> Option<DedicatedWorkerNetworkIdentity> {
    let document_token = global.network_document_token();
    let parent_worker_context = global
        .downcast::<WorkerGlobalScope>()
        .and_then(WorkerGlobalScope::network_worker_context_token);
    let creator_worker_token = global.resource_threads().worker_token;
    if document_token.is_some() {
        Some(DedicatedWorkerNetworkIdentity::Legacy {
            worker_token: NetworkWorkerToken::issue(),
            document_token,
            worker_context_token: None,
            creator_worker_token,
        })
    } else if let Some(context) = parent_worker_context {
        Some(DedicatedWorkerNetworkIdentity::Legacy {
            worker_token: creator_worker_token?,
            document_token: None,
            worker_context_token: Some(NetworkWorkerToken::issue()),
            creator_worker_token: Some(context),
        })
    } else {
        Some(DedicatedWorkerNetworkIdentity::Legacy {
            worker_token: creator_worker_token?,
            document_token: None,
            worker_context_token: None,
            creator_worker_token: None,
        })
    }
}

fn spawn_parent_relay(
    worker: TrustedWorkerAddress,
    receiver: GenericReceiver<DedicatedWorkerParentMsg>,
    pipeline_id: PipelineId,
    event_loop_sender: ScriptEventLoopSender,
    worker_id: WorkerId,
    script_to_constellation: ScriptToConstellationChan,
) -> (Sender<()>, JoinHandle<()>) {
    let (stop_sender, stop_receiver) = unbounded::<()>();
    let relay_handle = thread::Builder::new()
        .name("DedicatedWorkerParentRelay".to_owned())
        .spawn(move || {
            let receiver = receiver.route_preserving_errors();
            let mut select = Select::new();
            let message_index = select.recv(&receiver);
            let stop_index = select.recv(&stop_receiver);
            loop {
                let operation = select.select();
                if operation.index() == message_index {
                    match operation.recv(&receiver) {
                        Ok(Ok(DedicatedWorkerParentMsg::PostMessage { data, .. })) => {
                            let worker = worker.clone();
                            let task = Box::new(task!(post_worker_message: move |cx| {
                                Worker::handle_message(worker, *data, cx);
                            }));
                            let _ = event_loop_sender.send(CommonScriptMsg::Task(
                                WorkerEvent,
                                task,
                                Some(pipeline_id),
                                TaskSourceName::DOMManipulation,
                            ));
                        },
                        Ok(Ok(DedicatedWorkerParentMsg::ForwardError(error_info))) => {
                            let worker = worker.clone();
                            let task = Box::new(task!(forward_error_to_worker_object: move |cx| {
                                let worker = worker.root();
                                let global = worker.global();
                                let error_info = ErrorInfo {
                                    message: error_info.message,
                                    filename: error_info.filename,
                                    lineno: error_info.lineno,
                                    column: error_info.column,
                                };
                                let event = ErrorEvent::new(
                                    cx,
                                    &global,
                                    atom!("error"),
                                    EventBubbles::DoesNotBubble,
                                    EventCancelable::Cancelable,
                                    DOMString::from(error_info.message.as_str()),
                                    DOMString::from(error_info.filename.as_str()),
                                    error_info.lineno,
                                    error_info.column,
                                    HandleValue::null(),
                                );
                                if event.upcast::<Event>().fire(cx, worker.upcast::<EventTarget>()) {
                                    global.report_an_error(cx, error_info, HandleValue::null());
                                }
                            }));
                            let _ = event_loop_sender.send(CommonScriptMsg::Task(
                                WorkerEvent,
                                task,
                                Some(pipeline_id),
                                TaskSourceName::DOMManipulation,
                            ));
                        },
                        Ok(Ok(DedicatedWorkerParentMsg::ForwardSimpleError)) => {
                            let task = Worker::report_simple_error_to_relay(worker.clone());
                            let _ = event_loop_sender.send(CommonScriptMsg::Task(
                                WorkerEvent,
                                task,
                                Some(pipeline_id),
                                TaskSourceName::DOMManipulation,
                            ));
                        },
                        Ok(Ok(DedicatedWorkerParentMsg::ReportCspViolations(violations))) => {
                            let _ = event_loop_sender.send(
                                CommonScriptMsg::ReportCspViolations(pipeline_id, violations),
                            );
                        },
                        Ok(Err(_)) | Err(_) => {
                            let _ = script_to_constellation.send(
                                ScriptToConstellationMessage::TerminateDedicatedWorker(worker_id),
                            );
                            break;
                        },
                    }
                } else if operation.index() == stop_index {
                    let _ = operation.recv(&stop_receiver);
                    break;
                }
            }
        })
        .expect("Failed to spawn dedicated worker parent relay thread");
    (stop_sender, relay_handle)
}

impl WorkerMethods<crate::DomTypeHolder> for Worker {
    /// <https://html.spec.whatwg.org/multipage/#dom-worker>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        script_url: TrustedScriptURLOrUSVString,
        worker_options: &WorkerOptions,
    ) -> Fallible<DomRoot<Worker>> {
        // Step 1: Let compliantScriptURL be the result of invoking the
        // Get Trusted Type compliant string algorithm with TrustedScriptURL,
        // this's relevant global object, scriptURL, "Worker constructor", and "script".
        let compliant_script_url = TrustedScriptURL::get_trusted_type_compliant_string(
            cx,
            global,
            script_url,
            "Worker constructor",
        )?;
        // Step 2. Let outsideSettings be this's relevant settings object.
        // Step 3. Let workerURL be the result of encoding-parsing a URL given compliantScriptURL,
        // relative to outsideSettings.
        let Ok(worker_url) = global
            .encoding_parse_a_url(&compliant_script_url.str())
            .map(|url| ensure_blob_referenced_by_url_is_kept_alive(global, url))
        else {
            // Step 4. If workerURL is failure, then throw a "SyntaxError" DOMException.
            return Err(Error::Syntax(None));
        };
        let Some(worker_url) = worker_url.into_transfer() else {
            return Err(Error::Type(c"Worker URL is not transferable".to_owned()));
        };

        let worker_load_origin = WorkerScriptLoadOrigin {
            referrer_url: match global.get_referrer() {
                net_traits::request::Referrer::Client(url) => Some(url),
                net_traits::request::Referrer::ReferrerUrl(url) => Some(url),
                _ => None,
            },
            referrer_policy: global.get_referrer_policy(),
            pipeline_id: global.pipeline_id(),
        };

        let webview_id = global
            .webview_id()
            .expect("Global object must have a WebViewId");
        let browsing_context = global
            .downcast::<Window>()
            .map(|w| w.window_proxy().browsing_context_id())
            .or_else(|| {
                global
                    .downcast::<DedicatedWorkerGlobalScope>()
                    .and_then(|w| w.browsing_context())
                    .or_else(|| {
                        global
                            .downcast::<SharedWorkerGlobalScope>()
                            .and_then(|w| w.browsing_context())
                    })
            });
        let worker_id = WorkerId::issue();
        let pipeline_id = global.pipeline_id();
        let is_module = matches!(worker_options.type_, WorkerType::Module);
        let worker_name = worker_options.name.to_string();
        let credentials = worker_options.credentials.convert();

        let (to_worker_sender, to_worker_receiver) =
            generic_channel::channel::<DedicatedWorkerChildMsg>()
                .ok_or_else(|| Error::Type(c"Failed to create worker channel".to_owned()))?;
        let (from_worker_sender, from_worker_receiver) =
            generic_channel::channel::<DedicatedWorkerParentMsg>()
                .ok_or_else(|| Error::Type(c"Failed to create worker channel".to_owned()))?;
        let script_to_constellation = global.script_to_constellation_chan();
        let worker = Worker::new(
            cx,
            global,
            proto,
            worker_id,
            script_to_constellation.clone(),
            to_worker_sender.clone(),
        );
        let worker_ref = Trusted::new(&*worker);
        let event_loop_sender = global
            .event_loop_sender()
            .expect("Tried to create a worker in a worker while not handling a message?");
        let (relay_stop_sender, relay_handle) = spawn_parent_relay(
            worker_ref,
            from_worker_receiver,
            pipeline_id,
            event_loop_sender,
            worker_id,
            script_to_constellation.clone(),
        );

        #[cfg(feature = "devtools")]
        let (devtools_sender, devtools_receiver) = {
            let (sender, receiver) = generic_channel::channel().expect("devtools channel");
            (sender, Some(receiver))
        };
        #[cfg(feature = "devtools")]
        let to_devtools_sender = global.devtools_chan().cloned();
        #[cfg(feature = "devtools")]
        let from_devtools_sender = if to_devtools_sender.is_some() {
            let title = format!("Worker for {}", worker_url.url());
            if let Some(browsing_context) = browsing_context
                && let Some(chan) = global.devtools_chan()
            {
                let page_info = DevtoolsPageInfo {
                    title,
                    url: worker_url.url(),
                    is_top_level_global: false,
                    is_service_worker: false,
                };
                let _ = chan.send(ScriptToDevtoolsControlMsg::NewGlobal(
                    (browsing_context, pipeline_id, Some(worker_id), webview_id),
                    devtools_sender.clone(),
                    page_info,
                ));
            }
            Some(devtools_sender.clone())
        } else {
            None
        };

        let origin = global.origin().immutable().clone();
        let network_partition_key = global.network_partition_key();
        let policy_container = global.policy_container();
        let insecure_requests_policy = global.insecure_requests_policy();
        let has_trustworthy_ancestor_origin = global.has_trustworthy_ancestor_origin();
        let is_nested_browsing_context = global.is_nested_browsing_context();
        let inherited_secure_context = Some(global.is_secure_context());
        let upgrade_insecure_navigations_set = global.upgrade_insecure_navigations_set().clone();
        let unminify_js = global.unminify_javascript();
        let online = global.online();
        let referrer = global.get_referrer();
        let animation_frame_provider_supported = global.downcast::<Window>().is_some() ||
            global
                .downcast::<DedicatedWorkerGlobalScope>()
                .is_some_and(|worker| worker.animation_frame_provider_supported());
        #[cfg(feature = "webgl")]
        let webgl_chan = global.webgl_chan();

        let is_multiprocess = opts::get().multiprocess;
        let blob_transfer = is_multiprocess.then(|| worker_url.transfer_guard());
        let runtime_thread = if is_multiprocess {
            let Some(creator) = process_worker_creator(global) else {
                let _ = from_worker_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
                return Err(Error::Type(c"Unable to determine worker creator".to_owned()));
            };
            let error_sender = from_worker_sender.clone();
            let request = DedicatedWorkerCreationRequest {
                worker_id,
                webview_id,
                pipeline_id,
                creator,
                worker_url,
                origin,
                network_partition_key,
                policy_container,
                insecure_requests_policy,
                has_trustworthy_ancestor_origin,
                is_nested_browsing_context,
                is_module,
                worker_name,
                credentials,
                worker_load_origin,
                referrer,
                browsing_context,
                inherited_secure_context,
                upgrade_insecure_navigations_set,
                unminify_js,
                online,
                animation_frame_provider_supported,
                parent_to_worker: to_worker_receiver,
                worker_to_parent: from_worker_sender,
                #[cfg(feature = "devtools")]
                to_devtools_sender,
                #[cfg(feature = "devtools")]
                from_devtools_sender,
                #[cfg(feature = "devtools")]
                devtools_receiver,
                #[cfg(feature = "webgl")]
                webgl_chan,
            };
            let sent = script_to_constellation
                .send(ScriptToConstellationMessage::CreateDedicatedWorker(Box::new(request)))
                .is_ok();
            if sent {
                if let Some(blob_transfer) = blob_transfer {
                    blob_transfer.commit();
                }
            } else {
                let _ = error_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
            }
            drop(error_sender);
            None
        } else {
            let Some(network_identity) = legacy_worker_identity(global) else {
                let _ = from_worker_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
                return Err(Error::Type(c"Unable to determine worker network identity".to_owned()));
            };
            let init = DedicatedWorkerProcessInit {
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
                resource_threads: global.resource_threads().clone(),
                parent_to_worker: to_worker_receiver,
                worker_to_parent: from_worker_sender,
                process_control_receiver: None,
                bootstrap_status: None,
                worker_load_origin,
                referrer,
                browsing_context,
                inherited_secure_context,
                upgrade_insecure_navigations_set,
                unminify_js,
                online,
                animation_frame_provider_supported,
                script_to_constellation_chan: global.script_to_constellation_sender(),
                script_to_embedder_chan: global.script_to_embedder_chan().clone(),
                mem_profiler_chan: global.mem_profiler_chan().clone(),
                time_profiler_chan: global.time_profiler_chan().clone(),
                paint_api: None,
                system_font_service_sender: None,
                namespace_request_sender: None,
                #[cfg(feature = "devtools")]
                to_devtools_sender,
                #[cfg(feature = "devtools")]
                from_devtools_sender,
                #[cfg(feature = "devtools")]
                devtools_receiver,
                #[cfg(feature = "webgl")]
                webgl_chan,
            };
            let handles = DedicatedWorkerGlobalScope::spawn_dedicated_worker_runtime(
                init,
                global.image_cache(),
                Arc::new(global.font_context().new_for_worker()),
            )
            .map_err(|_| Error::Type(c"Failed to spawn worker runtime".to_owned()))?;
            Some(handles.runtime)
        };

        let animation_frame_provider_supported_flag =
            Arc::new(AtomicBool::new(animation_frame_provider_supported));
        global.track_worker(
            worker_id,
            to_worker_sender,
            animation_frame_provider_supported_flag,
            runtime_thread,
            relay_stop_sender,
            relay_handle,
        );

        Ok(worker)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-worker-postmessage>
    fn PostMessage(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        self.post_message_impl(cx, message, transfer)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-worker-postmessage>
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

    /// <https://html.spec.whatwg.org/multipage/#terminate-a-worker>
    fn Terminate(&self) {
        // Step 1
        if self.terminated.replace(true) {
            return;
        }

        // Step 3
        let _ = self.sender.send(DedicatedWorkerChildMsg::Terminate);
        let _ = self
            .script_to_constellation
            .send(ScriptToConstellationMessage::TerminateDedicatedWorker(
                self.worker_id,
            ));
    }

    // https://html.spec.whatwg.org/multipage/#handler-worker-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    // https://html.spec.whatwg.org/multipage/#handler-worker-onmessageerror
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);

    // https://html.spec.whatwg.org/multipage/#handler-workerglobalscope-onerror
    event_handler!(error, GetOnerror, SetOnerror);
}

impl TaskOnce for SimpleWorkerErrorHandler<Worker> {
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    fn run_once(self, cx: &mut JSContext) {
        Worker::dispatch_simple_error(cx, self.addr);
    }
}
