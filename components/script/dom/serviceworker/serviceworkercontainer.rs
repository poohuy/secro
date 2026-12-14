/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::default::Default;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use rustc_hash::FxBuildHasher;
use script_bindings::cell::DomRefCell;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{PipelineId, ServiceWorkerId};
use servo_constellation_traits::{
    Job, JobError, JobResult, JobResultValue, JobType, ScriptToConstellationMessage,
    ServiceWorkerAlgorithm, ServiceWorkerAlgorithmResult, ServiceWorkerClientFrame,
    ServiceWorkerMessageClient, ServiceWorkerRegistrationInfo, StructuredSerializedData,
};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::dom::bindings::codegen::Bindings::NavigatorBinding::NavigatorMethods;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerContainerBinding::{
    RegistrationOptions, ServiceWorkerContainerMethods,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::USVString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::HashMapTracedValues;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::serviceworker::ServiceWorker;
use crate::dom::serviceworkerregistration::ServiceWorkerRegistration;
use crate::dom::types::MessageEvent;
use crate::dom::window::Window;
use crate::dom::{RootedPromise, TracedPromise};
use crate::event_loop::script_thread::ScriptThread;

/// <https://w3c.github.io/ServiceWorker/#serviceworkercontainer>
#[dom_struct]
pub(crate) struct ServiceWorkerContainer {
    eventtarget: EventTarget,
    controller: MutNullableDom<ServiceWorker>,

    /// Pending results for
    /// <https://w3c.github.io/ServiceWorker/#algorithms>
    pending_algorithm_results: DomRefCell<HashMapTracedValues<u64, TracedPromise, FxBuildHasher>>,
    next_request_id: Cell<u64>,

    /// Handler of algorithm results.
    #[no_trace]
    callback: DomRefCell<Option<GenericCallback<ServiceWorkerAlgorithmResult>>>,
}

impl ServiceWorkerContainer {
    fn new_inherited() -> ServiceWorkerContainer {
        ServiceWorkerContainer {
            eventtarget: EventTarget::new_inherited(),
            controller: Default::default(),
            pending_algorithm_results: DomRefCell::new(HashMapTracedValues::new_fx()),
            next_request_id: Cell::new(0),
            callback: Default::default(),
        }
    }

    pub(crate) fn clear_controller(&self, cx: &mut JSContext) {
        if self.controller.get().is_some() {
            self.controller.set(None);
            self.upcast::<EventTarget>()
                .fire_event(cx, stylo_atoms::Atom::from("controllerchange"));
        }
    }

    pub(crate) fn set_initial_controller(
        &self,
        cx: &mut JSContext,
        info: servo_constellation_traits::ServiceWorkerController,
    ) {
        let global = self.global();
        let worker =
            global.get_serviceworker(cx, &info.worker.script_url, &info.scope, info.worker.id);
        worker.set_state(info.worker.state);
        self.controller.set(Some(&worker));
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<ServiceWorkerContainer> {
        reflect_dom_object(
            cx,
            Box::new(ServiceWorkerContainer::new_inherited()),
            global,
        )
    }

    /// <https://w3c.github.io/ServiceWorker/#reject-job-promise>
    /// <https://w3c.github.io/ServiceWorker/#resolve-job-promise>
    fn handle_job_result(&self, cx: &mut JSContext, result: JobResult, promise: &RootedPromise) {
        let global = self.global();
        match result {
            // <https://w3c.github.io/ServiceWorker/#reject-job-promise>
            // Step 2.2: Queue a task, on equivalentJob’s client’s responsible event loop
            // using the DOM manipulation task source,
            // to reject equivalentJob’s job promise with a new exception with errorData,
            // in equivalentJob’s client’s Realm.
            // Note: we are in the task already.
            JobResult::RejectPromise(error) => match error {
                JobError::InvalidState => promise.reject_error(cx, Error::InvalidState(None)),
                JobError::TypeError => {
                    promise.reject_error(
                        cx,
                        Error::Type(c"Service Worker operation failed".to_owned()),
                    );
                },
                JobError::SecurityError => {
                    promise.reject_error(cx, Error::Security(None));
                },
            },
            // <https://w3c.github.io/ServiceWorker/#resolve-job-promise>
            JobResult::ResolvePromise(value) => {
                match value {
                    JobResultValue::Unregister(success) => {
                        promise.resolve_native(cx, &success);
                    },
                    JobResultValue::Register(value) => {
                        let registration = global.get_serviceworker_registration(cx, value);

                        // TODO Step 2.3: Else, set convertedValue to value, in equivalentJob’s client’s Realm.

                        // Step 2.4: Resolve equivalentJob’s job promise with convertedValue.
                        promise.resolve_native(cx, &*registration);
                    },
                }
            },
        }
    }

    /// Continuation of the parallel steps from
    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-getregistration>
    fn handle_match_registration_result(
        &self,
        cx: &mut JSContext,
        registration_info: Option<ServiceWorkerRegistrationInfo>,
        promise: &RootedPromise,
    ) {
        // Step 8.1 Let registration be the result of running Match Service Worker Registration given storage key and clientURL.
        // Note: the `registration_info` argument is the result from the parallel algorithm run.

        // Step 8.2: If registration is null, resolve promise with undefined and abort these steps.
        let Some(info) = registration_info else {
            promise.resolve_native(cx, &());
            return;
        };

        // Step 8.3: Resolve promise with the result of getting the service worker registration object
        // that represents registration in promise’s relevant settings object.
        let registration = self.global().get_serviceworker_registration(cx, info);
        promise.resolve_native(cx, &*registration);
    }

    fn handle_algorithm_result(&self, cx: &mut JSContext, result: ServiceWorkerAlgorithmResult) {
        match result {
            ServiceWorkerAlgorithmResult::Job(request_id, job_result) => {
                let promise = self
                    .pending_algorithm_results
                    .borrow_mut()
                    .remove(&request_id)
                    .map(|promise| promise.root(cx));
                let Some(promise) = promise else {
                    return;
                };
                self.handle_job_result(cx, job_result, &promise);
            },
            ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistration(
                request_id,
                registration_info,
            ) => {
                let promise = self
                    .pending_algorithm_results
                    .borrow_mut()
                    .remove(&request_id)
                    .map(|promise| promise.root(cx));
                let Some(promise) = promise else {
                    return;
                };
                self.handle_match_registration_result(cx, registration_info, &promise);
            },
        }
    }

    pub(crate) fn message_client(
        &self,
        window: &Window,
        worker_id: ServiceWorkerId,
        script_url: ServoUrl,
        scope_url: ServoUrl,
    ) -> Result<ServiceWorkerMessageClient, Error> {
        let document = window.Document();
        let client_id = document.service_worker_client_id();
        let pipeline_id = document.pipeline_id();
        let tasks = self
            .global()
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let reply = GenericCallback::new(move |result: Result<StructuredSerializedData, _>| {
            let Ok(data) = result else { return };
            let script = script_url.clone();
            let scope = scope_url.clone();
            tasks.queue(task!(deliver_service_worker_reply: move |cx| {
                Self::deliver_worker_reply(cx, pipeline_id, client_id, worker_id, script, scope, data);
            }));
        }).map_err(|_| Error::Type(c"Failed to create service worker client channel".to_owned()))?;
        let frame = if !window.is_top_level() {
            ServiceWorkerClientFrame::Nested
        } else if window.window_proxy().is_auxiliary() {
            ServiceWorkerClientFrame::Auxiliary
        } else {
            ServiceWorkerClientFrame::TopLevel
        };
        Ok(ServiceWorkerMessageClient {
            id: client_id,
            url: window.as_global_scope().creation_url(),
            frame,
            reply,
        })
    }

    fn deliver_worker_reply(
        cx: &mut JSContext,
        pipeline: PipelineId,
        client_id: uuid::Uuid,
        worker: ServiceWorkerId,
        script: ServoUrl,
        scope: ServoUrl,
        data: StructuredSerializedData,
    ) {
        use crate::dom::bindings::codegen::UnionTypes::WindowProxyOrMessagePortOrServiceWorker;
        use crate::dom::event::Event;
        let Some(document) = ScriptThread::find_document(pipeline) else {
            return;
        };
        let origin = script.origin();
        if !document.is_fully_active() ||
            document.service_worker_client_id() != client_id ||
            document.origin().immutable() != &origin
        {
            return;
        }
        let window = document.window();
        let global = window.as_global_scope();
        let container = window.Navigator(cx).ServiceWorker(cx);
        let source = global.get_serviceworker(cx, &script, &scope, worker);
        rooted!(&in(cx) let mut value = UndefinedValue());
        if let Ok(ports) = structuredclone::read(cx, global, data, value.handle_mut()) {
            let event = MessageEvent::new(
                cx,
                global,
                atom!("message"),
                false,
                false,
                value.handle(),
                origin.ascii_serialization().into(),
                Some(&WindowProxyOrMessagePortOrServiceWorker::ServiceWorker(
                    source,
                )),
                Default::default(),
                ports,
            );
            event.upcast::<Event>().fire(cx, container.upcast());
        } else {
            MessageEvent::dispatch_error(cx, container.upcast(), global);
        }
    }

    /// Setup the callback to the backend service, if this hasn't been done already.
    fn get_or_setup_callback(
        &self,
        promise: &RootedPromise,
    ) -> (u64, GenericCallback<ServiceWorkerAlgorithmResult>) {
        let request_id = self.next_request_id.get();
        self.next_request_id.set(
            request_id
                .checked_add(1)
                .expect("Service Worker request ID overflow"),
        );
        self.pending_algorithm_results
            .borrow_mut()
            .insert(request_id, promise.to_traced());
        if let Some(cb) = self.callback.borrow().as_ref() {
            return (request_id, cb.clone());
        }

        let global = self.global();
        let response_listener = Trusted::new(self);

        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let response_listener = response_listener.clone();
            let response = match message {
                Ok(inner) => inner,
                Err(err) => {
                    return error!(
                        "Error in Service worker algorithm result handlings {:?}.",
                        err
                    );
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let container = response_listener.root();
                container.handle_algorithm_result(cx, response)
            }));
        })
        .expect("Could not create callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        (request_id, callback)
    }

    /// Continuation for
    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-unregister>
    pub(crate) fn schedule_from_worker(
        &self,
        cx: &mut JSContext,
        kind: JobType,
        worker: &crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope,
        promise: &RootedPromise,
    ) {
        let global = self.global();
        let (request_id, reply) = self.get_or_setup_callback(promise);
        let job = Job::create_job(
            request_id,
            kind,
            worker.scope_url(),
            reply,
            global.creation_url(),
            None,
            global.origin().immutable().clone(),
        );
        if !worker.send_registration_job(job, global.request_client(None)) {
            self.pending_algorithm_results
                .borrow_mut()
                .remove(&request_id);
            promise.reject_error(
                cx,
                Error::Type(c"Service Worker manager unavailable".to_owned()),
            );
        }
    }

    pub(crate) fn schedule_script_job(
        &self,
        cx: &mut JSContext,
        kind: JobType,
        storage_key: ImmutableOrigin,
        scope: ServoUrl,
        script_url: ServoUrl,
        promise: &RootedPromise,
    ) {
        let global = self.global();
        let Some(scope_things) =
            ServiceWorkerRegistration::create_scope_things(&global, script_url)
        else {
            promise.reject_error(
                cx,
                Error::Type(c"Failed to prepare the Service Worker registration".to_owned()),
            );
            return;
        };
        let (request_id, result_handler) = self.get_or_setup_callback(promise);
        let job = Job::create_job(
            request_id,
            kind,
            scope,
            result_handler,
            global.creation_url(),
            Some(scope_things),
            storage_key,
        );

        // B: Step 14: schedule job.
        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::StartRegister(job),
            ))
            .is_err()
        {
            self.pending_algorithm_results
                .borrow_mut()
                .remove(&request_id);
            promise.reject_error(
                cx,
                Error::Type(c"Failed to register a ServiceWorker".to_owned()),
            );
        }

        // A: Step 7
    }

    pub(crate) fn create_and_schedule_unregister_job(
        &self,
        cx: &mut JSContext,
        storage_key: ImmutableOrigin,
        scope: ServoUrl,
        promise: &RootedPromise,
    ) {
        let global = self.global();
        let (request_id, result_handler) = self.get_or_setup_callback(promise);

        // Step 3: Let job be the result of running Create Job with unregister,
        // registration’s storage key, registration’s scope url, null, promise,
        // and this’s relevant settings object.
        let job = Job::create_job(
            request_id,
            JobType::Unregister,
            scope,
            result_handler,
            global.creation_url(),
            None,
            storage_key,
        );

        // Step 4: Invoke Schedule Job with job.
        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::Unregister(job),
            ))
            .is_err()
        {
            self.pending_algorithm_results
                .borrow_mut()
                .remove(&request_id);

            promise.reject_error(
                cx,
                Error::Type(c"Failed to unregister a ServiceWorker".to_owned()),
            );
        }
    }
}

