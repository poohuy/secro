/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{io, thread};

use crossbeam_channel::{Sender, TrySendError};
use mio::{Events, Interest, Poll, Token, Waker};

pub(super) struct DevtoolsListener {
    stopping: Arc<AtomicBool>,
    waker: Waker,
    thread: Option<thread::JoinHandle<()>>,
}

impl DevtoolsListener {
    pub(super) fn start(
        socket: TcpListener,
        clients: Sender<TcpStream>,
        stopping: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        const LISTENER: Token = Token(0);
        const STOP: Token = Token(1);
        socket.set_nonblocking(true)?;
        let mut listener = mio::net::TcpListener::from_std(socket);
        let mut poll = Poll::new()?;
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)?;
        let waker = Waker::new(poll.registry(), STOP)?;
        let stop = stopping.clone();
        let thread = thread::Builder::new()
            .name("DevtoolsCliAcceptor".into())
            .spawn(move || {
                let mut events = Events::with_capacity(2);
                while !stop.load(Ordering::Acquire) {
                    if let Err(error) = poll.poll(&mut events, None) {
                        if error.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        log::warn!("DevTools listener stopped: {error}");
                        return;
                    }
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let stream: TcpStream = stream.into();
                                if stream.set_nonblocking(false).is_ok() &&
                                    matches!(
                                        clients.try_send(stream),
                                        Err(TrySendError::Disconnected(_))
                                    )
                                {
                                    return;
                                }
                            },
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                            Err(error) => {
                                log::warn!("DevTools listener stopped: {error}");
                                return;
                            },
                        }
                    }
                }
            })?;
        Ok(Self {
            stopping,
            waker,
            thread: Some(thread),
        })
    }

    pub(super) fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.stopping.store(true, Ordering::Release);
        if self.waker.wake().is_ok() {
            let _ = thread.join();
        }
    }
}

impl Drop for DevtoolsListener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Duration;

    use super::*;

    #[test]
    fn stopping_releases_the_listener_with_or_without_a_client() {
        for connect in [false, true] {
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = socket.local_addr().unwrap();
            let (send, receive) = crossbeam_channel::bounded(1);
            let mut listener = DevtoolsListener::start(socket, send, Default::default()).unwrap();
            let timeout = Duration::from_secs(3);
            if connect {
                let mut peer = TcpStream::connect(address).unwrap();
                let mut accepted = receive.recv_timeout(timeout).unwrap();
                accepted.set_read_timeout(Some(timeout)).unwrap();
                peer.write_all(b"x").unwrap();
                let mut byte = [0];
                accepted.read_exact(&mut byte).unwrap();
                assert_eq!(&byte, b"x");
            }
            let (done, stopped) = crossbeam_channel::bounded(1);
            thread::spawn(move || {
                listener.stop();
                done.send(()).unwrap();
            });
            stopped.recv_timeout(timeout).unwrap();
            assert!(TcpStream::connect(address).is_err());
            assert!(receive.recv_timeout(timeout).is_err());
        }
    }
}
