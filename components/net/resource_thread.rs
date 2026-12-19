/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A thread that takes a URL and streams back the binary data.

use std::borrow::ToOwned;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::thread;

use cookie::Cookie;
use embedder_traits::GenericEmbedderProxy;
use hyper_serde::Serde;
use log::{debug, trace};
use net_traits::blob_url_store::{BlobTokenCommunicator, parse_blob_url};
use net_traits::filemanager_thread::{BlobClient, FileTokenCheck};
use net_traits::pub_domains::public_suffix_list_size_of;
use net_traits::request::{BackpressureMode, RequestBuilder, RequestId};
use net_traits::response::Response;
use net_traits::{
    AsyncRuntime, BrowserResourceThreads, ChannelFetchTaskTarget, CookieData, CookieSource,
    CoreResourceMsg, CoreResourceThread, DiscardFetch, FetchChannels, FetchTaskTarget,
    NetworkError, ResourceThreads, WebSocketDomAction, WebSocketNetworkEvent,
};
use parking_lot::{Mutex, RwLock};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, ReportsChan,
    perform_memory_report,
};
use profile_traits::path;
use profile_traits::time::ProfilerChan;
use rustc_hash::FxHashMap;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use servo_base::generic_channel::{
    self, CallbackSetter, GenericReceiver, GenericReceiverSet, GenericSelectionResult,
    GenericSender,
};
use servo_url::ServoUrl;
use tokio::sync::watch;

use crate::async_runtime::{init_async_runtime, spawn_task};
use crate::connector::{
    CACertificates, CertificateErrorOverrideManager, HttpConnectionPools, ProxyConnector,
};
use crate::cookie::{CookieAccess, ServoCookie};
use crate::cookie_storage::CookieStorage;
use crate::embedder::NetToEmbedderMsg;
use crate::fetch::cors_cache::CorsCache;
use crate::fetch::methods::{
    BackpressureListener, CancellationListener, FetchContext, WebSocketChannel, fetch,
};
use crate::filemanager_thread::FileManager;
use crate::hsts::{self, HstsList};
use crate::http_cache::{HttpCache, HttpCacheAssignment};
use crate::http_loader::HttpState;
use crate::protocols::ProtocolRegistry;
use crate::request_interceptor::RequestInterceptor;
use crate::websocket_loader::create_handshake_request;

/// Load a file with CA certificate and produce a RootCertStore with the results.
fn load_root_cert_store_from_file(file_path: String) -> io::Result<Vec<CertificateDer<'static>>> {
    let mut pem = BufReader::new(File::open(file_path)?);

    let certs = CertificateDer::pem_reader_iter(&mut pem)
        .filter_map(|cert| {
            cert.inspect_err(|e| log::error!("Could not load certificate ({e}). Ignoring it."))
                .ok()
        })
        .collect();
    Ok(certs)
}

/// Returns a tuple of (public, private) senders to the new threads.
#[expect(clippy::too_many_arguments)]
pub fn new_resource_threads(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    storage_directory: PathBuf,
    cache_directory: PathBuf,
    certificate_path: Option<String>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
) -> (ResourceThreads, ResourceThreads, Box<dyn AsyncRuntime>) {
    let (public, private, runtime) = new_browser_resource_threads(
        devtools_sender,
        time_profiler_chan,
        mem_profiler_chan,
        embedder_proxy,
        storage_directory,
        cache_directory,
        certificate_path,
        ignore_certificate_errors,
        protocols,
    );
    (public.browser, private.browser, runtime)
}

/// Create independent browser and content endpoints for both profiles.
#[expect(clippy::too_many_arguments)]
pub fn new_browser_resource_threads(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    storage_directory: PathBuf,
    cache_directory: PathBuf,
    certificate_path: Option<String>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
) -> (
    BrowserResourceThreads,
    BrowserResourceThreads,
    Box<dyn AsyncRuntime>,
) {
    // Initialize the async runtime, and get a handle to it for use in clean shutdown.
    let async_runtime = init_async_runtime();

    let ca_certificates = certificate_path
        .and_then(|path| {
            Some(CACertificates::Override(
                load_root_cert_store_from_file(path).ok()?,
            ))
        })
        .unwrap_or_default();

    let (public_core, private_core) = new_core_resource_channels(
        devtools_sender,
        time_profiler_chan,
        mem_profiler_chan,
        embedder_proxy,
        storage_directory,
        cache_directory,
        ca_certificates,
        ignore_certificate_errors,
        protocols,
    );
    (public_core, private_core, async_runtime)
}

/// Create a CoreResourceThread
#[expect(clippy::too_many_arguments)]
pub fn new_core_resource_thread(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    storage_directory: PathBuf,
    cache_directory: PathBuf,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
) -> (CoreResourceThread, CoreResourceThread) {
    let (public, private) = new_core_resource_channels(
        devtools_sender,
        time_profiler_chan,
        mem_profiler_chan,
        embedder_proxy,
        storage_directory,
        cache_directory,
        ca_certificates,
        ignore_certificate_errors,
        protocols,
    );
    (public.browser.core_thread, private.browser.core_thread)
}

#[expect(clippy::too_many_arguments)]
pub fn new_core_resource_channels(
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    time_profiler_chan: ProfilerChan,
    mem_profiler_chan: MemProfilerChan,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    storage_directory: PathBuf,
    cache_directory: PathBuf,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    protocols: Arc<ProtocolRegistry>,
) -> (BrowserResourceThreads, BrowserResourceThreads) {
    let ignore_certificate_errors =
        crate::effective_ignore_certificate_errors(ignore_certificate_errors);
    let (public_setup_chan, public_setup_port) = generic_channel::channel().unwrap();
    let (private_setup_chan, private_setup_port) = generic_channel::channel().unwrap();
    let (public_content, public_content_port) = generic_channel::channel().unwrap();
    let (private_content, private_content_port) = generic_channel::channel().unwrap();
    let (public_worker_process, public_worker_process_port) = generic_channel::channel().unwrap();
    let (private_worker_process, private_worker_process_port) = generic_channel::channel().unwrap();
    let (report_chan, report_port) = generic_channel::channel().unwrap();
    let blob_channels = || {
        let (revoke_sender, revoke) = generic_channel::channel().unwrap();
        let (refresh_token_sender, refresh) = generic_channel::channel().unwrap();
        (
            Arc::new(Mutex::new(BlobTokenCommunicator {
                revoke_sender,
                refresh_token_sender,
            })),
            (revoke, refresh),
        )
    };
    let (public_tokens, public_token_ports) = blob_channels();
    let (private_tokens, private_token_ports) = blob_channels();
    thread::Builder::new()
        .name("ResourceManager".to_owned())
        .spawn(move || {
            let manager = |tokens, worker_process_sender| {
                CoreResourceManager::new(
                    devtools_sender.clone(),
                    time_profiler_chan.clone(),
                    embedder_proxy.clone(),
                    ca_certificates.clone(),
                    ignore_certificate_errors,
                    tokens,
                    worker_process_sender,
                )
            };

            let mut channel_manager = ResourceChannelManager {
                public_manager: manager(public_tokens, public_worker_process),
                private_manager: manager(private_tokens, private_worker_process),
                storage_directory,
                ca_certificates,
                ignore_certificate_errors,
            };

            mem_profiler_chan.run_with_memory_reporting(
                || {
                    channel_manager.start(
                        public_setup_port,
                        private_setup_port,
                        (public_content_port, private_content_port),
                        (public_worker_process_port, private_worker_process_port),
                        report_port,
                        public_token_ports,
                        private_token_ports,
                        protocols,
                        embedder_proxy,
                        cache_directory,
                    )
                },
                String::from("network-cache-reporter"),
                report_chan,
                CoreResourceMsg::CollectMemoryReport,
            );
        })
        .expect("Thread spawning failed");
    (
        BrowserResourceThreads {
            browser: ResourceThreads::new(public_setup_chan),
            content: ResourceThreads::new(public_content),
        },
        BrowserResourceThreads {
            browser: ResourceThreads::new(private_setup_chan),
            content: ResourceThreads::new(private_content),
        },
    )
}

struct ResourceChannelManager {
    public_manager: CoreResourceManager,
    private_manager: CoreResourceManager,
    storage_directory: PathBuf,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
}

#[derive(Default)]
struct RequestControls {
    cancellation_listeners: FxHashMap<RequestId, Weak<CancellationListener>>,
    backpressure_channels: FxHashMap<RequestId, watch::Sender<u64>>,
}

impl RequestControls {
    fn cancellation_listener(&self, request_id: RequestId) -> Option<Arc<CancellationListener>> {
        self.cancellation_listeners
            .get(&request_id)
            .and_then(Weak::upgrade)
    }

