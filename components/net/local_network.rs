/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use http::Uri;
use if_addrs::IfAddr;
use net_traits::NetworkError;
use net_traits::request::{LocalNetworkAccess, Origin, Request};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit, oneshot};
use tokio::task::JoinSet;

use crate::embedder::NetToEmbedderMsg;
use crate::fetch::methods::FetchContext;
use crate::hosts::connection_destination;

/// The transport consumes the exact addresses checked by the permission gate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NetworkRoute {
    Direct(Arc<[SocketAddr]>),
    Tunnel(Uri),
}

impl NetworkRoute {
    /// The sorted endpoints used for local-network consent. A proxy-resolved name has none.
    pub(crate) fn known_peers(&self) -> Vec<SocketAddr> {
        match self {
            Self::Direct(addresses) => {
                let mut peers = addresses.to_vec();
                peers.sort_unstable();
                peers.dedup();
                peers
            },
            Self::Tunnel(uri) => uri
                .host()
                .and_then(|host| {
                    let ip = host.trim_matches(['[', ']']).parse().ok()?;
                    Some(SocketAddr::new(ip, uri.port_u16()?))
                })
                .into_iter()
                .collect(),
        }
    }
}

fn inside_subnet(address: IpAddr, interface: IpAddr, mask: IpAddr) -> bool {
    match (address.to_canonical(), interface, mask) {
        (IpAddr::V4(a), IpAddr::V4(b), IpAddr::V4(mask)) => {
            !mask.is_unspecified() && a & mask == b & mask
        },
        (IpAddr::V6(a), IpAddr::V6(b), IpAddr::V6(mask)) => {
            !mask.is_unspecified() && a & mask == b & mask
        },
        _ => false,
    }
}

fn non_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 0 && c == 2)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19))
                || (a == 198 && b == 51 && c == 100)
                || (a == 203 && b == 0 && c == 113)
        },
        IpAddr::V6(ip) => {
            let [a, b, c, d, e, f, g, h] = ip.segments();
            if [a, b, c, d, e, f] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return non_public(IpAddr::V4(std::net::Ipv4Addr::from_bits(
                    (u32::from(g) << 16) | u32::from(h),
                )));
            }
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || a & 0xffc0 == 0xfec0
                || [a, b, c, d, e, f] == [0; 6]
                || (a == 0x64 && b == 0xff9b && c == 1)
                || (a == 0x0100 && b == 0 && c == 0 && d == 0)
                || (a == 0x2001 && b == 0)
                || (a == 0x2001 && b == 0x0002)
                || (a == 0x2001 && (b & 0xfff0 == 0x0010 || b & 0xfff0 == 0x0020))
                || (a == 0x2001 && b == 0x0db8)
                || (a == 0x3fff && b & 0xf000 == 0)
        },
    }
}

fn protected_addresses(addresses: &[SocketAddr]) -> bool {
    if addresses.iter().any(|a| non_public(a.ip())) {
        return true;
    }
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        // If system interface information is unavailable, require consent.
        return true;
    };
    interfaces.iter().any(|interface| {
        let mask = match &interface.addr {
            IfAddr::V4(v4) => IpAddr::V4(v4.netmask),
            IfAddr::V6(v6) => IpAddr::V6(v6.netmask),
        };
        addresses
            .iter()
            .any(|a| inside_subnet(a.ip(), interface.ip(), mask))
    })
}

#[derive(Debug)]
struct ResolvedRoute {
    route: NetworkRoute,
    protected: bool,
    proxy_dns: bool,
}

struct LookupLimits {
    global: Semaphore,
    local_work: Semaphore,
    views: Mutex<FxHashMap<Option<WebViewId>, Weak<Semaphore>>>,
}

impl LookupLimits {
    fn new() -> Self {
        Self {
            global: Semaphore::new(64),
            local_work: Semaphore::new(64),
            views: Mutex::default(),
        }
    }

    async fn acquire(
        &self,
        view: Option<WebViewId>,
    ) -> io::Result<(OwnedSemaphorePermit, SemaphorePermit<'_>)> {
        let slots = {
            let mut views = self.views.lock();
            if let Some(slots) = views.get(&view).and_then(Weak::upgrade) {
                slots
            } else {
                if views.len() >= 64 {
                    views.retain(|_, slots| slots.strong_count() != 0);
                }
                if views.len() >= 1024 {
                    return Err(io::Error::other("too many concurrent DNS clients"));
                }
                let slots = Arc::new(Semaphore::new(8));
                views.insert(view, Arc::downgrade(&slots));
                slots
            }
        };
        // A busy view waits on its own quota before entering the global FIFO.
        let view_permit = slots.acquire_owned().await.map_err(io::Error::other)?;
        let global_permit = self.global.acquire().await.map_err(io::Error::other)?;
        Ok((view_permit, global_permit))
    }
}

