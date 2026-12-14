/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::hash_map::HashMap;
use std::convert::TryFrom;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use std::{fmt, io};

use futures::task::{Context, Poll};
use futures::{Future, TryFutureExt};
use http::Uri as Destination;
use http_body_util::combinators::BoxBody;
use hyper::body::Bytes;
use hyper::rt::Executor;
use hyper_rustls::{HttpsConnector as HyperRustlsHttpsConnector, MaybeHttpsStream};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::legacy::connect::{
    Connected, Connection, HttpConnector as HyperHttpConnector,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use log::warn;
use net_traits::pub_domains::Site;
use net_traits::request::NetworkPartitionKey;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::{ClientConnection, EchStatus, Resumption};
use rustls::crypto::CryptoProvider;
use rustls::{CipherSuite, ClientConfig, NamedGroup, ProtocolVersion};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use servo_base::id::PipelineId;
use servo_config::pref;
use tokio::net::TcpStream;
use tower::Service;
use uuid::Uuid;

use crate::async_runtime::spawn_task;
use crate::hosts::connection_destination;
use crate::local_network::NetworkRoute;

pub const BUF_SIZE: usize = 32768;

/// ALPN identifier for HTTP/2 (RFC 7540 §3.1).
pub const ALPN_H2: &str = "h2";

const HTTP2_MAX_HEADER_LIST_SIZE: u32 = 64 * 1024;

#[derive(Clone)]
pub struct ServoHttpConnector {
    inner: HyperHttpConnector,
}

impl ServoHttpConnector {
    fn new() -> ServoHttpConnector {
        let mut inner = HyperHttpConnector::new();
        inner.enforce_http(false);
        inner.set_happy_eyeballs_timeout(None);
        inner.set_connect_timeout(Some(Duration::from_secs(pref!(network_connection_timeout))));
        ServoHttpConnector { inner }
    }
}

impl Service<Destination> for ServoHttpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn call(&mut self, dest: Destination) -> Self::Future {
        let mut inner = self.inner.clone();
        Box::pin(async move {
            let destination = if crate::hosts::host_override_configured() {
                // The table is still uninitialized, so reading a configured hosts file
                // must not block the async runtime thread.
                match tokio::task::spawn_blocking(move || connection_destination(dest)).await {
                    Ok(Ok(destination)) => destination,
                    Ok(Err(error)) => return Err(ConnectionError::HttpError(error.into())),
                    Err(error) => return Err(ConnectionError::HttpError(BoxError::from(error))),
                }
            } else {
                match connection_destination(dest) {
                    Ok(destination) => destination,
                    Err(error) => return Err(ConnectionError::HttpError(error.into())),
                }
            };
            inner
                .call(destination)
                .await
                .map_err(|error| ConnectionError::HttpError(BoxError::from(error)))
        })
    }

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Ok(()).into()
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone)]
pub struct InstrumentedConnector<T> {
    inner: HyperRustlsHttpsConnector<T>,
}

impl<T> InstrumentedConnector<T> {
    fn new(inner: HyperRustlsHttpsConnector<T>) -> Self {
        Self { inner }
    }
}

impl<T> From<HyperRustlsHttpsConnector<T>> for InstrumentedConnector<T> {
    fn from(inner: HyperRustlsHttpsConnector<T>) -> Self {
        Self::new(inner)
    }
}

pub struct InstrumentedStream<T> {
    inner: MaybeHttpsStream<T>,
    tls_info: RefCell<Option<TlsHandshakeInfo>>,
}

impl<T: Unpin> Unpin for InstrumentedStream<T> {}

impl<T> fmt::Debug for InstrumentedStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstrumentedStream")
            .field("tls_info", &self.tls_info)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct TlsHandshakeInfo {
    pub protocol_version: Option<ProtocolVersion>,
    pub cipher_suite: Option<CipherSuite>,
    pub kea_group_name: Option<NamedGroup>,
    pub signature_scheme_name: Option<String>,
    pub alpn_protocol: Option<String>,
    pub certificate_chain_der: Vec<Vec<u8>>,
    pub used_ech: bool,
}

impl TlsHandshakeInfo {
    fn from_connection(conn: &ClientConnection) -> Self {
        let protocol_version = conn.protocol_version();
        let cipher_suite = conn.negotiated_cipher_suite().map(|suite| suite.suite());
        let kea_group_name = conn
            .negotiated_key_exchange_group()
            .map(|group| group.name());
        let certificate_chain_der = conn
            .peer_certificates()
            .map(|certs| certs.iter().map(|cert| cert.as_ref().to_vec()).collect())
            .unwrap_or_default();
        let alpn_protocol = conn
            .alpn_protocol()
            .map(|proto| String::from_utf8_lossy(proto).into_owned());
        let used_ech = matches!(conn.ech_status(), EchStatus::Accepted);

        Self {
            protocol_version,
            cipher_suite,
            kea_group_name,
            signature_scheme_name: None,
            alpn_protocol,
            certificate_chain_der,
            used_ech,
        }
    }
}