    fn get_or_create_cancellation_listener(
        &mut self,
        request_id: RequestId,
    ) -> Arc<CancellationListener> {
        if let Some(listener) = self.cancellation_listener(request_id) {
            return listener;
        }

        // Clear away any cancellation listeners that are no longer valid.
        self.cancellation_listeners
            .retain(|_, listener| listener.strong_count() > 0);

        let cancellation_listener = Arc::new(Default::default());
        self.cancellation_listeners
            .insert(request_id, Arc::downgrade(&cancellation_listener));
        cancellation_listener
    }

    fn backpressure_sender(&self, request_id: RequestId) -> Option<&watch::Sender<u64>> {
        self.backpressure_channels.get(&request_id)
    }

    fn remove_backpressure_channel(&mut self, request_id: RequestId) {
        self.backpressure_channels.remove(&request_id);
    }

    fn create_backpressure_channel(
        &mut self,
        request_id: RequestId,
        initial: u64,
    ) -> watch::Receiver<u64> {
        // Closed senders are accumulated and swept at doubling sizes, making
        // cleanup amortized constant instead of scanning the whole map for
        // every new stream.
        let len = self.backpressure_channels.len();
        if len >= 16 && len.is_power_of_two() {
            self.backpressure_channels
                .retain(|_, sender| !sender.is_closed());
        }

        let (sender, receiver) = watch::channel(initial);
        self.backpressure_channels.insert(request_id, sender);
        receiver
    }
}

fn delete_and_persist_cookies(
    state: &HttpState,
    directory: &std::path::Path,
    delete: impl FnOnce(&mut CookieStorage),
) -> Result<(), net_traits::SiteDataError> {
    // Build the immutable persistent snapshot while holding the write guard,
    // then release it before the bounded JSON write and its durability barrier.
    let snapshot = {
        let mut cookies = state.cookie_jar.write();
        delete(&mut cookies);
        if state.private_profile {
            None
        } else {
            Some(cookies.persistent_snapshot())
        }
    };
    if let Some(snapshot) = snapshot {
        snapshot
            .write_profile(directory)
            .map_err(|_| net_traits::SiteDataError::Storage)?;
    }
    Ok(())
}

/// This returns a tuple HttpState and a private HttpState.
const HSTS_PROFILE_BYTES: u64 = 16 * 1024 * 1024;
const COOKIES_PER_HOST: usize = 150;

fn create_private_http_state(
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
) -> HttpState {
    let override_manager = CertificateErrorOverrideManager::new();
    HttpState {
        private_profile: true,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
        hsts_list: RwLock::new(HstsList::default()),
        cookie_jar: RwLock::new(CookieStorage::new(COOKIES_PER_HOST)),
        cors_cache: RwLock::new(CorsCache::default()),
        http_cache: HttpCache::new(HttpCacheAssignment::Private),
        connection_pools: HttpConnectionPools::new(
            ca_certificates,
            ignore_certificate_errors,
            override_manager.clone(),
            ProxyConnector::from_preferences(),
        ),
        override_manager,
        embedder_proxy,
    }
}

fn create_http_states(
    storage_directory: PathBuf,
    cache_directory: PathBuf,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
) -> (Arc<HttpState>, Arc<HttpState>) {
    let hsts_list: HstsList = match servo_base::read_bounded_json_from_file(
        &storage_directory,
        "hsts_list.json",
        HSTS_PROFILE_BYTES,
    ) {
        Ok(hsts_list) => hsts_list,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => HstsList::default(),
        Err(error) => {
            log::warn!(
                "HSTS profile could not be read ({:?}); keeping the saved file",
                error.kind()
            );
            HstsList::default()
        },
    };
    let cookie_jar = CookieStorage::load(&storage_directory, COOKIES_PER_HOST);

    let proxy_connector = ProxyConnector::from_preferences();
    let override_manager = CertificateErrorOverrideManager::new();
    let http_state = HttpState {
        private_profile: false,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
        hsts_list: RwLock::new(hsts_list),
        cookie_jar: RwLock::new(cookie_jar),
        cors_cache: RwLock::new(CorsCache::default()),
        http_cache: HttpCache::new(HttpCacheAssignment::Public(cache_directory)),
        connection_pools: HttpConnectionPools::new(
            ca_certificates.clone(),
            ignore_certificate_errors,
            override_manager.clone(),
            proxy_connector,
        ),
        override_manager,
        embedder_proxy: embedder_proxy.clone(),
    };

    let private_http_state =
        create_private_http_state(ca_certificates, ignore_certificate_errors, embedder_proxy);
    (Arc::new(http_state), Arc::new(private_http_state))
}

/// Check the combined field value before handing a no-CORS request to Fetch.
/// A renderer also creates single byte ranges for media and legacy CSP reports.
fn valid_no_cors_headers(request: &RequestBuilder) -> bool {
    use http::header;
    use net_traits::request::{CredentialsMode, Destination, is_cors_safelisted_request_header};

    request.headers.keys().all(|name| {
        let mut fields = request.headers.get_all(name).iter();
        let first = fields.next().expect("key has a value").as_bytes();
        let mut combined = Vec::new();
        let value = if let Some(second) = fields.next() {
            if first.len() > 128 {
                return false;
            }
            combined.extend_from_slice(first);
            for next in std::iter::once(second).chain(fields) {
                if next.len() > 128 || combined.len() + 2 + next.len() > 128 {
                    return false;
                }
                combined.extend_from_slice(b", ");
                combined.extend_from_slice(next.as_bytes());
            }
            combined.as_slice()
        } else {
            first
        };
        is_cors_safelisted_request_header(name, value)
            || (name == header::CONTENT_TYPE
                && value == b"application/csp-report"
                && request.method == http::Method::POST
                && request.destination == Destination::Report
                && request.credentials_mode == CredentialsMode::CredentialsSameOrigin)
    })
}

// Check the receiver chosen by the browser before dispatch. Newly added network
// commands are browser-only until their content-side uses have been reviewed.
fn prepare_content_message(message: &mut CoreResourceMsg) -> bool {
    use net_traits::filemanager_thread::FileManagerThreadMsg;
    if let CoreResourceMsg::Fetch(request, channels) = message {
        use net_traits::request::{
            CacheMode, RequestMode, ResponseTainting, is_cors_safelisted_method,
            is_navigation_destination,
        };
        // A content fetch starts at its declared URL. Only the network records redirects
        // and determines how the response can be exposed, including during a handshake.
        request.url_list.clear();
        request.response_tainting = ResponseTainting::Basic;
        request.navigation_cookie_site = None;
        request.navigation_cookie_partition = None;
        request.require_network_client = true;
        request.file_navigation = None;
        request.blob_navigation = None;
        request.navigation_controller = None;
        // Content fetches never carry document navigation state or navigation
        // destinations; navigations are issued only by the browser port.
        if request.mode == RequestMode::Navigate || is_navigation_destination(request.destination) {
            return false;
        }
        request.crash = None;
        request.user_activation = false;
        request.reload_navigation = false;
        request.history_navigation = false;
        if !request.url.has_consistent_claim() {
            return false;
        }
        match channels {
            FetchChannels::WebSocket { .. } => return true, // The handshake validates and rebuilds its headers.
            FetchChannels::ResponseMsg(_, Some(_)) => return false,
            FetchChannels::ResponseMsg(_, None) | FetchChannels::Prefetch => {},
        }
        let keepalive_without_fetch_group = request.keep_alive
            && (request.pipeline_id.is_none()
                || request.client.as_ref().is_none_or(|client| {
                        client.network_document_token.is_none()
                            && client.network_worker_token.is_none()
                            && client.network_worker_context_token.is_none()
                            && client.network_creator_worker_token.is_none()
                    }));
        // The browser starts HTTP navigations and attaches their own response observer.
        // A WebSocket handshake has a separate typed reply channel.
        if matches!(request.mode, RequestMode::WebSocket { .. })
            || net_traits::fetch::headers::is_forbidden_method(request.method.as_str().as_bytes())
            || (request.body.is_some()
                && matches!(request.method, http::Method::GET | http::Method::HEAD))
            || (request.mode == RequestMode::NoCors && !is_cors_safelisted_method(&request.method))
            || (request.cache_mode == CacheMode::OnlyIfCached
                && request.mode != RequestMode::SameOrigin)
            || keepalive_without_fetch_group
        {
            return false;
        }
        net_traits::fetch::headers::remove_forbidden_request_headers(&mut request.headers);
        if request.mode == RequestMode::NoCors && !valid_no_cors_headers(request) {
            return false;
        }
        // Compute preflight eligibility before Fetch supplies default network headers.
        if request.mode == RequestMode::CorsMode
            && (!is_cors_safelisted_method(&request.method)
                || !net_traits::request::get_cors_unsafe_header_names(&request.headers).is_empty())
        {
            request.unsafe_request = true;
        }
        return true;
    }
    matches!(
        message,
        CoreResourceMsg::Cancel(_)
            | CoreResourceMsg::SetResponseBackpressure(..)
            | CoreResourceMsg::CookieStore(..)
            | CoreResourceMsg::RemoveCookieListener(..)
            | CoreResourceMsg::ClientFileManager(
                _,
                FileManagerThreadMsg::ReadFile(..)
                    | FileManagerThreadMsg::PromoteMemory(..)
                    | FileManagerThreadMsg::AddSlicedURLEntry(..)
                    | FileManagerThreadMsg::DecRef(..)
                    | FileManagerThreadMsg::ActivateBlobURL(..)
                    | FileManagerThreadMsg::RevokeBlobURL(..)
                    | FileManagerThreadMsg::GetTokenForFile(..)
            )
    )
}

