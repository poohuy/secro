/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::collections::HashSet;
use std::sync::Arc;

use content_security_policy::{self as csp};
use http::header::{AUTHORIZATION, HeaderName, HeaderValue};
use http::{HeaderMap, Method};
use ipc_channel::ipc::{self, IpcReceiver, IpcSender};
use ipc_channel::router::ROUTER;
use malloc_size_of_derive::MallocSizeOf;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericSharedMemory;
use servo_base::id::{PipelineId, WebViewId};
use servo_url::{ImmutableOrigin, ServoUrl};
use url::Position;
use uuid::Uuid;

use crate::ReferrerPolicy;
use crate::blob_url_store::UrlWithBlobClaim;
use crate::policy_container::{PolicyContainer, RequestPolicyContainer};
use crate::pub_domains::{Site, is_same_site};
use crate::resource_fetch_timing::ResourceTimingType;
use crate::response::RedirectTaint;

/// A [network partition key](https://fetch.spec.whatwg.org/#network-partition-keys).
/// Currently consists of a top-level site, or null if unpartitioned.
pub type NetworkPartitionKey = Option<Site>;

/// Aggregate HTTP keepalive body budget for one fetch group.
pub const MAX_KEEPALIVE_BYTES: u64 = 64 * 1024;

/// Maximum number of concurrent HTTP keepalive requests for one fetch group.
/// This also bounds empty or bodiless keepalive requests that consume no bytes.
pub const MAX_KEEPALIVE_REQUESTS: u32 = 64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
/// An id to differentiate one network request from another.
pub struct RequestId(pub Uuid);

/// Source of authority for local file or Blob navigation, assigned on the browser port.
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum LocalNavigationSource {
    Selected,
    FromDocument(NetworkDocumentToken),
    Denied,
}

/// Browser-confirmed owner of a document's network resources within this profile.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkDocumentContext {
    /// Exact internal document approved by the browser after observing its navigation.
    pub internal_document_url: Option<ServoUrl>,
    pub file_navigation: Option<RequestId>,
    pub allows_browser_internals: bool,
    pub webview: WebViewId,
    pub pipeline: PipelineId,
    pub client: NetworkClientContext,
    /// Browser-attested policy container (CSP, referrer policy, and
    /// Permissions-Policy) for the committed document. Content requests
    /// authorized with this document token use these values instead of any
    /// renderer-supplied policy.
    pub policy_container: PolicyContainer,
    /// Browser-computed insecure-requests policy for the committed document.
    pub insecure_requests_policy: InsecureRequestsPolicy,
    /// Whether an active ancestor browsing context has a trustworthy origin.
    pub has_trustworthy_ancestor_origin: bool,
    /// Whether this document belongs to a nested browsing context.
    pub is_nested_browsing_context: bool,
    /// Browser-attested referrer source for this document (the document URL,
    /// or its creator's URL for local-scheme documents).
    pub referrer_source: Option<ServoUrl>,
}

impl PartialEq for NetworkDocumentContext {
    fn eq(&self, other: &Self) -> bool {
        let csp_eq = match (
            &self.policy_container.csp_list,
            &other.policy_container.csp_list,
        ) {
            (None, None) => true,
            (Some(left), Some(right)) => left.to_string() == right.to_string(),
            _ => false,
        };
        self.internal_document_url == other.internal_document_url
            && self.file_navigation == other.file_navigation
            && self.allows_browser_internals == other.allows_browser_internals
            && self.webview == other.webview
            && self.pipeline == other.pipeline
            && self.client == other.client
            && csp_eq
            && self.policy_container.embedder_policy == other.policy_container.embedder_policy
            && self.policy_container.referrer_policy == other.policy_container.referrer_policy
            && self.policy_container.permissions_policy == other.policy_container.permissions_policy
            && self.insecure_requests_policy == other.insecure_requests_policy
            && self.has_trustworthy_ancestor_origin == other.has_trustworthy_ancestor_origin
            && self.is_nested_browsing_context == other.is_nested_browsing_context
            && self.referrer_source == other.referrer_source
    }
}

impl Eq for NetworkDocumentContext {}

/// Document privileges returned only after the receiving network profile has registered the token.
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct DocumentGrant {
    pub token: Option<NetworkDocumentToken>,
    pub page_metadata_token: PageMetadataToken,
    pub allows_browser_internals: bool,
}

/// Identifies the document supplying its title and icon, independently of network access.
#[derive(Clone, Copy, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct PageMetadataToken(Uuid);

impl PageMetadataToken {
    pub fn issue() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Debug for PageMetadataToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PageMetadataToken")
    }
}

#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct NetworkClientContext {
    pub origin: ImmutableOrigin,
    pub top_level_site: Site,
    pub cross_site: bool,
}

/// A browser-issued proof of the document owning a network request.
#[derive(Clone, Copy, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct NetworkDocumentToken(Uuid);

impl NetworkDocumentToken {
    pub fn issue() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Debug for NetworkDocumentToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkDocumentToken")
    }
}

/// Network authority of one worker context: a shared/service worker manager in
/// its profile and storage partition, or a dedicated worker policy binding.
#[derive(Clone, Copy, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct NetworkWorkerToken(Uuid);

impl NetworkWorkerToken {
    pub fn issue() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Debug for NetworkWorkerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkWorkerToken")
    }
}

/// The browser-attested creator of a process-isolated dedicated worker.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DedicatedWorkerCreator {
    /// The worker was created by the document owning this browser-issued token.
    Document(NetworkDocumentToken),
    /// The worker was created by the managed worker context bound to this
    /// manager token.
    Manager {
        manager: NetworkWorkerToken,
        context: NetworkWorkerToken,
    },
    /// The worker was created by a process-isolated dedicated worker holding
    /// this browser-issued worker token.
    Worker(NetworkWorkerToken),
}

/// A transport permission query, sent only from Net to the trusted browser.
#[derive(Clone, Debug)]
pub struct LocalNetworkAccess {
    pub peers: Vec<std::net::SocketAddr>,
    pub document_token: Option<NetworkDocumentToken>,
    pub network_worker_token: Option<NetworkWorkerToken>,
    pub webview: WebViewId,
    pub pipeline: PipelineId,
    pub request: RequestId,
    pub initiator: Option<ImmutableOrigin>,
    pub destination: ImmutableOrigin,
    pub first_hop: bool,
    pub proxy_dns: bool,
    pub private_profile: bool,
}

impl LocalNetworkAccess {
    pub fn matches_document(
        &self,
        token: Option<NetworkDocumentToken>,
        origin: &ImmutableOrigin,
    ) -> bool {
        token.is_some() && self.document_token == token && self.initiator.as_ref() == Some(origin)
    }

    /// Process-bound dedicated workers have no document token; they are
    /// identified by their browser-issued worker token and creator origin.
    pub fn matches_process_dedicated_worker(
        &self,
        worker_token: NetworkWorkerToken,
        origin: &ImmutableOrigin,
    ) -> bool {
        self.document_token.is_none() &&
            self.network_worker_token == Some(worker_token) &&
            self.initiator.as_ref() == Some(origin)
    }
}

impl Default for RequestId {
    fn default() -> Self {
        Self(Uuid::new_v4())
    }
}

