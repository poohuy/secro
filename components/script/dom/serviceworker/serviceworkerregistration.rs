/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use net_traits::request::Referrer;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::NavigatorBinding::NavigatorMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{ServiceWorkerRegistrationId, WorkerId};
use servo_constellation_traits::{ScopeThings, WorkerScriptLoadOrigin};
use servo_url::ServoUrl;
use uuid::Uuid;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerRegistrationBinding::{
    ServiceWorkerRegistrationMethods, ServiceWorkerUpdateViaCache,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::{ByteString, USVString};
use crate::dom::cookiestoremanager::CookieStoreManager;
use crate::dom::csp::GlobalCspReporting;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::navigationpreloadmanager::NavigationPreloadManager;
use crate::dom::promise::Promise;
use crate::dom::serviceworker::ServiceWorker;
use crate::dom::window::Window;
use crate::dom::workerglobalscope::prepare_workerscope_init;

#[dom_struct]
pub(crate) struct ServiceWorkerRegistration {
    eventtarget: EventTarget,
    active: MutNullableDom<ServiceWorker>,
    installing: MutNullableDom<ServiceWorker>,
    waiting: MutNullableDom<ServiceWorker>,
    navigation_preload: MutNullableDom<NavigationPreloadManager>,
    // Each ServiceWorkerRegistration has an associated CookieStoreManager object.
    // https://cookiestore.spec.whatwg.org/#dom-serviceworkerregistration-cookies
    cookie_manager: MutNullableDom<CookieStoreManager>,
    #[no_trace]
    scope: ServoUrl,
    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-enabled>
    navigation_preload_enabled: Cell<bool>,
    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-header-value>
    navigation_preload_header_value: DomRefCell<ByteString>,
    update_via_cache: Cell<ServiceWorkerUpdateViaCache>,
    uninstalling: Cell<bool>,
    #[no_trace]
    registration_id: ServiceWorkerRegistrationId,
}

impl ServiceWorkerRegistration {
    fn new_inherited(
        scope: ServoUrl,
        registration_id: ServiceWorkerRegistrationId,
    ) -> ServiceWorkerRegistration {
        ServiceWorkerRegistration {
            eventtarget: EventTarget::new_inherited(),
            active: MutNullableDom::new(None),
            installing: MutNullableDom::new(None),
            waiting: MutNullableDom::new(None),
            navigation_preload: MutNullableDom::new(None),
            cookie_manager: MutNullableDom::new(None),
            scope,
            // https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-enabled
            // A service worker registration has an associated navigation preload enabled,
            // which is a boolean. It is initially set to false.
            navigation_preload_enabled: Cell::new(false),
            // https://w3c.github.io/ServiceWorker/#service-worker-registration-navigation-preload-header-value
            // A service worker registration has an associated navigation preload header value,
            // which is a byte sequence. It is initially set to `true`.
            navigation_preload_header_value: DomRefCell::new(ByteString::new(b"true".to_vec())),
            update_via_cache: Cell::new(ServiceWorkerUpdateViaCache::Imports),
            uninstalling: Cell::new(false),
            registration_id,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        scope: ServoUrl,
        registration_id: ServiceWorkerRegistrationId,
    ) -> DomRoot<ServiceWorkerRegistration> {
        reflect_dom_object(
            cx,
            Box::new(ServiceWorkerRegistration::new_inherited(
                scope,
                registration_id,
            )),
            global,
        )
    }

    /// <https://cookiestore.spec.whatwg.org/#subscribe>
    pub(crate) fn scope_url(&self) -> &ServoUrl {
        // Let url be registration's scope URL.
        &self.scope
    }

    pub(crate) fn set_update_via_cache(&self, mode: servo_constellation_traits::WorkerUpdateCache) {
        use servo_constellation_traits::WorkerUpdateCache;
        self.update_via_cache.set(match mode {
            WorkerUpdateCache::All => ServiceWorkerUpdateViaCache::All,
            WorkerUpdateCache::Imports => ServiceWorkerUpdateViaCache::Imports,
            WorkerUpdateCache::None => ServiceWorkerUpdateViaCache::None,
        });
    }

    pub(crate) fn registration_id(&self) -> ServiceWorkerRegistrationId {
        self.registration_id
    }

    /// Does this registration have an active worker?
    pub(crate) fn is_active(&self) -> bool {
        self.active.get().is_some()
    }

    pub(crate) fn set_workers(
        &self,
        installing: Option<&ServiceWorker>,
        waiting: Option<&ServiceWorker>,
        active: Option<&ServiceWorker>,
    ) {
        self.installing.set(installing);
        self.waiting.set(waiting);
        self.active.set(active);
    }

    pub(crate) fn update_worker_slot(
        &self,
        worker: &ServiceWorker,
        state: &servo_constellation_traits::ServiceWorkerState,
    ) {
        use servo_constellation_traits::ServiceWorkerState as State;
        let matches = |slot: &MutNullableDom<ServiceWorker>| {
            slot.get().is_some_and(|w| std::ptr::eq(&*w, worker))
        };
        match state {
            State::Installed if matches(&self.installing) => {
                self.installing.set(None);
                self.waiting.set(Some(worker));
            },
            State::Activating | State::Activated if matches(&self.waiting) => {
                self.waiting.set(None);
                self.active.set(Some(worker));
            },
            State::Redundant => {
                for slot in [&self.installing, &self.waiting, &self.active] {
                    if matches(slot) {
                        slot.set(None);
                    }
                }
            },
            _ => {},
        }
    }

    pub(crate) fn get_navigation_preload_header_value(&self) -> ByteString {
        self.navigation_preload_header_value.borrow().clone()
    }

    pub(crate) fn set_navigation_preload_header_value(&self, value: ByteString) {
        let mut header_value = self.navigation_preload_header_value.borrow_mut();
        *header_value = value;
    }

    pub(crate) fn get_navigation_preload_enabled(&self) -> bool {
        self.navigation_preload_enabled.get()
    }

    pub(crate) fn set_navigation_preload_enabled(&self, flag: bool) {
        self.navigation_preload_enabled.set(flag)
    }

    pub(crate) fn create_scope_things(
        global: &GlobalScope,
        script_url: ServoUrl,
    ) -> Option<ScopeThings> {
        let window = global.downcast::<Window>()?;
        let creator_client = window.worker_script_request_client();
        let creator_csp_reports = if creator_client.policy_container.csp_list.is_some() {
            let client = Trusted::new(global);
            let tasks = global
                .task_manager()
                .dom_manipulation_task_source()
                .to_sendable();
            Some(
                GenericCallback::new(move |message| {
                    if let Ok(violations) = message {
                        let client = client.clone();
                        tasks.queue(task!(report_worker_registration_csp: move |cx| {
                            client.root().report_csp_violations(cx, violations, None, None);
                        }));
                    }
                })
                .ok()?,
            )
        } else {
            None
        };
        let worker_load_origin = WorkerScriptLoadOrigin {
            referrer_url: match global.get_referrer() {
                Referrer::Client(url) => Some(url),
                Referrer::ReferrerUrl(url) => Some(url),
                _ => None,
            },
            referrer_policy: global.get_referrer_policy(),
            pipeline_id: global.pipeline_id(),
        };

        #[cfg(feature = "webgl")]
        let webgl_chan = global.webgl_chan();
        let worker_id = WorkerId(Uuid::new_v4());
        #[cfg(feature = "devtools")]
        let devtools_chan = global.devtools_chan().cloned();
        let init = prepare_workerscope_init(
            global,
            global.is_secure_context(),
            global.origin().immutable().clone(),
            // The constellation sets the partition from its record of the client document.
            None,
            #[cfg(feature = "devtools")]
            None,
            Some(worker_id),
            #[cfg(feature = "webgl")]
            webgl_chan,
        );
        let browsing_context_id = window.window_proxy().browsing_context_id();
        let webview_id = global
            .webview_id()
            .expect("Service worker must have a WebViewId");
        Some(ScopeThings {
            script_url,
            creator_client,
            creator_csp_reports,
            init,
            worker_load_origin,
            #[cfg(feature = "devtools")]
            devtools_chan,
            #[cfg(feature = "devtools")]
            worker_id,
            browsing_context_id,
            webview_id,
        })
    }

    /// <https://w3c.github.io/ServiceWorker/#get-newest-worker-algorithm>
    pub(crate) fn get_newest_worker(&self) -> Option<DomRoot<ServiceWorker>> {
        self.installing
            .get()
            .or_else(|| self.waiting.get())
            .or_else(|| self.active.get())
    }
}

pub(crate) fn longest_prefix_match(stored_scope: &ServoUrl, potential_match: &ServoUrl) -> bool {
    stored_scope.origin() == potential_match.origin() &&
        potential_match.as_str().starts_with(stored_scope.as_str())
}

impl ServiceWorkerRegistrationMethods<crate::DomTypeHolder> for ServiceWorkerRegistration {
    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-installing-attribute>
    fn GetInstalling(&self) -> Option<DomRoot<ServiceWorker>> {
        self.installing.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-update>
    fn Update(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        if let Some(scope) =
            global.downcast::<crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope>()
        {
            scope.registration_operations(cx).schedule_from_worker(
                cx,
                servo_constellation_traits::JobType::Update(self.registration_id),
                scope,
                &promise,
            );
            return promise;
        }
        let Some(worker) = self.get_newest_worker() else {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        };
        let Some(window) = global.downcast::<Window>() else {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        };
        let Some(key) = global.obtain_storage_key(servo_config::pref!(dom_serviceworker_enabled))
        else {
            promise.reject_error(cx, Error::Security(None));
            return promise;
        };
        let container = window.Navigator(cx).ServiceWorker(cx);
        container.schedule_script_job(
            cx,
            servo_constellation_traits::JobType::Update(self.registration_id),
            key,
            self.scope.clone(),
            worker.get_script_url(),
            &promise,
        );
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-unregister>
    fn Unregister(&self, cx: &mut JSContext) -> RootedPromise {
        // Step 1: Let registration be the service worker registration.
        // Note: `self` is the registration.

        // Step 2: Let promise be a new promise.
        let promise = Promise::new(cx, &self.global());

        let global = self.global();
        if let Some(scope) =
            global.downcast::<crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope>()
        {
            scope.registration_operations(cx).schedule_from_worker(
                cx,
                servo_constellation_traits::JobType::Unregister,
                scope,
                &promise,
            );
            return promise;
        }
        let Some(window) = global.downcast::<Window>() else {
            // Worker navigator does not have a service woker container yet.
            promise.resolve_native(cx, &false);
            return promise;
        };
        let service_worker_container = window.Navigator(cx).ServiceWorker(cx);

        // Step 3: Let job be the result of running Create Job with unregister,
        // registration’s storage key, registration’s scope url, null, promise,
        // and this’s relevant settings object.
        // Step 4: Invoke Schedule Job with job.
        // Note: done in the container.
        let Some(storage_key) =
            global.obtain_storage_key(servo_config::pref!(dom_serviceworker_enabled))
        else {
            promise.reject_error(
                cx,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };
        service_worker_container.create_and_schedule_unregister_job(
            cx,
            storage_key,
            self.scope.clone(),
            &promise,
        );

        // Step 5: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-active-attribute>
    fn GetActive(&self) -> Option<DomRoot<ServiceWorker>> {
        self.active.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-waiting-attribute>
    fn GetWaiting(&self) -> Option<DomRoot<ServiceWorker>> {
        self.waiting.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-scope-attribute>
    fn Scope(&self) -> USVString {
        USVString(self.scope.as_str().to_owned())
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-updateviacache>
    fn UpdateViaCache(&self) -> ServiceWorkerUpdateViaCache {
        self.update_via_cache.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-registration-navigationpreload>
    fn NavigationPreload(&self, cx: &mut JSContext) -> DomRoot<NavigationPreloadManager> {
        self.navigation_preload
            .or_init(|| NavigationPreloadManager::new(cx, &self.global(), self))
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-serviceworkerregistration-cookies>
    fn Cookies(&self, cx: &mut JSContext) -> DomRoot<CookieStoreManager> {
        // The cookies getter steps are to return this's associated
        // CookieStoreManager object.
        self.cookie_manager
            .or_init(|| CookieStoreManager::new(cx, &self.global(), self))
    }
}