impl ResourceChannelManager {
    #[expect(clippy::too_many_arguments)]
    fn start(
        &mut self,
        public_receiver: GenericReceiver<CoreResourceMsg>,
        private_receiver: GenericReceiver<CoreResourceMsg>,
        content: (
            GenericReceiver<CoreResourceMsg>,
            GenericReceiver<CoreResourceMsg>,
        ),
        worker_process: (
            GenericReceiver<CoreResourceMsg>,
            GenericReceiver<CoreResourceMsg>,
        ),
        memory_reporter: GenericReceiver<CoreResourceMsg>,
        public_tokens: (
            GenericReceiver<CoreResourceMsg>,
            GenericReceiver<CoreResourceMsg>,
        ),
        private_tokens: (
            GenericReceiver<CoreResourceMsg>,
            GenericReceiver<CoreResourceMsg>,
        ),
        protocols: Arc<ProtocolRegistry>,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        cache_directory: PathBuf,
    ) {
        let private_embedder_proxy = embedder_proxy.clone();
        let (public_http_state, mut private_http_state) = create_http_states(
            self.storage_directory.clone(),
            cache_directory,
            self.ca_certificates.clone(),
            self.ignore_certificate_errors,
            embedder_proxy,
        );

        let mut public_controls = RequestControls::default();
        let mut private_controls = RequestControls::default();
        let mut rx_set = GenericReceiverSet::new();
        let private_id = rx_set.add(private_receiver);
        let public_id = rx_set.add(public_receiver);
        let public_content_id = rx_set.add(content.0);
        let private_content_id = rx_set.add(content.1);
        let public_worker_id = rx_set.add(worker_process.0);
        let private_worker_id = rx_set.add(worker_process.1);
        let reporter_id = rx_set.add(memory_reporter);
        let public_revoke = rx_set.add(public_tokens.0);
        let public_refresh = rx_set.add(public_tokens.1);
        let private_revoke = rx_set.add(private_tokens.0);
        let private_refresh = rx_set.add(private_tokens.1);
        let mut selector = rx_set.selector();

        'outer: loop {
            for received in selector.select().into_iter() {
                match received {
                    // Handles case where profiler thread shuts down before resource thread.
                    GenericSelectionResult::ChannelClosed(_) => continue,
                    GenericSelectionResult::Error(error) => {
                        log::error!("Found selection error: {error}")
                    },
                    GenericSelectionResult::AllChannelsClosed(_) => break 'outer,
                    GenericSelectionResult::MessageReceived(id, mut msg) => {
                        if id == public_revoke || id == private_revoke {
                            let CoreResourceMsg::RevokeTokenForFile(revocation_request) = msg
                            else {
                                log::error!("Blob revocation channel received unexpected message");
                                continue;
                            };
                            let manager = if id == private_revoke {
                                &self.private_manager
                            } else {
                                &self.public_manager
                            };
                            manager.filemanager.invalidate_token(
                                &FileTokenCheck::Required(revocation_request.token),
                                &revocation_request.blob_id,
                            )
                        } else if id == public_refresh || id == private_refresh {
                            let CoreResourceMsg::RefreshTokenForFile(refresh_request) = msg else {
                                log::error!("Blob revocation channel received unexpected message");
                                continue;
                            };

                            let manager = if id == private_refresh {
                                &self.private_manager
                            } else {
                                &self.public_manager
                            };
                            let file = refresh_request.blob_id;
                            let token = manager
                                .filemanager
                                .refresh_token(&file, &refresh_request.token);
                            if refresh_request.new_token_sender.send(token).is_err()
                                && let Some(token) = token
                            {
                                manager
                                    .filemanager
                                    .invalidate_token(&FileTokenCheck::Required(token), &file);
                            }
                        } else if id == reporter_id {
                            if let CoreResourceMsg::CollectMemoryReport(report_chan) = msg {
                                self.process_report(
                                    report_chan,
                                    &public_http_state,
                                    &private_http_state,
                                );
                                continue;
                            } else {
                                log::error!("memory reporter should only send CollectMemoryReport");
                            }
                        } else if id == public_worker_id || id == private_worker_id {
                            let is_private = id == private_worker_id;
                            let (worker_token, mut inner) = match msg {
                                CoreResourceMsg::DedicatedWorkerProcessClosed(worker_token) => {
                                    let group = if is_private {
                                        &private_http_state
                                    } else {
                                        &public_http_state
                                    };
                                    let revoked = group
                                        .preloaded_resources
                                        .lock()
                                        .unwrap()
                                        .revoke_dedicated_worker_process(worker_token);
                                    let filemanager = if is_private {
                                        &self.private_manager.filemanager
                                    } else {
                                        &self.public_manager.filemanager
                                    };
                                    for token in revoked {
                                        filemanager.revoke_client(BlobClient::Worker(token));
                                    }
                                    continue;
                                },
                                CoreResourceMsg::DedicatedWorkerNetworkMessage(worker_token, inner) => {
                                    (worker_token, *inner)
                                },
                                _ => {
                                    log::error!(
                                        "Dedicated worker network channel received unexpected message"
                                    );
                                    continue;
                                },
                            };
                            let (group, controls, manager) = if is_private {
                                (
                                    &private_http_state,
                                    &mut private_controls,
                                    &mut self.private_manager,
                                )
                            } else {
                                (
                                    &public_http_state,
                                    &mut public_controls,
                                    &mut self.public_manager,
                                )
                            };
                            let authorized = group
                                .preloaded_resources
                                .lock()
                                .unwrap()
                                .authorize_worker_process_message(worker_token, &mut inner);
                            if !authorized || !prepare_content_message(&mut inner) {
                                match inner {
                                    CoreResourceMsg::Fetch(
                                        request,
                                        FetchChannels::ResponseMsg(sender, None),
                                    ) => {
                                        spawn_task(async move {
                                            use net_traits::{
                                                FetchResponseMsg, ResourceFetchTiming,
                                                ResourceTimingType,
                                            };
                                            let _ = sender.send(
                                                FetchResponseMsg::ProcessResponse(
                                                    request.id,
                                                    Err(NetworkError::ConnectionFailure),
                                                ),
                                            );
                                            let _ = sender.send(
                                                FetchResponseMsg::ProcessResponseEOF(
                                                    request.id,
                                                    Err(NetworkError::ConnectionFailure),
                                                    ResourceFetchTiming::new(
                                                        ResourceTimingType::Error,
                                                    ),
                                                ),
                                            );
                                        });
                                    },
                                    CoreResourceMsg::Fetch(
                                        _,
                                        FetchChannels::WebSocket { event_sender, .. },
                                    ) => {
                                        spawn_task(async move {
                                            let _ = event_sender.send(WebSocketNetworkEvent::Fail);
                                        });
                                    },
                                    CoreResourceMsg::ClientFileManager(_, msg) => {
                                        manager.filemanager.deny(msg);
                                    },
                                    _ => {},
                                }
                                continue;
                            }
                            if !manager.process_msg(
                                inner,
                                group,
                                controls,
                                Arc::clone(&protocols),
                                &self.storage_directory,
                            ) {
                                return;
                            }
                        } else {
                            let from_content = id == public_content_id || id == private_content_id;
                            let is_private = id == private_id || id == private_content_id;
                            if from_content && !prepare_content_message(&mut msg) {
                                match msg {
                                    CoreResourceMsg::Fetch(
                                        request,
                                        FetchChannels::ResponseMsg(sender, None),
                                    ) => {
                                        // Deliver both Fetch notifications outside the profile control loop.
                                        spawn_task(async move {
                                            use net_traits::{
                                                FetchResponseMsg, ResourceFetchTiming,
                                                ResourceTimingType,
                                            };
                                            let _ = sender.send(
                                                FetchResponseMsg::ProcessResponse(
                                                    request.id,
                                                    Err(NetworkError::ConnectionFailure),
                                                ),
                                            );
                                            let _ = sender.send(
                                                FetchResponseMsg::ProcessResponseEOF(
                                                    request.id,
                                                    Err(NetworkError::ConnectionFailure),
                                                    ResourceFetchTiming::new(
                                                        ResourceTimingType::Error,
                                                    ),
                                                ),
                                            );
                                        });
                                    },
                                    CoreResourceMsg::Fetch(
                                        _,
                                        FetchChannels::WebSocket { event_sender, .. },
                                    ) => {
                                        spawn_task(async move {
                                            let _ = event_sender.send(WebSocketNetworkEvent::Fail);
                                        });
                                    },
                                    CoreResourceMsg::ClientFileManager(_, msg) => {
                                        let filemanager = if is_private {
                                            &self.private_manager.filemanager
                                        } else {
                                            &self.public_manager.filemanager
                                        };
                                        filemanager.deny(msg);
                                    },
                                    _ => {},
                                }
                                continue;
                            }
                            debug_assert!(is_private || id == public_id || id == public_content_id);
                            // A new private session replaces the entire in-memory state,
                            // isolating it from any late messages or in-flight tasks of
                            // the previous private session. Only the private browser
                            // port can issue this command; content ports never reach here.
                            if is_private
                                && id == private_id
                                && let CoreResourceMsg::ClearPrivateSession(reply) = msg
                            {
                                let (documents, workers) = private_http_state
                                    .preloaded_resources
                                    .lock()
                                    .unwrap()
                                    .clear_all();
                                for token in documents {
                                    self.private_manager
                                        .filemanager
                                        .revoke_client(BlobClient::Document(token));
                                }
                                for token in workers {
                                    self.private_manager
                                        .filemanager
                                        .revoke_client(BlobClient::Worker(token));
                                }
                                private_http_state = Arc::new(create_private_http_state(
                                    self.ca_certificates.clone(),
                                    self.ignore_certificate_errors,
                                    private_embedder_proxy.clone(),
                                ));
                                private_controls = RequestControls::default();
                                if let Some(reply) = reply {
                                    let _ = reply.send(());
                                }
                                continue;
                            }
                            // Shutdown persists the ordinary profile, even when requested by
                            // the trusted private browser port. Private state is memory-only.
                            let (group, controls, manager) =
                                if is_private && !matches!(msg, CoreResourceMsg::Exit(_)) {
                                    (
                                        &private_http_state,
                                        &mut private_controls,
                                        &mut self.private_manager,
                                    )
                                } else {
                                    (
                                        &public_http_state,
                                        &mut public_controls,
                                        &mut self.public_manager,
                                    )
                                };
                            if from_content {
                                let rejected = match &msg {
                                    CoreResourceMsg::Fetch(request, _) => request
                                        .client
                                        .as_ref()
                                        .and_then(|client| client.network_worker_token)
                                        .is_some_and(|token| {
                                            group
                                                .preloaded_resources
                                                .lock()
                                                .unwrap()
                                                .is_dedicated_worker_process_token(token)
                                        }),
                                    CoreResourceMsg::ClientFileManager(
                                        BlobClient::Worker(token),
                                        _,
                                    ) => group
                                        .preloaded_resources
                                        .lock()
                                        .unwrap()
                                        .is_dedicated_worker_process_token(*token),
                                    CoreResourceMsg::ClientFileManager(_, _) => false,
                                    _ => false,
                                };
                                if rejected {
                                    match msg {
                                        CoreResourceMsg::Fetch(
                                            request,
                                            FetchChannels::ResponseMsg(sender, None),
                                        ) => {
                                            spawn_task(async move {
                                                use net_traits::{
                                                    FetchResponseMsg, ResourceFetchTiming,
                                                    ResourceTimingType,
                                                };
                                                let _ = sender.send(
                                                    FetchResponseMsg::ProcessResponse(
                                                        request.id,
                                                        Err(NetworkError::ConnectionFailure),
                                                    ),
                                                );
                                                let _ = sender.send(
                                                    FetchResponseMsg::ProcessResponseEOF(
                                                        request.id,
                                                        Err(NetworkError::ConnectionFailure),
                                                        ResourceFetchTiming::new(
                                                            ResourceTimingType::Error,
                                                        ),
                                                    ),
                                                );
                                            });
                                        },
                                        CoreResourceMsg::Fetch(
                                            _,
                                            FetchChannels::WebSocket { event_sender, .. },
                                        ) => {
                                            spawn_task(async move {
                                                let _ = event_sender
                                                    .send(WebSocketNetworkEvent::Fail);
                                            });
                                        },
                                        CoreResourceMsg::ClientFileManager(_, msg) => {
                                            manager.filemanager.deny(msg);
                                        },
                                        _ => {},
                                    }
                                    continue;
                                }
                            }
                            if !manager.process_msg(
                                msg,
                                group,
                                controls,
                                Arc::clone(&protocols),
                                &self.storage_directory,
                            ) {
                                return;
                            }
                        }
                    },
                }
            }
        }
        log::info!("Resource thread terminated");
    }

    fn process_report(
        &mut self,
        msg: ReportsChan,
        public_http_state: &Arc<HttpState>,
        private_http_state: &Arc<HttpState>,
    ) {
        perform_memory_report(|ops| {
            let mut reports = public_http_state.memory_reports("public", ops);
            reports.extend(private_http_state.memory_reports("private", ops));
            reports.extend(vec![
                Report {
                    path: path!["hsts-preload-list"],
                    kind: ReportKind::ExplicitJemallocHeapSize,
                    size: hsts::hsts_preload_size_of(ops),
                },
                Report {
                    path: path!["public-suffix-list"],
                    kind: ReportKind::ExplicitJemallocHeapSize,
                    size: public_suffix_list_size_of(ops),
                },
            ]);
            msg.send(ProcessReports::new(reports));
        })
    }
}