impl ServiceWorkerContainerMethods<crate::DomTypeHolder> for ServiceWorkerContainer {
    /// <https://w3c.github.io/ServiceWorker/#service-worker-container-controller-attribute>
    fn GetController(&self) -> Option<DomRoot<ServiceWorker>> {
        self.controller.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-register> - A
    /// and <https://w3c.github.io/ServiceWorker/#start-register> - B
    fn Register(
        &self,
        realm: &mut CurrentRealm,
        script_url: USVString,
        options: &RegistrationOptions,
    ) -> RootedPromise {
        // A: Step 2.
        let global = self.global();

        // A: Step 1
        let promise = Promise::new_in_realm(realm);
        let USVString(ref script_url) = script_url;

        // A: Step 3
        let api_base_url = global.api_base_url();
        let mut script_url = match api_base_url.join(script_url) {
            Ok(url) => url,
            Err(_) => {
                // B: Step 1
                promise.reject_error(realm, Error::Type(c"Invalid script URL".to_owned()));
                return promise;
            },
        };

        // A: Step 4-5
        let mut scope = match options.scope {
            Some(ref scope) => {
                let USVString(inner_scope) = scope;
                match api_base_url.join(inner_scope) {
                    Ok(url) => url,
                    Err(_) => {
                        promise.reject_error(realm, Error::Type(c"Invalid scope URL".to_owned()));
                        return promise;
                    },
                }
            },
            None => script_url.join("./").unwrap(),
        };

        script_url.set_fragment(None);
        scope.set_fragment(None);

        // A: Step 6 -> invoke B.

        if !script_url.is_service_worker_url() || !scope.is_service_worker_url() {
            promise.reject_error(
                realm,
                Error::Type(c"Invalid Service Worker script or scope URL".to_owned()),
            );
            return promise;
        }

        // B: Step 8 - 13

        // Step 10: Let storage key be the result of running obtain a storage key given client.
        let Some(storage_key) =
            global.obtain_storage_key(servo_config::pref!(dom_serviceworker_enabled))
        else {
            promise.reject_error(
                realm,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };

        if options.type_ !=
            crate::dom::bindings::codegen::Bindings::WorkerBinding::WorkerType::Classic
        {
            promise.reject_error(
                realm,
                Error::Type(c"Module service workers are unsupported".to_owned()),
            );
            return promise;
        }
        use servo_constellation_traits::WorkerUpdateCache;

        use crate::dom::bindings::codegen::Bindings::ServiceWorkerRegistrationBinding::ServiceWorkerUpdateViaCache;
        let cache = match options.updateViaCache {
            ServiceWorkerUpdateViaCache::All => WorkerUpdateCache::All,
            ServiceWorkerUpdateViaCache::Imports => WorkerUpdateCache::Imports,
            ServiceWorkerUpdateViaCache::None => WorkerUpdateCache::None,
        };
        self.schedule_script_job(
            realm,
            JobType::Register(cache),
            storage_key,
            scope,
            script_url,
            &promise,
        );
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#navigator-service-worker-getRegistration>
    fn GetRegistration(&self, realm: &mut CurrentRealm, client_url: USVString) -> RootedPromise {
        // Step 1: Let client be this’s service worker client.
        let global = self.global();

        // Step 7: Let promise be a new promise.
        // Note: done here so it can be used to handle failure of the below steps.
        let promise = Promise::new_in_realm(realm);

        // Step 2: Let client storage key be the result of running obtain a storage key given client.
        let Some(storage_key) =
            global.obtain_storage_key(servo_config::pref!(dom_serviceworker_enabled))
        else {
            promise.reject_error(
                realm,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };

        // Step 3: Let clientURL be the result of parsing clientURL with this’s relevant settings object’s API base URL.
        let mut client_url = match global.api_base_url().join(&client_url.0) {
            Ok(url) => url,
            Err(_) => {
                // Step 4: If clientURL is failure, return a promise rejected with a TypeError.
                promise.reject_error(realm, Error::Type(c"Failed to parse clientURL".to_owned()));
                return promise;
            },
        };

        // Step 5: Set clientURL’s fragment to null.
        client_url.set_fragment(None);

        // Step 6: If the origin of clientURL is not client’s origin, return a promise rejected with a "SecurityError" DOMException.
        if &client_url.origin() != global.origin().immutable() {
            promise.reject_error(realm, Error::Security(None));
            return promise;
        }

        let (request_id, result_handler) = self.get_or_setup_callback(&promise);

        // Step 8: Run the following substeps in parallel:
        // Note: continues in parallel in the service worker manager,
        // by way of the constellation.
        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistration {
                    request_id,
                    client_url,
                    storage_key,
                    result_handler,
                },
            ))
            .is_err()
        {
            self.pending_algorithm_results
                .borrow_mut()
                .remove(&request_id);
            promise.reject_error(
                realm,
                Error::Type(c"Failed to send MatchServiceWorkerRegistration algorithm".to_owned()),
            );
        }

        // Step 9: Return promise.
        promise
    }

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-onmessage>
    event_handler!(
        controllerchange,
        GetOncontrollerchange,
        SetOncontrollerchange
    );
    event_handler!(message, GetOnmessage, SetOnmessage);

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-onmessageerror>
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);
}
