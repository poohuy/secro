/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Low-level wire protocol implementation. Currently only supports
//! [JSON packets](https://firefox-source-docs.mozilla.org/devtools/backend/protocol.html#json-packets).

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};

use malloc_size_of_derive::MallocSizeOf;
use serde::Serialize;
use serde_json::{self, Value, json};

use crate::actor::ActorError;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActorDescription {
    pub category: &'static str,
    pub type_name: &'static str,
    pub methods: Vec<Method>,
}

#[derive(Serialize)]
pub(crate) struct Method {
    pub name: &'static str,
    pub request: Value,
    pub response: Value,
}

pub trait JsonPacketStream {
    fn write_json_packet<T: Serialize>(&mut self, message: &T) -> Result<(), ActorError>;
    fn read_json_packet(&mut self) -> Result<Option<Value>, String>;
}

/// Wraps a Remote Debugging Protocol TCP stream, guaranteeing that network
/// operations are synchronized when cloning across threads.
#[derive(Clone, MallocSizeOf)]
pub(crate) struct DevtoolsConnection {
    #[ignore_malloc_size_of = "Shared fixed-size socket and I/O guards"]
    inner: Arc<ConnectionIo>,
}

struct ConnectionIo {
    socket: TcpStream,
    reader: Mutex<()>,
    writer: Mutex<()>,
}

impl From<TcpStream> for DevtoolsConnection {
    fn from(socket: TcpStream) -> Self {
        Self {
            inner: Arc::new(ConnectionIo {
                socket,
                reader: Mutex::new(()),
                writer: Mutex::new(()),
            }),
        }
    }
}

impl DevtoolsConnection {
    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        // A blocked reader or writer must also be woken by shutdown.
        self.inner.socket.shutdown(how)
    }
}

impl JsonPacketStream for DevtoolsConnection {
    fn write_json_packet<T: serde::Serialize>(&mut self, message: &T) -> Result<(), ActorError> {
        let s = serde_json::to_string(message).map_err(|_| ActorError::Internal)?;
        log::debug!("Sending DevTools packet of {} bytes", s.len());
        let _writer = self.inner.writer.lock().unwrap();
        write!(&self.inner.socket, "{}:{}", s.len(), s).map_err(|_| {
            // A partial frame makes subsequent packets ambiguous to the peer.
            let _ = self.shutdown(Shutdown::Both);
            ActorError::Internal
        })
    }

    fn read_json_packet(&mut self) -> Result<Option<Value>, String> {
        let _reader = self.inner.reader.lock().unwrap();
        read_json_packet_from(&self.inner.socket)
    }
}

const MAX_PACKET_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PACKET_LENGTH_DIGITS: usize = 8;

pub(super) fn read_json_packet_from(mut reader: impl Read) -> Result<Option<Value>, String> {
    let mut packet_len = 0;
    let mut digits = 0;
    loop {
        let mut byte = [0];
        match reader.read(&mut byte) {
            Ok(0) if digits == 0 => return Ok(None),
            Ok(0) => return Err("incomplete DevTools packet length".into()),
            Ok(_) if byte[0] == b':' && digits > 0 => break,
            Ok(_) if byte[0].is_ascii_digit() && digits < MAX_PACKET_LENGTH_DIGITS => {
                digits += 1;
                packet_len = packet_len * 10 + u64::from(byte[0] - b'0');
                if packet_len > MAX_PACKET_BYTES {
                    return Err("DevTools packet exceeds maximum size".into());
                }
            },
            Ok(_) => return Err("invalid DevTools packet length".into()),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::ConnectionReset && digits == 0 => {
                return Ok(None);
            },
            Err(error) => return Err(error.to_string()),
        }
    }

    let mut packet = String::new();
    let read = reader
        .take(packet_len)
        .read_to_string(&mut packet)
        .map_err(|error| error.to_string())?;
    if read as u64 != packet_len {
        return Err("incomplete DevTools packet body".into());
    }
    serde_json::from_str(&packet)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Wrapper around a client stream that guarantees request/reply invariants.
///
/// Client messages, which are always requests, are dispatched to Actor instances one at a time via
/// [`crate::Actor::handle_message`]. In most cases, each request must be paired with exactly one
/// reply from the same actor the request was sent to, where a reply is a message with no type. (If
/// a message from the server has a type, it’s a notification, not a reply).
///
/// Unless a request is of one of the few types considered "one-way", failing to reply will almost
/// always permanently break that actor, because either the client gets stuck waiting for a reply,
/// or the client receives the reply for a subsequent request as if it was the reply for the current
/// request. If an actor fails to reply to a request, we want the dispatcher
/// ([`crate::ActorRegistry::handle_message`]) to send an error of type `unrecognizedPacketType`,
/// to keep the conversation for that actor in sync.
///
/// Since replies come in all shapes and sizes, we want to allow Actor types to send replies without
/// having to return them to the dispatcher. This wrapper type allows the dispatcher to check if a
/// valid reply was sent, and guarantees that if the actor tries to send a reply, it’s actually a
/// valid reply (see [`Self::is_valid_reply`]).
///
/// It does not currently guarantee anything about messages sent via the [`DevtoolsConnection`]
/// released via [`Self::stream`] or the return value of [`Self::reply`].
pub(crate) struct ClientRequest<'req, 'handled> {
    /// Client stream.
    stream: DevtoolsConnection,
    /// Expected actor name.
    actor_name: &'req str,
    /// Flag allowing ActorRegistry to check for unhandled requests.
    handled: &'handled mut bool,
}

impl ClientRequest<'_, '_> {
    /// Run the given handler, with a new request that wraps the given client stream and expected actor name.
    ///
    /// Returns [`ActorError::UnrecognizedPacketType`] if the actor did not send a reply.
    pub fn handle<'req>(
        stream: DevtoolsConnection,
        actor_name: &'req str,
        handler: impl FnOnce(ClientRequest<'req, '_>) -> Result<(), ActorError>,
    ) -> Result<(), ActorError> {
        let mut sent = false;
        let request = ClientRequest {
            stream,
            actor_name,
            handled: &mut sent,
        };
        handler(request)?;

        if sent {
            Ok(())
        } else {
            Err(ActorError::UnrecognizedPacketType)
        }
    }
}