impl CoreResourceManager {
    /// Returns false if the thread should exit.
    fn process_msg(
        &mut self,
        msg: CoreResourceMsg,
        http_state: &Arc<HttpState>,
        controls: &mut RequestControls,
        protocols: Arc<ProtocolRegistry>,
        storage_directory: &std::path::Path,
    ) -> bool {
        match msg {
            CoreResourceMsg::Fetch(request_builder, channels) => match channels {
                FetchChannels::ResponseMsg(sender, navigation_result) => {
                    let cancellation_listener =
                        controls.get_or_create_cancellation_listener(request_builder.id);
                    let backpressure_listener = match request_builder.backpressure_mode {
                        BackpressureMode::Disabled => None,
                        BackpressureMode::Controlled { initial_bytes } => Some(
                            controls.create_backpressure_channel(request_builder.id, initial_bytes),
                        ),
                    };
                    let target = ChannelFetchTaskTarget {
                        sender,
                        navigation_result,
                        expect_backpressure: backpressure_listener.is_some(),
                    };

                    self.fetch(
                        *request_builder,
                        target,
                        http_state,
                        cancellation_listener,
                        backpressure_listener,
                        protocols,
                    );
                },
                FetchChannels::WebSocket {
                    event_sender,
                    action_receiver,
                } => {
                    let cancellation_listener =
                        controls.get_or_create_cancellation_listener(request_builder.id);

                    self.websocket_connect(
                        *request_builder,
                        event_sender,
                        action_receiver,
                        http_state,
                        cancellation_listener,
                        protocols,
                    )
                },
                FetchChannels::Prefetch => self.fetch(
                    *request_builder,
                    DiscardFetch,
                    http_state,
                    Arc::new(Default::default()),
                    None,
                    protocols,
                ),
            },
            CoreResourceMsg::ApproveCertificate(owner, token, callback) => {
                let accepted = http_state.override_manager.approve_exception(owner, token);
                let _ = callback.send(accepted);
            },
            CoreResourceMsg::Cancel(request_ids) => {
                http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .cancel_navigations(&request_ids);
                for request_id in request_ids {
                    controls.remove_backpressure_channel(request_id);
                    if let Some(cancellation_listener) = controls.cancellation_listener(request_id)
                    {
                        cancellation_listener.cancel();
                    }
                }
            },
            CoreResourceMsg::SetResponseBackpressure(request_id, num_bytes) => {
                if let Some(sender) = controls.backpressure_sender(request_id) {
                    let _ = sender.send(num_bytes);
                }
            },
            CoreResourceMsg::DeleteCookiesForSites(sites, sender) => {
                let result = delete_and_persist_cookies(http_state, storage_directory, |jar| {
                    jar.delete_cookies_for_sites(&sites);
                });
                let _ = sender.send(result);
            },
            CoreResourceMsg::DeleteSessionCookies(sender) => {
                http_state.cookie_jar.write().clear_session_cookies();
                let _ = sender.send(());
            },
            CoreResourceMsg::DeleteCookies(request, sender) => {
                let result = delete_and_persist_cookies(http_state, storage_directory, |jar| {
                    jar.clear_storage(request.as_ref());
                });
                if let Some(sender) = sender {
                    let _ = sender.send(result);
                } else if let Err(error) = result {
                    log::warn!("{error}");
                }
                return true;
            },
            CoreResourceMsg::WebDriverCookies(url, partition, command) => {
                let access = CookieAccess::from(CookieSource::HTTP).with_partition(partition);
                use embedder_traits::{WebDriverCookieCommand, WebDriverErrorStatus};
                match command {
                    WebDriverCookieCommand::Get(name, reply) => {
                        let mut jar = http_state.cookie_jar.write();
                        jar.remove_expired_cookies_for_url(&url);
                        let cookies = jar
                            .cookies_data_for_url(&url, access)
                            .filter(|cookie| {
                                name.as_deref().is_none_or(|name| cookie.name() == name)
                            })
                            .map(Serde)
                            .collect();
                        reply.send_or_ignore(Ok(cookies));
                    },
                    WebDriverCookieCommand::Add(cookie, reply) => {
                        let result = if cookie
                            .domain()
                            .is_some_and(|domain| Some(domain) != url.host_str())
                        {
                            Err(WebDriverErrorStatus::InvalidCookieDomain)
                        } else if self.set_cookie_for_url(&url, cookie, access, http_state) {
                            Ok(())
                        } else {
                            Err(WebDriverErrorStatus::UnableToSetCookie)
                        };
                        reply.send_or_ignore(result);
                    },
                    WebDriverCookieCommand::Delete(name, reply) => {
                        let result =
                            delete_and_persist_cookies(http_state, storage_directory, |jar| {
                                jar.delete_visible_cookies(&url, name.as_deref(), &access);
                            });
                        reply
                            .send_or_ignore(result.map_err(|_| WebDriverErrorStatus::UnknownError));
                    },
                }
            },
            CoreResourceMsg::SetCookieForUrl(request, cookie, source, sender) => {
                self.set_cookie_for_url(
                    &request,
                    cookie.into_inner().to_owned(),
                    source,
                    http_state,
                );
                if let Some(sender) = sender {
                    let _ = sender.send(());
                }
            },
            CoreResourceMsg::DocumentCookies {
                url,
                partition,
                request,
            } => {
                let mut jar = http_state.cookie_jar.write();
                let access =
                    CookieAccess::script(partition.as_ref().is_none_or(|key| key.cross_site))
                        .with_partition(partition);
                match request {
                    net_traits::DocumentCookieRequest::Get(reply) => {
                        jar.remove_expired_cookies_for_url(&url);
                        reply.send_or_ignore(jar.cookies_for_url(&url, access));
                    },
                    net_traits::DocumentCookieRequest::Set(input, reply) => {
                        if let Some(cookie) = ServoCookie::from_cookie_string(&input, &url, &access)
                        {
                            jar.push(cookie, &url, access);
                        }
                        reply.send_or_ignore(());
                    },
                }
            },
            CoreResourceMsg::CookieStore(token, operation) => {
                use net_traits::CookieStoreOperation;
                let mut jar = http_state.cookie_jar.write();
                let Some((url, access)) = jar.query_target(token) else {
                    return true;
                };
                let data = match operation {
                    CookieStoreOperation::Get(name) => {
                        jar.remove_expired_cookies_for_url(&url);
                        CookieData::Get(
                            jar.query_visible_cookies(&url, name, access)
                                .into_iter()
                                .next()
                                .map(Serde),
                        )
                    },
                    CookieStoreOperation::GetAll(name) => {
                        jar.remove_expired_cookies_for_url(&url);
                        CookieData::GetAll(
                            jar.query_visible_cookies(&url, name, access)
                                .into_iter()
                                .map(Serde)
                                .collect(),
                        )
                    },
                    CookieStoreOperation::Set(cookie) => {
                        if let Some(cookie) =
                            ServoCookie::new_wrapped(cookie.into_inner(), &url, &access)
                        {
                            jar.push(cookie, &url, access);
                        }
                        CookieData::Set(Ok(()))
                    },
                };
                jar.send_response(token, data);
            },
            CoreResourceMsg::GetCookieStringForUrl(url, consumer, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                consumer.send_or_ignore(cookie_jar.cookies_for_url(&url, source));
            },
            CoreResourceMsg::GetCookiesForUrl(url, consumer, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let cookies = cookie_jar
                    .cookies_data_for_url(&url, source)
                    .map(Serde)
                    .collect();
                consumer.send_or_ignore(cookies);
            },
            CoreResourceMsg::EmbedderGetCookiesForUrl(operation_id, url, source) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_expired_cookies_for_url(&url);
                let cookies: Vec<Cookie<'static>> =
                    cookie_jar.cookies_data_for_url(&url, source).collect();
                http_state.embedder_proxy.send(
                    NetToEmbedderMsg::EmbedderCookieOperationResponseWithCookies(
                        operation_id,
                        cookies,
                    ),
                );
            },
            CoreResourceMsg::EmbedderSetCookieForUrl(operation_id, url, cookie, source) => {
                self.set_cookie_for_url(&url, cookie.into_inner(), source, http_state);
                http_state
                    .embedder_proxy
                    .send(NetToEmbedderMsg::EmbedderCookieOperationResponse(
                        operation_id,
                    ));
            },
            CoreResourceMsg::EmbedderClearCookies(operation_id) => {
                let result = delete_and_persist_cookies(http_state, storage_directory, |jar| {
                    jar.clear_storage(None);
                });
                http_state
                    .embedder_proxy
                    .send(NetToEmbedderMsg::EmbedderCookiesCleared(
                        operation_id,
                        result,
                    ));
            },
            CoreResourceMsg::EmbedderClearSessionCookies(operation_id) => {
                http_state.cookie_jar.write().clear_session_cookies();
                http_state
                    .embedder_proxy
                    .send(NetToEmbedderMsg::EmbedderCookieOperationResponse(
                        operation_id,
                    ));
            },
            CoreResourceMsg::WorkerCookieSubscriptions(key, operation, reply, events) => {
                let result = http_state
                    .cookie_jar
                    .write()
                    .worker_subscriptions(key, operation, events);
                let _ = reply.send(result);
            },
            CoreResourceMsg::ForgetWorkerCookieSubscriptions(key) => {
                http_state
                    .cookie_jar
                    .write()
                    .forget_worker_subscriptions(&key);
            },
            CoreResourceMsg::NewCookieListener(context, callback, reply) => {
                let mut jar = http_state.cookie_jar.write();
                let token = jar.add_listener(context, callback);
                if reply.send(token).is_err() {
                    jar.remove_listener(token);
                }
            },
            CoreResourceMsg::RemoveCookieListener(token) => {
                http_state.cookie_jar.write().remove_listener(token);
            },
            CoreResourceMsg::SetNetworkDocumentContext(token, context, ready) => {
                let had_context = context.is_some();
                let network_token = context.as_ref().map(|_| token);
                let allows_browser_internals = context
                    .as_ref()
                    .is_some_and(|document| document.allows_browser_internals);
                let (changed, mut revoked) = http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .set_document(token, context);
                if changed {
                    self.filemanager
                        .revoke_client(BlobClient::Document(token));
                }
                if let Some((page_metadata_token, ready)) = ready {
                    let grant = net_traits::request::DocumentGrant {
                        token: network_token,
                        page_metadata_token,
                        allows_browser_internals,
                    };
                    if ready.send(Some(grant)).is_err() && changed && had_context {
                        let (_, rollback_revoked) = http_state
                            .preloaded_resources
                            .lock()
                            .unwrap()
                            .set_document(token, None);
                        revoked.extend(rollback_revoked);
                        self.filemanager
                            .revoke_client(BlobClient::Document(token));
                    }
                }
                for worker_token in revoked {
                    self.filemanager
                        .revoke_client(BlobClient::Worker(worker_token));
                }
            },
            CoreResourceMsg::SetDocumentWorker(token, route) => {
                http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .set_controller(token, route);
            },
            CoreResourceMsg::RevokeDocumentResources(token) => {
                let revoked = http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .revoke(token);
                self.filemanager
                    .revoke_client(net_traits::filemanager_thread::BlobClient::Document(token));
                for worker_token in revoked {
                    self.filemanager
                        .revoke_client(BlobClient::Worker(worker_token));
                }
                http_state.cookie_jar.write().revoke_document(token);
            },
            CoreResourceMsg::SetNetworkWorkerContext(token, context, ready) => {
                let revoking = context.is_none();
                let mut revoked = http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .set_worker(token, context);
                let abandoned = ready.is_some_and(|ready| ready.send(()).is_err());
                if abandoned {
                    revoked.extend(
                        http_state
                            .preloaded_resources
                            .lock()
                            .unwrap()
                            .set_worker(token, None),
                    );
                }
                if revoking || abandoned {
                    revoked.push(token);
                }
                for revoked_token in revoked {
                    self.filemanager
                        .revoke_client(BlobClient::Worker(revoked_token));
                }
            },
            CoreResourceMsg::RegisterNetworkWorkerContext(
                manager_token,
                context_token,
                script_url,
                document,
            ) => {
                http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .expect_worker_context(manager_token, context_token, script_url, document);
            },
            CoreResourceMsg::RegisterDedicatedWorkerProcess {
                worker_token,
                creator,
                script_url,
                receiver,
                ready,
            } => {
                let registered = http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .register_dedicated_worker_process(worker_token, creator, &script_url);
                if !registered {
                    let _ = ready.send(false);
                    return true;
                }
                let sender = self.dedicated_worker_network_sender.clone();
                let spawned = thread::Builder::new()
                    .name("DedicatedWorkerNetPort".to_owned())
                    .spawn(move || {
                        while let Ok(message) = receiver.recv() {
                            if sender
                                .send(CoreResourceMsg::DedicatedWorkerNetworkMessage(
                                    worker_token,
                                    Box::new(message),
                                ))
                                .is_err()
                            {
                                return;
                            }
                        }
                        let _ = sender
                            .send(CoreResourceMsg::DedicatedWorkerProcessClosed(worker_token));
                    });
                if spawned.is_err() {
                    let revoked = http_state
                        .preloaded_resources
                        .lock()
                        .unwrap()
                        .revoke_dedicated_worker_process(worker_token);
                    for token in revoked {
                        self.filemanager.revoke_client(BlobClient::Worker(token));
                    }
                    let _ = ready.send(false);
                } else {
                    let _ = ready.send(true);
                }
            },
            CoreResourceMsg::RevokeDedicatedWorkerProcess(worker_token) => {
                let revoked = http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .revoke_dedicated_worker_process(worker_token);
                for token in revoked {
                    self.filemanager.revoke_client(BlobClient::Worker(token));
                }
            },
            CoreResourceMsg::DedicatedWorkerNetworkMessage(..)
            | CoreResourceMsg::DedicatedWorkerProcessClosed(..) => {
                log::error!("Dedicated worker network message received outside its worker channel");
            },
            CoreResourceMsg::ListCookies(sender) => {
                let mut cookie_jar = http_state.cookie_jar.write();
                cookie_jar.remove_all_expired_cookies();
                let result = if cookie_jar.unreadable_profile {
                    Err(net_traits::SiteDataError::Storage)
                } else {
                    Ok(cookie_jar.cookie_site_descriptors())
                };
                sender.send_or_ignore(result);
            },
            CoreResourceMsg::GetCacheEntries(sender) => {
                sender.send_or_ignore(http_state.http_cache.cache_entry_descriptors());
            },
            CoreResourceMsg::ClearPrivateSession(_) => {
                // Only the private browser port resets private state; it is
                // handled in the channel loop before manager dispatch.
                log::warn!("Ignoring private network reset on a non-private port");
            },
            CoreResourceMsg::ClearCache(sender) => {
                let result = http_state.http_cache.clear();
                if let Some(sender) = sender {
                    sender.send_or_ignore(result);
                }
            },
            CoreResourceMsg::ToFileManager(msg) => self.filemanager.handle(msg),
            CoreResourceMsg::ClientFileManager(client, msg) => {
                let owner = http_state
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .blob_owner_for_origin(client, msg.origin())
                    .cloned();
                if let Some(owner) = owner {
                    self.filemanager.for_client(client, &owner).handle(msg);
                } else {
                    self.filemanager.deny(msg);
                }
            },
            CoreResourceMsg::Exit(sender) => {
                let snapshot = http_state.cookie_jar.read().persistent_snapshot();
                if let Err(error) = snapshot.write_profile(storage_directory) {
                    log::warn!("Could not save cookie profile ({:?})", error.kind());
                }
                let hsts = http_state.hsts_list.read();
                if let Err(error) = servo_base::try_write_bounded_json_to_file(
                    &*hsts,
                    storage_directory,
                    "hsts_list.json",
                    HSTS_PROFILE_BYTES,
                ) {
                    log::warn!("Could not save HSTS profile ({:?})", error.kind());
                }

                self.exit();

                let _ = sender.send(());
                return false;
            },
            CoreResourceMsg::StoreCacheToDisk(sender) => {
                let http_state = http_state.clone();
                spawn_task(async move {
                    http_state.http_cache.drain_to_disk().await;
                    let _ = sender.send(());
                })
            },
            // Ignore these messages as they are only sent on very specific channels.
            CoreResourceMsg::CollectMemoryReport(_)
            | CoreResourceMsg::RevokeTokenForFile(..)
            | CoreResourceMsg::RefreshTokenForFile(..) => {},
        }
        true
    }
}

