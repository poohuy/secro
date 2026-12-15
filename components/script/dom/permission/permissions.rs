/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use embedder_traits::{AllowOrDeny, WakeLockType};
use js::context::JSContext;
use js::conversions::ConversionResult;
use js::jsapi::JSObject;
use js::jsval::{ObjectValue, UndefinedValue};
use js::realm::CurrentRealm;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::generic_channel;
use servo_base::generic_channel::GenericCallback;
use servo_config::pref;
use servo_constellation_traits::ScriptToConstellationMessage;

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::PermissionStatusBinding::{
    PermissionDescriptor, PermissionName, PermissionState, PermissionStatusMethods,
};
use crate::dom::bindings::codegen::Bindings::PermissionsBinding::PermissionsMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
#[cfg(feature = "bluetooth")]
use crate::dom::bluetooth::Bluetooth;
#[cfg(feature = "bluetooth")]
use crate::dom::bluetoothpermissionresult::BluetoothPermissionResult;
use crate::dom::globalscope::GlobalScope;
use crate::dom::notification::NotificationPermissionRequests;
use crate::dom::permissionstatus::PermissionStatus;
use crate::dom::promise::Promise;
use crate::dom::window::Window;

pub(crate) trait PermissionAlgorithm {
    type Descriptor;
    #[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
    type Status;
    fn create_descriptor(
        cx: &mut JSContext,
        permission_descriptor_obj: js::gc::HandleValue,
    ) -> Result<Self::Descriptor, Error>;
    fn permission_query(
        cx: &mut JSContext,
        promise: &RootedPromise,
        descriptor: &Self::Descriptor,
        status: &Self::Status,
    );
    fn permission_request(
        cx: &mut JSContext,
        promise: &RootedPromise,
        descriptor: &Self::Descriptor,
        status: &Self::Status,
    );
    fn permission_revoke(cx: &mut JSContext, descriptor: &Self::Descriptor, status: &Self::Status);
}

enum Operation {
    Query,
    Request,
    Revoke,
}

// https://w3c.github.io/permissions/#permissions
#[dom_struct]
pub(crate) struct Permissions {
    reflector_: Reflector,
}