/// An [initiator](https://fetch.spec.whatwg.org/#concept-request-initiator)
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum Initiator {
    None,
    Download,
    ImageSet,
    Manifest,
    XSLT,
    Prefetch,
    Link,
}

/// A request [destination](https://fetch.spec.whatwg.org/#concept-request-destination)
pub use csp::Destination;

/// Whether this destination identifies the initial load of a worker script.
pub fn is_worker_script_destination(destination: Destination) -> bool {
    matches!(
        destination,
        Destination::Worker | Destination::SharedWorker | Destination::ServiceWorker
    )
}

/// <https://fetch.spec.whatwg.org/#navigation-request>
pub fn is_navigation_destination(destination: Destination) -> bool {
    matches!(
        destination,
        Destination::Document
            | Destination::Embed
            | Destination::Frame
            | Destination::IFrame
            | Destination::Object
    )
}

/// A request [origin](https://fetch.spec.whatwg.org/#concept-request-origin)
#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum Origin {
    Client,
    Origin(ImmutableOrigin),
}

impl Origin {
    pub fn is_opaque(&self) -> bool {
        matches!(self, Origin::Origin(ImmutableOrigin::Opaque(_)))
    }
}

/// A [referer](https://fetch.spec.whatwg.org/#concept-request-referrer)
#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum Referrer {
    NoReferrer,
    /// Contains the url that "client" would be resolved to. See
    /// [https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer](https://w3c.github.io/webappsec-referrer-policy/#determine-requests-referrer)
    ///
    /// If you are unsure you should probably use
    /// [`GlobalScope::get_referrer`](https://doc.servo.org/script/dom/globalscope/struct.GlobalScope.html#method.get_referrer)
    Client(ServoUrl),
    ReferrerUrl(ServoUrl),
}

/// A [request mode](https://fetch.spec.whatwg.org/#concept-request-mode)
#[derive(Clone, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub enum RequestMode {
    Navigate,
    SameOrigin,
    NoCors,
    CorsMode,
    WebSocket {
        protocols: Vec<String>,
        original_url: ServoUrl,
    },
}

/// <https://websockets.spec.whatwg.org/#dom-websocket>
pub fn validate_websocket_protocols(protocols: &[String]) -> Result<(), &'static str> {
    let mut seen = HashSet::new();
    for protocol in protocols {
        if protocol.is_empty()
            || !protocol
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
        {
            return Err("Protocol header field is not a valid token");
        }
        if !seen.insert(protocol.as_str()) {
            return Err("Duplicate protocol header");
        }
    }
    Ok(())
}

#[test]
fn websocket_protocols_preserve_case_and_require_distinct_http_tokens() {
    for offered in [
        vec![],
        vec!["chat"],
        vec!["chat", "Chat"],
        vec!["v1+json", "chat.v2"],
    ] {
        assert!(
            validate_websocket_protocols(
                &offered.into_iter().map(String::from).collect::<Vec<_>>()
            )
            .is_ok()
        );
    }
    for offered in [
        vec![""],
        vec!["chat", "chat"],
        vec!["chat,more"],
        vec!["a b"],
        vec!["café"],
    ] {
        assert!(
            validate_websocket_protocols(
                &offered.into_iter().map(String::from).collect::<Vec<_>>()
            )
            .is_err()
        );
    }
}

/// Request [credentials mode](https://fetch.spec.whatwg.org/#concept-request-credentials-mode)
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub enum CredentialsMode {
    Omit,
    CredentialsSameOrigin,
    Include,
}

/// [Cache mode](https://fetch.spec.whatwg.org/#concept-request-cache-mode)
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CacheMode {
    Default,
    NoStore,
    Reload,
    NoCache,
    ForceCache,
    OnlyIfCached,
}

/// [Service-workers mode](https://fetch.spec.whatwg.org/#request-service-workers-mode)
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum ServiceWorkersMode {
    All,
    None,
}

/// [Redirect mode](https://fetch.spec.whatwg.org/#concept-request-redirect-mode)
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum RedirectMode {
    Follow,
    Error,
    Manual,
}

/// [Response tainting](https://fetch.spec.whatwg.org/#concept-request-response-tainting)
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum ResponseTainting {
    Basic,
    CorsTainting,
    Opaque,
}

/// Servo-internal to keep track of which requests originate from Servo internal implementation
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum InternalRequest {
    Yes,
    #[default]
    No,
}

/// Servo-internal. Indicates whether fetch of the HTTP response body shoulld be throttled.
///
/// By default, all HTTP response bodies are streamed into memory as fast as the underlying
/// connection is capable of. This is generally the desired outcome, particularly if the response
/// is being consumed in-memory. In some cases, a consumer may wish to control the flow of data
/// being drained from the HTTP connection. This could for instance be to constrain memory usage
/// while a file is being written.
///
/// # Usage instructions
/// Applying backpressure on a fetch might look something like this:
/// 1. A requester requests a HTTP [`crate::CoreResourceMsg::Fetch`] with
///    [`BackpressureMode::Controlled`] with an initial number of bytes.
/// 2. Intermediate responses such as automatic redirects are handled like normal.
/// 3. `net` starts emitting response body chunks. At least one chunk is always emitted, unless the
///    response body was empty.
/// 4. Response handling gets suspended if more bytes than requested are ever emitted from the
///    body. To continue receiving chunks, a new limit must be set by sending
///    [`crate::CoreResourceMsg::SetResponseBackpressure`].
///
/// Care must be taken to eventually request more bytes or to cancel the request to avoid deadlock.
///
/// As always, remote servers may close the connection at any time. A server implementation might
/// close the connection if they deem that we are reading too slowly.
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum BackpressureMode {
    /// Bytes are forwarded to the fetch target as soon as possible.
    #[default]
    Disabled,
    /// Requests up to a certain number of HTTP response bytes before backpressure kicks in.
    /// See [BackpressureMode].
    Controlled { initial_bytes: u64 },
}

/// <https://html.spec.whatwg.org/multipage/#preload-key>
#[derive(Clone, Debug, Eq, Hash, Deserialize, MallocSizeOf, Serialize, PartialEq)]
pub struct PreloadKey {
    /// <https://html.spec.whatwg.org/multipage/#preload-url>
    pub url: ServoUrl,
    /// <https://html.spec.whatwg.org/multipage/#preload-destination>
    pub destination: Destination,
    /// <https://html.spec.whatwg.org/multipage/#preload-mode>
    pub mode: RequestMode,
    /// <https://html.spec.whatwg.org/multipage/#preload-credentials-mode>
    pub credentials_mode: CredentialsMode,
}

impl PreloadKey {
    pub fn new(request: &RequestBuilder) -> Self {
        Self {
            url: request.url.url(),
            destination: request.destination,
            mode: request.mode.clone(),
            credentials_mode: request.credentials_mode,
        }
    }
}

#[derive(PartialEq, Eq, Clone, Debug, Serialize, Deserialize, Hash, MallocSizeOf)]
pub struct PreloadId(pub Uuid);

impl Default for PreloadId {
    fn default() -> Self {
        Self(Uuid::new_v4())
    }
}

pub type PreloadedResources = FxHashMap<PreloadKey, PreloadId>;