/// Dropping the enclosing request aborts work still queued on the blocking pool.
async fn run_route_work<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let mut worker = JoinSet::new();
    worker.spawn_blocking(work);
    worker
        .join_next()
        .await
        .expect("one route worker was submitted")
        .map_err(io::Error::other)?
}

async fn resolve_in_process(
    host: String,
    port: u16,
    permits: (OwnedSemaphorePermit, SemaphorePermit<'static>),
) -> io::Result<Vec<SocketAddr>> {
    run_route_work(move || {
        let _permits = permits;
        servo_system_resolver::lookup(&host, port)
    })
    .await
}

async fn resolve(
    destination: Uri,
    proxy: bool,
    view: Option<WebViewId>,
    limits: &'static LookupLimits,
) -> io::Result<ResolvedRoute> {
    // Initializing the optional hosts-file override may read from disk. Keep
    // that case on the blocking pool, but without a configured hosts file the
    // lookup is an in-memory table check and stays on the current task.
    let destination = if crate::hosts::host_override_configured() {
        let local_slot = limits
            .local_work
            .acquire()
            .await
            .map_err(io::Error::other)?;
        run_route_work(move || {
            let _slot = local_slot;
            connection_destination(destination).map_err(io::Error::other)
        })
        .await?
    } else {
        connection_destination(destination).map_err(io::Error::other)?
    };
    let host = destination
        .host()
        .ok_or_else(|| io::Error::other("missing host"))?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = destination
        .port_u16()
        .ok_or_else(|| io::Error::other("missing port"))?;
    let literal = host.parse::<IpAddr>().ok();
    if proxy && literal.is_none() {
        // Preserve proxy-side DNS. Its final IP is not visible to the browser.
        return Ok(ResolvedRoute {
            route: NetworkRoute::Tunnel(destination),
            protected: true,
            proxy_dns: true,
        });
    }
    let addresses = if let Some(ip) = literal {
        vec![SocketAddr::new(ip, port)]
    } else {
        let permits = limits.acquire(view).await?;
        let host = host.to_owned();
        #[cfg(not(target_env = "ohos"))]
        let result = if crate::system_resolver::enabled() {
            crate::system_resolver::lookup(host, port, permits).await
        } else {
            resolve_in_process(host, port, permits).await
        };
        #[cfg(target_env = "ohos")]
        let result = resolve_in_process(host, port, permits).await;
        result?
    };
    if addresses.is_empty() {
        return Err(io::Error::other("no destination addresses"));
    }
    // Non-public destinations are protected unconditionally; avoid a
    // blocking-pool round trip for the common localhost/LAN case while
    // keeping the fail-closed interface enumeration for public addresses.
    if addresses.iter().any(|address| non_public(address.ip())) {
        let route = if proxy {
            NetworkRoute::Tunnel(destination)
        } else {
            NetworkRoute::Direct(addresses.into())
        };
        return Ok(ResolvedRoute {
            route,
            protected: true,
            proxy_dns: false,
        });
    }
    let slot = limits
        .local_work
        .acquire()
        .await
        .map_err(io::Error::other)?;
    run_route_work(move || {
        let _slot = slot;
        let protected = protected_addresses(&addresses);
        let route = if proxy {
            NetworkRoute::Tunnel(destination)
        } else {
            NetworkRoute::Direct(addresses.into())
        };
        Ok(ResolvedRoute {
            route,
            protected,
            proxy_dns: false,
        })
    })
    .await
}

pub(crate) async fn prepare(
    request: &Request,
    context: &FetchContext,
) -> Result<(Option<NetworkRoute>, bool), NetworkError> {
    let connector = context.state.connection_pools.connector();
    if !connector.requires_checked_route() {
        return Ok((None, false));
    }
    let url = request.current_url();
    let host = url.host_str().ok_or(NetworkError::ConnectionFailure)?;
    let port = url
        .port_or_known_default()
        .ok_or(NetworkError::ConnectionFailure)?;
    let uri: Uri = format!("{}://{host}:{port}/", url.scheme())
        .parse()
        .map_err(|_| NetworkError::ConnectionFailure)?;
    let proxy = connector.uses_proxy(&uri);
    static LOOKUPS: LazyLock<LookupLimits> = LazyLock::new(LookupLimits::new);
    let lookup = resolve(uri, proxy, request.target_webview_id, &LOOKUPS);
    let timeout = Duration::from_secs(servo_config::pref!(network_connection_timeout));
    let ResolvedRoute {
        route,
        protected,
        proxy_dns,
    } = tokio::time::timeout(timeout, lookup)
        .await
        .map_err(|_| NetworkError::ConnectionFailure)?
        .map_err(|_| NetworkError::ConnectionFailure)?;
    if protected {
        let deny = NetworkError::LocalNetworkAccessDenied;
        let (Some(webview), Some(pipeline)) = (request.target_webview_id, request.pipeline_id)
        else {
            return Err(deny);
        };
        let origin = request
            .client
            .as_ref()
            .map(|client| &client.origin)
            .unwrap_or(&request.origin);
        let access = LocalNetworkAccess {
            peers: route.known_peers(),
            document_token: request
                .client
                .as_ref()
                .and_then(|client| client.network_document_token),
            network_worker_token: request
                .client
                .as_ref()
                .and_then(|client| client.network_worker_token),
            webview,
            pipeline,
            request: request.id,
            initiator: match origin {
                Origin::Origin(o) => Some(o.clone()),
                Origin::Client => None,
            },
            destination: url.origin(),
            first_hop: request.url_list.len() == 1,
            proxy_dns,
            private_profile: context.state.private_profile,
        };
        let (reply, decision) = oneshot::channel();
        context
            .state
            .embedder_proxy
            .send(NetToEmbedderMsg::LocalNetworkAccess(access, reply));
        if !tokio::time::timeout(Duration::from_secs(60), decision)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false)
        {
            return Err(deny);
        }
    }
    Ok((Some(route), protected))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classifies_local_addresses_and_interface_prefixes() {
        for local in [
            "127.0.0.1",
            "192.168.1.3",
            "100.64.0.2",
            "169.254.2.1",
            "::1",
            "::ffff:10.0.0.2",
            "64:ff9b::c0a8:0103",
            "64:ff9b:1::808:808",
            "240.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "100::1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "fe80::5",
            "fd00::5",
            "fec0::5",
        ] {
            assert!(non_public(local.parse().unwrap()), "{local}");
        }
        assert!(non_public("2001:db8::1".parse().unwrap()));
        assert!(non_public("3fff:abc::1".parse().unwrap()));
        for public in ["8.8.8.8", "100.128.0.1", "2001:4860::1", "64:ff9b::808:808"] {
            assert!(!non_public(public.parse().unwrap()), "{public}");
        }
        for (dest, net, mask, expected) in [
            ("203.0.113.9", "203.0.113.12", "255.255.255.0", true),
            ("203.0.112.9", "203.0.113.12", "255.255.255.0", false),
            (
                "2001:db8:1::4",
                "2001:db8:1::3",
                "ffff:ffff:ffff:ffff::",
                true,
            ),
            ("8.8.8.8", "127.0.0.1", "0.0.0.0", false),
        ] {
            assert_eq!(
                inside_subnet(
                    dest.parse().unwrap(),
                    net.parse().unwrap(),
                    mask.parse().unwrap()
                ),
                expected
            );
        }
    }

    #[tokio::test]
    async fn local_resolver_preserves_ports_and_keeps_local_names_out_of_the_filter() {
        static LIMITS: LazyLock<LookupLimits> = LazyLock::new(LookupLimits::new);
        let resolved = resolve(
            "http://localhost:64321/".parse().unwrap(),
            false,
            None,
            &LIMITS,
        )
        .await
        .unwrap();
        let NetworkRoute::Direct(addresses) = resolved.route else {
            panic!("expected a direct route")
        };
        assert!(!addresses.is_empty());
        assert!(addresses.iter().all(|addr| addr.port() == 64321));
        assert!(resolved.protected);
    }

    #[tokio::test]
    async fn literal_and_proxy_routes_work_with_all_dns_slots_occupied() {
        static LIMITS: LazyLock<LookupLimits> = LazyLock::new(LookupLimits::new);
        let _all = LIMITS.global.acquire_many(64).await.unwrap();
        let uri: Uri = "https://fixture.invalid:443/".parse().unwrap();
        let ResolvedRoute {
            route,
            protected,
            proxy_dns: unknown,
        } = tokio::time::timeout(
            Duration::from_secs(5),
            resolve(uri.clone(), true, None, &LIMITS),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(route, NetworkRoute::Tunnel(uri));
        assert!(protected && unknown);
        let literal = tokio::time::timeout(
            Duration::from_secs(5),
            resolve(
                "http://127.0.0.1:81/".parse().unwrap(),
                false,
                None,
                &LIMITS,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            literal.route.known_peers(),
            ["127.0.0.1:81".parse().unwrap()]
        );
        assert!(literal.protected);
    }

    #[tokio::test]
    async fn one_view_cannot_exhaust_dns_and_cancelled_waiters_release_the_queue() {
        let limits = LookupLimits::new();
        let view = Some(servo_base::id::TEST_WEBVIEW_ID);
        let mut active = Vec::new();
        for _ in 0..8 {
            active.push(limits.acquire(view).await.unwrap());
        }
        let mut cancelled = Box::pin(limits.acquire(view));
        assert!(futures::FutureExt::now_or_never(cancelled.as_mut()).is_none());
        let other = limits.acquire(None).await.unwrap();
        assert_eq!(limits.global.available_permits(), 55);
        drop(cancelled);
        active.pop();
        let resumed = limits.acquire(view).await.unwrap();
        drop((active, other, resumed));
        assert_eq!(limits.global.available_permits(), 64);
        assert!(
            limits
                .views
                .lock()
                .values()
                .all(|slots| slots.strong_count() == 0)
        );
    }
}
