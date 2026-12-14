/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! System DNS in the caller or in a cancellable helper process.

#![deny(unsafe_code)]

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, SocketAddrV6};

use serde::{Deserialize, Serialize};

mod dns;
pub use dns::lookup;

pub const WORKER_ARGUMENT: &str = "--secro-system-resolver";
pub const MAX_FRAME: usize = 4096;
pub type Answer = Vec<SocketAddr>;

// std's serialized SocketAddrV6 omits flowinfo and scope_id. Preserve both for local interfaces.
#[derive(Deserialize, Serialize)]
pub struct WireAnswer {
    peers: Vec<(IpAddr, u32, u32)>,
}

impl WireAnswer {
    fn from_lookup(addresses: Answer) -> Self {
        let peers = addresses
            .into_iter()
            .map(|address| match address {
                SocketAddr::V4(addr) => (IpAddr::V4(*addr.ip()), 0, 0),
                SocketAddr::V6(addr) => (IpAddr::V6(*addr.ip()), addr.flowinfo(), addr.scope_id()),
            })
            .collect();
        Self { peers }
    }

    pub fn into_answer(self, port: u16) -> io::Result<Answer> {
        if self.peers.is_empty() || self.peers.len() > 32 {
            return Err(io::Error::other("invalid resolver address count"));
        }
        let addresses = self
            .peers
            .into_iter()
            .map(|(ip, flow, scope)| match ip {
                IpAddr::V4(_) => SocketAddr::new(ip, port),
                IpAddr::V6(ip) => SocketAddr::V6(SocketAddrV6::new(ip, port, flow, scope)),
            })
            .collect();
        Ok(addresses)
    }
}

/// A bounded hostname sent to a resolver worker.
pub struct WorkerRequest {
    host: String,
}

impl WorkerRequest {
    pub fn new(host: String) -> io::Result<Self> {
        if host.is_empty() || host.len() > MAX_FRAME {
            return Err(io::Error::other("invalid resolver host length"));
        }
        Ok(Self { host })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut frame = Vec::with_capacity(2 + self.host.len());
        frame.extend_from_slice(&(self.host.len() as u16).to_be_bytes());
        frame.extend_from_slice(self.host.as_bytes());
        frame
    }

    fn read(input: &mut impl Read) -> io::Result<Option<Self>> {
        let mut header = [0; 2];
        if input.read(&mut header[..1])? == 0 {
            return Ok(None);
        }
        input.read_exact(&mut header[1..])?;
        let length = usize::from(u16::from_be_bytes(header));
        if !(1..=MAX_FRAME).contains(&length) {
            return Err(io::Error::other("invalid resolver request length"));
        }
        let mut name = vec![0; length];
        input.read_exact(&mut name)?;
        Ok(Some(Self {
            host: String::from_utf8(name).map_err(io::Error::other)?,
        }))
    }

    fn lookup(&self) -> io::Result<Answer> {
        dns::lookup(&self.host, 0)
    }
}

/// Serve inherited pipes only. EOF on the input pipe ends an idle helper when its parent exits.
pub fn run_worker() -> io::Result<()> {
    let mut input = io::stdin().lock();
    // stdin also conveys parent liveness. Keep reading while libc is busy, so the
    // process entry point returns on parent death even if getaddrinfo never returns.
    let (queries, names) = std::sync::mpsc::sync_channel::<WorkerRequest>(1);
    std::thread::Builder::new()
        .name("SystemDNS".into())
        .spawn(move || {
            let mut output = io::stdout().lock();
            let mut buffer = [0; MAX_FRAME];
            for request in names {
                let answer = request.lookup().ok().map(WireAnswer::from_lookup);
                let result = postcard::to_slice(&answer, &mut buffer)
                    .map_err(io::Error::other)
                    .and_then(|encoded| {
                        output.write_all(&(encoded.len() as u16).to_be_bytes())?;
                        output.write_all(encoded)?;
                        output.flush()
                    });
                if result.is_err() {
                    std::process::exit(1);
                }
            }
        })?;
    while let Some(request) = WorkerRequest::read(&mut input)? {
        queries
            .try_send(request)
            .map_err(|_| io::Error::other("resolver request out of sequence"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_frames_are_bounded_and_separate_reused_queries() {
        use std::io::Cursor;
        let mut frames = Vec::new();
        for host in ["localhost".to_owned(), "a".repeat(MAX_FRAME)] {
            let request = WorkerRequest { host };
            frames.extend(request.encode());
        }
        let mut input = Cursor::new(frames);
        for expected in ["localhost".to_owned(), "a".repeat(MAX_FRAME)] {
            let decoded = WorkerRequest::read(&mut input).unwrap().unwrap();
            assert_eq!(decoded.host, expected);
        }
        assert!(WorkerRequest::read(&mut input).unwrap().is_none());
        for mut bad in [&[0][..], &[0, 0][..], &[0xff, 0xff][..], &[0, 2, b'x'][..]] {
            assert!(WorkerRequest::read(&mut bad).is_err());
        }
        assert!(WorkerRequest::new(String::new()).is_err());
        assert!(WorkerRequest::new("a".repeat(MAX_FRAME + 1)).is_err());
    }

    #[test]
    fn wire_reply_preserves_address_order_scope_and_flow_information() {
        let input = vec![
            SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 443, 17, 8)),
            "192.0.2.3:443".parse().unwrap(),
        ];
        let answer = WireAnswer::from_lookup(input.clone());
        let encoded = postcard::to_stdvec(&answer).unwrap();
        let result: WireAnswer = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(result.into_answer(443).unwrap(), input);
    }
}
