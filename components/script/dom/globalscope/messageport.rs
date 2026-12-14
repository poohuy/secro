/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsapi::JSObject;
use js::jsval::UndefinedValue;
use js::rust::{CustomAutoRooterGuard, HandleValue};
use rustc_hash::FxHashMap;
use script_bindings::callback::RootedCallback;
use script_bindings::js::JS_NewObject;
use script_bindings::reflector::reflect_weak_referenceable_dom_object;
use script_bindings::structuredclone::StructuredData;
use servo_base::id::{MessagePortDataId, MessagePortId, MessagePortIndex};
use servo_constellation_traits::{MessagePortImpl, PortToken};

use crate::dom::bindings::codegen::Bindings::EventHandlerBinding::EventHandlerNonNull;
use crate::dom::bindings::codegen::Bindings::MessagePortBinding::{
    MessagePortMethods, StructuredSerializeOptions,
};
use crate::dom::bindings::conversions::root_from_object;
use crate::dom::bindings::error::{Error, ErrorResult, ErrorToJsval, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::transferable::Transferable;
use crate::dom::bindings::utils::set_dictionary_property;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
/// The MessagePort used in the DOM.
pub(crate) struct MessagePort {
    eventtarget: EventTarget,
    #[no_trace]
    message_port_id: MessagePortId,
    #[no_trace]
    entangled_port: RefCell<Option<MessagePortId>>,
    detached: Cell<bool>,
    #[no_trace]
    serializing: RefCell<Vec<PortToken>>,
}

impl MessagePort {
    fn new_inherited(message_port_id: MessagePortId) -> MessagePort {
        MessagePort {
            eventtarget: EventTarget::new_inherited(),
            entangled_port: RefCell::new(None),
            detached: Cell::new(false),
            serializing: Default::default(),
            message_port_id,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#create-a-new-messageport-object>
    pub(crate) fn new(cx: &mut JSContext, owner: &GlobalScope) -> DomRoot<MessagePort> {
        let port_id = MessagePortId::allocate();
        reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(MessagePort::new_inherited(port_id)),
            owner,
        )
    }

    /// Create a new port for an incoming transfer-received one.
    pub(crate) fn new_transferred(
        cx: &mut JSContext,
        owner: &GlobalScope,
        transferred_port: MessagePortId,
        entangled_port: Option<MessagePortId>,
    ) -> DomRoot<MessagePort> {
        reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(MessagePort {
                message_port_id: transferred_port,
                entangled_port: RefCell::new(entangled_port),
                eventtarget: EventTarget::new_inherited(),
                detached: Cell::new(false),
                serializing: Default::default(),
            }),
            owner,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#entangle>
    pub(crate) fn entangle(&self, other_id: MessagePortId) {
        *self.entangled_port.borrow_mut() = Some(other_id);
    }

    /// <https://html.spec.whatwg.org/multipage/#disentangle>
    pub(crate) fn disentangle(&self) -> Option<MessagePortId> {
        // Disentangle initiatorPort and otherPort, so that they are no longer entangled or associated with each other.
        // Note: called from `disentangle_port` in the global, where the rest happens.
        self.entangled_port.borrow_mut().take()
    }

    pub(crate) fn is_detached(&self) -> bool {
        self.detached.get()
    }

    pub(crate) fn detach_after_rejected_claim(&self) {
        self.detached.set(true);
        self.disentangle();
    }

    pub(crate) fn message_port_id(&self) -> &MessagePortId {
        &self.message_port_id
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-messageport-onmessage>
    fn set_onmessage(
        &self,
        cx: &mut JSContext,
        listener: Option<RootedCallback<EventHandlerNonNull>>,
    ) {
        let eventtarget = self.upcast::<EventTarget>();
        eventtarget.set_event_handler_common(cx, "message", listener);
    }

    /// <https://html.spec.whatwg.org/multipage/#message-port-post-message-steps>
    #[expect(unsafe_code)]
    fn post_message_impl(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        let target_port = if self.detached.get() {
            None
        } else {
            self.global().port_post_address(*self.message_port_id())
        };

        // Step 3
        let mut doomed = false;

        let ports = transfer
            .iter()
            .filter_map(|&obj| unsafe { root_from_object::<MessagePort>(cx, obj).ok() });
        for port in ports {
            // Step 2
            if port.message_port_id() == self.message_port_id() {
                return Err(Error::DataClone(None));
            }

            // Step 4
            if let Some((_, post)) = target_port.as_ref() &&
                *port.message_port_id() == post.target
            {
                doomed = true;
            }
        }

        // Capture the destination before invoking JS, including getters that can transfer this port.
        let post = target_port.filter(|_| !doomed);
        if let Some((_, post)) = post {
            self.serializing.borrow_mut().push(post.operation);
        }
        let data = structuredclone::write(cx, message, Some(transfer));
        if let Some((router, post)) = post {
            self.serializing.borrow_mut().pop();
            match data {
                Ok(data) => self.global().post_port_message(router, post, Some(data)),
                Err(error) => {
                    if self.detached.get() {
                        self.global().post_port_message(router, post, None);
                    }
                    return Err(error);
                },
            }
        } else {
            self.global().discard_port_transfers(&data?);
        }
        Ok(())
    }

    /// <https://streams.spec.whatwg.org/#abstract-opdef-crossrealmtransformsenderror>
    pub(crate) fn cross_realm_transform_send_error(&self, cx: &mut JSContext, error: HandleValue) {
        // Perform PackAndPostMessage(port, "error", error),
        // discarding the result.
        let _ = self.pack_and_post_message(cx, "error", error);
    }

    /// <https://streams.spec.whatwg.org/#abstract-opdef-packandpostmessagehandlingerror>
    pub(crate) fn pack_and_post_message_handling_error(
        &self,
        cx: &mut JSContext,
        type_: &str,
        value: HandleValue,
    ) -> ErrorResult {
        // Let result be PackAndPostMessage(port, type, value).
        let result = self.pack_and_post_message(cx, type_, value);

        // If result is an abrupt completion,
        if let Err(error) = result.as_ref() {
            // Perform ! CrossRealmTransformSendError(port, result.[[Value]]).
            rooted!(&in(cx) let mut rooted_error = UndefinedValue());
            error
                .clone()
                .to_jsval(cx, &self.global(), rooted_error.handle_mut());
            self.cross_realm_transform_send_error(cx, rooted_error.handle());
        }

        result
    }

    /// <https://streams.spec.whatwg.org/#abstract-opdef-packandpostmessage>
    pub(crate) fn pack_and_post_message(
        &self,
        cx: &mut JSContext,
        type_: &str,
        value: HandleValue,
    ) -> ErrorResult {
        // Let message be OrdinaryObjectCreate(null).
        rooted!(&in(cx) let mut message = JS_NewObject(cx, None));
        rooted!(&in(cx) let mut type_string = UndefinedValue());
        type_.to_jsval(cx, type_string.handle_mut());

        // Perform ! CreateDataProperty(message, "type", type).
        set_dictionary_property(cx, message.handle(), c"type", type_string.handle())
            .expect("Setting the message type should not fail.");

        // Perform ! CreateDataProperty(message, "value", value).
        set_dictionary_property(cx, message.handle(), c"value", value)
            .expect("Setting the message value should not fail.");

        // Let targetPort be the port with which port is entangled, if any; otherwise let it be null.
        // Done in `global.post_messageport_msg`.

        // Let options be «[ "transfer" → « » ]».
        auto_root!(&in(cx) let transfer = Vec::<*mut JSObject>::new());

        // Run the message port post message steps providing targetPort, message, and options.
        rooted!(&in(cx) let mut message_val = UndefinedValue());
        message.to_jsval(cx, message_val.handle_mut());
        self.post_message_impl(cx, message_val.handle(), transfer)
    }
}

impl Transferable for MessagePort {
    type Index = MessagePortIndex;
    type Data = MessagePortImpl;

    /// <https://html.spec.whatwg.org/multipage/#message-ports:transfer-steps>
    fn transfer(
        &self,
        _cx: &mut js::context::JSContext,
    ) -> Fallible<(MessagePortDataId, MessagePortImpl)> {
        // <https://html.spec.whatwg.org/multipage/#structuredserializewithtransfer>
        // Step 5.2. If transferable has a [[Detached]] internal slot and
        // transferable.[[Detached]] is true, then throw a "DataCloneError"
        // DOMException.
        if self.detached.get() {
            return Err(Error::DataClone(None));
        }

        let id = self.message_port_id();

        // 1. Run local transfer logic, and return the object to be transferred.
        let transferred_port = self
            .global()
            .mark_port_as_transferred(id, self.serializing.borrow().clone())
            .ok_or(Error::DataClone(None))?;
        self.detached.set(true);
        self.entangled_port.borrow_mut().take();

        Ok((MessagePortDataId::new(), transferred_port))
    }

    /// <https://html.spec.whatwg.org/multipage/#message-ports:transfer-receiving-steps>
    fn transfer_receive(
        cx: &mut js::context::JSContext,
        owner: &GlobalScope,
        _id: MessagePortDataId,
        port_impl: MessagePortImpl,
    ) -> Result<DomRoot<Self>, ()> {
        if !port_impl.can_receive() {
            return Err(());
        }
        let transferred_port = MessagePort::new_transferred(
            cx,
            owner,
            *port_impl.message_port_id(),
            port_impl.entangled_port_id(),
        );
        owner
            .track_message_port(&transferred_port, Some(port_impl))
            .then_some(transferred_port)
            .ok_or(())
    }

    fn serialized_storage<'a>(
        data: StructuredData<'a, '_>,
    ) -> &'a mut Option<FxHashMap<MessagePortDataId, Self::Data>> {
        match data {
            StructuredData::Reader(r) => &mut r.port_impls,
            StructuredData::Writer(w) => &mut w.ports,
        }
    }
}

impl MessagePortMethods<crate::DomTypeHolder> for MessagePort {
    /// <https://html.spec.whatwg.org/multipage/#dom-messageport-postmessage>
    fn PostMessage(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        self.post_message_impl(cx, message, transfer)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-messageport-postmessage>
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

    /// <https://html.spec.whatwg.org/multipage/#dom-messageport-start>
    fn Start(&self, cx: &mut JSContext) {
        if self.detached.get() {
            return;
        }
        self.global().start_message_port(cx, self.message_port_id());
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-messageport-close>
    fn Close(&self, cx: &mut JSContext) {
        if self.detached.replace(true) {
            return;
        }

        let global = self.global();
        global.close_message_port(self.message_port_id());

        // If this is entangled, disentangle it.
        global.disentangle_port(cx, self);
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-messageport-onmessage>
    fn GetOnmessage(&self, cx: &mut JSContext) -> Option<RootedCallback<EventHandlerNonNull>> {
        if self.detached.get() {
            return None;
        }
        let eventtarget = self.upcast::<EventTarget>();
        eventtarget.get_event_handler_common(cx, "message")
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-messageport-onmessage>
    fn SetOnmessage(
        &self,
        cx: &mut JSContext,
        listener: Option<RootedCallback<EventHandlerNonNull>>,
    ) {
        if self.detached.get() {
            return;
        }
        self.set_onmessage(cx, listener);
        // Note: we cannot use the event_handler macro, due to the need to start the port.
        self.global().start_message_port(cx, self.message_port_id());
    }

    // <https://html.spec.whatwg.org/multipage/#handler-messageport-onmessageerror>
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);

    // <https://html.spec.whatwg.org/multipage/#handler-messageport-onclose>
    event_handler!(close, GetOnclose, SetOnclose);
}