#[cfg(feature = "devtools")]
type DevtoolsMessage = devtools_traits::DevtoolsControlMsg;

#[cfg(not(feature = "devtools"))]
type DevtoolsMessage = ();

pub struct CoreResourceManager {
    #[cfg(feature = "devtools")]
    devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
    filemanager: FileManager,
    request_interceptor: RequestInterceptor,
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    dedicated_worker_network_sender: GenericSender<CoreResourceMsg>,
}

impl CoreResourceManager {
    pub fn new(
        _devtools_sender: Option<crossbeam_channel::Sender<DevtoolsMessage>>,
        _profiler_chan: ProfilerChan,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        ca_certificates: CACertificates<'static>,
        ignore_certificate_errors: bool,
        blob_token_communicator: Arc<Mutex<BlobTokenCommunicator>>,
        dedicated_worker_network_sender: GenericSender<CoreResourceMsg>,
    ) -> CoreResourceManager {
        CoreResourceManager {
            #[cfg(feature = "devtools")]
            devtools_sender: _devtools_sender,
            filemanager: FileManager::new(embedder_proxy.clone(), blob_token_communicator),
            request_interceptor: RequestInterceptor::new(embedder_proxy),
            ca_certificates,
            ignore_certificate_errors,
            dedicated_worker_network_sender,
        }
    }

