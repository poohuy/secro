/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use script_bindings::reflector::DomObject;
pub(crate) use script_bindings::routed_promise::RoutedPromiseListener;
use serde::Serialize;
use serde::de::DeserializeOwned;
use servo_base::generic_channel::{GenericCallback, SendError};

use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::promise::RootedPromise;
use crate::tasks::task_source::TaskSource;

pub(crate) fn callback_promise<
    R: Serialize + DeserializeOwned + Send + 'static,
    T: RoutedPromiseListener<crate::DomTypeHolder, R> + DomObject + 'static,
>(
    promise: &RootedPromise,
    receiver: &T,
    task_source: TaskSource,
) -> Option<GenericCallback<R>> {
    let tasks = task_source.to_sendable();
    let trusted = TrustedPromise::from(promise);
    let receiver = Trusted::new(receiver);
    GenericCallback::new_once(move |reply: Result<R, SendError>| {
        tasks.queue(task!(routed_promise_task: move |cx| {
            let promise = trusted.root(cx);
            if !promise.is_pending() { return; }
            let receiver = receiver.root();
            match reply {
                Ok(response) => receiver.handle_response(cx, response, &promise),
                Err(_) => receiver.handle_transport_error(cx, &promise),
            }
        }));
    })
    .ok()
}