impl<T> InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn from_maybe_https_stream(stream: MaybeHttpsStream<T>) -> Self {
        match stream {
            MaybeHttpsStream::Http(inner) => Self {
                inner: MaybeHttpsStream::Http(inner),
                tls_info: RefCell::new(None),
            },
            MaybeHttpsStream::Https(tls_stream) => {
                let (_tcp, tls) = tls_stream.inner().get_ref();
                let tls_info = TlsHandshakeInfo::from_connection(tls);

                Self {
                    inner: MaybeHttpsStream::Https(tls_stream),
                    tls_info: RefCell::new(Some(tls_info)),
                }
            },
        }
    }
}

impl<T> Connection for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn connected(&self) -> Connected {
        let connected = match &self.inner {
            MaybeHttpsStream::Http(stream) => stream.connected(),
            MaybeHttpsStream::Https(stream) => {
                let (tcp, tls) = stream.inner().get_ref();
                if tls.alpn_protocol() == Some(ALPN_H2.as_bytes()) {
                    tcp.inner().connected().negotiated_h2()
                } else {
                    tcp.inner().connected()
                }
            },
        };
        if let Some(info) = self.tls_info.borrow_mut().take() {
            connected.extra(info)
        } else {
            connected
        }
    }
}

impl<T> hyper::rt::Read for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<T> hyper::rt::Write for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

impl<T> Service<Destination> for InstrumentedConnector<T>
where
    T: Service<Destination>,
    T::Response: Connection + hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    T::Future: Send + 'static,
    T::Error: Into<BoxError>,
{
    type Response = InstrumentedStream<T::Response>;
    type Error = BoxError;
    type Future = std::pin::Pin<
        Box<dyn Future<Output = Result<InstrumentedStream<T::Response>, BoxError>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Destination) -> Self::Future {
        let future = self.inner.call(dst);
        Box::pin(async move {
            let stream = future.await.map_err(|error| -> BoxError { error })?;
            Ok(InstrumentedStream::from_maybe_https_stream(stream))
        })
    }
}

pub type Connector = InstrumentedConnector<ServoHttpConnector>;
pub type TlsConfig = ClientConfig;

#[derive(Clone, Debug, Default)]
struct CertificateErrorOverrideManagerInternal {
    /// A list of certificates that should be accepted despite encountering verification
    /// errors.
    overrides: HashMap<ServerName<'static>, Vec<CertificateDer<'static>>>,
    pending: HashMap<PipelineId, CertificateDecision>,
}

#[derive(Clone, Debug)]
struct CertificateDecision {
    retry: net_traits::CertificateNavigationRetry,
    token: Uuid,
    host: ServerName<'static>,
    certificate: CertificateDer<'static>,
    created: Instant,
}

/// This data structure is used to track certificate verification errors and overrides.
/// Approval is limited to a host and leaf certificate within this browsing mode.
#[derive(Clone, Debug, Default)]
pub struct CertificateErrorOverrideManager(Arc<Mutex<CertificateErrorOverrideManagerInternal>>);

impl CertificateErrorOverrideManager {
    pub fn new() -> Self {
        Self(Default::default())
    }

    /// Created only for a failed top-level TLS navigation. The token stays in native code.
    pub(crate) fn offer_exception(
        &self,
        owner: PipelineId,
        retry: net_traits::CertificateNavigationRetry,
        failure: &FailedCertificate,
    ) -> Option<Uuid> {
        let host = tls_server_name(retry.url.host_str()?)?;
        if retry.url.scheme() != "https" || host != failure.host {
            return None;
        }
        let certificate = failure.certificate.clone();
        let token = Uuid::new_v4();
        let mut state = self.0.lock();
        state
            .pending
            .retain(|_, decision| decision.created.elapsed() < Duration::from_secs(600));
        if state.pending.len() >= 128 && !state.pending.contains_key(&owner) {
            return None;
        }
        state.pending.insert(
            owner,
            CertificateDecision {
                retry,
                token,
                host,
                certificate,
                created: Instant::now(),
            },
        );
        Some(token)
    }

    pub(crate) fn approve_exception(
        &self,
        owner: PipelineId,
        token: Uuid,
    ) -> Option<net_traits::CertificateNavigationRetry> {
        let mut state = self.0.lock();
        let decision = state.pending.get(&owner)?;
        if decision.token != token {
            return None;
        }
        let decision = state.pending.remove(&owner).expect("decision is locked");
        if decision.created.elapsed() >= Duration::from_secs(600) {
            return None;
        }
        let approved = state.overrides.entry(decision.host).or_default();
        if !approved.contains(&decision.certificate) {
            approved.push(decision.certificate);
        }
        Some(decision.retry)
    }

    pub(crate) fn has_exception_for_host(&self, host: &str) -> bool {
        tls_server_name(host).is_some_and(|host| self.0.lock().overrides.contains_key(&host))
    }

    #[cfg(feature = "test-util")]
    pub fn add_test_override(&self, host: &str, certificate: &CertificateDer<'static>) {
        self.0
            .lock()
            .overrides
            .entry(tls_server_name(host).expect("test server name"))
            .or_default()
            .push(certificate.clone());
    }
}

/// Carried by the failed TLS connection, so concurrent attempts cannot exchange certificates.
#[derive(Debug)]
pub(crate) struct FailedCertificate {
    host: ServerName<'static>,
    pub(crate) certificate: CertificateDer<'static>,
    reason: rustls::Error,
}

