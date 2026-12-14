/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::GenericCallback;
use storage_traits::cache_storage::{
    CacheStorageError, CacheStorageThreadMessage, CacheStorageThreadResponse,
};

use crate::dom::bindings::codegen::Bindings::CacheStorageBinding::CacheStorageMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;
use crate::dom::serviceworker::cache::Cache;
use crate::dom::{Promise, RootedPromise};

/// <https://w3c.github.io/ServiceWorker/#cachestorage>
#[dom_struct]
pub(crate) struct CacheStorage {
    reflector_: Reflector,
}

impl CacheStorage {
    fn new_inherited() -> CacheStorage {
        CacheStorage {
            reflector_: Reflector::new(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<CacheStorage> {
        reflect_dom_object(cx, Box::new(CacheStorage::new_inherited()), global)
    }

    fn response_callback(
        &self,
        promise: &RootedPromise,
    ) -> GenericCallback<CacheStorageThreadResponse> {
        let listener = Trusted::new(self);
        let promise = TrustedPromise::from(promise);
        let source = self
            .global()
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        GenericCallback::new_once(move |message| {
            source.queue(task!(cache_response: move |cx| {
                let promise = promise.root(cx);
                listener.root().handle_response(cx, &promise, message.ok());
            }));
        })
        .expect("Could not create cache response channel")
    }

    fn handle_response(
        &self,
        cx: &mut JSContext,
        promise: &RootedPromise,
        response: Option<CacheStorageThreadResponse>,
    ) {
        let response = match response {
            Some(response) => response,
            None => {
                promise.reject_error(
                    cx,
                    Error::Operation(Some("No response from CacheStorage backend.".to_string())),
                );
                return;
            },
        };
        match response {
            // <https://w3c.github.io/ServiceWorker/#cache-storage-has>
            // the steps resolving the promise with the result.
            // Note: spec forgets to queue a task see <https://github.com/w3c/ServiceWorker/issues/1831>
            CacheStorageThreadResponse::HasCacheResult(result) => {
                let Ok(has_cache) = result else {
                    promise.reject_error(
                        cx,
                        Error::Operation(Some(
                            result
                                .err()
                                .unwrap_or_else(|| "HasCacheResult error".to_string()),
                        )),
                    );
                    return;
                };
                // Step 2.1:For each key → value of the relevant name to cache map:
                // Step 2.1.1: If cacheName matches key, resolve promise with true and abort these steps.
                // Step 2.2: Resolve promise with false.
                // Note: promise resolved with the result obtained in parallel.
                promise.resolve_native(cx, &has_cache);
            },
            // <https://w3c.github.io/ServiceWorker/#cache-storage-open>
            // the steps resolving the promise with the result.
            CacheStorageThreadResponse::OpenCacheResult { result, cache_name } => {
                if let Err(error) = result {
                    let error = match error {
                        CacheStorageError::QuotaExceeded => Error::QuotaExceeded {
                            quota: None,
                            requested: None,
                        },
                        CacheStorageError::Internal(message) => Error::Operation(Some(message)),
                    };
                    promise.reject_error(cx, error);
                    return;
                }
                // Resolve promise with a new Cache object that represents value.
                let cache = Cache::new(cx, &self.global(), DOMString::from(cache_name));
                promise.resolve_native(cx, &cache);
            },
            // <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
            CacheStorageThreadResponse::DeleteCacheResult(result) => {
                let Ok(deleted) = result else {
                    promise.reject_error(
                        cx,
                        Error::Operation(Some(
                            result
                                .err()
                                .unwrap_or_else(|| "DeleteCacheResult error".to_string()),
                        )),
                    );
                    return;
                };
                promise.resolve_native(cx, &deleted);
            },
            // <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
            CacheStorageThreadResponse::CacheNames(cache_keys) => {
                // Step 2.2: Resolve promise with cacheKeys.
                match cache_keys {
                    Ok(names) => promise.resolve_native(cx, &names),
                    Err(err) => promise.reject_error(cx, Error::Operation(Some(err))),
                }
            },
            CacheStorageThreadResponse::KeysResult(_) => debug_assert!(
                false,
                "Unexpected KeysResult response in CacheStorage handle_response."
            ),
        }
    }
}

impl CacheStorageMethods<crate::DomTypeHolder> for CacheStorage {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn Has(&self, cx: &mut JSContext, cache_name: DOMString) -> RootedPromise {
        let global = self.global();

        // Step 1: Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 2: Run the following substeps in parallel:
        let callback = self.response_callback(&promise);
        let origin = global.origin().immutable().clone();
        if global
            .script_to_constellation_chan()
            .send_cache(CacheStorageThreadMessage::HasCache {
                cache_name: cache_name.to_string(),
                callback,
                origin,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-open>
    fn Open(&self, cx: &mut JSContext, cache_name: DOMString) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 2: Run the following substeps in parallel:
        let callback = self.response_callback(&promise);
        let origin = global.origin().immutable().clone();
        if global
            .script_to_constellation_chan()
            .send_cache(CacheStorageThreadMessage::OpenCache {
                cache_name: cache_name.to_string(),
                callback,
                origin,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        // Step 3: Return promise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn Delete(&self, cx: &mut JSContext, cache_name: DOMString) -> RootedPromise {
        // Step 1: Let promise be the result of running the algorithm specified in has(cacheName) method with cacheName.
        // Step 2: Return the result of reacting to promise with a fulfillment handler that,
        // when called with argument cacheExists, performs the following substeps:
        // Step 2.1: If cacheExists is false, then
        // Step 2.1.1: Return false.
        // Note: we skip the promise, and will run the equivalent steps directly in the backend.

        // Step 2.2: Let cacheJobPromise be a new promise.
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 3: Run the following substeps in parallel:
        let callback = self.response_callback(&promise);
        let origin = global.origin().immutable().clone();
        if global
            .script_to_constellation_chan()
            .send_cache(CacheStorageThreadMessage::DeleteCache {
                cache_name: cache_name.to_string(),
                callback,
                origin,
            })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        // Step 4: Return cacheJobPromise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn Keys(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();

        // Step 1: Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 2: Run the following substeps in parallel:
        let origin = global.origin().immutable().clone();
        let callback = self.response_callback(&promise);
        if global
            .script_to_constellation_chan()
            .send_cache(CacheStorageThreadMessage::CacheNames { origin, callback })
            .is_err()
        {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_string())),
            );
            return promise;
        }

        // Step 3: Return promise.
        promise
    }
}
