/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};

use bitflags::bitflags;
use cookie::Cookie;
use embedder_traits::GenericEmbedderProxy;
use log::warn;
use net::embedder::NetToEmbedderMsg;
pub use net_traits::SiteDataError;
use net_traits::pub_domains::registered_domain_name;
use net_traits::{CookieOperationId, ResourceThreads, SITE_DATA_TIMEOUT};
use rustc_hash::FxHashMap;
use servo_url::ServoUrl;
use storage_traits::StorageThreads;
use storage_traits::webstorage_thread::WebStorageType;
use tokio::sync::oneshot;
use url::Url;

use crate::CookieSource;

bitflags! {
    /// Identifies categories of site data associated with a site.
    ///
    /// This type is used by `SiteDataManager` to query, describe, and manage
    /// different kinds of data stored by the user agent for a given site.
    ///
    /// Additional storage categories (e.g. IndexedDB) may be added in the
    /// future.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct StorageType: u8 {
        /// Corresponds to the HTTP cookies:
        /// <https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/Cookies>
        const Cookies = 1 << 0;

        /// Corresponds to the `localStorage` Web API:
        /// <https://developer.mozilla.org/en-US/docs/Web/API/Window/localStorage>
        const Local   = 1 << 1;

        /// Corresponds to the `sessionStorage` Web API:
        /// <https://developer.mozilla.org/en-US/docs/Web/API/Window/sessionStorage>
        const Session = 1 << 2;
        /// Installed service worker registrations and their validated scripts.
        const ServiceWorkers = 1 << 3;
    }
}

/// Storage profile served by a site-data operation. Worker management spans both.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SiteDataProfile {
    Public,
    Private,
    Both,
}

/// One requested storage operation that could not be confirmed.
#[derive(Clone, Debug, PartialEq)]
pub struct SiteDataFailure {
    pub storage_type: StorageType,
    pub profile: SiteDataProfile,
    pub error: SiteDataError,
}