impl fmt::Display for FailedCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}

impl Error for FailedCertificate {}

impl FailedCertificate {
    pub(crate) fn from_connection_error<'a>(
        mut error: &'a (dyn Error + 'static),
    ) -> Option<&'a Self> {
        loop {
            if let Some(rustls::Error::InvalidCertificate(rustls::CertificateError::Other(
                reason,
            ))) = error.downcast_ref::<rustls::Error>()
            {
                return reason.0.downcast_ref::<Self>();
            }
            error = if let Some(cause) = error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
            {
                cause
            } else {
                error.source()?
            };
        }
    }
}

fn tls_server_name(host: &str) -> Option<ServerName<'static>> {
    // http::Uri includes brackets around IPv6 literal hosts.
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(host).ok().map(|name| name.to_owned())
}

#[derive(Clone, Debug, Default)]
pub enum CACertificates<'de> {
    #[default]
    Default,
    Override(Vec<CertificateDer<'de>>),
}

/// Create a [TlsConfig] to use for managing a HTTP connection. This currently creates
/// a rustls [ClientConfig].
///
/// FIXME: The `ignore_certificate_errors` argument ignores all certificate errors. This
/// is used when running the WPT tests, because rustls currently rejects the WPT certificiate.
/// See <https://github.com/servo/servo/issues/30080>
#[servo_tracing::instrument(skip_all)]
pub fn create_tls_config(
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
) -> TlsConfig {
    let ignore_certificate_errors = crate::effective_ignore_certificate_errors(ignore_certificate_errors);
    let verifier = CertificateVerificationOverrideVerifier::new(
        ca_certificates,
        ignore_certificate_errors,
        override_manager,
    );
    // TODO: After <https://github.com/rustls/rustls-platform-verifier/pull/204> is merged,
    // `dangerous` can be removed.
    rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth()
}

#[derive(Clone)]
struct TokioExecutor {}

impl<F> Executor<F> for TokioExecutor
where
    F: Future<Output = ()> + 'static + std::marker::Send,
{
    fn execute(&self, fut: F) {
        spawn_task(fut);
    }
}

static CRYPTO_PROVIDER_CACHE: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    CryptoProvider::get_default()
        .cloned()
        // The embedder should have initialized the default crypto provider before
        // initializing servo, so this should never fail.
        .unwrap_or_else(|| {
            #[cfg(feature = "aws-lc-rs")]
            {
                warn!("Default crypto provider not initialized before first access in connector.");
                Arc::new(rustls::crypto::aws_lc_rs::default_provider())
            }
            #[cfg(not(feature = "aws-lc-rs"))]
            {
                panic!("Default crypto provider not initialized before first access in connector.");
            }
        })
});

/// A cache for the default rustls platform verifier.
///
/// Instantiating a new verifier can be expensive, since it can read through all certificates:
/// <https://github.com/rustls/rustls-platform-verifier/blob/996b1c903491641b17b3c9afb65d1352f6fc6b76/rustls-platform-verifier/src/verification/others.rs#L92>
static RUSTLS_PLATFORM_VERIFIER_CACHE: LazyLock<Arc<rustls_platform_verifier::Verifier>> =
    LazyLock::new(|| {
        Arc::new(
            rustls_platform_verifier::Verifier::new(CRYPTO_PROVIDER_CACHE.clone())
                .expect("Could not initialize platform certificate verifier"),
        )
    });

/// Prewarm the TLS stack to speed up the first connection
///
/// Currently, this force-seeds the crypto provider (from aws_lc_rs),
/// which on my system takes around 30-50ms according to samply, spent in
/// `tree_jitter_initialize_once`. If we don't call this function, then
/// the initialization will happen much later, on a tokio runtime thread.
#[inline]
pub fn prewarm_tls() {
    #[servo_tracing::instrument]
    fn prewarm_tls_impl() {
        let mut sink = [0u8; 32];
        // The first access can be slow, if the provider needs to gather entropy.
        let _ = CRYPTO_PROVIDER_CACHE.secure_random.fill(&mut sink);
        // Note: We don't need to explicitly force initialize RUSTLS_PLATFORM_VERIFIER_CACHE,
        // since the resource manager thread will do that during startup.
    }

    if let Err(error) = std::thread::Builder::new()
        .name("Net-TLS-prewarm".into())
        .spawn(prewarm_tls_impl)
    {
        warn!("Failed to spawn thread to prewarm TLS: {error:?}");
    }
}

#[derive(Debug)]
struct CertificateVerificationOverrideVerifier {
    main_verifier: Arc<dyn ServerCertVerifier>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
}

