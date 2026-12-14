/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::atomic::Ordering;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::{HandleObject, HandleValue};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_constellation_traits::ServiceWorkerLifecycleEvent;
use stylo_atoms::Atom;

use super::serviceworker_manager::WorkerLifecycleTask;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::ExtendableEventBinding::{
    ExtendableEventInit, ExtendableEventMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope;
use crate::runtime::job_queue::MicrotaskRunnable;

// https://w3c.github.io/ServiceWorker/#extendable-event
#[dom_struct]
pub(crate) struct ExtendableEvent {
    event: Event,
    extensions: Cell<usize>,
    #[no_trace]
    lifecycle: DomRefCell<Option<WorkerLifecycleTask>>,
    rejected: Cell<bool>,
}

impl ExtendableEvent {
    pub(crate) fn new_inherited() -> ExtendableEvent {
        ExtendableEvent {
            event: Event::new_inherited(),
            extensions: Cell::new(0),
            lifecycle: Default::default(),
            rejected: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
    ) -> DomRoot<ExtendableEvent> {
        Self::new_with_proto(cx, worker, None, type_, bubbles, cancelable)
    }

    pub(crate) fn fire_lifecycle(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        task: WorkerLifecycleTask,
    ) {
        let name = match task.event {
            ServiceWorkerLifecycleEvent::Install => Atom::from("install"),
            ServiceWorkerLifecycleEvent::Activate => atom!("activate"),
        };
        let event = Self::new(cx, worker, name, false, false);
        *event.lifecycle.borrow_mut() = Some(task);
        event.upcast::<Event>().fire(cx, worker.upcast());
        event.finish_if_settled(worker);
    }

    fn finish_if_settled(&self, worker: &ServiceWorkerGlobalScope) {
        if !self.event.dispatching() &&
            self.extensions.get() == 0 &&
            let Some(task) = self.lifecycle.borrow_mut().take()
        {
            if task.event == ServiceWorkerLifecycleEvent::Install {
                worker.script_resources().finish_install();
            }
            task.complete(!self.rejected.get());
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
    ) -> DomRoot<ExtendableEvent> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(ExtendableEvent::new_inherited()),
            worker,
            proto,
        );
        {
            let event = ev.upcast::<Event>();
            event.init_event(type_, bubbles, cancelable);
        }
        ev
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct SettleExtension {
    event: Dom<ExtendableEvent>,
    rejected: bool,
}

impl Callback for SettleExtension {
    fn callback(&self, cx: &mut CurrentRealm, _: HandleValue) {
        self.event.global().enqueue_microtask(
            cx,
            Box::new(SettleExtension {
                event: self.event.clone(),
                rejected: self.rejected,
            }),
        );
    }
}

impl MicrotaskRunnable for SettleExtension {
    fn handler(&self, _: &mut JSContext) {
        let event = &self.event;
        if self.rejected {
            event.rejected.set(true);
        }
        event.extensions.set(event.extensions.get() - 1);
        let global = event.global();
        let worker = global.downcast::<ServiceWorkerGlobalScope>().unwrap();
        worker.event_activity().fetch_sub(1, Ordering::AcqRel);
        event.finish_if_settled(worker);
    }
}

impl ExtendableEventMethods<crate::DomTypeHolder> for ExtendableEvent {
    /// <https://w3c.github.io/ServiceWorker/#dom-extendableevent-extendableevent>
    fn Constructor(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &ExtendableEventInit,
    ) -> Fallible<DomRoot<ExtendableEvent>> {
        Ok(ExtendableEvent::new_with_proto(
            cx,
            worker,
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
        ))
    }

    /// <https://w3c.github.io/ServiceWorker/#wait-until-method>
    fn WaitUntil(&self, cx: &mut CurrentRealm, promise: &Promise) -> ErrorResult {
        if !self.event.IsTrusted() || (!self.event.dispatching() && self.extensions.get() == 0) {
            return Err(Error::InvalidState(None));
        }
        let global = self.global();
        let worker = global.downcast::<ServiceWorkerGlobalScope>().unwrap();
        worker.event_activity().fetch_add(1, Ordering::AcqRel);
        self.extensions.set(self.extensions.get() + 1);
        let handler = PromiseNativeHandler::new(
            cx,
            &global,
            Some(Box::new(SettleExtension {
                event: Dom::from_ref(self),
                rejected: false,
            })),
            Some(Box::new(SettleExtension {
                event: Dom::from_ref(self),
                rejected: true,
            })),
        );
        promise.append_native_handler(cx, &handler);
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
