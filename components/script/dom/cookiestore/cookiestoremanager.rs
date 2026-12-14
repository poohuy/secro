/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use net_traits::{CookieSubscription, CookieSubscriptionOperation};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use servo_base::generic_channel::GenericCallback;
use servo_constellation_traits::{RegistrationCookieRequest, ScriptToConstellationMessage};
use servo_url::ServoUrl;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::CookieStoreBinding::CookieStoreGetOptions;
use crate::dom::bindings::codegen::Bindings::CookieStoreManagerBinding::CookieStoreManagerMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::TrustedPromise;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::USVString;
use crate::dom::cookiestore::cookiestore::CookieStore;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::serviceworker::serviceworkerregistration::{
    ServiceWorkerRegistration, longest_prefix_match,
};

/// <https://cookiestore.spec.whatwg.org/#cookie-store-manager-interface>
#[dom_struct]
pub(crate) struct CookieStoreManager {
    reflector_: Reflector,
    // A CookieStoreManager has an associated registration which is a service worker registration.
    serviceworker_registration: Dom<ServiceWorkerRegistration>,
}

impl CookieStoreManager {
    fn new_inherited(registration: &ServiceWorkerRegistration) -> CookieStoreManager {
        // Each ServiceWorkerRegistration has an associated CookieStoreManager
        // object. The CookieStoreManager's registration is equal to the
        // ServiceWorkerRegistration's service worker registration.
        CookieStoreManager {
            reflector_: Reflector::new(),
            serviceworker_registration: Dom::from_ref(registration),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        registration: &ServiceWorkerRegistration,
    ) -> DomRoot<CookieStoreManager> {
        // The cookies getter steps are to return this's associated
        // CookieStoreManager object.
        reflect_dom_object(cx, Box::new(Self::new_inherited(registration)), global)
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-cookiestoremanager-subscribe>
    fn normalize_subscription(
        &self,
        subscription: CookieStoreGetOptions,
    ) -> Result<CookieSubscription, Error> {
        // Step 4.2.1. Let name be null.
        let name = subscription
            .name
            .as_ref()
            // Step 4.2.2. If entry["name"] exists:
            // Step 4.2.2.1. Set name to entry["name"].
            // Step 4.2.2.2. Normalize name.
            .map(CookieStore::normalize);

        // Step 4.2.3. Let url be registration's scope URL.
        let mut url = self.serviceworker_registration.scope_url().clone();
        // Step 4.2.4. If entry["url"] exists, then set url to the result of
        // parsing entry["url"] with settings' API base URL.
        if let Some(entry_url) = subscription.url {
            url = ServoUrl::parse_with_base(Some(&self.global().get_url()), &entry_url.0)
                .map_err(|_| Error::Type(c"Invalid cookie subscription URL".to_owned()))?;
        }

        // Step 4.2.5. If url is failure or url does not start with
        // registration's scope URL, reject p with a TypeError and abort these
        // steps.
        if !longest_prefix_match(self.serviceworker_registration.scope_url(), &url) {
            return Err(Error::Type(
                c"Cookie subscription URL is outside the scope".to_owned(),
            ));
        }

        // Step 4.2.6. Let subscription be the cookie change subscription
        // (name, url).
        Ok(CookieSubscription { name, url })
    }

    fn request(
        &self,
        cx: &mut JSContext,
        operation: CookieSubscriptionOperation,
        invalid_option: bool,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let get = matches!(&operation, CookieSubscriptionOperation::Get);
        let pending = TrustedPromise::from(&promise);
        let tasks = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(reply) = GenericCallback::new_once(
            move |result: Result<Result<Vec<CookieSubscription>, ()>, _>| {
                tasks.queue(task!(cookie_subscriptions: move |cx| {
                    let promise = pending.root(cx);
                    match result.ok().and_then(Result::ok) {
                        Some(_) if invalid_option => promise.reject_error(cx, Error::Type(c"Invalid cookie subscription URL".to_owned())),
                        Some(items) if get => {
                            let items: Vec<_> = items.into_iter().map(|item| CookieStoreGetOptions {
                                name: item.name.map(USVString),
                                url: Some(USVString(item.url.as_str().to_owned())),
                            }).collect();
                            promise.resolve_native(cx, &items);
                        },
                        Some(_) => promise.resolve_native(cx, &UndefinedValue()),
                        None => promise.reject_error(cx, Error::InvalidState(None)),
                    }
                }));
            },
        ) else {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        };
        let registration = &self.serviceworker_registration;
        let request = RegistrationCookieRequest {
            scope: registration.scope_url().clone(),
            registration: registration.registration_id(),
            operation,
            reply,
        };
        if global
            .script_to_constellation_chan()
            .send(
                ScriptToConstellationMessage::RegistrationCookieSubscriptions(
                    global.network_document_token(),
                    Box::new(request),
                ),
            )
            .is_err()
        {
            promise.reject_error(cx, Error::InvalidState(None));
        }
        promise
    }

    fn modify(
        &self,
        cx: &mut JSContext,
        options: Vec<CookieStoreGetOptions>,
        operation: fn(Vec<CookieSubscription>) -> CookieSubscriptionOperation,
    ) -> RootedPromise {
        // The standard applies each preceding valid entry before rejecting an invalid one.
        let mut items = Vec::new();
        for option in options {
            match self.normalize_subscription(option) {
                Ok(item) => items.push(item),
                Err(_) => return self.request(cx, operation(items), true),
            }
        }
        self.request(cx, operation(items), false)
    }
}

impl CookieStoreManagerMethods<crate::DomTypeHolder> for CookieStoreManager {
    /// <https://cookiestore.spec.whatwg.org/#dom-cookiestoremanager-subscribe>
    fn Subscribe(
        &self,
        cx: &mut JSContext,
        subscriptions: Vec<CookieStoreGetOptions>,
    ) -> RootedPromise {
        self.modify(cx, subscriptions, CookieSubscriptionOperation::Subscribe)
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-cookiestoremanager-getsubscriptions>
    fn GetSubscriptions(&self, cx: &mut JSContext) -> RootedPromise {
        self.request(cx, CookieSubscriptionOperation::Get, false)
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-cookiestoremanager-unsubscribe>
    fn Unsubscribe(
        &self,
        cx: &mut JSContext,
        subscriptions: Vec<CookieStoreGetOptions>,
    ) -> RootedPromise {
        self.modify(cx, subscriptions, CookieSubscriptionOperation::Unsubscribe)
    }
}