impl Permissions {
    pub(crate) fn new_inherited() -> Permissions {
        Permissions {
            reflector_: Reflector::new(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Permissions> {
        reflect_dom_object(cx, Box::new(Permissions::new_inherited()), global)
    }

    /// <https://w3c.github.io/permissions/#dom-permissions-query>
    /// <https://w3c.github.io/permissions/#dom-permissions-request>
    /// <https://w3c.github.io/permissions/#dom-permissions-revoke>
    fn manipulate(
        &self,
        cx: &mut CurrentRealm,
        op: Operation,
        permission_desc: *mut JSObject,
        promise: Option<RootedPromise>,
    ) -> RootedPromise {
        rooted!(&in(cx) let mut permission_desc_value = UndefinedValue());
        permission_desc_value
            .handle_mut()
            .set(ObjectValue(permission_desc));

        // (Query, Request) Step 3.
        let p = match promise {
            Some(promise) => promise,
            None => Promise::new_in_realm(cx),
        };

        // (Query, Request, Revoke) Step 1.
        let root_desc = match Permissions::create_descriptor(cx, permission_desc_value.handle()) {
            Ok(descriptor) => descriptor,
            Err(error) => {
                p.reject_error(cx, error);
                return p;
            },
        };

        // (Query, Request) Step 5.
        let status = PermissionStatus::new(cx, &self.global(), &root_desc);

        #[cfg(feature = "bluetooth")]
        if root_desc.name == PermissionName::Bluetooth
            && self.global().downcast::<Window>().is_none()
        {
            // The Bluetooth permission descriptor is only supported for
            // Window globals; workers receive a consistent denied state.
            if matches!(&op, Operation::Revoke) {
                self.global()
                    .permission_state_invocation_results()
                    .borrow_mut()
                    .remove(&root_desc.name);
            }
            status.set_state(PermissionState::Denied);
            p.resolve_native(cx, &status);
            return p;
        }

        // (Query, Request, Revoke) Step 2.
        match root_desc.name {
            #[cfg(feature = "bluetooth")]
            PermissionName::Bluetooth => {
                let bluetooth_desc =
                    match Bluetooth::create_descriptor(cx, permission_desc_value.handle()) {
                        Ok(descriptor) => descriptor,
                        Err(error) => {
                            p.reject_error(cx, error);
                            return p;
                        },
                    };

                // (Query, Request) Step 5.
                let result = BluetoothPermissionResult::new(cx, &self.global(), &status);

                match op {
                    // (Request) Step 6 - 8.
                    Operation::Request => {
                        Bluetooth::permission_request(cx, &p, &bluetooth_desc, &result)
                    },

                    // (Query) Step 6 - 7.
                    Operation::Query => {
                        Bluetooth::permission_query(cx, &p, &bluetooth_desc, &result)
                    },

                    Operation::Revoke => {
                        // (Revoke) Step 3.
                        let globalscope = self.global();
                        globalscope
                            .permission_state_invocation_results()
                            .borrow_mut()
                            .remove(&root_desc.name);

                        // (Revoke) Step 4.
                        Bluetooth::permission_revoke(cx, &bluetooth_desc, &result)
                    },
                }
            },
            _ => {
                match op {
                    Operation::Request if root_desc.name == PermissionName::Notifications => {
                        NotificationPermissionRequests::request(
                            &self.global(),
                            &p,
                            None,
                            Some(&status),
                        );
                    },
                    Operation::Request => {
                        // (Request) Step 6.
                        Permissions::permission_request(cx, &p, &root_desc, &status);

                        // (Request) Step 7. The default algorithm always resolve

                        // (Request) Step 8.
                        p.resolve_native(cx, &status);
                    },
                    Operation::Query => {
                        // (Query) Step 6.
                        Permissions::permission_query(cx, &p, &root_desc, &status);

                        // (Query) Step 7.
                        p.resolve_native(cx, &status);
                    },

                    Operation::Revoke => {
                        // (Revoke) Step 3.
                        let globalscope = self.global();
                        if root_desc.name == PermissionName::Notifications {
                            NotificationPermissionRequests::invalidate(&globalscope);
                        }
                        globalscope
                            .permission_state_invocation_results()
                            .borrow_mut()
                            .remove(&root_desc.name);

                        // (Revoke) Step 4.
                        Permissions::permission_revoke(cx, &root_desc, &status);
                    },
                }
            },
        };
        match op {
            // (Revoke) Step 5.
            Operation::Revoke => self.manipulate(cx, Operation::Query, permission_desc, Some(p)),

            // (Query, Request) Step 4.
            _ => p,
        }
    }
}

// Currently these methods use Raw *mut JSObject which is potentially dangerous. We root this object immediately in `self.manipulate`.
impl PermissionsMethods<crate::DomTypeHolder> for Permissions {
    /// <https://w3c.github.io/permissions/#dom-permissions-query>
    fn Query(&self, cx: &mut CurrentRealm, permission_desc: *mut JSObject) -> RootedPromise {
        self.manipulate(cx, Operation::Query, permission_desc, None)
    }

    /// <https://w3c.github.io/permissions/#dom-permissions-request>
    fn Request(&self, cx: &mut CurrentRealm, permission_desc: *mut JSObject) -> RootedPromise {
        self.manipulate(cx, Operation::Request, permission_desc, None)
    }

    /// <https://w3c.github.io/permissions/#dom-permissions-revoke>
    fn Revoke(&self, cx: &mut CurrentRealm, permission_desc: *mut JSObject) -> RootedPromise {
        self.manipulate(cx, Operation::Revoke, permission_desc, None)
    }
}

impl PermissionAlgorithm for Permissions {
    type Descriptor = PermissionDescriptor;
    type Status = PermissionStatus;

    fn create_descriptor(
        cx: &mut JSContext,
        property: js::gc::HandleValue,
    ) -> Result<PermissionDescriptor, Error> {
        match PermissionDescriptor::new(cx, property) {
            Ok(ConversionResult::Success(descriptor)) => Ok(descriptor),
            Ok(ConversionResult::Failure(error)) => Err(Error::Type(error.into_owned())),
            Err(_) => Err(Error::JSFailed),
        }
    }

    /// <https://w3c.github.io/permissions/#dfn-permission-query-algorithm>
    ///
    /// > permission query algorithm:
    /// > Takes an instance of the permission descriptor type and a new or existing instance of
    /// > the permission result type, and updates the permission result type instance with the
    /// > query result. Used by Permissions' query(permission_desc) method and the
    /// > PermissionStatus update steps. If unspecified, this defaults to the default permission
    /// > query algorithm.
    ///
    /// > The default permission query algorithm, given a PermissionDescriptor
    /// > permission_desc and a PermissionStatus status, runs the following steps:
    fn permission_query(
        _cx: &mut JSContext,
        _promise: &RootedPromise,
        _descriptor: &PermissionDescriptor,
        status: &PermissionStatus,
    ) {
        // Step 1. Set status's state to permission_desc's permission state.
        status.set_state(descriptor_permission_state(status.get_query(), None));
    }

    /// <https://w3c.github.io/permissions/#boolean-permission-request-algorithm>
    fn permission_request(
        cx: &mut JSContext,
        promise: &RootedPromise,
        descriptor: &PermissionDescriptor,
        status: &PermissionStatus,
    ) {
        // Step 1.
        Permissions::permission_query(cx, promise, descriptor, status);

        // Step 2.
        let PermissionState::Prompt = status.State() else {
            return;
        };

        // Step 3.
        let permission_name = status.get_query();
        let Some(globalscope) = GlobalScope::current() else {
            status.set_state(PermissionState::Denied);
            return;
        };
        let state = request_permission_to_use(permission_name, &globalscope);

        // Step 4: apply the result of "request permission to use". Features
        // without a document-bound prompt return `Denied` without memoizing it,
        // so re-running the query here would report `Prompt` again and resolve
        // the promise with the wrong state.
        status.set_state(state);
    }

    fn permission_revoke(
        _cx: &mut JSContext,
        _descriptor: &PermissionDescriptor,
        _status: &PermissionStatus,
    ) {
    }
}

/// <https://w3c.github.io/permissions/#dfn-permission-state>
pub(crate) fn descriptor_permission_state(
    feature: PermissionName,
    env_settings_obj: Option<&GlobalScope>,
) -> PermissionState {
    // Step 1. If settings wasn't passed, set it to the current settings object.
    let global_scope = match env_settings_obj {
        Some(env_settings_obj) => DomRoot::from_ref(env_settings_obj),
        None => match GlobalScope::current() {
            Some(global_scope) => global_scope,
            None => return PermissionState::Denied,
        },
    };

    if feature == PermissionName::Notifications && !pref!(dom_notification_enabled) {
        return PermissionState::Denied;
    }

    // Step 4. If there exists a policy-controlled feature for feature and settings'
    // relevant global object has an associated Document or WorkerGlobalScope,
    // check its effective Permissions-Policy before returning a state.
    if !global_scope.allowed_to_use_feature(feature) {
        return PermissionState::Denied;
    }

    // Step 2. If settings is a non-secure context, return "denied".
    if !global_scope.is_secure_context() {
        if pref!(dom_permissions_testing_allowed_in_nonsecure_contexts) {
            return PermissionState::Granted;
        }
        return PermissionState::Denied;
    }

    // Step 5. Let key be the result of generating a permission key for descriptor with settings.
    // Step 6. Let entry be the result of getting a permission store entry with descriptor and key.
    // Step 7. If entry is not null, return a PermissionState enum value from entry's state.
    //
    // TODO: We aren't making a key based on the descriptor, but on the descriptor's name. This really
    // only matters for WebBluetooth, which adds more fields to the descriptor beyond the name.
    if let Some(entry) = global_scope
        .permission_state_invocation_results()
        .borrow()
        .get(&feature)
    {
        return *entry;
    }

    // Step 8. Return the PermissionState enum value that represents the permission state
    // of feature, taking into account any permission state constraints for descriptor's
    // name.
    PermissionState::Prompt
}

/// <https://w3c.github.io/permissions/#request-permission-to-use>
pub(crate) fn request_permission_to_use(
    name: PermissionName,
    global_scope: &GlobalScope,
) -> PermissionState {
    let state = descriptor_permission_state(name, Some(global_scope));
    if state != PermissionState::Prompt {
        return state;
    }

    if !has_document_permission_prompt(name) {
        // Deny fail-closed without memoizing the result: a future
        // document-bound prompt must not be poisoned by a denial recorded for
        // a feature that currently has no verified prompt path.
        return PermissionState::Denied;
    }
    let Some(state) = prompt_user_from_embedder(name, global_scope) else {
        // Prompt infrastructure failed: deny this request without memoizing a
        // denial that would poison future prompts for the same feature.
        return PermissionState::Denied;
    };
    global_scope
        .permission_state_invocation_results()
        .borrow_mut()
        .insert(name, state);
    descriptor_permission_state(name, Some(global_scope))
}

/// A feature that has a document-bound constellation permission prompt.
///
/// Using this enum as the single feature list keeps the "has a prompt" check
/// and the message construction in sync.
#[derive(Clone, Copy)]
enum DocumentPermission {
    Geolocation,
    ScreenWakeLock,
}

fn document_permission(name: PermissionName) -> Option<DocumentPermission> {
    match name {
        PermissionName::Geolocation => Some(DocumentPermission::Geolocation),
        PermissionName::Screen_wake_lock => Some(DocumentPermission::ScreenWakeLock),
        _ => None,
    }
}

/// Whether `name` has a document-bound constellation permission prompt.
///
/// Only these prompts carry a verified origin and participate in focus
/// cancellation; other features are denied fail-closed by the Permissions API.
fn has_document_permission_prompt(name: PermissionName) -> bool {
    document_permission(name).is_some()
}

fn document_permission_message(
    permission: DocumentPermission,
    callback: GenericCallback<AllowOrDeny>,
) -> ScriptToConstellationMessage {
    match permission {
        DocumentPermission::Geolocation => {
            ScriptToConstellationMessage::RequestGeolocationPermission(callback)
        },
        DocumentPermission::ScreenWakeLock => {
            ScriptToConstellationMessage::RequestWakeLockPermission(WakeLockType::Screen, callback)
        },
    }
}

fn prompt_user_from_embedder(
    name: PermissionName,
    global_scope: &GlobalScope,
) -> Option<PermissionState> {
    if global_scope.downcast::<Window>().is_none() {
        warn!("Requesting document permissions from a non-Window global scope");
        return None;
    }
    if global_scope.webview_id().is_none() {
        warn!("Requesting permissions from non-webview-associated global scope");
        return None;
    }
    // Features without a document-bound constellation prompt have no verified
    // origin and no focus binding, so they must be denied rather than asking
    // the embedder through an unattributed legacy message. Moving the only
    // sender into the callback ensures a dropped callback unblocks `recv` with
    // an error instead of hanging the script thread forever.
    let permission = document_permission(name)?;
    let (sender, receiver) = generic_channel::channel()?;
    let callback = GenericCallback::new_once(move |response| {
        let _ = sender.send(response.unwrap_or(AllowOrDeny::Deny));
    })
    .ok()?;
    let message = document_permission_message(permission, callback);
    global_scope
        .script_to_constellation_chan()
        .send(message)
        .ok()?;
    match receiver.recv() {
        Ok(AllowOrDeny::Allow) => Some(PermissionState::Granted),
        Ok(AllowOrDeny::Deny) => Some(PermissionState::Denied),
        Err(_) => None,
    }
}

/// The outcome of request_permission_to_use_async()
pub(crate) enum AsyncPermissionRequest {
    /// The state was already known, so the user was not prompted. The caller should continue
    /// immediately with this state.
    Settled(PermissionState),
    /// The user is being prompted. The callback will be invoked with their decision.
    Prompting,
}

/// Non-blocking variant of request_permission_to_use(), for specifications that obtain
/// permission "in parallel" rather than on the script thread.
///
/// `callback` is only invoked when the return value is AsyncPermissionRequest::Prompting
pub(crate) fn request_permission_to_use_async(
    name: PermissionName,
    global_scope: &GlobalScope,
    callback: GenericCallback<AllowOrDeny>,
) -> AsyncPermissionRequest {
    let state = descriptor_permission_state(name, Some(global_scope));
    if state != PermissionState::Prompt {
        return AsyncPermissionRequest::Settled(state);
    }

    if global_scope.downcast::<Window>().is_none() {
        warn!("Requesting document permissions from a non-Window global scope");
        return AsyncPermissionRequest::Settled(PermissionState::Denied);
    }
    if global_scope.webview_id().is_none() {
        warn!("Requesting permissions from non-webview-associated global scope");
        return AsyncPermissionRequest::Settled(PermissionState::Denied);
    }
    let Some(permission) = document_permission(name) else {
        // Only document-bound constellation permission flows carry a verified
        // origin and participate in focus cancellation.
        return AsyncPermissionRequest::Settled(PermissionState::Denied);
    };
    let message = document_permission_message(permission, callback);
    if global_scope
        .script_to_constellation_chan()
        .send(message)
        .is_err()
    {
        return AsyncPermissionRequest::Settled(PermissionState::Denied);
    }
    AsyncPermissionRequest::Prompting
}

/// Store the user's answer to a prompt started by request_permission_to_use_async(), and return
/// the resulting permission state.
pub(crate) fn record_permission_request_result(
    name: PermissionName,
    global_scope: &GlobalScope,
    response: AllowOrDeny,
) -> PermissionState {
    let state = match response {
        AllowOrDeny::Allow => PermissionState::Granted,
        AllowOrDeny::Deny => PermissionState::Denied,
    };
    global_scope
        .permission_state_invocation_results()
        .borrow_mut()
        .insert(name, state);
    descriptor_permission_state(name, Some(global_scope))
}