    /// Exit the core resource manager.
    pub fn exit(&mut self) {
        debug!("Exited CoreResourceManager");
    }

    fn set_cookie_for_url(
        &mut self,
        request: &ServoUrl,
        cookie: Cookie<'static>,
        access: impl Into<CookieAccess>,
        http_state: &Arc<HttpState>,
    ) -> bool {
        let access = access.into();
        ServoCookie::new_wrapped(cookie, request, &access)
            .is_some_and(|cookie| http_state.cookie_jar.write().push(cookie, request, access))
    }

    fn fetch<Target: 'static + FetchTaskTarget + Send>(
        &self,
        mut request_builder: RequestBuilder,
        mut sender: Target,
        http_state: &Arc<HttpState>,
        cancellation_listener: Arc<CancellationListener>,
        backpressure_listener: Option<BackpressureListener>,
        protocols: Arc<ProtocolRegistry>,
    ) {
        let http_state = http_state.clone();
        #[cfg(feature = "devtools")]
        let devtools_chan = self.devtools_sender.clone();
        let mut filemanager = self.filemanager.clone();
        let request_interceptor = self.request_interceptor.clone();

        let worker_navigation = request_builder
            .navigation_controller
            .as_ref()
            .map(|_| request_builder.id);
        if let Some((worker, route)) = request_builder.navigation_controller.take() {
            http_state
                .preloaded_resources
                .lock()
                .unwrap()
                .set_navigation_controller(request_builder.id, worker, route);
        }
        if let Some(source) = request_builder.file_navigation {
            http_state
                .preloaded_resources
                .lock()
                .unwrap()
                .prepare_file_navigation(request_builder.id, &request_builder.url, source);
        }
        let blob_navigation = request_builder.blob_navigation;
        if let Some(source) = blob_navigation {
            use net_traits::filemanager_thread::BlobClient;
            use net_traits::request::LocalNavigationSource;
            let claim = match source {
                LocalNavigationSource::Selected => {
                    filemanager.navigation_claim(&request_builder.url, None)
                },
                LocalNavigationSource::FromDocument(token) => {
                    let registry = http_state.preloaded_resources.lock().unwrap();
                    registry
                        .blob_owner(BlobClient::Document(token))
                        .and_then(|owner| {
                            filemanager.navigation_claim(&request_builder.url, Some(owner))
                        })
                },
                LocalNavigationSource::Denied => None,
            };
            let url = request_builder.url.url();
            request_builder.url = if let Some((owner, guard)) = claim {
                filemanager = owner;
                net_traits::blob_url_store::UrlWithBlobClaim::new(url, Some(guard))
            } else {
                net_traits::blob_url_store::UrlWithBlobClaim::new(url, None)
            };
        }
        let request = request_builder.build();
        let url = request.current_url();

        let mut has_owner = !request.require_network_client;
        if url.scheme() == "blob"
            && request.require_network_client
            && let Some(client) = request.client.as_ref()
            && let Some(owner) = http_state
                .preloaded_resources
                .lock()
                .unwrap()
                .owner(&request)
                .cloned()
        {
            let source = net_traits::filemanager_thread::BlobClient::from_tokens(
                client.network_document_token,
                client.network_worker_token,
            );
            filemanager = filemanager.for_client(source, &owner);
            has_owner = true;
        }
        let (file_token, blob_url_file_id) = if url.scheme() == "blob" {
            if has_owner && let Some(token) = request.current_url_with_blob_claim().token() {
                let check = FileTokenCheck::Required(token.token);
                if filemanager.accepts_claim(&token.file_id, &check, &token.origin) {
                    (check, Some(token.file_id))
                } else {
                    (FileTokenCheck::ShouldFail, None)
                }
            } else if !request.require_network_client
                && blob_navigation.is_none()
                && let Ok(id) = parse_blob_url(&url)
            {
                (filemanager.get_token_for_file(&id, &url.origin()), Some(id))
            } else {
                (FileTokenCheck::ShouldFail, None)
            }
        } else {
            (FileTokenCheck::NotRequired, None)
        };

        let ca_certificates = self.ca_certificates.clone();
        let ignore_certificate_errors = self.ignore_certificate_errors;
        let in_flight_keep_alive_records = http_state.in_flight_keep_alive_records.clone();
        let preloaded_resources = http_state.preloaded_resources.clone();
        let preload_sender = if request.preload_id.is_some() {
            preloaded_resources.lock().unwrap().register(&request)
        } else {
            None
        };

        spawn_task(async move {
            // todo load context / mimesniff in fetch
            // todo referrer policy?
            // todo service worker stuff
            let context = FetchContext {
                state: http_state,
                user_agent: servo_config::pref!(user_agent),
                #[cfg(feature = "devtools")]
                devtools_chan,
                filemanager,
                file_token,
                request_interceptor,
                cancellation_listener,
                backpressure_listener,
                protocols,
                websocket_chan: None,
                ca_certificates,
                ignore_certificate_errors,
                preloaded_resources,
                in_flight_keep_alive_records,
            };

            let response = fetch(request, &mut sender, &context).await;
            if let Some(id) = worker_navigation {
                context
                    .preloaded_resources
                    .lock()
                    .unwrap()
                    .finish_worker_navigation(id);
            }
            if let Some(sender) = preload_sender {
                let response = if response.get_network_error().is_some() {
                    Response::network_error(NetworkError::ResourceLoadError(
                        "Failed to preload".into(),
                    ))
                } else {
                    response
                };
                let _ = sender.send(response);
            }

            // Remove token after fetch.
            if let Some(id) = blob_url_file_id.as_ref() {
                context
                    .filemanager
                    .invalidate_token(&context.file_token, id);
            }
        });
    }

    /// <https://websockets.spec.whatwg.org/#concept-websocket-establish>
    fn websocket_connect(
        &self,
        request: RequestBuilder,
        event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
        action_receiver: CallbackSetter<WebSocketDomAction>,
        http_state: &Arc<HttpState>,
        cancellation_listener: Arc<CancellationListener>,
        protocols: Arc<ProtocolRegistry>,
    ) {
        let http_state = http_state.clone();
        #[cfg(feature = "devtools")]
        let devtools_chan = self.devtools_sender.clone();
        let filemanager = self.filemanager.clone();
        let request_interceptor = self.request_interceptor.clone();

        let ca_certificates = self.ca_certificates.clone();
        let ignore_certificate_errors = self.ignore_certificate_errors;
        let in_flight_keep_alive_records = http_state.in_flight_keep_alive_records.clone();
        let preloaded_resources = http_state.preloaded_resources.clone();

        spawn_task(async move {
            let mut event_sender = event_sender;

            match create_handshake_request(request) {
                Ok(request) => {
                    let context = FetchContext {
                        state: http_state,
                        user_agent: servo_config::pref!(user_agent),
                        #[cfg(feature = "devtools")]
                        devtools_chan,
                        filemanager,
                        file_token: FileTokenCheck::NotRequired,
                        request_interceptor,
                        cancellation_listener,
                        backpressure_listener: Default::default(),
                        protocols: protocols.clone(),
                        websocket_chan: Some(Arc::new(Mutex::new(WebSocketChannel::new(
                            event_sender.clone(),
                            Some(action_receiver),
                        )))),
                        ca_certificates,
                        ignore_certificate_errors,
                        preloaded_resources,
                        in_flight_keep_alive_records,
                    };
                    fetch(request, &mut event_sender, &context).await;
                },
                Err(e) => {
                    trace!("unable to create websocket handshake request {:?}", e);
                    let _ = event_sender.send(WebSocketNetworkEvent::Fail);
                },
            }
        });
    }
}