impl CertificateVerificationOverrideVerifier {
    fn new(
        ca_certficates: CACertificates<'static>,
        ignore_certificate_errors: bool,
        override_manager: CertificateErrorOverrideManager,
    ) -> Self {
        // From <https://github.com/rustls/rustls-platform-verifier/blob/main/README.md>:
        // > Some manual setup is required, outside of cargo, to use this crate on
        // > Android. In order to use Android's certificate verifier, the crate needs to
        // > call into the JVM. A small Kotlin component must be included in your app's
        // > build to support rustls-platform-verifier.
        //
        // Since we cannot count on embedders to do this setup, just stick with webpki roots
        // on Android.
        let use_webpki_roots = cfg!(target_os = "android") || pref!(network_use_webpki_roots);
        let main_verifier = if !use_webpki_roots {
            let verifier = match ca_certficates {
                CACertificates::Default => RUSTLS_PLATFORM_VERIFIER_CACHE.clone(),
                // Android doesn't support `Verifier::new_with_extra_roots`, but currently Android
                // never uses the platform verifier at all.
                CACertificates::Override(_certificates) => {
                    #[cfg(target_os = "android")]
                    unreachable!("Android should always use the WebPKI verifier.");
                    #[cfg(not(target_os = "android"))]
                    {
                        let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
                            _certificates,
                            CRYPTO_PROVIDER_CACHE.clone(),
                        )
                        .expect("Could not initialize platform certificate verifier");
                        Arc::new(verifier)
                    }
                },
            };
            verifier as Arc<dyn ServerCertVerifier>
        } else {
            let mut root_store =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            match ca_certficates {
                CACertificates::Default => {},
                CACertificates::Override(certificates) => {
                    for certificate in certificates {
                        if root_store.add(certificate).is_err() {
                            log::error!("Could not add an override certificate.");
                        }
                    }
                },
            }
            rustls::client::WebPkiServerVerifier::builder(root_store.into())
                .build()
                .expect("Could not initialize platform certificate verifier.")
                as Arc<dyn ServerCertVerifier>
        };

        Self {
            main_verifier,
            ignore_certificate_errors,
            override_manager,
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for CertificateVerificationOverrideVerifier {
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.main_verifier.supported_verify_schemes()
    }

    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let error = match self.main_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };

        if self.ignore_certificate_errors {
            warn!("Ignoring certficate error: {error:?}");
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }

        let state = self.override_manager.0.lock();
        if state
            .overrides
            .get(server_name)
            .is_some_and(|certificates| certificates.contains(end_entity))
        {
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::Other(rustls::OtherError(Arc::new(FailedCertificate {
                host: server_name.to_owned(),
                certificate: end_entity.clone().into_owned(),
                reason: error,
            }))),
        ))
    }
}

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;

#[derive(Debug)]
/// The error type for the MaybeProxyConnector
pub enum ConnectionError {
    HttpError(BoxError),
    // It looks like currently the type is not exported.
    ProxyError(BoxError),
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ConnectionError::HttpError(error) | ConnectionError::ProxyError(error) => {
                Some(error.as_ref())
            },
        }
    }
}

#[derive(Clone)]
/// A proxy connector. This will automatically open a proxy connection if the uri matches the proxy uri.
/// Also respects 'no_proxy'.
pub struct ProxyConnector {
    checked: bool,
    route: Option<NetworkRoute>,
    /// A client without proxy for `no_proxy` matches.
    client: ServoHttpConnector,
    /// Matcher to see if we should forward to the proxy or not.
    matcher: std::sync::Arc<hyper_util::client::proxy::matcher::Matcher>,
}

impl ProxyConnector {
    pub fn from_preferences() -> Self {
        let mut connector = Self::with_proxy_configuration(
            &pref!(network_http_proxy_uri),
            &pref!(network_https_proxy_uri),
            &pref!(network_http_no_proxy),
        );
        connector.checked = true;
        connector
    }

    #[cfg(feature = "test-util")]
    pub fn for_test_transport() -> Self {
        let mut connector = Self::from_preferences();
        connector.checked = false;
        connector
    }

    #[cfg(feature = "test-util")]
    pub fn for_test_local_network(proxy: &str) -> Self {
        let mut connector = Self::with_proxy_configuration(proxy, proxy, "");
        connector.checked = true;
        connector
    }

    pub(crate) fn requires_checked_route(&self) -> bool {
        self.checked
    }

    pub(crate) fn uses_proxy(&self, uri: &Destination) -> bool {
        self.matcher.intercept(uri).is_some()
    }

    pub(crate) fn with_route(&self, route: Option<NetworkRoute>) -> Self {
        Self {
            route,
            ..self.clone()
        }
    }

    fn with_proxy_configuration(http: &str, https: &str, no_proxy: &str) -> Self {
        let matcher = hyper_util::client::proxy::matcher::Matcher::builder()
            .http(http)
            .https(https)
            .no(no_proxy)
            .build();
        Self {
            client: ServoHttpConnector::new(),
            checked: false,
            route: None,
            matcher: Arc::new(matcher),
        }
    }

    pub(crate) async fn connect_websocket(
        &mut self,
        url: &servo_url::ServoUrl,
    ) -> io::Result<TcpStream> {
        let scheme = match url.scheme() {
            "ws" | "http" => "http",
            "wss" | "https" => "https",
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid WebSocket scheme",
                ));
            },
        };
        let host = url.host_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "WebSocket URL has no host")
        })?;
        let port = url.port_or_known_default().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "WebSocket URL has no port")
        })?;
        // CONNECT defaults to port 443 when no port is supplied, including for plain WebSocket.
        let destination = format!("{scheme}://{host}:{port}")
            .parse::<Destination>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        self.call(destination)
            .await
            .map(TokioIo::into_inner)
            .map_err(io::Error::other)
    }
}

