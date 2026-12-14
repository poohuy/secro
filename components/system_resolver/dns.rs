/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::CString;
use std::{io, ptr};

#[cfg(unix)]
use libc::{
    AF_INET, AF_INET6, SOCK_STREAM, addrinfo as AddrInfo, freeaddrinfo, getaddrinfo,
    sockaddr_in as SockAddrV4, sockaddr_in6 as SockAddrV6,
};
use socket2::SockAddr;
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{
    ADDRINFOA as AddrInfo, AF_INET, AF_INET6, SOCK_STREAM, SOCKADDR_IN as SockAddrV4,
    SOCKADDR_IN6 as SockAddrV6, freeaddrinfo, getaddrinfo,
};

struct AddressList(*mut AddrInfo);

impl Drop for AddressList {
    #[expect(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: only a successful non-null getaddrinfo result can create this owner.
        // The list outlives all of its borrowed nodes and is released exactly once.
        unsafe { freeaddrinfo(self.0) }
    }
}

/// Obtain TCP addresses from the system resolver.
#[expect(unsafe_code)]
pub fn lookup(host: &str, port: u16) -> io::Result<super::Answer> {
    #[cfg(windows)]
    {
        // The standard socket library initializes Winsock. This socket remains unbound.
        static INITIALIZED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if INITIALIZED.get().is_none() {
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
            let _ = INITIALIZED.set(());
        }
    }
    let input = CString::new(host)?;
    // SAFETY: zeroed addrinfo fields are the platform-defined defaults for input hints.
    let mut hints: AddrInfo = unsafe { std::mem::zeroed() };
    hints.ai_socktype = SOCK_STREAM;
    let mut first = ptr::null_mut();
    // SAFETY: the name, hints and output pointer live through the call. A null service
    // requests addresses only. AddressList takes ownership on success.
    let status = unsafe { getaddrinfo(input.as_ptr().cast(), ptr::null(), &hints, &mut first) };
    if status != 0 || first.is_null() {
        return Err(io::Error::other(format!(
            "system address lookup failed ({status})"
        )));
    }
    let list = AddressList(first);
    let mut next = list.0;
    let mut addresses = Vec::new();
    for _ in 0..32 {
        // SAFETY: the system owns the linked nodes until AddressList is dropped.
        let Some(entry) = (unsafe { next.as_ref() }) else {
            break;
        };
        next = entry.ai_next;
        let family = entry.ai_family;
        #[cfg(windows)]
        let Ok(family) = u16::try_from(family) else {
            continue;
        };
        let minimum = if family == AF_INET {
            size_of::<SockAddrV4>()
        } else if family == AF_INET6 {
            size_of::<SockAddrV6>()
        } else {
            continue;
        };
        #[cfg(unix)]
        let len = entry.ai_addrlen as usize;
        #[cfg(windows)]
        let len = entry.ai_addrlen;
        if entry.ai_addr.is_null() || len < minimum || len > size_of::<socket2::SockAddrStorage>() {
            return Err(io::Error::other("invalid system socket address length"));
        }
        // SAFETY: ai_addrlen is the size of the address returned by getaddrinfo.
        // The checks above bound the copy by the destination's capacity.
        let (_, address) = unsafe {
            SockAddr::try_init(|storage, used| {
                ptr::copy_nonoverlapping(entry.ai_addr.cast::<u8>(), storage.cast::<u8>(), len);
                *used = len as _;
                Ok(())
            })?
        };
        let mut address = address
            .as_socket()
            .ok_or_else(|| io::Error::other("invalid system socket family"))?;
        address.set_port(port);
        addresses.push(address);
    }
    Ok(addresses)
}