/// <https://fetch.spec.whatwg.org/#concept-request-client>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct RequestClient {
    #[serde(default)]
    pub network_worker_token: Option<NetworkWorkerToken>,
    #[serde(default)]
    pub network_document_token: Option<NetworkDocumentToken>,
    /// Per-worker policy token for shared/service worker globals, bound to the
    /// registered worker-manager token in the network process.
    #[serde(default)]
    pub network_worker_context_token: Option<NetworkWorkerToken>,
    /// Dedicated worker token that created a nested dedicated worker, used to
    /// inherit the creator worker's browser-attested policy on its initial load.
    #[serde(default)]
    pub network_creator_worker_token: Option<NetworkWorkerToken>,
    /// <https://html.spec.whatwg.org/multipage/#map-of-preloaded-resources>
    pub preloaded_resources: PreloadedResources,
    /// <https://html.spec.whatwg.org/multipage/#concept-settings-object-policy-container>
    #[conditional_malloc_size_of]
    pub policy_container: Arc<PolicyContainer>,
    /// <https://html.spec.whatwg.org/multipage/#concept-settings-object-origin>
    pub origin: Origin,
    /// <https://html.spec.whatwg.org/multipage/#nested-browsing-context>
    pub is_nested_browsing_context: bool,
    /// <https://w3c.github.io/webappsec-upgrade-insecure-requests/#insecure-requests-policy>
    pub insecure_requests_policy: InsecureRequestsPolicy,
    /// <https://w3c.github.io/webappsec-upgrade-insecure-requests/#upgrade-insecure-navigations-set>
    pub upgrade_insecure_navigations_set: HashSet<UpgradeInsecureNavigations>,
    /// <https://w3c.github.io/webappsec-secure-contexts/#potentially-trustworthy-origin>
    pub has_trustworthy_ancestor_origin: bool,
    /// <https://fetch.spec.whatwg.org/#determining-the-network-partition-key>
    pub network_partition_key: NetworkPartitionKey,
}

/// <https://html.spec.whatwg.org/multipage/#system-visibility-state>
#[derive(Clone, Copy, Default, MallocSizeOf, PartialEq)]
pub enum SystemVisibilityState {
    #[default]
    Hidden,
    Visible,
}

/// <https://html.spec.whatwg.org/multipage/#traversable-navigable>
#[derive(Clone, Copy, Default, MallocSizeOf, PartialEq)]
pub struct TraversableNavigable {
    /// <https://html.spec.whatwg.org/multipage/#tn-current-session-history-step>
    current_session_history_step: u8,
    // TODO: https://html.spec.whatwg.org/multipage/#tn-session-history-entries
    // TODO: https://html.spec.whatwg.org/multipage/#tn-session-history-traversal-queue
    /// <https://html.spec.whatwg.org/multipage/#tn-running-nested-apply-history-step>
    running_nested_apply_history_step: bool,
    /// <https://html.spec.whatwg.org/multipage/#system-visibility-state>
    system_visibility_state: SystemVisibilityState,
    /// <https://html.spec.whatwg.org/multipage/#is-created-by-web-content>
    is_created_by_web_content: bool,
}

/// <https://fetch.spec.whatwg.org/#concept-request-window>
#[derive(Clone, Copy, MallocSizeOf, PartialEq)]
pub enum TraversableForUserPrompts {
    NoTraversable,
    Client,
    TraversableNavigable(TraversableNavigable),
}

/// [CORS settings attribute](https://html.spec.whatwg.org/multipage/#attr-crossorigin-anonymous)
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub enum CorsSettings {
    Anonymous,
    UseCredentials,
}

impl CorsSettings {
    /// <https://html.spec.whatwg.org/multipage/#cors-settings-attribute>
    pub fn from_enumerated_attribute(value: &str) -> CorsSettings {
        if value.eq_ignore_ascii_case("use-credentials") {
            CorsSettings::UseCredentials
        } else {
            CorsSettings::Anonymous
        }
    }
}

/// [Parser Metadata](https://fetch.spec.whatwg.org/#concept-request-parser-metadata)
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum ParserMetadata {
    Default,
    ParserInserted,
    NotParserInserted,
}

/// <https://fetch.spec.whatwg.org/#concept-body-source>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum BodySource {
    Null,
    Object,
}

/// Messages used to implement <https://fetch.spec.whatwg.org/#concept-request-transmit-body>
/// which are sent from script to net.
#[derive(Debug, Deserialize, Serialize)]
pub enum BodyChunkResponse {
    /// A chunk of bytes.
    Chunk(GenericSharedMemory),
    /// The body is done.
    Done,
    /// There was an error streaming the body,
    /// terminate fetch.
    Error,
}

/// Messages used to implement [request body transmission] which are sent from
/// net to script.
///
/// [request body transmission]: <https://fetch.spec.whatwg.org/#concept-request-transmit-body>
#[derive(Debug, Deserialize, Serialize)]
pub enum BodyChunkRequest {
    /// Obtain a read-only copy when the producer already owns replayable bytes.
    /// This does not connect, pull from, or advance the original upload.
    Snapshot(servo_base::generic_channel::GenericCallback<Option<GenericSharedMemory>>),
    /// Connect a fetch in `net`, with a stream of bytes from `script`.
    Connect(IpcSender<BodyChunkResponse>),
    /// Re-extract a new stream from the source, following a redirect.
    Extract(IpcReceiver<BodyChunkRequest>),
    /// Ask for another chunk.
    Chunk,
}

/// A process local view into <https://fetch.spec.whatwg.org/#bodies>.
/// After IPC serialization, each process gets its own shared sender state for the same body
/// stream. The network component keeps its copy through redirects and clears it at the end of the fetch.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct RequestBody {
    /// Net's channel to communicate with script re this body.
    #[conditional_malloc_size_of]
    body_chunk_request_channel: Arc<Mutex<Option<IpcSender<BodyChunkRequest>>>>,
    /// <https://fetch.spec.whatwg.org/#concept-body-source>
    source: BodySource,
    /// <https://fetch.spec.whatwg.org/#concept-body-total-bytes>
    total_bytes: Option<usize>,
    #[serde(default)]
    snapshot_available: bool,
}

impl RequestBody {
    pub fn new(
        body_chunk_request_channel: IpcSender<BodyChunkRequest>,
        source: BodySource,
        total_bytes: Option<usize>,
    ) -> Self {
        RequestBody {
            body_chunk_request_channel: Arc::new(Mutex::new(Some(body_chunk_request_channel))),
            source,
            total_bytes,
            snapshot_available: false,
        }
    }

    pub fn with_snapshot_support(mut self, available: bool) -> Self {
        self.snapshot_available = available;
        self
    }

    pub fn has_snapshot(&self) -> bool {
        self.snapshot_available
    }

    /// Step 12 of <https://fetch.spec.whatwg.org/#concept-http-redirect-fetch>
    pub fn extract_source(&mut self) -> Result<(), crate::NetworkError> {
        if self.source_is_null() {
            return Err(crate::NetworkError::RedirectError);
        }
        let (sender, receiver) =
            ipc::channel().map_err(|_| crate::NetworkError::ConnectionFailure)?;
        let mut stream = self.body_chunk_request_channel.lock();
        stream
            .as_ref()
            .ok_or(crate::NetworkError::ConnectionFailure)?
            .send(BodyChunkRequest::Extract(receiver))
            .map_err(|_| crate::NetworkError::ConnectionFailure)?;
        *stream = Some(sender);
        Ok(())
    }