/// Connect only to endpoints approved by the local-network gate. A stalled
/// address family must not consume the entire budget for the other family.
async fn connect_checked_addresses<T, F: Future<Output = io::Result<T>>>(
    addresses: &[SocketAddr],
    timeout: Duration,
    connect: impl Fn(SocketAddr) -> F,
) -> io::Result<T> {
    let Some(first) = addresses.first() else {
        return Err(io::ErrorKind::AddrNotAvailable.into());
    };
    if addresses.len() == 1 {
        return tokio::time::timeout(timeout, connect(*first)).await?;
    }

    let (preferred, fallback): (Vec<_>, Vec<_>) = addresses
        .iter()
        .copied()
        .partition(|addr| addr.is_ipv4() == first.is_ipv4());
    let deadline = tokio::time::Instant::now() + timeout;
    let connect_family = |family: Vec<SocketAddr>| {
        let connect = &connect;
        async move {
            let mut last_error = io::Error::from(io::ErrorKind::TimedOut);
            let mut addresses = family.into_iter();
            while let Some(address) = addresses.next() {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let remaining = u32::try_from(addresses.len() + 1).unwrap_or(u32::MAX);
                let attempt_deadline = now + (deadline - now) / remaining;
                match tokio::time::timeout_at(attempt_deadline, connect(address)).await {
                    Ok(Ok(stream)) => return Ok(stream),
                    Ok(Err(error)) => last_error = error,
                    Err(_) => last_error = io::ErrorKind::TimedOut.into(),
                }
            }
            Err(last_error)
        }
    };
    let preferred = connect_family(preferred);
    if fallback.is_empty() {
        return preferred.await;
    }
    let fallback = connect_family(fallback);
    tokio::pin!(preferred, fallback);
    // RFC 8305 section 8 recommends 250 ms between attempts. A refusal
    // releases the fallback immediately, and both families share one deadline.
    let delay = Duration::from_millis(250).min(timeout / 2);
    if let Ok(result) = tokio::time::timeout(delay, &mut preferred).await {
        return match result {
            Ok(stream) => Ok(stream),
            Err(_) => fallback.await,
        };
    }
    tokio::select! {
        result = &mut preferred => match result {
            Ok(stream) => Ok(stream),
            Err(_) => fallback.await,
        },
        result = &mut fallback => match result {
            Ok(stream) => Ok(stream),
            Err(_) => preferred.await,
        },
    }
}

impl Service<Destination> for ProxyConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.client.poll_ready(cx)
    }

    fn call(&mut self, req: Destination) -> Self::Future {
        let tunnel_destination = match &self.route {
            Some(NetworkRoute::Direct(addresses)) => {
                if self.uses_proxy(&req) {
                    return Box::pin(async {
                        Err(ConnectionError::ProxyError(
                            io::Error::other("proxy route changed").into(),
                        ))
                    });
                }
                let addresses = addresses.clone();
                return Box::pin(async move {
                    let timeout = Duration::from_secs(pref!(network_connection_timeout));
                    let stream = connect_checked_addresses(&addresses, timeout, TcpStream::connect)
                        .await
                        .map_err(|e| ConnectionError::HttpError(e.into()))?;
                    Ok(TokioIo::new(stream))
                });
            },
            Some(NetworkRoute::Tunnel(uri)) => Some(uri.clone()),
            None if self.checked => {
                return Box::pin(async {
                    Err(ConnectionError::HttpError(
                        io::Error::other("missing checked network route").into(),
                    ))
                });
            },
            None => None,
        };
        match self.matcher.intercept(&req) {
            Some(intercept) => {
                let mut tunnel = Tunnel::new(intercept.uri().clone(), self.client.clone());
                let final_tunnel = if let Some(auth) = intercept.basic_auth() {
                    tunnel.with_auth(auth.clone())
                } else {
                    tunnel
                }
                .call(tunnel_destination.unwrap_or(req))
                .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)));
                Box::pin(final_tunnel)
            },
            None if tunnel_destination.is_some() => Box::pin(async {
                Err(ConnectionError::ProxyError(
                    io::Error::other("proxy route changed").into(),
                ))
            }),
            None => self.client.call(req),
        }
    }
}

pub type ServoClient = Client<InstrumentedConnector<ProxyConnector>, BoxedBody>;

// Bound the number of idle partition pools retained by each HTTP state.
const MAX_HTTP_CONNECTION_POOLS: usize = 32;

#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    site: Site,
    include_credentials: bool,
    strict_tls: bool,
    route: Option<NetworkRoute>,
}

struct PoolEntry {
    last_used: u64,
    client: ServoClient,
}

#[derive(Default)]
struct ConnectionPools {
    entries: FxHashMap<PoolKey, PoolEntry>,
    clock: u64,
}

pub struct HttpConnectionPools {
    tls_config: TlsConfig,
    strict_tls_config: TlsConfig,
    proxy_connector: ProxyConnector,
    pools: Mutex<ConnectionPools>,
}

