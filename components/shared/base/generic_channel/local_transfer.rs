/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Local endpoints embedded in a native IPC message. The native send right
//! travels with the message, so discarding it releases an unclaimed endpoint.

use std::any::Any;
use std::collections::HashMap;
use std::sync::LazyLock;

use ipc_channel::ipc::{self, IpcSender};
use ipc_channel::router::ROUTER;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_PENDING: usize = 4096;
type Endpoints = HashMap<Uuid, Box<dyn Any + Send>>;
static PENDING: LazyLock<Mutex<Endpoints>> = LazyLock::new(Mutex::default);

struct Pending(Uuid);

impl Drop for Pending {
    fn drop(&mut self) {
        // Dropping user-owned endpoints can call arbitrary destructors. Release
        // the registry lock before dropping the endpoint.
        let endpoint = PENDING.lock().remove(&self.0);
        drop(endpoint);
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct LocalTransfer {
    id: Uuid,
    lease: IpcSender<()>,
}

impl LocalTransfer {
    pub(super) fn new<T: Send + 'static>(endpoint: T) -> Result<Self, &'static str> {
        if super::use_ipc() || !ipc::is_serializing_message() {
            return Err("local endpoint requires an in-process IPC message");
        }
        let (lease, receiver) = ipc::channel().map_err(|_| "cannot allocate endpoint lease")?;
        let id = Uuid::new_v4();
        {
            let mut pending = PENDING.lock();
            if pending.len() >= MAX_PENDING || pending.contains_key(&id) {
                return Err("local endpoint transfer unavailable");
            }
            pending.insert(id, Box::new(endpoint));
        }
        let guard = Pending(id);
        ROUTER.add_typed_route(
            receiver,
            Box::new(move |_| {
                // No payload is expected. The router owns the guard until the last
                // copy of the send right is dropped.
                let _ = &guard;
            }),
        );
        // A shut-down router drops the callback immediately.
        if !PENDING.lock().contains_key(&id) {
            return Err("local endpoint router unavailable");
        }
        Ok(Self { id, lease })
    }

    pub(super) fn claim<T: Send + 'static>(self) -> Result<T, &'static str> {
        if super::use_ipc() {
            return Err("local endpoint cannot cross a process boundary");
        }
        let mut pending = PENDING.lock();
        if !pending.get(&self.id).is_some_and(|entry| entry.is::<T>()) {
            return Err("missing local endpoint or incompatible type");
        }
        let entry = pending.remove(&self.id).expect("entry checked under lock");
        drop(pending);
        // Keep the native lease alive until the lookup and removal have finished.
        drop(self.lease);
        entry
            .downcast::<T>()
            .map(|endpoint| *endpoint)
            .map_err(|_| "incompatible local endpoint")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ipc_channel::ipc;
    use serde::{Deserialize, Serialize, Serializer};

    use crate::generic_channel::{
        GenericCallback, GenericReceiver, GenericSender, ReceiveError, TryReceiveError, channel,
        lazy_callback, oneshot,
    };

    fn assert_disconnected(receiver: &GenericReceiver<u8>) {
        assert!(matches!(
            receiver.try_recv_timeout(Duration::from_secs(5)),
            Err(TryReceiveError::ReceiveError(ReceiveError::Disconnected))
        ));
    }

    #[test]
    fn queued_handle_is_released_if_the_recipient_disappears() {
        let (tx, rx) = channel::<u8>().unwrap();
        let (carrier, destination) = ipc::channel().unwrap();
        carrier.send(tx).unwrap();
        drop(destination);
        assert_disconnected(&rx);
    }

    #[test]
    fn failed_serialization_releases_previous_fields() {
        fn reject<S: Serializer>(_: &(), _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("cancel test packet"))
        }
        #[derive(Serialize, Deserialize)]
        struct Packet {
            endpoint: GenericSender<u8>,
            #[serde(serialize_with = "reject")]
            end: (),
        }
        let (carrier, _destination) = ipc::channel().unwrap();
        let (endpoint, receiver) = channel::<u8>().unwrap();
        assert!(carrier.send(Packet { endpoint, end: () }).is_err());
        assert_disconnected(&receiver);
    }

    #[test]
    fn local_endpoints_require_a_transport_and_a_matching_message_type() {
        let (tx, rx) = channel::<u8>().unwrap();
        assert!(serde_json::to_vec(&tx).is_err());
        let (carrier, destination) = ipc::channel().unwrap();
        carrier.send(tx).unwrap();
        let different_type = destination.to_opaque().to::<GenericSender<u16>>();
        assert!(different_type.recv().is_err());
        assert_disconnected(&rx);
    }

    #[test]
    fn callback_setter_and_oneshot_survive_native_handoff() {
        let (callback, replies) = GenericCallback::<u8>::new_blocking().unwrap();
        let (lazy, setter) = lazy_callback::<u8>();
        let (once, result) = oneshot::<u8>().unwrap();
        let (carrier, destination) = ipc::channel().unwrap();
        carrier.send((callback, setter, once)).unwrap();
        let (callback, setter, once) = destination.recv().unwrap();
        setter.set_callback(move |value| callback.send(value.unwrap()).unwrap());
        lazy.send(19).unwrap();
        assert!(matches!(
            replies.try_recv_timeout(Duration::from_secs(5)),
            Ok(19)
        ));
        once.send(31).unwrap();
        assert_eq!(result.recv().unwrap(), 31);
    }
}
