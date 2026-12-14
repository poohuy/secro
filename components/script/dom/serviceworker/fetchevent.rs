/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::{HandleObject, HandleValue};
use net_traits::service_worker::{WorkerFetch, WorkerFetchReply};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_base::generic_channel::GenericCallback;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::ExtendableEventBinding::ExtendableEventMethods;
use crate::dom::bindings::codegen::Bindings::FetchEventBinding::{
    FetchEventInit, FetchEventMethods,
};
use crate::dom::bindings::conversions::{ConversionResult, FromJSValConvertible};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::extendableevent::ExtendableEvent;
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::request::Request;
use crate::dom::response::Response;
use crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope;

#[dom_struct]
pub(crate) struct FetchEvent {
    event: ExtendableEvent,
    request: Dom<Request>,
    responded: Cell<bool>,
    #[no_trace]
    reply: DomRefCell<Option<GenericCallback<WorkerFetchReply>>>,
}

impl FetchEvent {
    fn new(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        request: &Request,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                event: ExtendableEvent::new_inherited(),
                request: Dom::from_ref(request),
                responded: Cell::new(false),
                reply: Default::default(),
            }),
            worker,
            proto,
        )
    }

    pub(crate) fn dispatch(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        fetch: WorkerFetch,
    ) {
        let Ok(request) = Request::for_worker_fetch(cx, worker.upcast(), &fetch) else {
            let _ = fetch.reply.send(WorkerFetchReply::Failed);
            return;
        };
        let event = Self::new(cx, worker, None, &request);
        *event.reply.borrow_mut() = Some(fetch.reply);
        event
            .upcast::<Event>()
            .init_event(Atom::from("fetch"), false, true);
        event.upcast::<Event>().fire(cx, worker.upcast());
        if !event.responded.get() &&
            let Some(reply) = event.reply.borrow_mut().take()
        {
            let _ = reply.send(if event.upcast::<Event>().DefaultPrevented() {
                WorkerFetchReply::Failed
            } else {
                WorkerFetchReply::Network
            });
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct SettleResponse {
    event: Dom<FetchEvent>,
    rejected: bool,
}

impl Callback for SettleResponse {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let Some(reply) = self.event.reply.borrow_mut().take() else {
            return;
        };
        let global = self.event.global();
        let result = if !self.rejected &&
            let Some(worker) = global.downcast::<ServiceWorkerGlobalScope>() &&
            let Ok(ConversionResult::Success(response)) =
                DomRoot::<Response>::from_jsval(cx, value, ()) &&
            let Some(response) = response.worker_response(cx, worker)
        {
            WorkerFetchReply::Response(Box::new(response))
        } else {
            WorkerFetchReply::Failed
        };
        let _ = reply.send(result);
    }
}

impl FetchEventMethods<crate::DomTypeHolder> for FetchEvent {
    fn Constructor(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &FetchEventInit,
    ) -> DomRoot<Self> {
        let event = Self::new(cx, worker, proto, &init.request);
        event.upcast::<Event>().init_event(
            Atom::from(type_),
            init.parent.parent.bubbles,
            init.parent.parent.cancelable,
        );
        event
    }

    fn Request(&self) -> DomRoot<Request> {
        DomRoot::from_ref(&*self.request)
    }

    fn RespondWith(&self, cx: &mut CurrentRealm, promise: &Promise) -> ErrorResult {
        let event = self.upcast::<Event>();
        if !event.dispatching() || self.reply.borrow().is_none() || self.responded.get() {
            return Err(Error::InvalidState(None));
        }
        self.event.WaitUntil(cx, promise)?;
        self.responded.set(true);
        event.StopImmediatePropagation();
        let handler = PromiseNativeHandler::new(
            cx,
            &self.global(),
            Some(Box::new(SettleResponse {
                event: Dom::from_ref(self),
                rejected: false,
            })),
            Some(Box::new(SettleResponse {
                event: Dom::from_ref(self),
                rejected: true,
            })),
        );
        promise.append_native_handler(cx, &handler);
        Ok(())
    }

    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