impl HttpConnectionPools {
    pub(crate) fn connector(&self) -> &ProxyConnector {
        &self.proxy_connector
    }

    pub fn new(
        ca: CACertificates<'static>,
        ignore_certificate_errors: bool,
        exceptions: CertificateErrorOverrideManager,
        proxy_connector: ProxyConnector,
    ) -> Self {
        Self {
            tls_config: create_tls_config(ca.clone(), ignore_certificate_errors, exceptions),
            strict_tls_config: create_tls_config(ca, false, CertificateErrorOverrideManager::new()),
            proxy_connector,
            pools: Mutex::new(ConnectionPools::default()),
        }
    }

    pub(crate) fn client_for(
        &self,
        partition: NetworkPartitionKey,
        include_credentials: bool,
        strict_tls: bool,
        route: Option<NetworkRoute>,
    ) -> ServoClient {
        let Some(site) = partition else {
            // An unknown partition must not reuse state from another request.
            return self.new_client(strict_tls, route);
        };
        let key = PoolKey {
            site,
            include_credentials,
            strict_tls,
            route: route.clone(),
        };
        let mut pools = self.pools.lock();
        pools.clock = pools.clock.wrapping_add(1);
        let tick = pools.clock;
        if let Some(entry) = pools.entries.get_mut(&key) {
            entry.last_used = tick;
            return entry.client.clone();
        }
        drop(pools);

        // Build the client outside the pool lock so one slow construction does
        // not serialize unrelated partitions.
        let client = self.new_client(strict_tls, route);

        let mut pools = self.pools.lock();
        pools.clock = pools.clock.wrapping_add(1);
        let tick = pools.clock;
        if let Some(entry) = pools.entries.get_mut(&key) {
            entry.last_used = tick;
            return entry.client.clone();
        }
        if pools.entries.len() >= MAX_HTTP_CONNECTION_POOLS
            && let Some(least_recent) = pools
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
        {
            pools.entries.remove(&least_recent);
        }
        pools.entries.insert(
            key,
            PoolEntry {
                last_used: tick,
                client: client.clone(),
            },
        );
        client
    }

    fn new_client(&self, strict_tls: bool, route: Option<NetworkRoute>) -> ServoClient {
        let mut tls_config = if strict_tls {
            &self.strict_tls_config
        } else {
            &self.tls_config
        }
        .clone();
        // Cloning the template also clones its resumption store. Each pool needs its own.
        tls_config.resumption = Resumption::default();
        create_http_client(tls_config, self.proxy_connector.with_route(route))
    }
}

fn create_http_client(tls_config: TlsConfig, proxy_connector: ProxyConnector) -> ServoClient {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls_config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(proxy_connector);

    Client::builder(TokioExecutor {})
        .http1_title_case_headers(true)
        // The default 16 KiB size is insufficient for certain sites like YouTube
        .http2_max_header_list_size(HTTP2_MAX_HEADER_LIST_SIZE)
        // This is necessary to allow hyper to perform various background tasks for HTTP/2.
        .timer(TokioTimer::new())
        // This is necessary for hyper to reap unused idle keep-alive connections.
        .pool_timer(TokioTimer::new())
        // Other browsers control the maximum connections per host, tyipcally set to 6, but hyper
        // does not allow controlling this directly. Until we have code to manually do that, this
        // limit controls the maximum idle connections per host, which we still don't want to grow
        // without bound.
        .pool_max_idle_per_host(6)
        .build(InstrumentedConnector::from(connector))
}

#[cfg(test)]
mod websocket_proxy_tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn checked_addresses_try_the_other_family_and_cancel_the_unused_attempt() {
        let v4: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let v6: SocketAddr = "[::1]:80".parse().unwrap();
        for addresses in [[v6, v4], [v4, v6]] {
            let attempts = RefCell::new(Vec::new());
            let (pending, mut cancelled) = tokio::sync::oneshot::channel::<()>();
            let pending = RefCell::new(Some(pending));
            let winner = connect_checked_addresses(&addresses, Duration::from_secs(5), |addr| {
                attempts.borrow_mut().push(addr);
                let pending = &pending;
                async move {
                    if addr == addresses[0] {
                        let _pending_attempt = pending.borrow_mut().take().unwrap();
                        std::future::pending::<()>().await;
                    }
                    Ok(addr)
                }
            })
            .await
            .unwrap();
            assert_eq!(winner, addresses[1]);
            assert_eq!(attempts.into_inner(), addresses);
            assert_eq!(
                cancelled.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            );
        }

