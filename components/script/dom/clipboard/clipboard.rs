/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use embedder_traits::{ClipboardAccessError, ClipboardTextRequest};
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object;
use servo_constellation_traits::ScriptToConstellationMessage;

use super::clipboardevent::{ClipboardEvent, ClipboardEventType};
use crate::dom::bindings::codegen::Bindings::ClipboardBinding::ClipboardMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::routed_promise::{RoutedPromiseListener, callback_promise};

enum TextAccess {
    Read,
    Write(String),
}

#[dom_struct]
pub(crate) struct Clipboard {
    event_target: EventTarget,
    document: Dom<Document>,
}

impl Clipboard {
    fn new_inherited(document: &Document) -> Clipboard {
        Clipboard {
            event_target: EventTarget::new_inherited(),
            document: Dom::from_ref(document),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Clipboard> {
        reflect_dom_object(
            cx,
            Box::new(Clipboard::new_inherited(&global.as_window().Document())),
            global,
        )
    }

    fn foreground_document(&self) -> bool {
        let global = self.global();
        let document = global.as_window().Document();
        self.document == &*document &&
            global.is_secure_context() &&
            global.origin().is_tuple() &&
            document.is_fully_active() &&
            document.HasFocus()
    }

    fn request_text_access(
        &self,
        realm: &mut CurrentRealm,
        operation: TextAccess,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(realm);
        let global = self.global();
        let window = global.as_window();
        if !self.foreground_document() {
            promise.reject_error(realm, Error::NotAllowed(None));
            return promise;
        }
        let feature = match &operation {
            TextAccess::Read => "clipboard-read",
            TextAccess::Write(_) => "clipboard-write",
        };
        if !self.document.allowed_to_use_policy_feature(feature) {
            promise.reject_error(realm, Error::NotAllowed(None));
            return promise;
        }

        // The trusted paste event already exposes this snapshot to the focused
        // document. Reading it again must not fetch a newer system clipboard.
        if matches!(operation, TextAccess::Read) &&
            let Some(event) = window.current_event() &&
            event.IsTrusted() &&
            let Some(event) = event.downcast::<ClipboardEvent>() &&
            matches!(event.clipboard_event_type(), ClipboardEventType::Paste)
        {
            promise.resolve_native(
                realm,
                &DOMString::from(event.text_content().unwrap_or_default()),
            );
            return promise;
        }

        // The native permission dialog identifies the top-level WebView. It
        // cannot ask on behalf of an independently navigable child document.
        if !window.is_top_level() || !window.has_transient_activation() {
            promise.reject_error(realm, Error::NotAllowed(None));
            return promise;
        }
        let manager = global.task_manager();
        let tasks = manager.clipboard_task_source();
        let request = match operation {
            TextAccess::Read => {
                let Some(reply) = callback_promise(&promise, self, tasks) else {
                    return promise;
                };
                ClipboardTextRequest::Read(reply)
            },
            TextAccess::Write(text) => {
                let Some(reply) = callback_promise(&promise, self, tasks) else {
                    return promise;
                };
                ClipboardTextRequest::Write(text, reply)
            },
        };
        window.consume_user_activation();
        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::RequestClipboardText(request))
            .is_err()
        {
            promise.reject_error(realm, Error::NotAllowed(None));
        }
        promise
    }
}

impl ClipboardMethods<crate::DomTypeHolder> for Clipboard {
    /// <https://w3c.github.io/clipboard-apis/#dom-clipboard-readtext>
    fn ReadText(&self, realm: &mut CurrentRealm) -> RootedPromise {
        self.request_text_access(realm, TextAccess::Read)
    }

    /// <https://w3c.github.io/clipboard-apis/#dom-clipboard-writetext>
    fn WriteText(&self, realm: &mut CurrentRealm, data: DOMString) -> RootedPromise {
        self.request_text_access(realm, TextAccess::Write(data.into()))
    }
}

impl RoutedPromiseListener<crate::DomTypeHolder, Result<String, ClipboardAccessError>>
    for Clipboard
{
    fn handle_response(
        &self,
        cx: &mut JSContext,
        response: Result<String, ClipboardAccessError>,
        promise: &RootedPromise,
    ) {
        if !self.foreground_document() {
            promise.reject_error(cx, Error::NotAllowed(None));
            return;
        }
        match response {
            Ok(text) => promise.resolve_native(cx, &DOMString::from(text)),
            Err(ClipboardAccessError::Unavailable) => {
                promise.reject_error(cx, Error::NotFound(None))
            },
            Err(ClipboardAccessError::NotAllowed) => {
                promise.reject_error(cx, Error::NotAllowed(None))
            },
        }
    }
}

impl RoutedPromiseListener<crate::DomTypeHolder, Result<(), ClipboardAccessError>> for Clipboard {
    fn handle_response(
        &self,
        cx: &mut JSContext,
        response: Result<(), ClipboardAccessError>,
        promise: &RootedPromise,
    ) {
        if !self.foreground_document() || response.is_err() {
            promise.reject_error(cx, Error::NotAllowed(None));
        } else {
            promise.resolve_native(cx, &());
        }
    }
}