    /// This is the current process shared optional sender for requesting body chunks.
    pub fn clone_stream(&self) -> Arc<Mutex<Option<IpcSender<BodyChunkRequest>>>> {
        self.body_chunk_request_channel.clone()
    }

    /// Clears the current process shared sender state for this "RequestBody" copy.
    ///
    /// This does not notify or mutate other deserialized "RequestBody" values in other processes.
    /// Can be called multiple times.
    pub fn close_stream(&self) {
        self.body_chunk_request_channel.lock().take();
    }

    pub fn source_is_null(&self) -> bool {
        self.source == BodySource::Null
    }

    #[expect(clippy::len_without_is_empty)]
    pub fn len(&self) -> Option<usize> {
        self.total_bytes
    }
}

trait RequestBodySize {
    fn body_length(&self) -> usize;
}

impl RequestBodySize for Option<RequestBody> {
    fn body_length(&self) -> usize {
        self.as_ref()
            .and_then(|body| body.len())
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum InsecureRequestsPolicy {
    DoNotUpgrade,
    Upgrade,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Eq, Hash, Serialize)]
pub struct UpgradeInsecureNavigations {
    pub host: String,
    pub port: u16,
}

pub trait RequestHeadersSize {
    fn total_size(&self) -> usize;
}

impl RequestHeadersSize for HeaderMap {
    fn total_size(&self) -> usize {
        self.iter()
            .map(|(name, value)| name.as_str().len() + value.len())
            .sum()
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct RequestBuilder {
    pub id: RequestId,

    pub preload_id: Option<PreloadId>,

    /// <https://fetch.spec.whatwg.org/#concept-request-method>
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub method: Method,

    /// <https://fetch.spec.whatwg.org/#concept-request-url>
    pub url: UrlWithBlobClaim,

    /// <https://fetch.spec.whatwg.org/#concept-request-header-list>
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub headers: HeaderMap,

    /// <https://fetch.spec.whatwg.org/#unsafe-request-flag>
    pub unsafe_request: bool,

    /// <https://fetch.spec.whatwg.org/#concept-request-body>
    pub body: Option<RequestBody>,
    /// <https://fetch.spec.whatwg.org/#concept-request-reload-navigation-flag>
    /// A request has an associated reload-navigation flag. Unless stated otherwise, it is unset.
    pub reload_navigation: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-history-navigation-flag>
    /// A request has an associated history-navigation flag. Unless stated otherwise, it is unset.
    pub history_navigation: bool,

    /// <https://fetch.spec.whatwg.org/#request-service-workers-mode>
    pub service_workers_mode: ServiceWorkersMode,
    pub client: Option<RequestClient>,
    /// Site for cookies of the initiator of a browser-owned navigation.
    #[serde(default)]
    pub navigation_cookie_site: Option<Site>,
    /// Top-level site and ancestor chain of the target frame, chosen by the browser.
    #[serde(default)]
    pub navigation_cookie_partition: Option<crate::CookiePartitionKey>,
    /// Set by the receiving network port after decoding the request.
    #[serde(skip)]
    pub require_network_client: bool,
    pub file_navigation: Option<LocalNavigationSource>,
    pub blob_navigation: Option<LocalNavigationSource>,
    pub navigation_controller: Option<(
        NetworkWorkerToken,
        servo_base::generic_channel::GenericCallback<crate::service_worker::WorkerFetch>,
    )>,
    /// <https://fetch.spec.whatwg.org/#concept-request-destination>
    pub destination: Destination,
    pub synchronous: bool,
    pub mode: RequestMode,

    /// <https://fetch.spec.whatwg.org/#concept-request-cache-mode>
    pub cache_mode: CacheMode,

    /// <https://fetch.spec.whatwg.org/#use-cors-preflight-flag>
    pub use_cors_preflight: bool,

    /// <https://fetch.spec.whatwg.org/#request-keepalive-flag>
    pub keep_alive: bool,

    /// <https://fetch.spec.whatwg.org/#concept-request-credentials-mode>
    pub credentials_mode: CredentialsMode,
    pub use_url_credentials: bool,

    /// <https://fetch.spec.whatwg.org/#concept-request-origin>
    pub origin: Origin,

    /// <https://fetch.spec.whatwg.org/#concept-request-policy-container>
    pub policy_container: RequestPolicyContainer,

    /// <https://fetch.spec.whatwg.org/#request-user-activation>
    pub user_activation: bool,

    /// <https://fetch.spec.whatwg.org/#concept-request-referrer>
    pub referrer: Referrer,

    /// <https://fetch.spec.whatwg.org/#concept-request-referrer-policy>
    pub referrer_policy: ReferrerPolicy,
    pub pipeline_id: Option<PipelineId>,
    pub target_webview_id: Option<WebViewId>,

    /// <https://fetch.spec.whatwg.org/#concept-request-redirect-mode>
    pub redirect_mode: RedirectMode,

    /// <https://fetch.spec.whatwg.org/#concept-request-integrity-metadata>
    pub integrity_metadata: String,

    /// <https://fetch.spec.whatwg.org/#concept-request-nonce-metadata>
    pub cryptographic_nonce_metadata: String,

    /// <https://fetch.spec.whatwg.org/#concept-request-url-list>
    pub url_list: Vec<UrlWithBlobClaim>,

    /// <https://fetch.spec.whatwg.org/#concept-request-parser-metadata>
    pub parser_metadata: ParserMetadata,

    /// <https://fetch.spec.whatwg.org/#concept-request-initiator>
    pub initiator: Initiator,
    pub response_tainting: ResponseTainting,
    /// Servo internal: if crash details are present, trigger a crash error page with these details.
    pub crash: Option<String>,
    /// Servo internal: whether this request originates from Servo internal implementation
    pub is_internal_request: InternalRequest,

    /// Servo internal: Whether the response body is potentially throttled
    pub backpressure_mode: BackpressureMode,
}

impl RequestBuilder {
    pub fn new(
        webview_id: Option<WebViewId>,
        url: UrlWithBlobClaim,
        referrer: Referrer,
    ) -> RequestBuilder {
        RequestBuilder {
            id: RequestId::default(),
            preload_id: None,
            method: Method::GET,
            url,
            headers: HeaderMap::new(),
            unsafe_request: false,
            body: None,
            reload_navigation: false,
            history_navigation: false,
            service_workers_mode: ServiceWorkersMode::All,
            destination: Destination::None,
            synchronous: false,
            mode: RequestMode::NoCors,
            cache_mode: CacheMode::Default,
            use_cors_preflight: false,
            keep_alive: false,
            credentials_mode: CredentialsMode::CredentialsSameOrigin,
            use_url_credentials: false,
            user_activation: false,
            origin: Origin::Client,
            client: None,
            navigation_cookie_site: None,
            navigation_cookie_partition: None,
            require_network_client: false,
            file_navigation: None,
            blob_navigation: None,
            navigation_controller: None,
            policy_container: RequestPolicyContainer::default(),
            referrer,
            referrer_policy: ReferrerPolicy::EmptyString,
            pipeline_id: None,
            target_webview_id: webview_id,
            redirect_mode: RedirectMode::Follow,
            integrity_metadata: String::new(),
            cryptographic_nonce_metadata: String::new(),
            url_list: vec![],
            parser_metadata: ParserMetadata::Default,
            initiator: Initiator::None,
            response_tainting: ResponseTainting::Basic,
            is_internal_request: Default::default(),
            crash: None,
            backpressure_mode: BackpressureMode::Disabled,
        }
    }

    pub fn preload_id(mut self, preload_id: PreloadId) -> RequestBuilder {
        self.preload_id = Some(preload_id);
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-initiator>
    pub fn initiator(mut self, initiator: Initiator) -> RequestBuilder {
        self.initiator = initiator;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-method>
    pub fn method(mut self, method: Method) -> RequestBuilder {
        self.method = method;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-header-list>
    pub fn headers(mut self, headers: HeaderMap) -> RequestBuilder {
        self.headers = headers;
        self
    }

    /// <https://fetch.spec.whatwg.org/#unsafe-request-flag>
    pub fn unsafe_request(mut self, unsafe_request: bool) -> RequestBuilder {
        self.unsafe_request = unsafe_request;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-body>
    pub fn body(mut self, body: Option<RequestBody>) -> RequestBuilder {
        self.body = body;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-destination>
    pub fn destination(mut self, destination: Destination) -> RequestBuilder {
        self.destination = destination;
        self
    }

    pub fn synchronous(mut self, synchronous: bool) -> RequestBuilder {
        self.synchronous = synchronous;
        self
    }

    pub fn mode(mut self, mode: RequestMode) -> RequestBuilder {
        self.mode = mode;
        self
    }

    /// <https://fetch.spec.whatwg.org/#use-cors-preflight-flag>
    pub fn use_cors_preflight(mut self, use_cors_preflight: bool) -> RequestBuilder {
        self.use_cors_preflight = use_cors_preflight;
        self
    }

    /// <https://fetch.spec.whatwg.org/#request-keepalive-flag>
    pub fn keep_alive(mut self, keep_alive: bool) -> RequestBuilder {
        self.keep_alive = keep_alive;
        self
    }

    /// <https://fetch.spec.whatwg.org/#request-user-activation>
    pub fn user_activation(mut self, user_activation: bool) -> RequestBuilder {
        self.user_activation = user_activation;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-credentials-mode>
    pub fn credentials_mode(mut self, credentials_mode: CredentialsMode) -> RequestBuilder {
        self.credentials_mode = credentials_mode;
        self
    }

    pub fn use_url_credentials(mut self, use_url_credentials: bool) -> RequestBuilder {
        self.use_url_credentials = use_url_credentials;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-origin>
    pub fn origin(mut self, origin: ImmutableOrigin) -> RequestBuilder {
        self.origin = Origin::Origin(origin);
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-referrer-policy>
    pub fn referrer_policy(mut self, referrer_policy: ReferrerPolicy) -> RequestBuilder {
        self.referrer_policy = referrer_policy;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-url-list>
    pub fn url_list(mut self, url_list: Vec<UrlWithBlobClaim>) -> RequestBuilder {
        self.url_list = url_list;
        self
    }

    pub fn pipeline_id(mut self, pipeline_id: Option<PipelineId>) -> RequestBuilder {
        self.pipeline_id = pipeline_id;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-redirect-mode>
    pub fn redirect_mode(mut self, redirect_mode: RedirectMode) -> RequestBuilder {
        self.redirect_mode = redirect_mode;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-integrity-metadata>
    pub fn integrity_metadata(mut self, integrity_metadata: String) -> RequestBuilder {
        self.integrity_metadata = integrity_metadata;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-nonce-metadata>
    pub fn cryptographic_nonce_metadata(mut self, nonce_metadata: String) -> RequestBuilder {
        self.cryptographic_nonce_metadata = nonce_metadata;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-parser-metadata>
    pub fn parser_metadata(mut self, parser_metadata: ParserMetadata) -> RequestBuilder {
        self.parser_metadata = parser_metadata;
        self
    }

    pub fn response_tainting(mut self, response_tainting: ResponseTainting) -> RequestBuilder {
        self.response_tainting = response_tainting;
        self
    }

    pub fn crash(mut self, crash: Option<String>) -> Self {
        self.crash = crash;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-policy-container>
    pub fn policy_container(mut self, policy_container: Arc<PolicyContainer>) -> RequestBuilder {
        self.policy_container = RequestPolicyContainer::PolicyContainer(policy_container);
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-client>
    pub fn client(mut self, client: RequestClient) -> RequestBuilder {
        self.client = Some(client);
        self
    }

    /// <https://fetch.spec.whatwg.org/#request-service-workers-mode>
    pub fn service_workers_mode(
        mut self,
        service_workers_mode: ServiceWorkersMode,
    ) -> RequestBuilder {
        self.service_workers_mode = service_workers_mode;
        self
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-cache-mode>
    pub fn cache_mode(mut self, cache_mode: CacheMode) -> RequestBuilder {
        self.cache_mode = cache_mode;
        self
    }

    pub fn is_internal_request(mut self, is_internal_request: InternalRequest) -> RequestBuilder {
        self.is_internal_request = is_internal_request;
        self
    }

    pub fn backpressure_mode(mut self, backpressure_mode: BackpressureMode) -> RequestBuilder {
        self.backpressure_mode = backpressure_mode;
        self
    }

    pub fn build(self) -> Request {
        let mut request = Request::new(
            self.id,
            self.url.clone(),
            Some(self.origin),
            self.referrer,
            self.pipeline_id,
            self.target_webview_id,
        );
        request.preload_id = self.preload_id;
        request.initiator = self.initiator;
        request.method = self.method;
        request.headers = self.headers;
        request.unsafe_request = self.unsafe_request;
        request.body = self.body;
        request.reload_navigation = self.reload_navigation;
        request.history_navigation = self.history_navigation;
        request.service_workers_mode = self.service_workers_mode;
        request.destination = self.destination;
        request.synchronous = self.synchronous;
        request.mode = self.mode;
        request.use_cors_preflight = self.use_cors_preflight;
        request.keep_alive = self.keep_alive;
        request.credentials_mode = self.credentials_mode;
        request.use_url_credentials = self.use_url_credentials;
        request.cache_mode = self.cache_mode;
        request.referrer_policy = self.referrer_policy;
        request.redirect_mode = self.redirect_mode;
        let mut url_list = self.url_list;
        if url_list.is_empty() {
            url_list.push(self.url);
        }
        request.redirect_count = url_list.len() as u32 - 1;
        request.url_list = url_list;
        request.integrity_metadata = self.integrity_metadata;
        request.cryptographic_nonce_metadata = self.cryptographic_nonce_metadata;
        request.parser_metadata = self.parser_metadata;
        request.response_tainting = self.response_tainting;
        request.crash = self.crash;
        request.client = self.client;
        request.navigation_cookie_site = self.navigation_cookie_site;
        request.navigation_cookie_partition = self.navigation_cookie_partition;
        request.require_network_client = self.require_network_client;
        request.file_navigation = self.file_navigation.is_some();
        request.user_activation = self.user_activation;
        request.policy_container = self.policy_container;
        request.is_internal_request = self.is_internal_request;
        request.backpressure_mode = self.backpressure_mode;
        request
    }

    /// The body length for a keep-alive request. Is 0 if this request is not keep-alive
    pub fn keep_alive_body_length(&self) -> u64 {
        assert!(self.keep_alive);
        self.body.body_length() as u64
    }
}

/// A [Request](https://fetch.spec.whatwg.org/#concept-request) as defined by
/// the Fetch spec.
#[derive(Clone, MallocSizeOf)]
pub struct Request {
    /// The unique id of this request so that the task that triggered it can route
    /// messages to the correct listeners. This is a UUID that is generated when a request
    /// is being built.
    pub id: RequestId,
    pub preload_id: Option<PreloadId>,
    /// <https://fetch.spec.whatwg.org/#concept-request-method>
    pub method: Method,
    /// <https://fetch.spec.whatwg.org/#local-urls-only-flag>
    pub local_urls_only: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-header-list>
    pub headers: HeaderMap,
    /// <https://fetch.spec.whatwg.org/#unsafe-request-flag>
    pub unsafe_request: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-body>
    pub body: Option<RequestBody>,
    /// <https://fetch.spec.whatwg.org/#concept-request-reload-navigation-flag>
    /// A request has an associated reload-navigation flag. Unless stated otherwise, it is unset.
    pub reload_navigation: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-history-navigation-flag>
    /// A request has an associated history-navigation flag. Unless stated otherwise, it is unset.
    pub history_navigation: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-client>
    pub client: Option<RequestClient>,
    pub navigation_cookie_site: Option<Site>,
    pub navigation_cookie_partition: Option<crate::CookiePartitionKey>,
    pub require_network_client: bool,
    pub file_navigation: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-window>
    pub traversable_for_user_prompts: TraversableForUserPrompts,
    pub target_webview_id: Option<WebViewId>,
    /// <https://fetch.spec.whatwg.org/#request-keepalive-flag>
    pub keep_alive: bool,
    /// Servo internal: set by the receiving network profile after a keepalive
    /// request was authorized while its client was live.
    pub authorized_keepalive: bool,
    /// Servo internal: network context captured at keepalive authorization time.
    pub authorized_keepalive_client: Option<NetworkClientContext>,
    /// <https://fetch.spec.whatwg.org/#request-service-workers-mode>
    pub service_workers_mode: ServiceWorkersMode,
    /// <https://fetch.spec.whatwg.org/#concept-request-initiator>
    pub initiator: Initiator,
    /// <https://fetch.spec.whatwg.org/#concept-request-destination>
    pub destination: Destination,
    // TODO: priority object
    /// <https://fetch.spec.whatwg.org/#concept-request-origin>
    pub origin: Origin,
    /// <https://fetch.spec.whatwg.org/#concept-request-referrer>
    pub referrer: Referrer,
    /// <https://fetch.spec.whatwg.org/#concept-request-referrer-policy>
    pub referrer_policy: ReferrerPolicy,
    pub pipeline_id: Option<PipelineId>,
    /// <https://fetch.spec.whatwg.org/#synchronous-flag>
    pub synchronous: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-mode>
    pub mode: RequestMode,
    /// <https://fetch.spec.whatwg.org/#use-cors-preflight-flag>
    pub use_cors_preflight: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-credentials-mode>
    pub credentials_mode: CredentialsMode,
    /// <https://fetch.spec.whatwg.org/#concept-request-use-url-credentials-flag>
    pub use_url_credentials: bool,
    /// <https://fetch.spec.whatwg.org/#concept-request-cache-mode>
    pub cache_mode: CacheMode,
    /// <https://fetch.spec.whatwg.org/#concept-request-redirect-mode>
    pub redirect_mode: RedirectMode,
    /// <https://fetch.spec.whatwg.org/#concept-request-integrity-metadata>
    pub integrity_metadata: String,
    /// <https://fetch.spec.whatwg.org/#concept-request-nonce-metadata>
    pub cryptographic_nonce_metadata: String,
    /// <https://fetch.spec.whatwg.org/#concept-request-url-list>
    pub url_list: Vec<UrlWithBlobClaim>,
    /// <https://fetch.spec.whatwg.org/#concept-request-redirect-count>
    pub redirect_count: u32,
    /// Enforced policies observed on followed HTTP navigation redirects.
    pub opener_redirects: Vec<(ImmutableOrigin, crate::OpenerPolicy)>,
    /// <https://fetch.spec.whatwg.org/#concept-request-response-tainting>
    pub response_tainting: ResponseTainting,
    /// <https://fetch.spec.whatwg.org/#concept-request-parser-metadata>
    pub parser_metadata: ParserMetadata,
    /// <https://fetch.spec.whatwg.org/#concept-request-policy-container>
    pub policy_container: RequestPolicyContainer,
    /// <https://fetch.spec.whatwg.org/#request-user-activation>
    pub user_activation: bool,
    /// Servo internal: if crash details are present, trigger a crash error page with these details.
    pub crash: Option<String>,
    /// Servo internal: whether this request originates from Servo internal implementation
    pub is_internal_request: InternalRequest,
    /// Servo internal: Whether the response body is potentially throttled
    pub backpressure_mode: BackpressureMode,
}

impl Request {
    pub fn new(
        id: RequestId,
        url: UrlWithBlobClaim,
        origin: Option<Origin>,
        referrer: Referrer,
        pipeline_id: Option<PipelineId>,
        webview_id: Option<WebViewId>,
    ) -> Request {
        Request {
            id,
            preload_id: None,
            method: Method::GET,
            local_urls_only: false,
            headers: HeaderMap::new(),
            unsafe_request: false,
            body: None,
            reload_navigation: false,
            history_navigation: false,
            client: None,
            navigation_cookie_site: None,
            navigation_cookie_partition: None,
            require_network_client: false,
            file_navigation: false,
            traversable_for_user_prompts: TraversableForUserPrompts::Client,
            keep_alive: false,
            authorized_keepalive: false,
            authorized_keepalive_client: None,
            service_workers_mode: ServiceWorkersMode::All,
            initiator: Initiator::None,
            destination: Destination::None,
            origin: origin.unwrap_or(Origin::Client),
            referrer,
            referrer_policy: ReferrerPolicy::EmptyString,
            pipeline_id,
            target_webview_id: webview_id,
            synchronous: false,
            mode: RequestMode::NoCors,
            use_cors_preflight: false,
            credentials_mode: CredentialsMode::CredentialsSameOrigin,
            use_url_credentials: false,
            user_activation: false,
            cache_mode: CacheMode::Default,
            redirect_mode: RedirectMode::Follow,
            integrity_metadata: String::new(),
            cryptographic_nonce_metadata: String::new(),
            url_list: vec![url],
            parser_metadata: ParserMetadata::Default,
            redirect_count: 0,
            opener_redirects: Vec::new(),
            response_tainting: ResponseTainting::Basic,
            policy_container: RequestPolicyContainer::Client,
            is_internal_request: Default::default(),
            crash: None,
            backpressure_mode: BackpressureMode::Disabled,
        }
    }

    /// Whether this keepalive request was authorized while its client was live
    /// and still matches that authorization snapshot. The snapshot is created
    /// only by the network profile and never crosses the content IPC boundary.
    pub fn has_valid_keepalive_authorization(&self) -> bool {
        if !self.keep_alive || !self.authorized_keepalive {
            return false;
        }
        match &self.authorized_keepalive_client {
            Some(client) => {
                self.origin == Origin::Origin(client.origin.clone())
                    && self.client.as_ref().is_some_and(|request_client| {
                        request_client.origin == self.origin
                            && request_client.network_partition_key.as_ref()
                                == Some(&client.top_level_site)
                    })
            },
            // Opaque origins never had a tuple network client context; their
            // initial authorization already stripped credentials and headers.
            None => self.origin.is_opaque(),
        }
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-url>
    pub fn url(&self) -> ServoUrl {
        self.url_list.first().unwrap().url()
    }

    pub fn url_with_blob_claim(&self) -> UrlWithBlobClaim {
        self.url_list.first().unwrap().clone()
    }

    pub fn original_url(&self) -> ServoUrl {
        match self.mode {
            RequestMode::WebSocket {
                protocols: _,
                ref original_url,
            } => original_url.clone(),
            _ => self.url(),
        }
    }

    /// Use the current destination for a top-level HTTP navigation, including each redirect.
    /// Embedded navigations and subresources retain their client's top-level site.
    pub fn network_partition_key(&self) -> NetworkPartitionKey {
        let client = self.client.as_ref()?;
        if self.mode == RequestMode::Navigate && !client.is_nested_browsing_context {
            let url = self.current_url();
            if matches!(url.scheme(), "http" | "https") {
                return Some(Site::from_origin(&url.origin()));
            }
        }
        client.network_partition_key.clone()
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-current-url>
    pub fn current_url(&self) -> ServoUrl {
        self.current_url_with_blob_claim().url()
    }

    /// Include intermediate sites even when the response returns to the original site.
    pub fn crosses_cookie_site(&self, initiator: Option<&Site>) -> bool {
        let first = self.url_list[0].origin();
        initiator.is_some_and(|site| site != &Site::from_origin(&first))
            || self.url_list[1..]
                .iter()
                .any(|url| !is_same_site(&first, &url.origin()))
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-current-url>
    pub fn current_url_with_blob_claim(&self) -> UrlWithBlobClaim {
        self.url_list.last().unwrap().clone()
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-current-url>
    pub fn current_url_mut(&mut self) -> &mut ServoUrl {
        self.url_list.last_mut().unwrap()
    }

    /// <https://fetch.spec.whatwg.org/#navigation-request>
    pub fn is_navigation_request(&self) -> bool {
        is_navigation_destination(self.destination)
    }

    /// <https://fetch.spec.whatwg.org/#subresource-request>
    pub fn is_subresource_request(&self) -> bool {
        matches!(
            self.destination,
            Destination::Audio
                | Destination::AudioWorklet
                | Destination::Font
                | Destination::Image
                | Destination::Json
                | Destination::Manifest
                | Destination::PaintWorklet
                | Destination::Script
                | Destination::Style
                | Destination::Text
                | Destination::Track
                | Destination::Video
                | Destination::Xslt
                | Destination::None
        )
    }

    pub fn timing_type(&self) -> ResourceTimingType {
        if self.is_navigation_request() {
            ResourceTimingType::Navigation
        } else {
            ResourceTimingType::Resource
        }
    }

    /// <https://fetch.spec.whatwg.org/#populate-request-from-client>
    pub fn populate_request_from_client(&mut self) {
        // Step 1. If request’s traversable for user prompts is "client":
        if self.traversable_for_user_prompts == TraversableForUserPrompts::Client {
            // Step 1.1. Set request’s traversable for user prompts to "no-traversable".
            self.traversable_for_user_prompts = TraversableForUserPrompts::NoTraversable;
            // Step 1.2. If request’s client is non-null:
            if self.client.is_some() {
                // Step 1.2.1. Let global be request’s client’s global object.
                // TODO
                // Step 1.2.2. If global is a Window object and global’s navigable is not null,
                // then set request’s traversable for user prompts to global’s navigable’s traversable navigable.
                self.traversable_for_user_prompts =
                    TraversableForUserPrompts::TraversableNavigable(Default::default());
            }
        }
        // Step 2. If request’s origin is "client":
        if self.origin == Origin::Client
            && let Some(client) = self.client.as_ref()
        {
            self.origin = client.origin.clone();
        }
        // Step 3. If request’s policy container is "client":
        if matches!(self.policy_container, RequestPolicyContainer::Client) {
            // Step 3.1. If request’s client is non-null, then set request’s
            // policy container to a clone of request’s client’s policy container. [HTML]
            if let Some(client) = self.client.as_ref() {
                self.policy_container =
                    RequestPolicyContainer::PolicyContainer(client.policy_container.clone());
            } else {
                // Step 3.2. Otherwise, set request’s policy container to a new policy container.
                self.policy_container =
                    RequestPolicyContainer::PolicyContainer(Arc::new(PolicyContainer::default()));
            }
        }
    }

    /// The body length for a keep-alive request. Is 0 if this request is not keep-alive
    pub fn keep_alive_body_length(&self) -> u64 {
        assert!(self.keep_alive);
        self.body.body_length() as u64
    }

    /// <https://fetch.spec.whatwg.org/#total-request-length>
    pub fn total_request_length(&self) -> usize {
        // Step 1. Let totalRequestLength be the length of request’s URL, serialized with exclude fragment set to true.
        let mut total_request_length = self.url()[..Position::AfterQuery].len();
        // Step 2. Increment totalRequestLength by the length of request’s referrer, serialized.
        total_request_length += self
            .referrer
            .to_url()
            .map(|url| url.as_str().len())
            .unwrap_or_default();
        // Step 3. For each (name, value) of request’s header list, increment totalRequestLength
        // by name’s length + value’s length.
        total_request_length += self.headers.total_size();
        // Step 4. Increment totalRequestLength by request’s body’s length.
        total_request_length += self.body.body_length();
        // Step 5. Return totalRequestLength.
        total_request_length
    }

    /// <https://fetch.spec.whatwg.org/#concept-request-tainted-origin>
    pub fn redirect_taint_for_request(&self) -> RedirectTaint {
        // Step 1. Assert: request’s origin is not "client".
        let Origin::Origin(request_origin) = &self.origin else {
            unreachable!("origin cannot be \"client\" at this point in time");
        };

        // Step 2. Let lastURL be null.
        let mut last_url = None;

        // Step 3. Let taint be "same-origin".
        let mut taint = RedirectTaint::SameOrigin;

        // Step 4. For each url of request’s URL list:
        for url in &self.url_list {
            // Step 4.1 If lastURL is null, then set lastURL to url and continue.
            let Some(last_url) = &mut last_url else {
                last_url = Some(url);
                continue;
            };

            // Step 4.2. If url’s origin is not same site with lastURL’s origin and
            // request’s origin is not same site with lastURL’s origin, then return "cross-site".
            if !is_same_site(&url.origin(), &last_url.origin())
                && !is_same_site(request_origin, &last_url.origin())
            {
                return RedirectTaint::CrossSite;
            }

            // Step 4.3. If url’s origin is not same origin with lastURL’s origin
            // and request’s origin is not same origin with lastURL’s origin, then set taint to "same-site".
            if url.origin() != last_url.origin() && *request_origin != last_url.origin() {
                taint = RedirectTaint::SameSite;
            }

            // Step 4.4 Set lastURL to url.
            *last_url = url;
        }

        // Step 5. Return taint.
        taint
    }
}

impl Referrer {
    pub fn to_url(&self) -> Option<&ServoUrl> {
        match *self {
            Referrer::NoReferrer => None,
            Referrer::Client(ref url) => Some(url),
            Referrer::ReferrerUrl(ref url) => Some(url),
        }
    }
}

// https://fetch.spec.whatwg.org/#cors-unsafe-request-header-byte
// TODO: values in the control-code range are being quietly stripped out by
// HeaderMap and never reach this function to be loudly rejected!
fn is_cors_unsafe_request_header_byte(value: &u8) -> bool {
    matches!(value,
        0x00..=0x08 |
        0x10..=0x19 |
        0x22 |
        0x28 |
        0x29 |
        0x3A |
        0x3C |
        0x3E |
        0x3F |
        0x40 |
        0x5B |
        0x5C |
        0x5D |
        0x7B |
        0x7D |
        0x7F
    )
}

// https://fetch.spec.whatwg.org/#cors-safelisted-request-header
// subclause `accept`
fn is_cors_safelisted_request_accept(value: &[u8]) -> bool {
    !(value.iter().any(is_cors_unsafe_request_header_byte))
}

// https://fetch.spec.whatwg.org/#cors-safelisted-request-header
// subclauses `accept-language`, `content-language`
fn is_cors_safelisted_language(value: &[u8]) -> bool {
    value.iter().all(|&x| {
        matches!(x,
            0x30..=0x39 |
            0x41..=0x5A |
            0x61..=0x7A |
            0x20 |
            0x2A |
            0x2C |
            0x2D |
            0x2E |
            0x3B |
            0x3D
        )
    })
}

// https://fetch.spec.whatwg.org/#cors-safelisted-request-header
// subclause `content-type`
pub fn is_cors_safelisted_request_content_type(value: &[u8]) -> bool {
    // step 1
    if value.iter().any(is_cors_unsafe_request_header_byte) {
        return false;
    }
    // MIME Sniffing parses parameters after the essence and skips malformed
    // parameters. Only the essence participates in this comparison.
    let essence =
        crate::trim_http_whitespace(value.split(|byte| *byte == b';').next().unwrap_or_default());
    essence.eq_ignore_ascii_case(b"application/x-www-form-urlencoded")
        || essence.eq_ignore_ascii_case(b"multipart/form-data")
        || essence.eq_ignore_ascii_case(b"text/plain")
}

// https://fetch.spec.whatwg.org/#cors-safelisted-request-header
pub fn is_cors_safelisted_request_header<N: AsRef<str> + ?Sized, V: AsRef<[u8]> + ?Sized>(
    name: &N,
    value: &V,
) -> bool {
    let name: &str = name.as_ref();
    let value: &[u8] = value.as_ref();
    if value.len() > 128 {
        return false;
    }
    match name {
        "accept" => is_cors_safelisted_request_accept(value),
        "accept-language" | "content-language" => is_cors_safelisted_language(value),
        "content-type" => is_cors_safelisted_request_content_type(value),
        "range" => is_cors_safelisted_request_range(value),
        _ => false,
    }
}

pub fn is_cors_safelisted_request_range(value: &[u8]) -> bool {
    let Some((start, end)) = std::str::from_utf8(value)
        .ok()
        .and_then(|s| s.strip_prefix("bytes="))
        .and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    if start.is_empty()
        || !start.bytes().all(|b| b.is_ascii_digit())
        || !end.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    if end.is_empty() {
        return true;
    }
    // Compare decimal integers without a machine-word limit.
    let start = start.trim_start_matches('0');
    let end = end.trim_start_matches('0');
    (start.len(), start) <= (end.len(), end)
}

/// <https://fetch.spec.whatwg.org/#cors-safelisted-method>
pub fn is_cors_safelisted_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::POST)
}

/// <https://fetch.spec.whatwg.org/#cors-non-wildcard-request-header-name>
pub fn is_cors_non_wildcard_request_header_name(name: &HeaderName) -> bool {
    name == AUTHORIZATION
}

/// <https://fetch.spec.whatwg.org/#cors-unsafe-request-header-names>
pub fn get_cors_unsafe_header_names<'a>(
    headers: impl IntoIterator<Item = (&'a HeaderName, &'a HeaderValue)>,
) -> Vec<HeaderName> {
    // Step 1
    let mut unsafe_names: Vec<&HeaderName> = vec![];
    // Step 2
    let mut potentially_unsafe_names: Vec<&HeaderName> = vec![];
    // Step 3
    let mut safelist_value_size = 0;

    // Step 4
    for (name, value) in headers {
        if !is_cors_safelisted_request_header(name, value) {
            unsafe_names.push(name);
        } else {
            potentially_unsafe_names.push(name);
            safelist_value_size += value.as_ref().len();
        }
    }

    // Step 5
    if safelist_value_size > 1024 {
        unsafe_names.extend_from_slice(&potentially_unsafe_names);
    }

    // Step 6
    convert_header_names_to_sorted_lowercase_set(unsafe_names)
}

/// <https://fetch.spec.whatwg.org/#ref-for-convert-header-names-to-a-sorted-lowercase-set>
pub fn convert_header_names_to_sorted_lowercase_set(
    mut header_names: Vec<&HeaderName>,
) -> Vec<HeaderName> {
    // HeaderName does not implement the needed traits to use a BTreeSet
    // So sort the Vec, then dedup
    header_names.sort_by(|a, b| a.as_str().partial_cmp(b.as_str()).unwrap());
    header_names.dedup();
    header_names.into_iter().cloned().collect()
}

pub fn create_request_body_with_content(content: String) -> RequestBody {
    let content_bytes = GenericSharedMemory::from_vec(content.into_bytes());
    let content_len = content_bytes.len();

    let (chunk_request_sender, chunk_request_receiver) = ipc::channel().unwrap();
    serve_body_bytes(chunk_request_receiver, content_bytes);
    RequestBody::new(chunk_request_sender, BodySource::Object, Some(content_len))
        .with_snapshot_support(true)
}

/// A replayable byte source. Both initial requests and 307/308 redirects use the
/// same pull protocol as script streams.
fn serve_body_bytes(receiver: IpcReceiver<BodyChunkRequest>, bytes: GenericSharedMemory) {
    let mut destination = None;
    let mut sent = false;
    ROUTER.add_typed_route(
        receiver,
        Box::new(move |message| match message {
            Ok(BodyChunkRequest::Connect(sender)) => {
                destination = Some(sender);
                sent = false;
            },
            Ok(BodyChunkRequest::Snapshot(reply)) => {
                let _ = reply.send(Some(bytes.clone()));
            },
            Ok(BodyChunkRequest::Extract(receiver)) => serve_body_bytes(receiver, bytes.clone()),
            Ok(BodyChunkRequest::Chunk) => {
                if let Some(sender) = destination.as_ref() {
                    if sent || bytes.is_empty() {
                        let _ = sender.send(BodyChunkResponse::Done);
                        destination = None;
                    } else {
                        sent = true;
                        let _ = sender.send(BodyChunkResponse::Chunk(bytes.clone()));
                    }
                }
            },
            Err(_) => destination = None,
        }),
    );
}