        let fallback_tried = tokio::sync::Notify::new();
        let winner = connect_checked_addresses(&[v4, v6], Duration::from_secs(5), |addr| {
            let fallback_tried = &fallback_tried;
            async move {
                if addr == v6 {
                    fallback_tried.notify_one();
                    return Err(io::ErrorKind::ConnectionRefused.into());
                }
                fallback_tried.notified().await;
                Ok(addr)
            }
        })
        .await
        .unwrap();
        assert_eq!(winner, v4);
    }

    #[tokio::test]
    async fn checked_addresses_preserve_family_order_and_share_the_timeout() {
        let first: SocketAddr = "127.0.0.1:8000".parse().unwrap();
        let second: SocketAddr = "127.0.0.1:8001".parse().unwrap();
        let selected = connect_checked_addresses(
            &[first, second],
            Duration::from_millis(400),
            |addr| async move {
                if addr == first {
                    std::future::pending::<()>().await;
                }
                Ok(addr)
            },
        )
        .await
        .unwrap();
        assert_eq!(selected, second);
        let error = connect_checked_addresses::<(), _>(&[first], Duration::from_millis(10), |_| {
            std::future::pending()
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let empty = connect_checked_addresses(
            &[],
            Duration::from_secs(5),
            |_| -> std::future::Ready<io::Result<()>> {
                panic!("an empty checked route cannot open a socket");
            },
        )
        .await
        .unwrap_err();
        assert_eq!(empty.kind(), io::ErrorKind::AddrNotAvailable);
    }

    #[tokio::test]
    async fn checked_route_connects_to_the_approved_peer_with_its_port() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.unwrap() });
        let mut connector = ProxyConnector::with_proxy_configuration("", "", "");
        connector.route = Some(NetworkRoute::Direct(Arc::from([peer])));
        let socket = connector
            .call("http://local-test.invalid:8000".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(socket.inner().peer_addr().unwrap(), peer);
        assert_eq!(
            accepted.await.unwrap().1,
            socket.inner().local_addr().unwrap()
        );
        let error =
            ConnectionError::HttpError(io::Error::from(io::ErrorKind::ConnectionRefused).into());
        assert_eq!(
            error
                .source()
                .unwrap()
                .downcast_ref::<io::Error>()
                .unwrap()
                .kind(),
            io::ErrorKind::ConnectionRefused
        );
    }

    #[tokio::test]
    async fn direct_connector_preserves_transport_errors_without_a_proxy() {
        let mut connector = ProxyConnector::with_proxy_configuration("", "", "");
        let result = connector.call("/missing-authority".parse().unwrap()).await;
        assert!(matches!(result, Err(ConnectionError::HttpError(_))));
    }

    #[tokio::test]
    async fn direct_socket_uses_the_ipv6_address_from_the_hosts_file() {
        // The hosts table is initialized once per process. Give this test its own
        // process so other network tests keep their resolver configuration.
        const CHILD: &str = "SECRO_TEST_IPV6_HOSTS_CHILD";
        const HOSTS_PATH: &str = "SECRO_TEST_IPV6_HOSTS_PATH";
        if std::env::var_os(CHILD).is_none() {
            let profile = tempfile::tempdir().unwrap();
            let hosts = profile.path().join("hosts");
            std::fs::write(&hosts, "::1 Socket.Hosts.Invalid\n").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "connector::websocket_proxy_tests::direct_socket_uses_the_ipv6_address_from_the_hosts_file"])
                .env(CHILD, "1")
                .env(HOSTS_PATH, &hosts)
                // The implicit environment override was removed; only opts.host_file is trusted.
                .env("HOST_FILE", profile.path().join("ignored-hosts"))
                .output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        let mut opts = servo_config::opts::Opts::default();
        opts.host_file = Some(std::env::var_os(HOSTS_PATH).unwrap().into());
        servo_config::opts::initialize_options(opts);
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let accepted = tokio::spawn(async move { listener.accept().await.unwrap() });
        let url =
            servo_url::ServoUrl::parse(&format!("ws://socket.hosts.invalid:{port}/")).unwrap();
        let mut connector = ProxyConnector::with_proxy_configuration("", "", "");
        let stream = connector.connect_websocket(&url).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), address);
        let (_, peer) = accepted.await.unwrap();
        assert_eq!(peer, stream.local_addr().unwrap());
    }

    #[tokio::test]
    async fn websocket_uses_proxy_for_its_scheme_and_connects_to_the_default_port() {
        for (scheme, port) in [("ws", 80), ("wss", 443)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = format!("http://{}", listener.local_addr().unwrap());
            let (http, https) = if scheme == "ws" {
                (proxy.as_str(), "")
            } else {
                ("", proxy.as_str())
            };
            let mut connector = ProxyConnector::with_proxy_configuration(http, https, "");
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                assert!(request.starts_with(
                    format!("CONNECT example.invalid:{port} HTTP/1.1\r\n").as_bytes()
                ));
                stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .unwrap();
            });
            let url =
                servo_url::ServoUrl::parse(&format!("{scheme}://example.invalid/socket")).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                connector.connect_websocket(&url).await.unwrap();
                server.await.unwrap();
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn websocket_only_connects_directly_when_excluded_from_the_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = servo_url::ServoUrl::parse(&format!("ws://{address}/socket")).unwrap();
        let refused = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", refused.local_addr().unwrap());
        let mut connector = ProxyConnector::with_proxy_configuration(&proxy, "", "");
        let server = tokio::spawn(async move {
            let (mut stream, _) = refused.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(connector.connect_websocket(&url).await.is_err());
            server.await.unwrap();
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );

        let mut connector = ProxyConnector::with_proxy_configuration(&proxy, "", "127.0.0.1");
        tokio::time::timeout(Duration::from_secs(5), async {
            let stream = connector.connect_websocket(&url).await.unwrap();
            let (_, peer) = listener.accept().await.unwrap();
            assert_eq!(peer, stream.local_addr().unwrap());
        })
        .await
        .unwrap();
    }
}