#[cfg(test)]
mod profile_control_tests {
    use super::*;

    #[test]
    fn content_fetch_rejects_navigation_destinations_and_modes() {
        use net_traits::request::{Destination, Referrer, RequestMode};
        use servo_base::generic_channel::GenericCallback;

        let base = || {
            RequestBuilder::new(
                None,
                net_traits::blob_url_store::UrlWithBlobClaim::for_url(
                    servo_url::ServoUrl::parse("https://example.test/").unwrap(),
                )
                .unwrap(),
                Referrer::NoReferrer,
            )
        };
        let (reply, _responses) = GenericCallback::new_blocking().unwrap();
        for (mode, destination, accepted) in [
            (RequestMode::Navigate, Destination::Document, false),
            (RequestMode::Navigate, Destination::IFrame, false),
            (RequestMode::CorsMode, Destination::Document, false),
            (RequestMode::NoCors, Destination::IFrame, false),
            (RequestMode::SameOrigin, Destination::Embed, false),
            (RequestMode::CorsMode, Destination::Object, false),
            (RequestMode::CorsMode, Destination::Image, true),
            (RequestMode::CorsMode, Destination::None, true),
        ] {
            let mut request = base().mode(mode).destination(destination);
            request.crash = Some("navigation diagnostic".into());
            request.user_activation = true;
            request.reload_navigation = true;
            request.history_navigation = true;
            let mut message = CoreResourceMsg::Fetch(
                Box::new(request),
                FetchChannels::ResponseMsg(reply.clone(), None),
            );
            assert_eq!(prepare_content_message(&mut message), accepted);
            if accepted {
                let CoreResourceMsg::Fetch(prepared, _) = message else {
                    unreachable!()
                };
                assert!(prepared.crash.is_none());
                assert!(!prepared.user_activation);
                assert!(!prepared.reload_navigation);
                assert!(!prepared.history_navigation);
            }
        }
    }