/// Available sites and any failures encountered while collecting them.
#[derive(Default)]
pub struct SiteDataListing {
    pub sites: Vec<SiteData>,
    pub failures: Vec<SiteDataFailure>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SiteData {
    name: String,
    storage_types: StorageType,
}

impl SiteData {
    pub fn new(name: impl Into<String>, storage_types: StorageType) -> SiteData {
        SiteData {
            name: name.into(),
            storage_types,
        }
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn storage_types(&self) -> StorageType {
        self.storage_types
    }
}

/// The response data for a pending embedder cookie operation.
pub(crate) enum CookieOperationResponse {
    /// Cookies returned from a get operation.
    Cookies(Vec<Cookie<'static>>),
    /// Acknowledgement that a operation is completed.
    Done(Result<(), SiteDataError>),
    Failed(SiteDataError),
}

/// A callback for a pending embedder cookie operation,
/// paired with the [`CookieOperationResponse`].
enum CookieOperationCallback {
    Cookies(Box<dyn FnOnce(Vec<Cookie<'static>>)>),
    Done(Box<dyn FnOnce()>),
    DoneAfterResponses {
        first: Option<Result<(), SiteDataError>>,
        callback: Box<dyn FnOnce(Result<(), SiteDataError>)>,
    },
}

struct PendingCookieOperation {
    callback: CookieOperationCallback,
    /// Dropping the sender cancels the deadline task on completion or shutdown.
    cancel_deadline: oneshot::Sender<()>,
}

/// Provides APIs for inspecting and managing site data.
///
/// `SiteDataManager` exposes information about data that is conceptually
/// associated with a site (equivalent to an eTLD+1), such as web exposed
/// storage mechanisms like `localStorage` and `sessionStorage`.
///
/// Embedders can list and clear cookies, Web Storage and Service Worker
/// registrations for selected sites and inspect failures by storage type.
///
/// Note: Network layer state (such as the HTTP cache) is intentionally not
/// handled by `SiteDataManager`. That functionality lives in `NetworkManager`.
pub struct SiteDataManager {
    constellation: crate::proxies::ConstellationProxy,
    public_resource_threads: ResourceThreads,
    private_resource_threads: ResourceThreads,
    public_storage_threads: StorageThreads,
    private_storage_threads: StorageThreads,
    next_cookie_op_id: Cell<u64>,
    pending_cookie_callbacks: RefCell<FxHashMap<CookieOperationId, PendingCookieOperation>>,
    net_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    runtime: tokio::runtime::Handle,
}

impl SiteDataManager {
    pub(crate) fn new(
        public_resource_threads: ResourceThreads,
        private_resource_threads: ResourceThreads,
        public_storage_threads: StorageThreads,
        private_storage_threads: StorageThreads,
        constellation: crate::proxies::ConstellationProxy,
        net_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            constellation,
            public_resource_threads,
            private_resource_threads,
            public_storage_threads,
            private_storage_threads,
            next_cookie_op_id: Cell::new(0),
            pending_cookie_callbacks: RefCell::new(FxHashMap::default()),
            net_proxy,
            runtime,
        }
    }

    /// Return a list of sites that have associated site data.
    ///
    /// The returned list is filtered by the provided `storage_types` bitflags.
    /// Each [`SiteData`] entry represents a site (equivalent to an eTLD+1)
    /// and indicates which kinds of storage data are present for it (e.g.
    /// localStorage, sessionStorage).
    ///
    /// The returned list is sorted by site name.
    ///
    /// Both public and private storage are included in the result.
    /// Use `site_data_with_status` to distinguish missing data from a failed backend.
    pub fn site_data(&self, storage_types: StorageType) -> Vec<SiteData> {
        let report = self.site_data_with_status(storage_types);
        for failure in report.failures {
            warn!("Could not list site data: {failure:?}");
        }
        report.sites
    }

    fn profiles(&self) -> [(SiteDataProfile, &ResourceThreads, &StorageThreads); 2] {
        [
            (
                SiteDataProfile::Public,
                &self.public_resource_threads,
                &self.public_storage_threads,
            ),
            (
                SiteDataProfile::Private,
                &self.private_resource_threads,
                &self.private_storage_threads,
            ),
        ]
    }

    fn request_workers<T>(
        &self,
        message: impl FnOnce(
            std::sync::mpsc::Sender<Result<T, SiteDataError>>,
        ) -> servo_constellation_traits::EmbedderToConstellationMessage,
    ) -> Result<T, SiteDataError> {
        let (reply, received) = std::sync::mpsc::channel();
        self.constellation
            .try_send(message(reply))
            .map_err(|_| SiteDataError::Unavailable)?;
        received.recv_timeout(SITE_DATA_TIMEOUT)?
    }

    /// List available data and report which requested types and profiles could not be read.
    pub fn site_data_with_status(&self, storage_types: StorageType) -> SiteDataListing {
        let mut all_sites: FxHashMap<String, StorageType> = FxHashMap::default();
        let mut failures = Vec::new();
        let mut record =
            |storage_type, profile, result: Result<Vec<String>, SiteDataError>| match result {
                Ok(names) => {
                    for name in names {
                        *all_sites.entry(name).or_insert(StorageType::empty()) |= storage_type;
                    }
                },
                Err(error) => failures.push(SiteDataFailure {
                    storage_type,
                    profile,
                    error,
                }),
            };
        if storage_types.contains(StorageType::ServiceWorkers) {
            record(StorageType::ServiceWorkers, SiteDataProfile::Both,
                self.request_workers(servo_constellation_traits::EmbedderToConstellationMessage::WorkerRegistrationSites));
        }
        for (profile, cookies, storage) in self.profiles() {
            if storage_types.contains(StorageType::Cookies) {
                record(
                    StorageType::Cookies,
                    profile,
                    cookies
                        .try_cookies()
                        .map(|sites| sites.into_iter().map(|site| site.name).collect()),
                );
            }
            for (flag, backend) in [
                (StorageType::Local, WebStorageType::Local),
                (StorageType::Session, WebStorageType::Session),
            ] {
                if storage_types.contains(flag) {
                    record(
                        flag,
                        profile,
                        storage.try_webstorage_origins(backend).map(|origins| {
                            origins
                                .into_iter()
                                .filter_map(|origin| storage_site_name(&origin.name))
                                .collect()
                        }),
                    );
                }
            }
        }
        let mut sites: Vec<_> = all_sites
            .into_iter()
            .map(|(name, types)| SiteData::new(name, types))
            .collect();
        sites.sort_by(|a, b| a.name.cmp(&b.name));
        SiteDataListing { sites, failures }
    }

    /// Clear each requested storage type in both profiles. Errors identify every
    /// profile and storage type whose removal could not be confirmed.
    pub fn clear_site_data(
        &self,
        sites: &[&str],
        storage_types: StorageType,
    ) -> Result<(), Vec<SiteDataFailure>> {
        let mut failures = Vec::new();
        let mut record = |storage_type, profile, result: Result<(), SiteDataError>| {
            if let Err(error) = result {
                failures.push(SiteDataFailure {
                    storage_type,
                    profile,
                    error,
                });
            }
        };
        if storage_types.contains(StorageType::ServiceWorkers) {
            let result = self.request_workers(|reply|
                servo_constellation_traits::EmbedderToConstellationMessage::ClearWorkerRegistrationSites(
                    sites.iter().map(|site| (*site).to_owned()).collect(), reply));
            record(StorageType::ServiceWorkers, SiteDataProfile::Both, result);
        }
        for (profile, cookies, storage) in self.profiles() {
            if storage_types.contains(StorageType::Cookies) {
                record(
                    StorageType::Cookies,
                    profile,
                    cookies.clear_cookies_for_sites(sites),
                );
            }
            for (flag, backend) in [
                (StorageType::Local, WebStorageType::Local),
                (StorageType::Session, WebStorageType::Session),
            ] {
                if storage_types.contains(flag) {
                    record(
                        flag,
                        profile,
                        storage.clear_webstorage_for_sites(backend, sites),
                    );
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures)
        }
    }

    /// Clears all cookies from both the public and private cookie jars.
    ///
    /// An optional callback is provided for async operation.
    /// The legacy callback signals completion. Use `clear_cookies_with_result` to observe errors.
    pub fn clear_cookies(&self, callback: Option<Box<dyn FnOnce()>>) {
        if let Some(callback) = callback {
            self.clear_cookies_with_result(move |result| {
                if let Err(error) = result {
                    warn!("{error}");
                }
                callback();
            });
        } else if let Err(error) = self.try_clear_cookies() {
            warn!("{error}");
        }
    }

    /// Complete only after both profiles have responded and the public profile is durable.
    pub fn try_clear_cookies(&self) -> Result<(), SiteDataError> {
        let public = self.public_resource_threads.clear_cookies();
        let private = self.private_resource_threads.clear_cookies();
        public.and(private)
    }

    /// Asynchronously report the outcome of clearing both cookie profiles.
    pub fn clear_cookies_with_result(
        &self,
        callback: impl FnOnce(Result<(), SiteDataError>) + 'static,
    ) {
        self.clear_both_async(ResourceThreads::clear_cookies_async, callback);
    }

    /// Delete all session cookies (cookies that have no expiry or max-age).
    ///
    /// Session cookies from both the public and private browsing session cookies are removed.
    /// An optional callback is provided for async operation.
    pub fn clear_session_cookies(&self, callback: Option<Box<dyn FnOnce()>>) {
        match callback {
            None => {
                self.public_resource_threads.clear_session_cookies();
                self.private_resource_threads.clear_session_cookies();
            },
            Some(callback) => {
                self.clear_session_cookies_with_result(move |result| {
                    if let Err(error) = result {
                        warn!("Could not confirm session-cookie removal: {error}");
                    }
                    callback();
                });
            },
        }
    }

    /// Report success once both profiles acknowledge removal of their session cookies.
    pub fn clear_session_cookies_with_result(
        &self,
        callback: impl FnOnce(Result<(), SiteDataError>) + 'static,
    ) {
        self.clear_both_async(ResourceThreads::clear_session_cookies_async, callback);
    }

    fn clear_both_async(
        &self,
        send: impl Fn(&ResourceThreads, CookieOperationId) -> Result<(), SiteDataError>,
        callback: impl FnOnce(Result<(), SiteDataError>) + 'static,
    ) {
        let id = self.register_callback(CookieOperationCallback::DoneAfterResponses {
            first: None,
            callback: Box::new(callback),
        });
        for threads in [
            &self.public_resource_threads,
            &self.private_resource_threads,
        ] {
            if let Err(error) = send(threads, id) {
                self.net_proxy
                    .send(NetToEmbedderMsg::EmbedderCookiesCleared(id, Err(error)));
            }
        }
    }

    /// Returns the cookies for the domain associated with the given [`Url`].
    pub fn cookies_for_url(&self, url: Url, source: CookieSource) -> Vec<Cookie<'static>> {
        self.public_resource_threads
            .cookies_for_url(url.into(), source)
    }

    /// Asynchronously returns the cookies for the domain associated with the given [`Url`].
    pub fn cookies_for_url_async(
        &self,
        url: Url,
        source: CookieSource,
        callback: impl FnOnce(Vec<Cookie<'static>>) + 'static,
    ) {
        let id = self.register_callback(CookieOperationCallback::Cookies(Box::new(callback)));
        if let Err(error) =
            self.public_resource_threads
                .cookies_for_url_async(id, url.into(), source)
        {
            self.net_proxy
                .send(NetToEmbedderMsg::CookieOperationFailed(id, error));
        }
    }

    /// Sets a cookie for the domain associated with the given [`Url`].
    ///
    /// An optional callback is provided for async operation.
    pub fn set_cookie_for_url(
        &self,
        url: Url,
        cookie: Cookie<'static>,
        callback: Option<Box<dyn FnOnce()>>,
    ) {
        match callback {
            None => {
                self.public_resource_threads.set_cookie_for_url_sync(
                    url.into(),
                    cookie,
                    CookieSource::HTTP,
                );
            },
            Some(callback) => {
                let id = self.register_callback(CookieOperationCallback::Done(callback));
                if let Err(error) = self.public_resource_threads.set_cookie_for_url_async(
                    id,
                    url.into(),
                    cookie,
                    CookieSource::HTTP,
                ) {
                    self.net_proxy
                        .send(NetToEmbedderMsg::CookieOperationFailed(id, error));
                }
            },
        }
    }

    /// Handle a cookie operation response from the resource thread.
    ///
    /// This is called by the event loop when an embedder cookie response is received.
    pub(crate) fn handle_cookie_response(
        &self,
        id: CookieOperationId,
        response: CookieOperationResponse,
    ) {
        let pending = self.pending_cookie_callbacks.borrow_mut().remove(&id);
        let Some(PendingCookieOperation {
            callback,
            cancel_deadline,
        }) = pending
        else {
            // A late backend acknowledgement or deadline can already be in the event queue.
            return;
        };
        match (response, callback) {
            (CookieOperationResponse::Cookies(cookies), CookieOperationCallback::Cookies(cb)) => {
                cb(cookies);
            },
            (CookieOperationResponse::Done(Ok(())), CookieOperationCallback::Done(cb)) => {
                cb();
            },
            (
                CookieOperationResponse::Done(result),
                CookieOperationCallback::DoneAfterResponses { first, callback },
            ) => {
                if let Some(previous) = first {
                    callback(previous.and(result));
                } else {
                    self.pending_cookie_callbacks.borrow_mut().insert(
                        id,
                        PendingCookieOperation {
                            callback: CookieOperationCallback::DoneAfterResponses {
                                first: Some(result),
                                callback,
                            },
                            cancel_deadline,
                        },
                    );
                }
            },
            (response, callback) => {
                let error = match response {
                    CookieOperationResponse::Failed(error) |
                    CookieOperationResponse::Done(Err(error)) => error,
                    _ => SiteDataError::Unavailable,
                };
                match callback {
                    CookieOperationCallback::DoneAfterResponses { first, callback } => {
                        callback(first.unwrap_or(Ok(())).and(Err(error)));
                    },
                    CookieOperationCallback::Done(callback) => {
                        warn!("Could not confirm cookie update: {error}");
                        callback();
                    },
                    CookieOperationCallback::Cookies(callback) => {
                        warn!("Could not read cookies: {error}");
                        callback(Vec::new());
                    },
                }
            },
        }
    }

    /// Drop all pending cookie-operation callbacks without invoking them.
    ///
    /// Used during Servo teardown so embedder callback pointers and user data
    /// are not accessed after the corresponding handle has been freed.
    pub fn cancel_pending_callbacks(&self) {
        let pending = std::mem::take(&mut *self.pending_cookie_callbacks.borrow_mut());
        drop(pending);
    }

    fn register_callback(&self, callback: CookieOperationCallback) -> CookieOperationId {
        let id = CookieOperationId(self.next_cookie_op_id.get());
        self.next_cookie_op_id.set(id.0 + 1);
        let (cancel_deadline, finished) = oneshot::channel();
        self.pending_cookie_callbacks.borrow_mut().insert(
            id,
            PendingCookieOperation {
                callback,
                cancel_deadline,
            },
        );
        let proxy = self.net_proxy.clone();
        let deadline = tokio::time::Instant::now() + SITE_DATA_TIMEOUT;
        self.runtime.spawn(async move {
            if tokio::time::timeout_at(deadline, finished).await.is_err() {
                proxy.send(NetToEmbedderMsg::CookieOperationFailed(
                    id,
                    SiteDataError::TimedOut,
                ));
            }
        });
        id
    }
}

/// Opaque origins and unreadable legacy origin names have no displayable site.
fn storage_site_name(origin: &str) -> Option<String> {
    let url = ServoUrl::parse(origin).ok()?;
    registered_domain_name(&url).map(|host| host.to_string())
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use embedder_traits::EventLoopWaker;
    use net_traits::CoreResourceMsg;
    use servo_base::generic_channel;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clearing_cookies_reports_a_silent_profile_once_and_accepts_later_operations() {
        struct Waker;
        impl EventLoopWaker for Waker {
            fn clone_box(&self) -> Box<dyn EventLoopWaker> {
                Box::new(Waker)
            }
            fn wake(&self) {}
        }
        let (public, public_rx) = generic_channel::channel().unwrap();
        let (private, private_rx) = generic_channel::channel().unwrap();
        let storage = StorageThreads::new(
            generic_channel::channel().unwrap().0,
            generic_channel::channel().unwrap().0,
            generic_channel::channel().unwrap().0,
            generic_channel::channel().unwrap().0,
        );
        let (sender, events) = crossbeam_channel::unbounded();
        let manager = SiteDataManager::new(
            ResourceThreads::new(public),
            ResourceThreads::new(private),
            storage.clone(),
            storage,
            crate::proxies::ConstellationProxy::new().0,
            GenericEmbedderProxy {
                sender,
                event_loop_waker: Box::new(Waker),
            },
            tokio::runtime::Handle::current(),
        );
        let results = Rc::new(RefCell::new(Vec::new()));
        let record = |name| {
            let results = results.clone();
            move |result| results.borrow_mut().push((name, result))
        };
        manager.clear_cookies_with_result(record("silent"));
        let Ok(CoreResourceMsg::EmbedderClearCookies(silent)) = public_rx.try_recv() else {
            panic!("expected a cookie clear request")
        };
        assert!(
            matches!(private_rx.try_recv(), Ok(CoreResourceMsg::EmbedderClearCookies(id)) if id == silent)
        );
        manager.handle_cookie_response(silent, CookieOperationResponse::Done(Ok(())));
        assert!(results.borrow().is_empty());

        manager.clear_session_cookies_with_result(record("healthy"));
        let Ok(CoreResourceMsg::EmbedderClearSessionCookies(healthy)) = public_rx.try_recv() else {
            panic!("expected a session-cookie clear request")
        };
        assert!(
            matches!(private_rx.try_recv(), Ok(CoreResourceMsg::EmbedderClearSessionCookies(id)) if id == healthy)
        );
        for _ in 0..2 {
            manager.handle_cookie_response(healthy, CookieOperationResponse::Done(Ok(())));
        }
        assert_eq!(*results.borrow(), [("healthy", Ok(()))]);

        let limit = SITE_DATA_TIMEOUT + std::time::Duration::from_secs(3);
        let NetToEmbedderMsg::CookieOperationFailed(id, SiteDataError::TimedOut) =
            events.recv_timeout(limit).unwrap()
        else {
            panic!("expected a cookie operation timeout")
        };
        assert_eq!(id, silent);
        manager
            .handle_cookie_response(id, CookieOperationResponse::Failed(SiteDataError::TimedOut));
        manager.handle_cookie_response(silent, CookieOperationResponse::Done(Ok(())));
        assert_eq!(
            *results.borrow(),
            [
                ("healthy", Ok(())),
                ("silent", Err(SiteDataError::TimedOut))
            ]
        );

        // Cancelling pending callbacks drops them without invoking or
        // reporting results for late backend acknowledgements.
        manager.clear_cookies_with_result(record("cancelled"));
        let Ok(CoreResourceMsg::EmbedderClearCookies(cancelled)) = public_rx.try_recv() else {
            panic!("expected a cookie clear request")
        };
        assert!(
            matches!(private_rx.try_recv(), Ok(CoreResourceMsg::EmbedderClearCookies(id)) if id == cancelled)
        );
        manager.cancel_pending_callbacks();
        assert!(manager.pending_cookie_callbacks.borrow().is_empty());
        manager.handle_cookie_response(cancelled, CookieOperationResponse::Done(Ok(())));
        manager.handle_cookie_response(cancelled, CookieOperationResponse::Done(Ok(())));
        assert_eq!(
            *results.borrow(),
            [
                ("healthy", Ok(())),
                ("silent", Err(SiteDataError::TimedOut))
            ]
        );

        drop(private_rx);
        manager.clear_cookies_with_result(record("disconnected"));
        let Ok(CoreResourceMsg::EmbedderClearCookies(last)) = public_rx.try_recv() else {
            panic!("expected the surviving profile to receive its request")
        };
        let NetToEmbedderMsg::EmbedderCookiesCleared(id, Err(error)) =
            events.recv_timeout(limit).unwrap()
        else {
            panic!("expected a profile dispatch failure")
        };
        assert_eq!((id, error), (last, SiteDataError::Unavailable));
        manager.handle_cookie_response(last, CookieOperationResponse::Done(Err(error)));
        manager.handle_cookie_response(last, CookieOperationResponse::Done(Ok(())));
        assert_eq!(
            results.borrow().last(),
            Some(&("disconnected", Err(SiteDataError::Unavailable)))
        );
        assert!(manager.pending_cookie_callbacks.borrow().is_empty());
    }

    #[test]
    fn storage_site_names_skip_opaque_and_malformed_entries() {
        for name in [
            "null",
            "",
            "invalid stored origin",
            "data:text/plain,fixture",
        ] {
            assert_eq!(storage_site_name(name), None);
        }
        assert_eq!(
            storage_site_name("https://www.example.org:8443").as_deref(),
            Some("example.org")
        );
        assert_eq!(
            storage_site_name("http://127.0.0.1").as_deref(),
            Some("127.0.0.1")
        );
    }
}