#[cfg(test)]
mod http_connection_pool_tests {
    use std::convert::Infallible;

    use http_body_util::{BodyExt, Empty, Full};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use servo_url::ServoUrl;
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn reuses_connections_only_in_the_same_partition_and_credentials_mode() {
        crate::test_util::ensure_async_runtime();
        // Drive the listener and pool on the same runtime as Hyper's client executor.
        crate::async_runtime::spawn_blocking_task(async {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let uri: Destination = format!("http://{}/", listener.local_addr().unwrap())
                .parse()
                .unwrap();
            let server = tokio::spawn(async move {
                let mut connection_id = 0;
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    connection_id += 1;
                    eprintln!("Pool fixture accepted connection {connection_id}");
                    let body = Bytes::from(connection_id.to_string());
                    tokio::spawn(async move {
                        let service = service_fn(move |_| {
                            eprintln!("Pool fixture received HTTP on connection {connection_id}");
                            std::future::ready(Ok::<_, Infallible>(hyper::Response::new(
                                Full::new(body.clone()),
                            )))
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(socket), service)
                            .await;
                    });
                }
            });
            let pools = HttpConnectionPools::new(
                CACertificates::Default,
                false,
                CertificateErrorOverrideManager::new(),
                ProxyConnector::with_proxy_configuration("", "", ""),
            );
            let first = Site::from_origin(&ServoUrl::parse("https://first.test").unwrap().origin());
            let second =
                Site::from_origin(&ServoUrl::parse("https://second.test").unwrap().origin());

            async fn connection_id(
                pools: &HttpConnectionPools,
                key: NetworkPartitionKey,
                credentials: bool,
                uri: &Destination,
            ) -> Bytes {
                let request = hyper::Request::get(uri.clone())
                    .body(
                        Empty::<Bytes>::new()
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .unwrap();
                eprintln!("Requesting from test pool {key:?} with credentials={credentials}");
                let client = pools.client_for(key, credentials, false, None);
                // A fresh process can take longer to send its first HTTP bytes even
                // after accept(). Use the connection budget configured for the client.
                let timeout = Duration::from_secs(pref!(network_connection_timeout));
                tokio::time::timeout(timeout, async {
                    client
                        .request(request)
                        .await
                        .expect("send loopback request")
                        .into_body()
                        .collect()
                        .await
                        .expect("read loopback response")
                        .to_bytes()
                })
                .await
                .expect("a single loopback request did not complete")
            }

            let first_id = connection_id(&pools, Some(first.clone()), true, &uri).await;
            assert_eq!(
                first_id,
                connection_id(&pools, Some(first.clone()), true, &uri).await
            );
            assert_ne!(
                first_id,
                connection_id(&pools, Some(second), true, &uri).await
            );
            assert_ne!(
                first_id,
                connection_id(&pools, Some(first), false, &uri).await
            );
            assert_ne!(
                connection_id(&pools, None, false, &uri).await,
                connection_id(&pools, None, false, &uri).await
            );
            server.abort();
            let _ = server.await;
        });
    }
}

#[cfg(test)]
mod certificate_exception_tests {
    use servo_base::id::{Index, PipelineNamespaceId};

    use super::*;

    #[test]
    fn decision_is_single_use_and_bound_to_pipeline_host_certificate_and_mode() {
        let owner = |n| PipelineId {
            namespace_id: PipelineNamespaceId(1),
            index: Index::new(n).expect("test index"),
        };
        let (profile, private) = (
            CertificateErrorOverrideManager::new(),
            CertificateErrorOverrideManager::new(),
        );
        let retry = |host| net_traits::CertificateNavigationRetry {
            followed_redirect: false,
            url: servo_url::ServoUrl::parse(&format!("https://{host}/accepted")).expect("test URL"),
            local_peers: vec!["127.0.0.1:443".parse().expect("test peer")],
        };
        let failure = FailedCertificate {
            host: tls_server_name("example.test").expect("host"),
            certificate: CertificateDer::from(vec![1, 2, 3]),
            reason: rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
        };
        assert!(
            profile
                .offer_exception(owner(1), retry("other.test"), &failure)
                .is_none()
        );
        let token = profile
            .offer_exception(owner(1), retry("example.test"), &failure)
            .expect("offer for matching host");
        assert!(private.approve_exception(owner(1), token).is_none());
        assert!(profile.approve_exception(owner(2), token).is_none());
        assert!(
            profile
                .approve_exception(owner(1), Uuid::new_v4())
                .is_none()
        );
        let target = profile
            .approve_exception(owner(1), token)
            .expect("single retry");
        assert_eq!(target.url, retry("example.test").url);
        assert_eq!(target.local_peers, retry("example.test").local_peers);
        assert!(profile.approve_exception(owner(1), token).is_none());
        let state = profile.0.lock();
        assert_eq!(
            state.overrides.get(&failure.host).expect("approved host"),
            &[failure.certificate]
        );
        assert!(
            !state
                .overrides
                .contains_key(&tls_server_name("other.test").expect("host"))
        );
    }
}