    #[test]
    fn content_fetch_keeps_author_headers_and_leaves_cookie_selection_to_the_network() {
        use http::header::{self, HeaderValue};
        use net_traits::request::{Referrer, RequestMode, ResponseTainting};

        let mut request = RequestBuilder::new(
            None,
            net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                servo_url::ServoUrl::parse("https://example.test/").unwrap(),
            ),
            Referrer::NoReferrer,
        )
        .mode(RequestMode::CorsMode);
        request.url_list.push(request.url.clone());
        request.response_tainting = ResponseTainting::Opaque;
        request.crash = Some("navigation diagnostic".into());
        request.user_activation = true;
        request.reload_navigation = true;
        request.history_navigation = true;
        request.navigation_cookie_partition = net_traits::CookiePartitionKey::new(
            &net_traits::pub_domains::Site::from_origin(&request.url.origin()),
            true,
        );
        assert!(request.navigation_cookie_partition.is_some());
        for name in [
            "cookie",
            "cookie2",
            "proxy-authorization",
            "origin",
            "referer",
            "sec-fetch-user",
            "host",
            "content-length",
            "authorization",
            "x-application",
        ] {
            request
                .headers
                .append(name, HeaderValue::from_static("fixture"));
        }
        request
            .headers
            .append(header::COOKIE, HeaderValue::from_static("second"));
        request
            .headers
            .append("x-http-method", HeaderValue::from_static("PATCH"));
        request
            .headers
            .append("x-http-method", HeaderValue::from_static("get, TrAcE"));
        request
            .headers
            .insert("x-method-override", HeaderValue::from_static("PATCH"));
        let mut message = CoreResourceMsg::Fetch(Box::new(request), FetchChannels::Prefetch);
        assert!(prepare_content_message(&mut message));
        let CoreResourceMsg::Fetch(request, _) = message else {
            unreachable!()
        };
        assert_eq!(request.headers.len(), 3);
        assert!(request.url_list.is_empty());
        assert_eq!(request.response_tainting, ResponseTainting::Basic);
        assert!(request.crash.is_none());
        assert!(!request.user_activation);
        assert!(!request.reload_navigation);
        assert!(!request.history_navigation);
        assert!(request.navigation_cookie_partition.is_none());
        assert_eq!(request.headers[header::AUTHORIZATION], "fixture");
        assert_eq!(request.headers["x-application"], "fixture");
        assert_eq!(request.headers["x-method-override"], "PATCH");
        let mut method = request;
        for name in ["CONNECT", "track", "TrAcE"] {
            method.method = name.parse().unwrap();
            let mut message = CoreResourceMsg::Fetch(method.clone(), FetchChannels::Prefetch);
            assert!(!prepare_content_message(&mut message));
        }
    }

    #[test]
    fn content_request_modes_enforce_method_cache_body_and_header_limits() {
        use http::{Method, header};
        use net_traits::request::{
            BodySource, CacheMode, CredentialsMode, Destination, Referrer, RequestBody, RequestMode,
        };

        let base = RequestBuilder::new(
            None,
            net_traits::blob_url_store::UrlWithBlobClaim::for_url(
                ServoUrl::parse("https://request.test/").unwrap(),
            )
            .unwrap(),
            Referrer::NoReferrer,
        );
        let prepare = |request: RequestBuilder| {
            let mut msg = CoreResourceMsg::Fetch(Box::new(request), FetchChannels::Prefetch);
            if !prepare_content_message(&mut msg) {
                return None;
            }
            let CoreResourceMsg::Fetch(request, _) = msg else {
                unreachable!()
            };
            Some(request)
        };
        for (mode, accepted) in [(RequestMode::NoCors, false), (RequestMode::CorsMode, true)] {
            let mut request = base.clone().mode(mode).method(Method::PUT);
            request.user_activation = true;
            request.reload_navigation = true;
            request.history_navigation = true;
            let result = prepare(request);
            assert_eq!(result.is_some(), accepted);
            if let Some(request) = result {
                assert!(request.unsafe_request);
                assert!(
                    !request.user_activation
                        && !request.reload_navigation
                        && !request.history_navigation
                );
            }
        }
        let mut cors = base.clone().mode(RequestMode::CorsMode);
        cors.headers
            .insert("x-application", "value".parse().unwrap());
        assert!(prepare(cors).unwrap().unsafe_request);
        let cached = base.clone().cache_mode(CacheMode::OnlyIfCached);
        assert!(prepare(cached.clone().mode(RequestMode::CorsMode)).is_none());
        assert!(prepare(cached.mode(RequestMode::SameOrigin)).is_some());
        for method in [Method::GET, Method::HEAD, Method::POST] {
            let (sender, _receiver) = ipc_channel::ipc::channel().unwrap();
            let request = base
                .clone()
                .method(method.clone())
                .body(Some(RequestBody::new(sender, BodySource::Object, Some(0))));
            assert_eq!(prepare(request).is_some(), method == Method::POST);
        }
        let mut request = base.clone();
        request
            .headers
            .append(header::ACCEPT, "a".repeat(125).parse().unwrap());
        request.headers.append(header::ACCEPT, "b".parse().unwrap());
        assert!(prepare(request.clone()).is_some());
        request.headers.append(header::ACCEPT, "".parse().unwrap());
        assert!(prepare(request).is_none());
        let mut request = base.clone();
        request
            .headers
            .insert(header::RANGE, "bytes=0-".parse().unwrap());
        assert!(prepare(request.clone()).is_some());
        request
            .headers
            .append(header::RANGE, "bytes=20-".parse().unwrap());
        assert!(prepare(request).is_none());
        let mut report = base.method(Method::POST).destination(Destination::Report);
        report.headers.insert(
            header::CONTENT_TYPE,
            "application/csp-report".parse().unwrap(),
        );
        assert!(prepare(report.clone()).is_some());
        assert!(prepare(report.clone().credentials_mode(CredentialsMode::Include)).is_none());
        assert!(prepare(report.clone().destination(Destination::None)).is_none());
        report
            .headers
            .insert("x-application", "fixture".parse().unwrap());
        assert!(prepare(report).is_none());
    }

    #[test]
    fn content_keepalive_requires_pipeline_and_token_presence() {
        use net_traits::request::{
            InsecureRequestsPolicy, NetworkDocumentToken, Origin, Referrer, RequestClient,
        };

        let url = ServoUrl::parse("https://request.test/upload").unwrap();
        let origin = url.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let base = RequestBuilder::new(
            None,
            net_traits::blob_url_store::UrlWithBlobClaim::for_url(url).unwrap(),
            Referrer::NoReferrer,
        )
        .method(http::Method::POST)
        .keep_alive(true);
        let prepare = |request: RequestBuilder| {
            let mut msg = CoreResourceMsg::Fetch(Box::new(request), FetchChannels::Prefetch);
            prepare_content_message(&mut msg)
        };
        assert!(!prepare(base.clone()));
        let with_pipeline = base.pipeline_id(Some(servo_base::id::TEST_PIPELINE_ID));
        assert!(!prepare(with_pipeline.clone()));
        let with_token = with_pipeline.client(RequestClient {
            network_worker_token: None,
            network_document_token: Some(NetworkDocumentToken::issue()),
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site),
        });
        assert!(prepare(with_token));
    }

    #[test]
    fn certificate_approval_requires_the_browser_network_port() {
        let reply = servo_base::generic_channel::GenericCallback::new(|_| {}).unwrap();
        let mut message = CoreResourceMsg::ApproveCertificate(
            servo_base::id::TEST_PIPELINE_ID,
            uuid::Uuid::new_v4(),
            reply,
        );
        assert!(!prepare_content_message(&mut message));
    }

    #[test]
    fn worker_context_registration_requires_the_browser_network_port() {
        let mut message = CoreResourceMsg::RegisterNetworkWorkerContext(
            net_traits::request::NetworkWorkerToken::issue(),
            net_traits::request::NetworkWorkerToken::issue(),
            ServoUrl::parse("https://example.test/worker.js").unwrap(),
            None,
        );
        assert!(!prepare_content_message(&mut message));
    }

    #[test]
    fn dedicated_worker_registration_and_internal_messages_require_their_ports() {
        let (_receiver_port, receiver) = servo_base::generic_channel::channel().unwrap();
        let (ready, _ready_port) = servo_base::generic_channel::channel().unwrap();
        let mut register = CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token: net_traits::request::NetworkWorkerToken::issue(),
            creator: net_traits::request::DedicatedWorkerCreator::Document(
                net_traits::request::NetworkDocumentToken::issue(),
            ),
            script_url: ServoUrl::parse("https://example.test/worker.js").unwrap(),
            receiver,
            ready,
        };
        assert!(!prepare_content_message(&mut register));
        let mut internal = CoreResourceMsg::DedicatedWorkerNetworkMessage(
            net_traits::request::NetworkWorkerToken::issue(),
            Box::new(CoreResourceMsg::Cancel(vec![])),
        );
        assert!(!prepare_content_message(&mut internal));
        let mut revoke = CoreResourceMsg::RevokeDedicatedWorkerProcess(
            net_traits::request::NetworkWorkerToken::issue(),
        );
        assert!(!prepare_content_message(&mut revoke));
        let mut closed = CoreResourceMsg::DedicatedWorkerProcessClosed(
            net_traits::request::NetworkWorkerToken::issue(),
        );
        assert!(!prepare_content_message(&mut closed));
    }

    #[test]
    fn request_controls_are_independent_for_the_same_id_in_two_profiles() {
        let request = RequestId(uuid::Uuid::new_v4());
        let mut ordinary = RequestControls::default();
        let mut private = RequestControls::default();
        let running = ordinary.get_or_create_cancellation_listener(request);
        let other = private.get_or_create_cancellation_listener(request);
        private.cancellation_listener(request).unwrap().cancel();
        assert!(other.cancelled());
        assert!(!running.cancelled());

        let ordinary_bytes = ordinary.create_backpressure_channel(request, 4);
        let private_bytes = private.create_backpressure_channel(request, 8);
        private
            .backpressure_sender(request)
            .unwrap()
            .send(16)
            .unwrap();
        assert_eq!(*private_bytes.borrow(), 16);
        assert_eq!(*ordinary_bytes.borrow(), 4);
    }
}