impl<'req> ClientRequest<'req, '_> {
    /// Send the given reply to the request being handled.
    ///
    /// If successful, sets the sent flag and returns the underlying stream,
    /// allowing other messages to be sent after replying to a request.
    pub fn reply<T: Serialize>(mut self, reply: &T) -> Result<Self, ActorError> {
        debug_assert!(self.is_valid_reply(reply), "Message is not a valid reply");
        self.stream.write_json_packet(reply)?;
        *self.handled = true;
        Ok(self)
    }

    /// Like `reply`, but for cases where the actor no longer needs the stream.
    pub fn reply_final<T: Serialize>(self, reply: &T) -> Result<(), ActorError> {
        let _stream = self.reply(reply)?;
        Ok(())
    }

    /// Return true iff the given message is a reply (has no `type` or `to`), and is from the expected actor.
    ///
    /// This incurs a runtime conversion to a BTreeMap, so it should only be used in debug assertions.
    fn is_valid_reply<T: Serialize>(&self, message: &T) -> bool {
        let reply = json!(message);
        reply.get("from").and_then(|from| from.as_str()) == Some(self.actor_name) &&
            reply.get("to").is_none() &&
            reply.get("type").is_none()
    }

    /// Manually mark the request as handled, for one-way message types.
    pub fn mark_handled(self) -> Self {
        *self.handled = true;
        self
    }

    /// Get a copy of the client connection.
    pub fn stream(&self) -> DevtoolsConnection {
        self.stream.clone()
    }
}

/// Actors can also send other messages before replying to a request.
impl JsonPacketStream for ClientRequest<'_, '_> {
    fn write_json_packet<T: Serialize>(&mut self, message: &T) -> Result<(), ActorError> {
        debug_assert!(
            !self.is_valid_reply(message),
            "Replies must use reply() or reply_final()"
        );
        self.stream.write_json_packet(message)
    }

    fn read_json_packet(&mut self) -> Result<Option<Value>, String> {
        self.stream.read_json_packet()
    }
}

#[cfg(test)]
mod packet_tests {
    use super::*;

    #[test]
    fn shutdown_does_not_wait_for_a_blocked_packet_reader() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let connection: DevtoolsConnection = listener.accept().unwrap().0.into();
        let reader = connection.clone();
        let (ready, started) = crossbeam_channel::bounded(1);
        let thread = std::thread::spawn(move || {
            let _reader = reader.inner.reader.lock().unwrap();
            ready.send(()).unwrap();
            read_json_packet_from(&reader.inner.socket)
        });
        let timeout = std::time::Duration::from_secs(3);
        started.recv_timeout(timeout).unwrap();
        let (closed, done) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || closed.send(connection.shutdown(Shutdown::Both)).unwrap());
        done.recv_timeout(timeout).unwrap().unwrap();
        assert_eq!(thread.join().unwrap().unwrap(), None);
    }

    #[test]
    fn reads_consecutive_complete_packets() {
        let mut input = "10:{\"x\":\"é\"}2:{}".as_bytes();
        assert_eq!(
            read_json_packet_from(&mut input).unwrap(),
            Some(json!({"x": "é"}))
        );
        assert_eq!(read_json_packet_from(&mut input).unwrap(), Some(json!({})));
        assert_eq!(read_json_packet_from(&mut input).unwrap(), None);
    }

    #[test]
    fn rejects_incomplete_invalid_and_oversized_packets() {
        for input in ["3:{}", "1", ":{}", "x:{}", "000000000", "16777217:"] {
            assert!(
                read_json_packet_from(input.as_bytes()).is_err(),
                "{input:?}"
            );
        }
    }
}
