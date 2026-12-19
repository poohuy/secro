/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex};

use content_security_policy as csp;
use headers::{HeaderMapExt, ReferrerPolicy as ReferrerPolicyHeader};
use http::header::{self, HeaderMap, HeaderName};
use net_traits::fetch::fetch_controller::{FetchController, FetchControllerState};
use net_traits::request::{
    DedicatedWorkerCreator, Destination, MAX_KEEPALIVE_BYTES, MAX_KEEPALIVE_REQUESTS,
    NetworkClientContext, NetworkDocumentContext, NetworkDocumentToken, NetworkWorkerToken, Origin,
    PreloadId, PreloadKey, Request, RequestClient, get_cors_unsafe_header_names,
};
use net_traits::response::Response;
use net_traits::{NetworkError, ResourceFetchTimingContainer};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::id::{PipelineId, WebViewId};
use tokio::sync::oneshot;

/// Fetch supplies these two defaults after receiving the author's headers. Keep the
/// author's copy, if present, in CORS checks even after a redirect changes other headers.
#[derive(Clone, Copy)]
pub(crate) struct CorsRequestHeaders {
    author_accept: bool,
    author_accept_language: bool,
}

impl CorsRequestHeaders {
    pub(crate) fn unsafe_names(&self, headers: &HeaderMap) -> Vec<HeaderName> {
        get_cors_unsafe_header_names(headers.iter().filter(|(name, _)| {
            (*name != header::ACCEPT || self.author_accept)
                && (*name != header::ACCEPT_LANGUAGE || self.author_accept_language)
        }))
    }
}

/// Network-attested identity of a keepalive fetch group. Content-supplied
/// pipeline ids are only used for trusted internal requests that carry no
/// document or worker token.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum KeepAliveQuotaKey {
    Document(NetworkDocumentToken),
    Worker(NetworkWorkerToken),
    Pipeline(PipelineId),
}

/// Byte and request totals for HTTP keepalive requests in this network profile.
#[derive(Clone, Default)]
pub struct InFlightKeepAliveBytes(
    Arc<parking_lot::Mutex<FxHashMap<KeepAliveQuotaKey, KeepAliveUsage>>>,
);

#[derive(Clone, Copy, Default)]
struct KeepAliveUsage {
    bytes: u64,
    requests: u32,
}

impl InFlightKeepAliveBytes {
    #[cfg(test)]
    pub(crate) fn total(&self, key: KeepAliveQuotaKey) -> u64 {
        self.0.lock().get(&key).map_or(0, |usage| usage.bytes)
    }

    fn reserve(
        &self,
        key: KeepAliveQuotaKey,
        bytes: u64,
    ) -> Result<KeepAliveReservation, NetworkError> {
        let mut totals = self.0.lock();
        let existing = totals.get(&key).copied().unwrap_or_default();
        if bytes > MAX_KEEPALIVE_BYTES.saturating_sub(existing.bytes)
            || existing.requests >= MAX_KEEPALIVE_REQUESTS
        {
            return Err(NetworkError::TooManyInFlightKeepAliveRequests);
        }
        totals.insert(
            key,
            KeepAliveUsage {
                bytes: existing.bytes + bytes,
                requests: existing.requests + 1,
            },
        );
        Ok(KeepAliveReservation {
            totals: self.clone(),
            key,
            bytes,
        })
    }
}

/// Released on completion, cancellation or destruction of the fetch future.
struct KeepAliveReservation {
    totals: InFlightKeepAliveBytes,
    key: KeepAliveQuotaKey,
    bytes: u64,
}

impl Drop for KeepAliveReservation {
    fn drop(&mut self) {
        let mut totals = self.totals.0.lock();
        if let std::collections::hash_map::Entry::Occupied(mut entry) = totals.entry(self.key) {
            let usage = entry.get_mut();
            usage.bytes = usage.bytes.saturating_sub(self.bytes);
            usage.requests = usage.requests.saturating_sub(1);
            if usage.bytes == 0 && usage.requests == 0 {
                entry.remove();
            }
        }
    }
}

fn keepalive_quota_key(request: &Request) -> Option<KeepAliveQuotaKey> {
    if let Some(client) = request.client.as_ref() {
        if let Some(token) = client.network_document_token {
            return Some(KeepAliveQuotaKey::Document(token));
        }
        if let Some(token) = client.network_worker_token {
            return Some(KeepAliveQuotaKey::Worker(token));
        }
    }
    // Content-originated keepalive requests must present a verified document
    // or worker token. Other requests are browser/internal and may fall back
    // to their pipeline id, but a missing group is always rejected.
    if request.require_network_client {
        return None;
    }
    request.pipeline_id.map(KeepAliveQuotaKey::Pipeline)
}

/// <https://fetch.spec.whatwg.org/#fetch-params>
pub struct FetchParams {
    /// <https://fetch.spec.whatwg.org/#fetch-params-request>
    pub request: Request,
    pub(crate) cors_headers: CorsRequestHeaders,
    keepalive: Option<KeepAliveReservation>,
    /// <https://fetch.spec.whatwg.org/#fetch-params-preloaded-response-candidate>
    pub preload_response_candidate: Option<oneshot::Receiver<Response>>,
    /// <https://fetch.spec.whatwg.org/#fetch-params-controller>
    pub controller: FetchController,
    /// <https://fetch.spec.whatwg.org/#fetch-params-timing-info>
    pub timing_info: ResourceFetchTimingContainer,
}

impl FetchParams {
    pub fn new(request: Request, timing_info: ResourceFetchTimingContainer) -> FetchParams {
        FetchParams {
            keepalive: None,
            cors_headers: CorsRequestHeaders {
                author_accept: request.headers.contains_key(header::ACCEPT),
                author_accept_language: request.headers.contains_key(header::ACCEPT_LANGUAGE),
            },
            request,
            timing_info,
            preload_response_candidate: None,
            controller: Default::default(),
        }
    }

    /// The HTTP request can acquire credentials and network-only headers. Keep the caller's
    /// CORS header provenance and quota reservation on the original fetch across redirects.
    pub(crate) fn copy_for_network(&mut self) -> Self {
        let mut original = Self::new(self.request.clone(), self.timing_info.clone());
        original.cors_headers = self.cors_headers;
        original.keepalive = self.keepalive.take();
        std::mem::replace(self, original)
    }

    pub(crate) fn reserve_keepalive_body(
        &mut self,
        totals: &InFlightKeepAliveBytes,
    ) -> Result<(), NetworkError> {
        if !self.request.keep_alive {
            self.keepalive = None;
            return Ok(());
        }
        // The reservation covers the whole fetch, including every redirect hop.
        if self.keepalive.is_some() {
            return Ok(());
        }
        let bytes = match self.request.body.as_ref() {
            Some(body) => body.len().ok_or_else(|| {
                NetworkError::ResourceLoadError(
                    "Keepalive request needs a body of known length".into(),
                )
            })? as u64,
            None => 0,
        };
        let key = keepalive_quota_key(&self.request).ok_or_else(|| {
            NetworkError::ResourceLoadError(
                "Keepalive request needs an authorized fetch group".into(),
            )
        })?;
        self.keepalive = Some(totals.reserve(key, bytes)?);
        Ok(())
    }

    /// <https://fetch.spec.whatwg.org/#fetch-params-aborted>
    pub fn is_aborted(&self) -> bool {
        // > A fetch params fetchParams is aborted
        // > if its controller’s state is "aborted".
        self.controller.state == FetchControllerState::Aborted
    }

    /// <https://fetch.spec.whatwg.org/#fetch-params-canceled>
    pub fn is_canceled(&self) -> bool {
        // > A fetch params fetchParams is canceled
        // > if its controller’s state is "aborted" or "terminated".
        matches!(
            self.controller.state,
            FetchControllerState::Aborted | FetchControllerState::Terminated
        )
    }
}

pub type SharedPreloadedResources = Arc<Mutex<DocumentPreloads>>;

pub(crate) type WorkerFetchRoute =
    servo_base::generic_channel::GenericCallback<net_traits::service_worker::WorkerFetch>;

#[derive(Default)]
pub struct DocumentPreloads {
    documents: FxHashMap<NetworkDocumentToken, NetworkDocumentContext>,
    workers: FxHashMap<NetworkWorkerToken, NetworkClientContext>,
    /// Browser-attested per-worker policy for dedicated workers that carry both
    /// the creator document token and a dedicated worker network token.
    dedicated_workers: FxHashMap<NetworkWorkerToken, DedicatedWorkerContext>,
    /// Tokens of browser-registered process-isolated dedicated workers. These
    /// tokens are valid only on the worker's dedicated network channel.
    dedicated_worker_process_tokens: FxHashMap<NetworkWorkerToken, DedicatedWorkerCreator>,
    /// Browser-registered process-isolated dedicated workers awaiting their
    /// initial worker script response.
    expected_dedicated_workers: FxHashMap<NetworkWorkerToken, ExpectedDedicatedWorker>,
    /// Browser-attested per-worker policy for shared and service worker globals,
    /// keyed by their per-worker context token and bound to a manager token.
    manager_workers: FxHashMap<NetworkWorkerToken, ManagerWorkerContext>,
    /// Browser-registered worker context tokens awaiting their initial worker
    /// script response.
    expected_manager_workers: FxHashMap<NetworkWorkerToken, ExpectedManagerWorkerContext>,
    worker_navigations: FxHashMap<
        net_traits::request::RequestId,
        (
            NetworkWorkerToken,
            WorkerFetchRoute,
            tokio::sync::watch::Sender<()>,
        ),
    >,
    file_navigations: FxHashMap<net_traits::request::RequestId, crate::protocols::file::FileScope>,
    file_documents: FxHashMap<NetworkDocumentToken, crate::protocols::file::FileScope>,
    controllers:
        FxHashMap<NetworkDocumentToken, (WorkerFetchRoute, tokio::sync::watch::Sender<()>)>,
    entries: FxHashMap<PreloadId, PendingPreload>,
}

struct PendingPreload {
    document: NetworkDocumentToken,
    key: PreloadKey,
    integrity: String,
    response: oneshot::Receiver<Response>,
}

/// Browser-registered expectation for the first worker script response that may
/// define a managed worker policy context.
struct ExpectedManagerWorkerContext {
    manager: NetworkWorkerToken,
    script_url: servo_url::ServoUrl,
    document: Option<NetworkDocumentToken>,
}

/// Browser-attested policy state shared by dedicated and managed workers.
#[derive(Clone)]
struct WorkerSecurityPolicy {
    policy_container: net_traits::policy_container::PolicyContainer,
    insecure_requests_policy: net_traits::request::InsecureRequestsPolicy,
    has_trustworthy_ancestor_origin: bool,
    is_nested_browsing_context: bool,
    referrer_policies: Vec<net_traits::ReferrerPolicy>,
    referrer_source: Option<servo_url::ServoUrl>,
}

/// Browser-registered expectation for a process-isolated dedicated worker.
#[derive(Clone)]
struct ExpectedDedicatedWorker {
    creator: DedicatedWorkerCreator,
    script_url: servo_url::ServoUrl,
    client: NetworkClientContext,
    webview: Option<WebViewId>,
    pipeline: Option<PipelineId>,
}

/// Browser-parsed policy state of one dedicated worker, bound to its creator
/// document or managed worker context and populated from the worker script's
/// final network response.
struct DedicatedWorkerContext {
    creator: DedicatedWorkerCreator,
    client: NetworkClientContext,
    webview: Option<WebViewId>,
    pipeline: Option<PipelineId>,
    /// Whether this worker runs in its own content process and holds a
    /// browser-issued network token bound to a dedicated network channel.
    process_bound: bool,
    /// Whether the worker global has an opaque origin (a `data:` worker script).
    opaque_origin: bool,
    security: WorkerSecurityPolicy,
}

fn belongs_to_document(creator: DedicatedWorkerCreator, document: NetworkDocumentToken) -> bool {
    matches!(creator, DedicatedWorkerCreator::Document(token) if token == document)
}

fn request_matches_worker_page(
    request: &Request,
    webview: Option<WebViewId>,
    pipeline: Option<PipelineId>,
) -> bool {
    webview.is_none_or(|webview| request.target_webview_id == Some(webview))
        && pipeline.is_none_or(|pipeline| request.pipeline_id == Some(pipeline))
}

fn client_origin_allowed(
    owner: &NetworkClientContext,
    origin: Option<&servo_url::ImmutableOrigin>,
) -> bool {
    origin.is_some_and(|origin| {
        *origin == owner.origin || (!origin.is_tuple() && !owner.origin.is_tuple())
    })
}

fn process_worker_origin_allowed(
    worker: &DedicatedWorkerContext,
    origin: Option<&servo_url::ImmutableOrigin>,
) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    if worker.opaque_origin {
        // Opaque origin identity is a per-worker UUID and FileManager entries
        // are additionally bound to the owner partition and this worker's
        // BlobClient::Worker(channel_token), so accepting an opaque origin for
        // a data: worker does not share blobs between workers. Tuple-origin
        // workers still require exact origin equality.
        !origin.is_tuple()
    } else {
        client_origin_allowed(&worker.client, Some(origin))
    }
}

fn creator_uses_worker(creator: DedicatedWorkerCreator, token: NetworkWorkerToken) -> bool {
    match creator {
        DedicatedWorkerCreator::Worker(worker) => worker == token,
        DedicatedWorkerCreator::Manager { manager, context } => {
            manager == token || context == token
        },
        DedicatedWorkerCreator::Document(_) => false,
    }
}

/// Browser-parsed policy state of one shared/service worker global or one
/// dedicated worker nested inside a managed worker, keyed by its per-worker
/// context token and bound to its manager token.
struct ManagerWorkerContext {
    manager: NetworkWorkerToken,
    security: WorkerSecurityPolicy,
}

enum TrustedSecurityState<'a> {
    Document(&'a NetworkDocumentContext),
    InitialWorker {
        document: &'a NetworkDocumentContext,
        creator_worker: Option<&'a DedicatedWorkerContext>,
    },
    DedicatedWorker {
        document: &'a NetworkDocumentContext,
        worker: &'a DedicatedWorkerContext,
    },
    ManagerWorker(&'a ManagerWorkerContext),
    InitialManagerWorker,
    InitialManagedDedicatedWorker(&'a ManagerWorkerContext),
    InitialProcessDedicatedWorker(WorkerSecurityPolicy),
    ProcessDedicatedWorker(&'a DedicatedWorkerContext),
}

fn combine_csp_lists(
    trusted: Option<&csp::CspList>,
    additional: Option<&csp::CspList>,
) -> Option<csp::CspList> {
    match (trusted, additional) {
        (None, None) => None,
        (Some(trusted), None) => Some(trusted.clone()),
        (None, Some(additional)) => Some(additional.clone()),
        (Some(trusted), Some(additional)) => {
            let mut combined = trusted.clone();
            combined.append(additional.clone());
            Some(combined)
        },
    }
}

fn csp_list_upgrades_insecure_requests(list: Option<&csp::CspList>) -> bool {
    list.is_some_and(|list| {
        list.0.iter().any(|policy| {
            policy.disposition == csp::PolicyDisposition::Enforce
                && policy.contains_a_directive_whose_name_is("upgrade-insecure-requests")
        })
    })
}

fn normalize_referrer_policy(policy: net_traits::ReferrerPolicy) -> net_traits::ReferrerPolicy {
    if policy == net_traits::ReferrerPolicy::EmptyString {
        net_traits::ReferrerPolicy::default()
    } else {
        policy
    }
}

/// Whether `requested` is at least as private as `base`. An origin is a prefix
/// of the full URL it came from, so a shorter/equal serialization is no wider.
fn referrer_is_no_more_wide(
    requested: &Option<servo_url::ServoUrl>,
    base: &Option<servo_url::ServoUrl>,
) -> bool {
    match (requested, base) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(requested), Some(base)) => base.as_str().starts_with(requested.as_str()),
    }
}

fn referrer_result_more_private(
    candidate: &Option<servo_url::ServoUrl>,
    current: &Option<servo_url::ServoUrl>,
) -> bool {
    match (candidate, current) {
        (None, Some(_)) => true,
        (Some(_), None) | (None, None) => false,
        (Some(candidate), Some(current)) => {
            candidate.as_str().len() < current.as_str().len()
                && current.as_str().starts_with(candidate.as_str())
        },
    }
}

fn narrowest_referrer_policy(
    policies: &[net_traits::ReferrerPolicy],
    source: &servo_url::ServoUrl,
    target: &servo_url::ServoUrl,
) -> (net_traits::ReferrerPolicy, Option<servo_url::ServoUrl>) {
    let mut chosen_policy = policies
        .first()
        .copied()
        .unwrap_or(net_traits::ReferrerPolicy::default());
    let mut chosen_referrer = crate::http_loader::determine_requests_referrer(
        chosen_policy,
        source.clone(),
        target.clone(),
    );
    for &policy in policies.iter().skip(1) {
        let candidate =
            crate::http_loader::determine_requests_referrer(policy, source.clone(), target.clone());
        if referrer_result_more_private(&candidate, &chosen_referrer) {
            chosen_policy = policy;
            chosen_referrer = candidate;
        }
    }
    (chosen_policy, chosen_referrer)
}

fn urls_match_ignoring_fragment(left: &servo_url::ServoUrl, right: &servo_url::ServoUrl) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    left.set_fragment(None);
    right.set_fragment(None);
    left == right
}

impl TrustedSecurityState<'_> {
    fn policy_container(&self) -> net_traits::policy_container::PolicyContainer {
        match self {
            TrustedSecurityState::Document(document) => document.policy_container.clone(),
            TrustedSecurityState::InitialWorker {
                document,
                creator_worker,
            } => creator_worker.map_or_else(
                || document.policy_container.clone(),
                |worker| worker.security.policy_container.clone(),
            ),
            TrustedSecurityState::DedicatedWorker { worker, .. } => {
                worker.security.policy_container.clone()
            },
            TrustedSecurityState::ManagerWorker(worker) => worker.security.policy_container.clone(),
            TrustedSecurityState::InitialManagerWorker => {
                net_traits::policy_container::PolicyContainer {
                    permissions_policy: net_traits::policy_container::PermissionsPolicy::deny_all(),
                    ..Default::default()
                }
            },
            TrustedSecurityState::InitialManagedDedicatedWorker(worker) => {
                worker.security.policy_container.clone()
            },
            TrustedSecurityState::InitialProcessDedicatedWorker(security) => {
                security.policy_container.clone()
            },
            TrustedSecurityState::ProcessDedicatedWorker(worker) => {
                worker.security.policy_container.clone()
            },
        }
    }

    fn insecure_requests_policy(&self) -> net_traits::request::InsecureRequestsPolicy {
        match self {
            TrustedSecurityState::Document(document) => document.insecure_requests_policy,
            TrustedSecurityState::InitialWorker {
                document,
                creator_worker,
            } => creator_worker.map_or(document.insecure_requests_policy, |worker| {
                worker.security.insecure_requests_policy
            }),
            TrustedSecurityState::DedicatedWorker { worker, .. } => {
                worker.security.insecure_requests_policy
            },
            TrustedSecurityState::ManagerWorker(worker) => worker.security.insecure_requests_policy,
            TrustedSecurityState::InitialManagerWorker => {
                net_traits::request::InsecureRequestsPolicy::DoNotUpgrade
            },
            TrustedSecurityState::InitialManagedDedicatedWorker(worker) => {
                worker.security.insecure_requests_policy
            },
            TrustedSecurityState::InitialProcessDedicatedWorker(security) => {
                security.insecure_requests_policy
            },
            TrustedSecurityState::ProcessDedicatedWorker(worker) => {
                worker.security.insecure_requests_policy
            },
        }
    }

    fn trust_flags(&self) -> (bool, bool) {
        match self {
            TrustedSecurityState::Document(document)
            | TrustedSecurityState::InitialWorker { document, .. }
            | TrustedSecurityState::DedicatedWorker { document, .. } => (
                document.has_trustworthy_ancestor_origin,
                document.is_nested_browsing_context,
            ),
            TrustedSecurityState::ManagerWorker(worker) => (
                worker.security.has_trustworthy_ancestor_origin,
                worker.security.is_nested_browsing_context,
            ),
            TrustedSecurityState::InitialManagerWorker => (false, false),
            TrustedSecurityState::InitialManagedDedicatedWorker(worker) => (
                worker.security.has_trustworthy_ancestor_origin,
                worker.security.is_nested_browsing_context,
            ),
            TrustedSecurityState::InitialProcessDedicatedWorker(security) => (
                security.has_trustworthy_ancestor_origin,
                security.is_nested_browsing_context,
            ),
            TrustedSecurityState::ProcessDedicatedWorker(worker) => (
                worker.security.has_trustworthy_ancestor_origin,
                worker.security.is_nested_browsing_context,
            ),
        }
    }

    fn referrer_source(&self) -> Option<&servo_url::ServoUrl> {
        match self {
            TrustedSecurityState::Document(document) => document.referrer_source.as_ref(),
            TrustedSecurityState::InitialWorker {
                document,
                creator_worker,
            } => creator_worker
                .and_then(|worker| worker.security.referrer_source.as_ref())
                .or(document.referrer_source.as_ref()),
            TrustedSecurityState::DedicatedWorker { worker, .. } => {
                worker.security.referrer_source.as_ref()
            },
            TrustedSecurityState::ManagerWorker(worker) => worker.security.referrer_source.as_ref(),
            TrustedSecurityState::InitialManagerWorker => None,
            TrustedSecurityState::InitialManagedDedicatedWorker(worker) => {
                worker.security.referrer_source.as_ref()
            },
            TrustedSecurityState::InitialProcessDedicatedWorker(security) => {
                security.referrer_source.as_ref()
            },
            TrustedSecurityState::ProcessDedicatedWorker(worker) => {
                worker.security.referrer_source.as_ref()
            },
        }
    }

    fn referrer_policies(&self) -> Vec<net_traits::ReferrerPolicy> {
        match self {
            TrustedSecurityState::Document(document) => {
                vec![document.policy_container.get_referrer_policy()]
            },
            TrustedSecurityState::InitialWorker {
                document,
                creator_worker,
            } => match creator_worker {
                Some(worker) => worker.security.referrer_policies.clone(),
                None => vec![document.policy_container.get_referrer_policy()],
            },
            TrustedSecurityState::DedicatedWorker { worker, .. } => {
                worker.security.referrer_policies.clone()
            },
            TrustedSecurityState::ManagerWorker(worker) => {
                worker.security.referrer_policies.clone()
            },
            TrustedSecurityState::InitialManagerWorker => Vec::new(),
            TrustedSecurityState::InitialManagedDedicatedWorker(worker) => {
                worker.security.referrer_policies.clone()
            },
            TrustedSecurityState::InitialProcessDedicatedWorker(security) => {
                security.referrer_policies.clone()
            },
            TrustedSecurityState::ProcessDedicatedWorker(worker) => {
                worker.security.referrer_policies.clone()
            },
        }
    }

    fn is_worker_policy(&self) -> bool {
        matches!(
            self,
            TrustedSecurityState::DedicatedWorker { .. }
                | TrustedSecurityState::ManagerWorker(_)
                | TrustedSecurityState::InitialManagedDedicatedWorker(_)
                | TrustedSecurityState::InitialProcessDedicatedWorker(_)
                | TrustedSecurityState::ProcessDedicatedWorker(_)
                | TrustedSecurityState::InitialWorker {
                    creator_worker: Some(_),
                    ..
                }
        )
    }
}

impl DocumentPreloads {
    fn key(request: &Request) -> PreloadKey {
        PreloadKey {
            url: request.url(),
            destination: request.destination,
            mode: request.mode.clone(),
            credentials_mode: request.credentials_mode,
        }
    }

    pub(crate) fn set_document(
        &mut self,
        token: NetworkDocumentToken,
        context: Option<NetworkDocumentContext>,
    ) -> (bool, Vec<NetworkWorkerToken>) {
        let mut revoked = Vec::new();
        let changed = self.documents.get(&token) != context.as_ref();
        if changed {
            revoked = self.revoke(token);
            if let Some(context) = context {
                if let Some(scope) = context
                    .file_navigation
                    .and_then(|id| self.file_navigations.remove(&id))
                {
                    self.file_documents.insert(token, scope);
                }
                self.documents.insert(token, context);
            }
        }
        (changed, revoked)
    }

    pub(crate) fn prepare_file_navigation(
        &mut self,
        id: net_traits::request::RequestId,
        url: &servo_url::ServoUrl,
        source: net_traits::request::LocalNavigationSource,
    ) {
        use net_traits::request::LocalNavigationSource;
        let scope = match source {
            LocalNavigationSource::Selected => crate::protocols::file::FileScope::selected(url),
            LocalNavigationSource::FromDocument(token) => self
                .file_documents
                .get(&token)
                .filter(|scope| scope.relative_path(url).is_some())
                .cloned(),
            LocalNavigationSource::Denied => None,
        };
        if let Some(scope) = scope {
            self.file_navigations.insert(id, scope);
        }
    }

    pub(crate) fn cancel_navigations(&mut self, ids: &[net_traits::request::RequestId]) {
        for id in ids {
            self.file_navigations.remove(id);
            self.worker_navigations.remove(id);
        }
    }

    pub(crate) fn file_scope(
        &self,
        request: &Request,
    ) -> Option<crate::protocols::file::FileScope> {
        if request.url_list.len() != 1 {
            return None;
        }
        let url = request.current_url();
        let scope = if request.require_network_client {
            // All actual file navigations use the browser port. Subresources of a
            // local document inherit its directory descriptor, never an ambient path.
            if request.mode == net_traits::request::RequestMode::Navigate {
                return None;
            }
            let (token, _) = self.document_owner(request, request.client.as_ref()?)?;
            self.file_documents.get(&token)?
        } else if request.file_navigation {
            self.file_navigations.get(&request.id)?
        } else {
            return crate::protocols::file::FileScope::selected(&url);
        };
        scope.relative_path(&url).map(|_| scope.clone())
    }

    pub(crate) fn set_controller(
        &mut self,
        token: NetworkDocumentToken,
        route: Option<
            servo_base::generic_channel::GenericCallback<net_traits::service_worker::WorkerFetch>,
        >,
    ) {
        self.controllers.remove(&token);
        if self.documents.contains_key(&token)
            && let Some(route) = route
        {
            self.controllers
                .insert(token, (route, tokio::sync::watch::channel(()).0));
        }
    }

    pub(crate) fn finish_worker_navigation(&mut self, id: net_traits::request::RequestId) {
        self.worker_navigations.remove(&id);
    }

    pub(crate) fn set_navigation_controller(
        &mut self,
        request: net_traits::request::RequestId,
        worker: NetworkWorkerToken,
        route: WorkerFetchRoute,
    ) {
        if self.workers.contains_key(&worker) {
            self.worker_navigations
                .insert(request, (worker, route, tokio::sync::watch::channel(()).0));
        }
    }

    pub(crate) fn controller(
        &self,
        request: &Request,
    ) -> Option<(WorkerFetchRoute, tokio::sync::watch::Receiver<()>)> {
        if request.mode == net_traits::request::RequestMode::Navigate {
            if request.require_network_client || request.url_list.len() != 1 {
                return None;
            }
            let (worker, route, lifetime) = self.worker_navigations.get(&request.id)?;
            let owner = self.workers.get(worker)?;
            return (request.current_url().origin() == owner.origin)
                .then(|| (route.clone(), lifetime.subscribe()));
        }
        let client = request.client.as_ref()?;
        let (token, _) = self.document_for(request, client)?;
        self.network_client(request)?;
        self.controllers
            .get(&token)
            .map(|(route, lifetime)| (route.clone(), lifetime.subscribe()))
    }

    fn document_owner(
        &self,
        request: &Request,
        client: &RequestClient,
    ) -> Option<(NetworkDocumentToken, &NetworkDocumentContext)> {
        let token = client.network_document_token?;
        let context = self.documents.get(&token)?;
        if !self.worker_token_allowed_for_document(request, client, token, context) {
            return None;
        }
        (request.target_webview_id == Some(context.webview)
            && request.pipeline_id == Some(context.pipeline))
        .then_some((token, context))
    }

    fn manager_worker_context_matches(
        &self,
        manager: NetworkWorkerToken,
        context: NetworkWorkerToken,
    ) -> bool {
        if let Some(worker) = self.manager_workers.get(&context) {
            return worker.manager == manager;
        }
        self.expected_manager_workers
            .get(&context)
            .is_some_and(|expected| expected.manager == manager)
    }

    fn worker_token_allowed_for_document(
        &self,
        request: &Request,
        client: &RequestClient,
        document: NetworkDocumentToken,
        context: &NetworkDocumentContext,
    ) -> bool {
        use net_traits::request::{Destination, is_worker_script_destination};
        if let Some(context_token) = client.network_worker_context_token {
            let Some(worker_token) = client.network_worker_token else {
                return false;
            };
            let Some(manager) = self.workers.get(&worker_token) else {
                return false;
            };
            return is_worker_script_destination(request.destination)
                && manager.origin == context.client.origin
                && manager.top_level_site == context.client.top_level_site
                && self.manager_worker_context_matches(worker_token, context_token);
        }
        match client.network_worker_token {
            None => true,
            Some(worker_token) => {
                if self
                    .dedicated_worker_process_tokens
                    .contains_key(&worker_token)
                {
                    return false;
                }
                if self.workers.contains_key(&worker_token) {
                    return false;
                }
                if let Some(worker) = self.dedicated_workers.get(&worker_token) {
                    return !worker.process_bound && belongs_to_document(worker.creator, document);
                }
                if request.destination != Destination::Worker {
                    return false;
                }
                match client.network_creator_worker_token {
                    Some(creator) => self.dedicated_workers.get(&creator).is_some_and(|worker| {
                        !worker.process_bound && belongs_to_document(worker.creator, document)
                    }),
                    None => true,
                }
            },
        }
    }

    pub(super) fn internal_document_url(&self, request: &Request) -> Option<&servo_url::ServoUrl> {
        let client = request.client.as_ref()?;
        let (_, owner) = self.document_owner(request, client)?;
        owner.internal_document_url.as_ref()
    }

    fn document_for(
        &self,
        request: &Request,
        client: &RequestClient,
    ) -> Option<(NetworkDocumentToken, &NetworkDocumentContext)> {
        self.document_owner(request, client).filter(|(_, context)| {
            context.client.origin.is_tuple() && Self::matches_client(client, &context.client)
        })
    }

    fn matches_client(client: &RequestClient, context: &NetworkClientContext) -> bool {
        matches!(&client.origin, Origin::Origin(value) if value == &context.origin)
            && client.network_partition_key.as_ref() == Some(&context.top_level_site)
    }

    pub(crate) fn blob_owner(
        &self,
        client: net_traits::filemanager_thread::BlobClient,
    ) -> Option<&NetworkClientContext> {
        use net_traits::filemanager_thread::BlobClient;
        match client {
            BlobClient::Document(token) => self.documents.get(&token).map(|d| &d.client),
            BlobClient::Worker(token) => self.workers.get(&token).or_else(|| {
                self.dedicated_workers
                    .get(&token)
                    .filter(|worker| worker.process_bound)
                    .map(|worker| &worker.client)
            }),
            BlobClient::Unbound => None,
        }
    }

    pub(crate) fn blob_owner_for_origin(
        &self,
        client: net_traits::filemanager_thread::BlobClient,
        origin: Option<&servo_url::ImmutableOrigin>,
    ) -> Option<&NetworkClientContext> {
        use net_traits::filemanager_thread::BlobClient;
        match client {
            BlobClient::Document(token) => self
                .documents
                .get(&token)
                .filter(|document| client_origin_allowed(&document.client, origin))
                .map(|document| &document.client),
            BlobClient::Worker(token) => self
                .workers
                .get(&token)
                .filter(|manager| client_origin_allowed(manager, origin))
                .or_else(|| {
                    self.dedicated_workers
                        .get(&token)
                        .filter(|worker| {
                            worker.process_bound &&
                                process_worker_origin_allowed(worker, origin)
                        })
                        .map(|worker| &worker.client)
                }),
            BlobClient::Unbound => None,
        }
    }

    pub(crate) fn owner(&self, request: &Request) -> Option<&NetworkClientContext> {
        let client = request.client.as_ref()?;
        match (client.network_document_token, client.network_worker_token) {
            (Some(_), _) => self
                .document_owner(request, client)
                .map(|(_, owner)| &owner.client),
            (None, Some(token)) => self
                .workers
                .get(&token)
                .or_else(|| {
                    self.expected_dedicated_workers
                        .get(&token)
                        .map(|expected| &expected.client)
                })
                .or_else(|| {
                    self.dedicated_workers
                        .get(&token)
                        .filter(|worker| worker.process_bound)
                        .map(|worker| &worker.client)
                }),
            _ => None,
        }
    }

    /// Browser-attested security state for a content request, if it carries a
    /// live document token or a bound managed-worker context.
    fn trusted_security_state(&self, request: &Request) -> Option<TrustedSecurityState<'_>> {
        use net_traits::request::Destination;
        let client = request.client.as_ref()?;
        if let Some(document_token) = client.network_document_token {
            let (_, document) = self.document_owner(request, client)?;
            if let Some(context_token) = client.network_worker_context_token {
                let Some(manager_token) = client.network_worker_token else {
                    return None;
                };
                if let Some(worker) = self.manager_workers.get(&context_token) {
                    if worker.manager != manager_token {
                        return None;
                    }
                    return Some(TrustedSecurityState::ManagerWorker(worker));
                }
                return Some(TrustedSecurityState::InitialWorker {
                    document,
                    creator_worker: None,
                });
            }
            return match client.network_worker_token {
                None => Some(TrustedSecurityState::Document(document)),
                Some(worker_token) => {
                    if self
                        .dedicated_worker_process_tokens
                        .contains_key(&worker_token)
                    {
                        return None;
                    }
                    if let Some(worker) = self.dedicated_workers.get(&worker_token) {
                        if worker.process_bound
                            || !belongs_to_document(worker.creator, document_token)
                        {
                            return None;
                        }
                        Some(TrustedSecurityState::DedicatedWorker { document, worker })
                    } else if request.destination == Destination::Worker {
                        match client.network_creator_worker_token {
                            Some(creator) => self
                                .dedicated_workers
                                .get(&creator)
                                .filter(|worker| {
                                    !worker.process_bound
                                        && belongs_to_document(worker.creator, document_token)
                                })
                                .map(|creator_worker| TrustedSecurityState::InitialWorker {
                                    document,
                                    creator_worker: Some(creator_worker),
                                }),
                            None => Some(TrustedSecurityState::InitialWorker {
                                document,
                                creator_worker: None,
                            }),
                        }
                    } else {
                        None
                    }
                },
            };
        }
        if let Some(worker_token) = client.network_worker_token
            && client.network_worker_context_token.is_none()
            && client.network_creator_worker_token.is_none()
            && self
                .dedicated_worker_process_tokens
                .contains_key(&worker_token)
        {
            if let Some(worker) = self.dedicated_workers.get(&worker_token).filter(|worker| {
                worker.process_bound
                    && request_matches_worker_page(request, worker.webview, worker.pipeline)
            }) {
                return Some(TrustedSecurityState::ProcessDedicatedWorker(worker));
            }
            let expected = self.expected_dedicated_workers.get(&worker_token)?;
            if request.destination != Destination::Worker
                || !urls_match_ignoring_fragment(&request.url(), &expected.script_url)
                || !request_matches_worker_page(request, expected.webview, expected.pipeline)
            {
                return None;
            }
            let base = self.base_security_for_creator(expected.creator)?;
            return Some(TrustedSecurityState::InitialProcessDedicatedWorker(base));
        }
        let manager_token = client.network_worker_token?;
        if !self.workers.contains_key(&manager_token) {
            return None;
        }
        let context_token = client.network_worker_context_token?;
        if let Some(worker) = self.manager_workers.get(&context_token) {
            if worker.manager != manager_token {
                return None;
            }
            return Some(TrustedSecurityState::ManagerWorker(worker));
        }
        if net_traits::request::is_worker_script_destination(request.destination)
            && self
                .expected_manager_workers
                .get(&context_token)
                .is_some_and(|expected| expected.manager == manager_token)
        {
            return Some(TrustedSecurityState::InitialManagerWorker);
        }
        if request.destination == Destination::Worker
            && let Some(creator_context) = client.network_creator_worker_token
            && let Some(parent) = self.manager_workers.get(&creator_context)
            && parent.manager == manager_token
            && creator_context != context_token
            && !self.manager_workers.contains_key(&context_token)
            && !self.expected_manager_workers.contains_key(&context_token)
        {
            return Some(TrustedSecurityState::InitialManagedDedicatedWorker(parent));
        }
        None
    }

    /// Replace renderer-supplied security state with browser-attested state
    /// for the document or dedicated worker that owns the request.
    pub(crate) fn apply_trusted_document_state(&self, request: &mut Request) -> bool {
        let Some(state) = self.trusted_security_state(request) else {
            return false;
        };
        Self::apply_trusted_security_state(request, &state);
        true
    }

    /// Replace renderer-supplied security state with browser-attested state
    /// for the document or dedicated worker that owns the request.
    fn apply_trusted_security_state(request: &mut Request, state: &TrustedSecurityState) {
        let requested_policy = if matches!(
            state,
            TrustedSecurityState::InitialWorker { .. }
                | TrustedSecurityState::InitialManagerWorker
                | TrustedSecurityState::InitialManagedDedicatedWorker(_)
        ) {
            request.policy_container.policy_container().cloned()
        } else {
            None
        };
        let mut effective_policy = state.policy_container();
        if let Some(requested) = requested_policy.as_ref() {
            effective_policy.csp_list = combine_csp_lists(
                effective_policy.csp_list.as_ref(),
                requested.csp_list.as_ref(),
            );
            effective_policy.permissions_policy = effective_policy
                .permissions_policy
                .intersect(&requested.permissions_policy);
        }
        let trusted_policy = Arc::new(effective_policy);
        request.policy_container =
            net_traits::policy_container::RequestPolicyContainer::PolicyContainer(
                trusted_policy.clone(),
            );
        if let Some(client) = request.client.as_mut() {
            let (has_trustworthy_ancestor_origin, is_nested_browsing_context) = state.trust_flags();
            client.policy_container = trusted_policy.clone();
            client.has_trustworthy_ancestor_origin = has_trustworthy_ancestor_origin;
            client.insecure_requests_policy = state.insecure_requests_policy();
            client.is_nested_browsing_context = is_nested_browsing_context;
        }
        let Some(trusted_source) = state.referrer_source().cloned() else {
            request.referrer = net_traits::request::Referrer::NoReferrer;
            return;
        };
        if !matches!(request.referrer, net_traits::request::Referrer::NoReferrer) {
            request.referrer = net_traits::request::Referrer::ReferrerUrl(trusted_source.clone());
        }
        let target = request.current_url().clone();
        if state.is_worker_policy() {
            let policies = state.referrer_policies();
            let (base_policy, base_referrer) =
                narrowest_referrer_policy(&policies, &trusted_source, &target);
            let requested_policy =
                if request.referrer_policy == net_traits::ReferrerPolicy::EmptyString {
                    base_policy
                } else {
                    request.referrer_policy
                };
            let requested_referrer = crate::http_loader::determine_requests_referrer(
                requested_policy,
                trusted_source,
                target,
            );
            let allowed = referrer_is_no_more_wide(&requested_referrer, &base_referrer);
            request.referrer_policy = if allowed {
                requested_policy
            } else {
                base_policy
            };
            return;
        }
        let base_policy = trusted_policy.get_referrer_policy();
        let requested_policy = if request.referrer_policy == net_traits::ReferrerPolicy::EmptyString
        {
                requested_policy
                    .as_ref()
                    .map_or(base_policy, |policy| policy.get_referrer_policy())
            } else {
                request.referrer_policy
            };
        let base_referrer = crate::http_loader::determine_requests_referrer(
            base_policy,
            trusted_source.clone(),
            target.clone(),
        );
        let requested_referrer = crate::http_loader::determine_requests_referrer(
            requested_policy,
            trusted_source,
            target,
        );
        // A renderer may narrow the effective referrer policy (for example via
        // an element's referrerpolicy attribute) but not widen it beyond the
        // browser-attested document policy.
        let allowed = referrer_is_no_more_wide(&requested_referrer, &base_referrer);
        request.referrer_policy = if allowed {
            requested_policy
        } else {
            base_policy
        };
    }

    pub(crate) fn record_worker_script_response(&mut self, request: &Request, response: &Response) {
        use net_traits::request::{Destination, is_worker_script_destination};
        if !is_worker_script_destination(request.destination)
            || response.is_network_error()
            || request.method != http::Method::GET
            || request.body.is_some()
        {
            return;
        }
        let Some(client) = request.client.as_ref() else {
            return;
        };
        if let Some(context_token) = client.network_worker_context_token {
            self.record_manager_worker_response(request, client, context_token, response);
            return;
        }
        if client.network_document_token.is_none()
            && client.network_creator_worker_token.is_none()
            && let Some(worker_token) = client.network_worker_token
            && self
                .dedicated_worker_process_tokens
                .contains_key(&worker_token)
        {
            self.record_process_dedicated_worker_response(worker_token, request, response);
            return;
        }
        if request.destination != Destination::Worker {
            return;
        }
        let Some(document_token) = client.network_document_token else {
            return;
        };
        let Some(worker_token) = client.network_worker_token else {
            return;
        };
        if self.dedicated_workers.contains_key(&worker_token) {
            // A worker token's response policy is recorded once and can never be
            // widened or replaced by a later worker-script response.
            return;
        }
        let Some(document_context) = self.documents.get(&document_token) else {
            return;
        };
        if request.target_webview_id != Some(document_context.webview)
            || request.pipeline_id != Some(document_context.pipeline)
        {
            return;
        }
        let creator_worker = match client.network_creator_worker_token {
            Some(creator) => match self.dedicated_workers.get(&creator).filter(|worker| {
                !worker.process_bound && belongs_to_document(worker.creator, document_token)
            }) {
                Some(worker) => Some(worker),
                None => return,
            },
            None => None,
        };
        let (base_policy, base_insecure, mut referrer_policies) = match creator_worker {
            Some(worker) => (
                worker.security.policy_container.clone(),
                worker.security.insecure_requests_policy,
                worker.security.referrer_policies.clone(),
            ),
            None => (
                document_context.policy_container.clone(),
                document_context.insecure_requests_policy,
                vec![document_context.policy_container.get_referrer_policy()],
            ),
        };
        let actual = response.actual_response();
        let final_url = actual
            .url()
            .cloned()
            .unwrap_or_else(|| request.current_url().clone());
        if !final_url.is_local_scheme() && final_url.origin() != document_context.client.origin {
            return;
        }
        let headers = &actual.headers;
        let (policy_container, insecure_requests_policy) = if final_url.is_local_scheme() {
            if referrer_policies.is_empty() {
                referrer_policies.push(base_policy.get_referrer_policy());
            }
            (base_policy, base_insecure)
        } else {
            let response_csp =
                net_traits::policy_container::parse_csp_list_from_metadata(Some(headers));
            let csp_list = combine_csp_lists(base_policy.csp_list.as_ref(), response_csp.as_ref());
            let response_permissions =
                net_traits::policy_container::PermissionsPolicy::from_headers(
                    Some(headers),
                    &final_url,
                );
            let referrer_policy = normalize_referrer_policy(net_traits::ReferrerPolicy::from(
                headers.typed_get::<ReferrerPolicyHeader>(),
            ));
            referrer_policies.push(referrer_policy);
            let insecure_requests_policy =
                if csp_list_upgrades_insecure_requests(response_csp.as_ref()) {
                    net_traits::request::InsecureRequestsPolicy::Upgrade
                } else {
                    base_insecure
                };
            (
                net_traits::policy_container::PolicyContainer {
                    csp_list,
                    embedder_policy: base_policy.embedder_policy.clone(),
                    referrer_policy,
                    permissions_policy: base_policy
                        .permissions_policy
                        .intersect(&response_permissions),
                },
                insecure_requests_policy,
            )
        };
        let opaque_origin = final_url.scheme() == "data";
        self.dedicated_workers.insert(
            worker_token,
            DedicatedWorkerContext {
                creator: DedicatedWorkerCreator::Document(document_token),
                client: document_context.client.clone(),
                webview: Some(document_context.webview),
                pipeline: Some(document_context.pipeline),
                process_bound: false,
                opaque_origin,
                security: WorkerSecurityPolicy {
                    policy_container,
                    insecure_requests_policy,
                    has_trustworthy_ancestor_origin: document_context
                        .has_trustworthy_ancestor_origin,
                    is_nested_browsing_context: document_context.is_nested_browsing_context,
                    referrer_policies,
                    referrer_source: Some(final_url),
                },
            },
        );
    }

    fn record_manager_worker_response(
        &mut self,
        request: &Request,
        client: &RequestClient,
        context_token: NetworkWorkerToken,
        response: &Response,
    ) {
        let Some(manager_token) = client.network_worker_token else {
            return;
        };
        let Some(manager_context) = self.workers.get(&manager_token).cloned() else {
            return;
        };
        if self.manager_workers.contains_key(&context_token) {
            // Never replace an already attested worker policy. Updates retain
            // the policy recorded for the live worker context.
            return;
        }
        if !self.expected_manager_workers.contains_key(&context_token) {
            if client.network_document_token.is_none() {
                self.record_managed_dedicated_worker_response(
                    request,
                    client,
                    context_token,
                    manager_token,
                    &manager_context.origin,
                    response,
                );
            }
            return;
        }
        let Some((expected_manager, expected_url, expected_document)) = self
            .expected_manager_workers
            .get(&context_token)
            .map(|expected| {
                (
                    expected.manager,
                    expected.script_url.clone(),
                    expected.document,
                )
            })
        else {
            return;
        };
        if expected_manager != manager_token
            || request.method != http::Method::GET
            || request.body.is_some()
            || !urls_match_ignoring_fragment(&request.url(), &expected_url)
            || client.network_document_token != expected_document
        {
            return;
        }
        let base_document = if let Some(document_token) = client.network_document_token {
            let Some(document_context) = self.documents.get(&document_token) else {
                return;
            };
            if request.target_webview_id != Some(document_context.webview)
                || request.pipeline_id != Some(document_context.pipeline)
                || manager_context.origin != document_context.client.origin
                || manager_context.top_level_site != document_context.client.top_level_site
            {
                return;
            }
            Some(document_context)
        } else {
            None
        };
        let base_policy = base_document.map_or_else(
            net_traits::policy_container::PolicyContainer::default,
            |document| document.policy_container.clone(),
        );
        let base_insecure = base_document.map_or(
            net_traits::request::InsecureRequestsPolicy::DoNotUpgrade,
            |document| document.insecure_requests_policy,
        );
        let (has_trustworthy_ancestor_origin, is_nested_browsing_context, mut referrer_policies) =
            match base_document {
                Some(document) => (
                    document.has_trustworthy_ancestor_origin,
                    document.is_nested_browsing_context,
                    vec![document.policy_container.get_referrer_policy()],
                ),
                None => (
                    manager_context.origin.is_potentially_trustworthy(),
                    false,
                    Vec::new(),
                ),
            };
        let actual = response.actual_response();
        let final_url = actual
            .url()
            .cloned()
            .unwrap_or_else(|| request.current_url().clone());
        if !final_url.is_local_scheme() && final_url.origin() != manager_context.origin {
            return;
        }
        let headers = &actual.headers;
        let (policy_container, insecure_requests_policy) = if final_url.is_local_scheme() {
            if referrer_policies.is_empty() {
                referrer_policies.push(base_policy.get_referrer_policy());
            }
            (base_policy, base_insecure)
        } else {
            let response_csp =
                net_traits::policy_container::parse_csp_list_from_metadata(Some(headers));
            let csp_list = combine_csp_lists(base_policy.csp_list.as_ref(), response_csp.as_ref());
            let response_permissions =
                net_traits::policy_container::PermissionsPolicy::from_headers(
                    Some(headers),
                    &final_url,
                );
            let referrer_policy = normalize_referrer_policy(net_traits::ReferrerPolicy::from(
                headers.typed_get::<ReferrerPolicyHeader>(),
            ));
            referrer_policies.push(referrer_policy);
            let insecure_requests_policy =
                if csp_list_upgrades_insecure_requests(response_csp.as_ref()) {
                    net_traits::request::InsecureRequestsPolicy::Upgrade
                } else {
                    base_insecure
                };
            (
                net_traits::policy_container::PolicyContainer {
                    csp_list,
                    embedder_policy: base_policy.embedder_policy.clone(),
                    referrer_policy,
                    permissions_policy: base_policy
                        .permissions_policy
                        .intersect(&response_permissions),
                },
                insecure_requests_policy,
            )
        };
        self.expected_manager_workers.remove(&context_token);
        self.manager_workers.insert(
            context_token,
            ManagerWorkerContext {
                manager: manager_token,
                security: WorkerSecurityPolicy {
                    policy_container,
                    insecure_requests_policy,
                    has_trustworthy_ancestor_origin,
                    is_nested_browsing_context,
                    referrer_policies,
                    referrer_source: Some(final_url),
                },
            },
        );
    }

    /// Records the response policy of a dedicated worker created inside a
    /// managed shared/service/dedicated worker. The child has no document
    /// token, so its manager token owns it and its creator's recorded managed
    /// context is the browser-attested policy ceiling. The child response is
    /// parsed once and combined with that ceiling; a permissive response can
    /// never widen the parent policy.
    fn record_managed_dedicated_worker_response(
        &mut self,
        request: &Request,
        client: &RequestClient,
        context_token: NetworkWorkerToken,
        manager_token: NetworkWorkerToken,
        manager_origin: &servo_url::ImmutableOrigin,
        response: &Response,
    ) {
        use net_traits::request::Destination;
        if request.destination != Destination::Worker || client.network_document_token.is_some() {
            return;
        }
        let Some(parent_context_token) = client.network_creator_worker_token else {
            return;
        };
        if parent_context_token == context_token {
            return;
        }
        let Some(parent_security) = self
            .manager_workers
            .get(&parent_context_token)
            .filter(|parent| parent.manager == manager_token)
            .map(|parent| parent.security.clone())
        else {
            return;
        };
        let actual = response.actual_response();
        let final_url = actual
            .url()
            .cloned()
            .unwrap_or_else(|| request.current_url().clone());
        if !final_url.is_local_scheme() && final_url.origin() != *manager_origin {
            return;
        }
        let headers = &actual.headers;
        let base_policy = parent_security.policy_container.clone();
        let base_insecure = parent_security.insecure_requests_policy;
        let mut referrer_policies = parent_security.referrer_policies.clone();
        let (policy_container, insecure_requests_policy) = if final_url.is_local_scheme() {
            if referrer_policies.is_empty() {
                referrer_policies.push(base_policy.get_referrer_policy());
            }
            (base_policy, base_insecure)
        } else {
            let response_csp =
                net_traits::policy_container::parse_csp_list_from_metadata(Some(headers));
            let csp_list = combine_csp_lists(base_policy.csp_list.as_ref(), response_csp.as_ref());
            let response_permissions =
                net_traits::policy_container::PermissionsPolicy::from_headers(
                    Some(headers),
                    &final_url,
                );
            let referrer_policy = normalize_referrer_policy(net_traits::ReferrerPolicy::from(
                headers.typed_get::<ReferrerPolicyHeader>(),
            ));
            referrer_policies.push(referrer_policy);
            let insecure_requests_policy =
                if csp_list_upgrades_insecure_requests(response_csp.as_ref()) {
                    net_traits::request::InsecureRequestsPolicy::Upgrade
                } else {
                    base_insecure
                };
            (
                net_traits::policy_container::PolicyContainer {
                    csp_list,
                    embedder_policy: base_policy.embedder_policy.clone(),
                    referrer_policy,
                    permissions_policy: base_policy
                        .permissions_policy
                        .intersect(&response_permissions),
                },
                insecure_requests_policy,
            )
        };
        self.manager_workers.insert(
            context_token,
            ManagerWorkerContext {
                manager: manager_token,
                security: WorkerSecurityPolicy {
                    policy_container,
                    insecure_requests_policy,
                    has_trustworthy_ancestor_origin: parent_security
                        .has_trustworthy_ancestor_origin,
                    is_nested_browsing_context: parent_security.is_nested_browsing_context,
                    referrer_policies,
                    referrer_source: Some(final_url),
                },
            },
        );
    }

    fn base_security_for_creator(
        &self,
        creator: DedicatedWorkerCreator,
    ) -> Option<WorkerSecurityPolicy> {
        match creator {
            DedicatedWorkerCreator::Document(document_token) => {
                let document = self.documents.get(&document_token)?;
                Some(WorkerSecurityPolicy {
                    policy_container: document.policy_container.clone(),
                    insecure_requests_policy: document.insecure_requests_policy,
                    has_trustworthy_ancestor_origin: document.has_trustworthy_ancestor_origin,
                    is_nested_browsing_context: document.is_nested_browsing_context,
                    referrer_policies: vec![document.policy_container.get_referrer_policy()],
                    referrer_source: document.referrer_source.clone(),
                })
            },
            DedicatedWorkerCreator::Manager { manager, context } => self
                .manager_workers
                .get(&context)
                .filter(|parent| parent.manager == manager)
                .map(|parent| parent.security.clone()),
            DedicatedWorkerCreator::Worker(worker_token) => self
                .dedicated_workers
                .get(&worker_token)
                .filter(|worker| worker.process_bound)
                .map(|worker| worker.security.clone()),
        }
    }

    fn record_process_dedicated_worker_response(
        &mut self,
        worker_token: NetworkWorkerToken,
        request: &Request,
        response: &Response,
    ) {
        if request.destination != Destination::Worker
            || self.dedicated_workers.contains_key(&worker_token)
        {
            return;
        }
        let Some(expected) = self.expected_dedicated_workers.get(&worker_token).cloned() else {
            return;
        };
        let Some(mut security) = self.base_security_for_creator(expected.creator) else {
            return;
        };
        let actual = response.actual_response();
        let final_url = actual
            .url()
            .cloned()
            .unwrap_or_else(|| request.current_url().clone());
        if !final_url.is_local_scheme() && final_url.origin() != expected.client.origin {
            return;
        }
        let headers = &actual.headers;
        if !final_url.is_local_scheme() {
            let response_csp =
                net_traits::policy_container::parse_csp_list_from_metadata(Some(headers));
            security.policy_container.csp_list = combine_csp_lists(
                security.policy_container.csp_list.as_ref(),
                response_csp.as_ref(),
            );
            let response_permissions =
                net_traits::policy_container::PermissionsPolicy::from_headers(
                    Some(headers),
                    &final_url,
                );
            security.policy_container.permissions_policy = security
                .policy_container
                .permissions_policy
                .intersect(&response_permissions);
            let referrer_policy = normalize_referrer_policy(net_traits::ReferrerPolicy::from(
                headers.typed_get::<ReferrerPolicyHeader>(),
            ));
            security.policy_container.referrer_policy = referrer_policy;
            security.referrer_policies.push(referrer_policy);
            if csp_list_upgrades_insecure_requests(response_csp.as_ref()) {
                security.insecure_requests_policy =
                    net_traits::request::InsecureRequestsPolicy::Upgrade;
            }
        }
        let opaque_origin = final_url.scheme() == "data";
        security.referrer_source = Some(final_url);
        self.expected_dedicated_workers.remove(&worker_token);
        self.dedicated_workers.insert(
            worker_token,
            DedicatedWorkerContext {
                creator: expected.creator,
                client: expected.client,
                webview: expected.webview,
                pipeline: expected.pipeline,
                process_bound: true,
                opaque_origin,
                security,
            },
        );
    }

    pub(crate) fn register_dedicated_worker_process(
        &mut self,
        worker_token: NetworkWorkerToken,
        creator: DedicatedWorkerCreator,
        script_url: &servo_url::ServoUrl,
    ) -> bool {
        if self
            .dedicated_worker_process_tokens
            .contains_key(&worker_token)
            || self.workers.contains_key(&worker_token)
            || self.dedicated_workers.contains_key(&worker_token)
            || self.expected_manager_workers.contains_key(&worker_token)
            || self.manager_workers.contains_key(&worker_token)
        {
            return false;
        }
        let (client, webview, pipeline) = match creator {
            DedicatedWorkerCreator::Document(document_token) => {
                let Some(document) = self.documents.get(&document_token) else {
                    return false;
                };
                (
                    document.client.clone(),
                    Some(document.webview),
                    Some(document.pipeline),
                )
            },
            DedicatedWorkerCreator::Manager { manager, context } => {
                let Some(owner) = self.workers.get(&manager) else {
                    return false;
                };
                if !self
                    .manager_workers
                    .get(&context)
                    .is_some_and(|parent| parent.manager == manager)
                {
                    return false;
                }
                (owner.clone(), None, None)
            },
            DedicatedWorkerCreator::Worker(worker_token) => {
                let Some(parent) = self
                    .dedicated_workers
                    .get(&worker_token)
                    .filter(|worker| worker.process_bound)
                else {
                    return false;
                };
                (parent.client.clone(), parent.webview, parent.pipeline)
            },
        };
        if !script_url.is_local_scheme() && script_url.origin() != client.origin {
            return false;
        }
        let mut script_url = script_url.clone();
        script_url.set_fragment(None);
        self.dedicated_worker_process_tokens
            .insert(worker_token, creator);
        self.expected_dedicated_workers.insert(
            worker_token,
            ExpectedDedicatedWorker {
                creator,
                script_url,
                client,
                webview,
                pipeline,
            },
        );
        true
    }

    #[cfg(feature = "test-util")]
    pub fn register_test_document_worker_pair(
        &mut self,
        document_url: &servo_url::ServoUrl,
        worker_url: &servo_url::ServoUrl,
    ) -> Option<(NetworkDocumentToken, NetworkWorkerToken)> {
        use net_traits::policy_container::PolicyContainer;
        use net_traits::request::InsecureRequestsPolicy;
        use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};

        let origin = document_url.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let worker_token = NetworkWorkerToken::issue();
        self.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin,
                    top_level_site: site,
                    cross_site: false,
                },
                policy_container: PolicyContainer::default(),
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document_url.clone()),
            }),
        );
        if self.register_dedicated_worker_process(
            worker_token,
            DedicatedWorkerCreator::Document(document_token),
            worker_url,
        ) {
            Some((document_token, worker_token))
        } else {
            self.set_document(document_token, None);
            None
        }
    }

    pub(crate) fn is_dedicated_worker_process_token(&self, token: NetworkWorkerToken) -> bool {
        self.dedicated_worker_process_tokens.contains_key(&token)
    }

    pub(crate) fn revoke_dedicated_worker_process(
        &mut self,
        token: NetworkWorkerToken,
    ) -> Vec<NetworkWorkerToken> {
        self.revoke_dedicated_process_children(token)
    }

    fn revoke_dedicated_process_children(
        &mut self,
        token: NetworkWorkerToken,
    ) -> Vec<NetworkWorkerToken> {
        self.revoke_dedicated_process_tokens([token])
    }

    fn revoke_dedicated_process_tokens(
        &mut self,
        roots: impl IntoIterator<Item = NetworkWorkerToken>,
    ) -> Vec<NetworkWorkerToken> {
        // Walk the creator graph breadth-first to a fixed point. A single scan
        // against the original token would only revoke direct children and
        // leave grandchildren holding live process-bound network tokens.
        let mut frontier: Vec<NetworkWorkerToken> = roots.into_iter().collect();
        let mut visited = FxHashSet::default();
        let mut revoked = Vec::new();
        while let Some(current) = frontier.pop() {
            if !visited.insert(current) {
                continue;
            }
            let mut was_registered = self
                .dedicated_worker_process_tokens
                .remove(&current)
                .is_some();
            was_registered |= self.expected_dedicated_workers.remove(&current).is_some();
            was_registered |= self.dedicated_workers.remove(&current).is_some();
            if was_registered {
                revoked.push(current);
            }
            let mut children = Vec::new();
            for (worker_token, expected) in &self.expected_dedicated_workers {
                if !visited.contains(worker_token) &&
                    creator_uses_worker(expected.creator, current)
                {
                    children.push(*worker_token);
                }
            }
            for (worker_token, worker) in &self.dedicated_workers {
                if !visited.contains(worker_token) &&
                    creator_uses_worker(worker.creator, current)
                {
                    children.push(*worker_token);
                }
            }
            for (worker_token, creator) in &self.dedicated_worker_process_tokens {
                if !visited.contains(worker_token) && creator_uses_worker(*creator, current) {
                    children.push(*worker_token);
                }
            }
            for child in children {
                if !visited.contains(&child) {
                    frontier.push(child);
                }
            }
        }
        revoked
    }

    pub(crate) fn authorize_worker_process_message(
        &self,
        channel_token: NetworkWorkerToken,
        message: &mut net_traits::CoreResourceMsg,
    ) -> bool {
        use net_traits::filemanager_thread::{BlobClient, FileManagerThreadMsg};
        use net_traits::{CoreResourceMsg, FetchChannels};

        if !self
            .dedicated_worker_process_tokens
            .contains_key(&channel_token)
        {
            return false;
        }
        match message {
            CoreResourceMsg::Fetch(request, channels) => {
                let Some(client) = request.client.as_ref() else {
                    return false;
                };
                if client.network_worker_token != Some(channel_token)
                    || client.network_document_token.is_some()
                    || client.network_worker_context_token.is_some()
                    || client.network_creator_worker_token.is_some()
                {
                    return false;
                }
                if let Some(expected) = self.expected_dedicated_workers.get(&channel_token) {
                    if !matches!(channels, FetchChannels::ResponseMsg(_, None)) {
                        return false;
                    }
                    let requested_url = request.url.url();
                    return request.destination == Destination::Worker &&
                        request.method == http::Method::GET &&
                        request.body.is_none() &&
                        urls_match_ignoring_fragment(&requested_url, &expected.script_url) &&
                        !expected
                            .webview
                            .is_some_and(|webview| request.target_webview_id != Some(webview)) &&
                        !expected
                            .pipeline
                            .is_some_and(|pipeline| request.pipeline_id != Some(pipeline));
                }
                let Some(worker) = self
                    .dedicated_workers
                    .get(&channel_token)
                    .filter(|worker| worker.process_bound)
                else {
                    return false;
                };
                match channels {
                    FetchChannels::ResponseMsg(_, None) => {
                        // Module worker dependencies keep Destination::Worker but use
                        // CORS mode; they remain bounded by the recorded process-bound
                        // worker policy and CSP. Post-record SameOrigin worker-script
                        // fetches stay rejected.
                        !(request.destination == Destination::Worker &&
                            request.mode != net_traits::request::RequestMode::CorsMode)
                    },
                    FetchChannels::WebSocket { .. } => {
                        // WebSocket handshakes are allowed only for a live
                        // process-bound worker after its response policy is
                        // recorded, bound to the same page with a consistent
                        // ws/wss URL.
                        let net_traits::request::RequestMode::WebSocket {
                            original_url,
                            ..
                        } = &request.mode
                        else {
                            return false;
                        };
                        let requested_url = request.url.url();
                        requested_url == *original_url &&
                            requested_url.fragment().is_none() &&
                            matches!(requested_url.scheme(), "ws" | "wss") &&
                            request.destination == Destination::None &&
                            worker.webview.is_none_or(|webview| {
                                request.target_webview_id == Some(webview)
                            }) &&
                            worker.pipeline.is_none_or(|pipeline| {
                                request.pipeline_id == Some(pipeline)
                            })
                    },
                    FetchChannels::Prefetch | FetchChannels::ResponseMsg(_, Some(_)) => false,
                }
            },
            CoreResourceMsg::ClientFileManager(client, msg) => {
                let Some(worker) = self
                    .dedicated_workers
                    .get(&channel_token)
                    .filter(|worker| worker.process_bound)
                else {
                    return false;
                };
                if *client != BlobClient::Worker(channel_token) {
                    return false;
                }
                if !process_worker_origin_allowed(worker, msg.origin()) {
                    return false;
                }
                matches!(
                    msg,
                    FileManagerThreadMsg::ReadFile(..) |
                        FileManagerThreadMsg::PromoteMemory(..) |
                        FileManagerThreadMsg::AddSlicedURLEntry(..) |
                        FileManagerThreadMsg::DecRef(..) |
                        FileManagerThreadMsg::ActivateBlobURL(..) |
                        FileManagerThreadMsg::RevokeBlobURL(..) |
                        FileManagerThreadMsg::GetTokenForFile(..)
                )
            },
            CoreResourceMsg::Cancel(_) | CoreResourceMsg::SetResponseBackpressure(..) => true,
            _ => false,
        }
    }

    pub(crate) fn network_client(&self, request: &Request) -> Option<&NetworkClientContext> {
        let client = request.client.as_ref()?;
        let owner = self.owner(request)?;
        (owner.origin.is_tuple()
            && request.origin == client.origin
            && Self::matches_client(client, owner))
        .then_some(owner)
    }

    pub(crate) fn has_live_client(&self, request: &Request) -> bool {
        if request.origin.is_opaque() {
            self.owner(request).is_some()
                && request
                    .client
                    .as_ref()
                    .is_some_and(|client| client.origin == request.origin)
        } else {
            self.network_client(request).is_some()
        }
    }

    pub(crate) fn authorize_network_request(&self, request: &mut Request) -> bool {
        if !request.origin.is_opaque() {
            let Some(owner) = self.owner(request) else {
                return false;
            };
            let Some(client) = request.client.as_ref() else {
                return false;
            };
            if !(owner.origin.is_tuple()
                && request.origin == client.origin
                && Self::matches_client(client, owner))
            {
                return false;
            }
            if let Some(state) = self.trusted_security_state(request) {
                Self::apply_trusted_security_state(request, &state);
            } else if request.client.as_ref().is_some_and(|client| {
                client.network_document_token.is_some()
                    || client.network_worker_token.is_some()
                    || client.network_worker_context_token.is_some()
                    || client.network_creator_worker_token.is_some()
            }) && !request.has_valid_keepalive_authorization()
            {
                return false;
            }
            return true;
        }
        // Sandboxed documents and data URL workers can use CORS from an opaque origin.
        // The token identifies the owner, never a tuple origin for this request.
        let Some(owner) = self.owner(request) else {
            return false;
        };
        let Some(client) = request
            .client
            .as_mut()
            .filter(|client| client.origin == request.origin)
        else {
            return false;
        };
        let origin = if owner.origin.is_tuple() {
            servo_url::ImmutableOrigin::new_opaque()
        } else {
            owner.origin.clone()
        };
        request.origin = Origin::Origin(origin);
        client.origin = request.origin.clone();
        client.network_partition_key = None;
        client.preloaded_resources.clear();
        request.preload_id = None;
        request.credentials_mode = net_traits::request::CredentialsMode::Omit;
        request.use_url_credentials = false;
        request.cache_mode = net_traits::request::CacheMode::NoStore;
        request.referrer = net_traits::request::Referrer::NoReferrer;
        request.service_workers_mode = net_traits::request::ServiceWorkersMode::None;
        request.headers.remove(header::AUTHORIZATION);
        request.headers.remove(header::REFERER);
        request.headers.remove(header::ORIGIN);
        if matches!(
            request.mode,
            net_traits::request::RequestMode::WebSocket { .. }
        ) {
            request
                .headers
                .insert(header::ORIGIN, http::HeaderValue::from_static("null"));
        }
        if let Some(state) = self.trusted_security_state(request) {
            Self::apply_trusted_security_state(request, &state);
        } else if request.client.as_ref().is_some_and(|client| {
            client.network_document_token.is_some()
                || client.network_worker_token.is_some()
                || client.network_worker_context_token.is_some()
                || client.network_creator_worker_token.is_some()
        }) && !request.has_valid_keepalive_authorization()
        {
            return false;
        }
        true
    }

    pub(crate) fn expect_worker_context(
        &mut self,
        manager: NetworkWorkerToken,
        context: NetworkWorkerToken,
        script_url: servo_url::ServoUrl,
        document: Option<NetworkDocumentToken>,
    ) -> bool {
        let Some(manager_context) = self.workers.get(&manager) else {
            return false;
        };
        if self.manager_workers.contains_key(&context) {
            return false;
        }
        if !script_url.is_local_scheme() && script_url.origin() != manager_context.origin {
            return false;
        }
        let mut script_url = script_url;
        script_url.set_fragment(None);
        // Repeated SharedWorker connections reuse an existing worker without
        // consuming the fresh context token, so bound outstanding expectations
        // per manager token in the network process.
        const MAX_PENDING_CONTEXTS_PER_MANAGER: usize = 64;
        let pending = self
            .expected_manager_workers
            .values()
            .filter(|expected| expected.manager == manager)
            .count();
        if pending >= MAX_PENDING_CONTEXTS_PER_MANAGER
            && let Some(stale) =
                self.expected_manager_workers
                    .iter()
                    .find_map(|(candidate, expected)| {
                    (expected.manager == manager && *candidate != context).then_some(*candidate)
                    })
        {
            self.expected_manager_workers.remove(&stale);
        }
        self.expected_manager_workers.insert(
            context,
            ExpectedManagerWorkerContext {
                manager,
                script_url,
                document,
            },
        );
        true
    }

    pub(crate) fn set_worker(
        &mut self,
        token: NetworkWorkerToken,
        context: Option<NetworkClientContext>,
    ) -> Vec<NetworkWorkerToken> {
        let mut revoked = Vec::new();
        if context.is_none() || self.workers.get(&token) != context.as_ref() {
            self.worker_navigations
                .retain(|_, (worker, _, _)| *worker != token);
            let removed_worker_contexts: Vec<_> = self
                .manager_workers
                .iter()
                .filter(|(_, worker)| worker.manager == token)
                .map(|(context, _)| *context)
                .collect();
            self.manager_workers
                .retain(|_, worker| worker.manager != token);
            let removed_expected_contexts: Vec<_> = self
                .expected_manager_workers
                .iter()
                .filter(|(_, expected)| expected.manager == token)
                .map(|(context, _)| *context)
                .collect();
            self.expected_manager_workers
                .retain(|_, expected| expected.manager != token);
            let mut roots = vec![token];
            roots.extend(removed_worker_contexts.iter().copied());
            roots.extend(removed_expected_contexts.iter().copied());
            revoked = self.revoke_dedicated_process_tokens(roots);
            revoked.extend(removed_worker_contexts);
            revoked.extend(removed_expected_contexts);
            let mut seen = FxHashSet::default();
            revoked.retain(|revoked_token| seen.insert(*revoked_token));
        }
        if let Some(context) = context {
            self.workers.insert(token, context);
        } else {
            self.workers.remove(&token);
        }
        revoked
    }

    pub(crate) fn register(&mut self, request: &Request) -> Option<oneshot::Sender<Response>> {
        let id = request.preload_id.as_ref()?;
        let client = request.client.as_ref()?;
        if request.method != http::Method::GET
            || request.body.is_some()
            || request.url_list.len() != 1
            || !matches!(request.url().scheme(), "http" | "https")
            || request.origin != client.origin
        {
            return None;
        }
        let (document, _) = self.document_for(request, client)?;
        let std::collections::hash_map::Entry::Vacant(slot) = self.entries.entry(id.clone()) else {
            return None;
        };
        let (sender, response) = oneshot::channel();
        slot.insert(PendingPreload {
            document,
            key: Self::key(request),
            integrity: request.integrity_metadata.clone(),
            response,
        });
        Some(sender)
    }

    /// <https://html.spec.whatwg.org/multipage/#consume-a-preloaded-resource>
    pub(crate) fn take(
        &mut self,
        request: &Request,
        client: &RequestClient,
    ) -> Option<oneshot::Receiver<Response>> {
        let (document, _) = self.document_for(request, client)?;
        let key = Self::key(request);
        let id = client.preloaded_resources.get(&key)?;
        if request.preload_id.as_ref() == Some(id) {
            return None;
        }
        let std::collections::hash_map::Entry::Occupied(slot) = self.entries.entry(id.clone())
        else {
            return None;
        };
        let entry = slot.get();
        if entry.document != document || entry.key != key {
            return None;
        }
        let integrity = csp::parse_subresource_integrity_metadata(&request.integrity_metadata);
        if integrity != csp::SubresourceIntegrityMetadata::NoMetadata
            && integrity != csp::parse_subresource_integrity_metadata(&entry.integrity)
        {
            return None;
        }
        // Claim the entry once, even when the producer has not finished yet.
        Some(slot.remove().response)
    }

    pub(crate) fn clear_all(
        &mut self,
    ) -> (Vec<NetworkDocumentToken>, Vec<NetworkWorkerToken>) {
        let mut documents = FxHashSet::default();
        documents.extend(self.documents.keys().copied());
        documents.extend(self.controllers.keys().copied());
        documents.extend(self.file_documents.keys().copied());
        let mut workers = FxHashSet::default();
        workers.extend(self.workers.keys().copied());
        workers.extend(self.manager_workers.keys().copied());
        workers.extend(self.manager_workers.values().map(|context| context.manager));
        workers.extend(self.expected_manager_workers.keys().copied());
        workers.extend(
            self.expected_manager_workers
                .values()
                .map(|expected| expected.manager),
        );
        workers.extend(self.dedicated_worker_process_tokens.keys().copied());
        workers.extend(self.expected_dedicated_workers.keys().copied());
        workers.extend(self.dedicated_workers.keys().copied());
        for creator in self
            .dedicated_workers
            .values()
            .map(|worker| worker.creator)
            .chain(
                self.expected_dedicated_workers
                    .values()
                    .map(|worker| worker.creator),
            )
            .chain(self.dedicated_worker_process_tokens.values().copied())
        {
            match creator {
                DedicatedWorkerCreator::Worker(token) => {
                    workers.insert(token);
                },
                DedicatedWorkerCreator::Manager { manager, context } => {
                    workers.insert(manager);
                    workers.insert(context);
                },
                DedicatedWorkerCreator::Document(token) => {
                    documents.insert(token);
                },
            }
        }
        self.documents.clear();
        self.workers.clear();
        self.dedicated_workers.clear();
        self.dedicated_worker_process_tokens.clear();
        self.expected_dedicated_workers.clear();
        self.manager_workers.clear();
        self.expected_manager_workers.clear();
        self.worker_navigations.clear();
        self.file_navigations.clear();
        self.file_documents.clear();
        self.controllers.clear();
        self.entries.clear();
        (
            documents.into_iter().collect(),
            workers.into_iter().collect(),
        )
    }

    pub(crate) fn revoke(&mut self, token: NetworkDocumentToken) -> Vec<NetworkWorkerToken> {
        self.file_documents.remove(&token);
        self.controllers.remove(&token);
        let mut direct = FxHashSet::default();
        for (worker_token, worker) in &self.dedicated_workers {
            if matches!(
                worker.creator,
                DedicatedWorkerCreator::Document(document) if document == token
            ) {
                direct.insert(*worker_token);
            }
        }
        for (worker_token, expected) in &self.expected_dedicated_workers {
            if matches!(
                expected.creator,
                DedicatedWorkerCreator::Document(document) if document == token
            ) {
                direct.insert(*worker_token);
            }
        }
        for (worker_token, creator) in &self.dedicated_worker_process_tokens {
            if matches!(
                *creator,
                DedicatedWorkerCreator::Document(document) if document == token
            ) {
                direct.insert(*worker_token);
            }
        }
        let mut revoked = Vec::new();
        let mut seen = FxHashSet::default();
        for worker_token in direct {
            for revoked_token in self.revoke_dedicated_process_children(worker_token) {
                if seen.insert(revoked_token) {
                    revoked.push(revoked_token);
                }
            }
        }
        self.documents.remove(&token);
        self.entries.retain(|_, entry| entry.document != token);
        revoked
    }
}

#[cfg(test)]
mod preload_tests {
    use net_traits::request::{InsecureRequestsPolicy, Referrer, RequestBuilder};
    use servo_base::id::{
        BrowsingContextId, PipelineNamespaceId, TEST_BROWSING_CONTEXT_ID, TEST_PIPELINE_ID,
        TEST_WEBVIEW_ID, WebViewId,
    };
    use servo_url::ServoUrl;

    use super::*;

    #[test]
    fn internal_document_resources_require_the_live_document_in_this_profile() {
        let page = ServoUrl::parse("servo:preferences").unwrap();
        let origin = page.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let token = NetworkDocumentToken::issue();
        let client = RequestClient {
            network_worker_token: None,
            network_document_token: Some(token),
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
        };
        let target = ServoUrl::parse("servo:default-user-agent").unwrap();
        let request = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::new(target, None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .client(client)
        .build();
        let mut store = DocumentPreloads::default();
        assert!(store.internal_document_url(&request).is_none());
        store.set_document(
            token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: Some(page.clone()),
                allows_browser_internals: true,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin,
                    top_level_site: site,
                    cross_site: false,
                },
                policy_container: Default::default(),
                insecure_requests_policy: net_traits::request::InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: false,
                is_nested_browsing_context: false,
                referrer_source: None,
            }),
        );
        assert_eq!(store.internal_document_url(&request), Some(&page));
        let mut wrong = request.clone();
        wrong.pipeline_id = None;
        assert!(store.internal_document_url(&wrong).is_none());
        let mut wrong = request.clone();
        wrong.target_webview_id = None;
        assert!(store.internal_document_url(&wrong).is_none());
        let mut worker = request.clone();
        worker.client.as_mut().unwrap().network_worker_token = Some(NetworkWorkerToken::issue());
        assert!(store.internal_document_url(&worker).is_none());
        assert!(
            DocumentPreloads::default()
                .internal_document_url(&request)
                .is_none()
        );
        store.revoke(token);
        assert!(store.internal_document_url(&request).is_none());
    }

    #[test]
    fn ambient_cookies_require_a_live_client_in_the_receiving_profile() {
        use net_traits::blob_url_store::UrlWithBlobClaim;
        use net_traits::pub_domains::Site;

        use crate::cookie::{CookieAccess, CookieOperation};
        let url = ServoUrl::parse("https://worker.test/data").unwrap();
        let origin = url.origin();
        let site = Site::from_origin(&origin);
        let owner = NetworkWorkerToken::issue();
        let context = NetworkClientContext {
            origin: origin.clone(),
            top_level_site: site.clone(),
            cross_site: false,
        };
        let client = RequestClient {
            network_worker_token: Some(owner),
            network_document_token: None,
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: true,
            network_partition_key: Some(site),
        };
        let mut request =
            RequestBuilder::new(None, UrlWithBlobClaim::new(url, None), Referrer::NoReferrer)
                .origin(origin)
                .client(client)
                .build();
        request.require_network_client = true;
        let regular = SharedPreloadedResources::default();
        let private = SharedPreloadedResources::default();
        let strict = cookie::Cookie::parse("a=v; Secure; SameSite=Strict").unwrap();
        let shared = cookie::Cookie::parse("b=v; Secure; SameSite=None").unwrap();
        let check =
            |request: &Request, registry: &SharedPreloadedResources, expected: (bool, bool)| {
                for operation in [CookieOperation::Send, CookieOperation::Store] {
                    let access = CookieAccess::http(request, operation, registry);
                    assert_eq!((access.permits(&strict), access.permits(&shared)), expected);
                }
            };
        regular
            .lock()
            .unwrap()
            .set_worker(owner, Some(context.clone()));
        check(&request, &regular, (true, true));
        check(&request, &private, (false, false));
        let mut unbound = request.clone();
        unbound.client = None;
        check(&unbound, &regular, (false, false));
        let mut missing = request.clone();
        missing.client.as_mut().unwrap().network_worker_token = None;
        check(&missing, &regular, (false, false));
        let mut wrong_origin = request.clone();
        wrong_origin.origin =
            Origin::Origin(ServoUrl::parse("https://other.test/").unwrap().origin());
        check(&wrong_origin, &regular, (false, false));
        let mut wrong_site = request.clone();
        wrong_site.client.as_mut().unwrap().network_partition_key = None;
        check(&wrong_site, &regular, (false, false));
        regular.lock().unwrap().set_worker(
            owner,
            Some(NetworkClientContext {
                cross_site: true,
                ..context
            }),
        );
        check(&request, &regular, (false, true));
        regular.lock().unwrap().set_worker(owner, None);
        check(&request, &regular, (false, false));
    }

    #[test]
    fn navigation_cookie_partition_follows_target_and_parent_ancestry() {
        use net_traits::CookiePartitionKey;
        use net_traits::blob_url_store::UrlWithBlobClaim;
        use net_traits::pub_domains::Site;
        use net_traits::request::{Destination, RequestMode};

        use crate::cookie::{CookieAccess, CookieOperation};

        let frame = ServoUrl::parse("https://frame.test/path").unwrap();
        let site = Site::from_origin(&frame.origin());
        let other = Site::from_origin(&ServoUrl::parse("https://parent.test/").unwrap().origin());
        let mut request = RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(frame, None),
            Referrer::NoReferrer,
        )
        .mode(RequestMode::Navigate)
        .destination(Destination::IFrame)
        .build();
        request.navigation_cookie_site = Some(site.clone());
        let documents = SharedPreloadedResources::default();
        let check = |request: &Request, expected: Option<CookiePartitionKey>| {
            for operation in [CookieOperation::Send, CookieOperation::Store] {
                assert_eq!(
                    CookieAccess::http(request, operation, &documents).partition,
                    expected
                );
            }
        };
        check(&request, None);
        for (parent, crossed, expected) in [
            (&site, false, false),
            (&site, true, true),
            (&other, false, true),
        ] {
            request.navigation_cookie_partition = CookiePartitionKey::new(parent, crossed);
            check(&request, CookiePartitionKey::new(parent, expected));
        }
        request.destination = Destination::Document;
        check(&request, CookiePartitionKey::new(&site, false));
    }

    #[test]
    fn preload_belongs_to_one_document_request_and_consumer() {
        let url = ServoUrl::parse("https://assets.example/resource").unwrap();
        let owner = NetworkDocumentToken::issue();
        let origin = url.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let client = RequestClient {
            network_worker_token: None,
            network_document_token: Some(owner),
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(url.origin()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: true,
            network_partition_key: Some(site.clone()),
        };
        let id = PreloadId::default();
        let producer = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::new(url, None),
            Referrer::NoReferrer,
        )
        .origin(origin.clone())
        .client(client.clone())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .preload_id(id.clone())
        .build();
        let mut consumer = producer.clone();
        consumer.preload_id = None;
        let mut client = client;
        client
            .preloaded_resources
            .insert(DocumentPreloads::key(&producer), id.clone());
        let mut store = DocumentPreloads::default();
        assert!(store.register(&producer).is_none());
        store.set_document(
            owner,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin,
                    top_level_site: site,
                    cross_site: false,
                },
                policy_container: Default::default(),
                insecure_requests_policy: net_traits::request::InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: false,
                is_nested_browsing_context: false,
                referrer_source: None,
            }),
        );
        let mut foreign_view = producer.clone();
        foreign_view.target_webview_id = Some(WebViewId::mock_for_testing(BrowsingContextId {
            namespace_id: PipelineNamespaceId(17),
            ..TEST_BROWSING_CONTEXT_ID
        }));
        let mut foreign_pipeline = producer.clone();
        foreign_pipeline.pipeline_id = Some(PipelineId {
            namespace_id: PipelineNamespaceId(17),
            ..TEST_PIPELINE_ID
        });
        assert!(store.register(&foreign_view).is_none());
        assert!(store.register(&foreign_pipeline).is_none());
        let mut post = producer.clone();
        post.method = http::Method::POST;
        assert!(store.register(&post).is_none());
        let mut wrong_partition = client.clone();
        wrong_partition.network_partition_key = None;
        let sender = store.register(&producer).unwrap();
        foreign_view.preload_id = None;
        foreign_pipeline.preload_id = None;
        assert!(store.take(&foreign_view, &client).is_none());
        assert!(store.take(&foreign_pipeline, &client).is_none());
        assert!(store.take(&consumer, &wrong_partition).is_none());
        assert!(store.register(&producer).is_none());
        assert!(store.take(&producer, &client).is_none());
        let mut stranger = client.clone();
        stranger.network_document_token = Some(NetworkDocumentToken::issue());
        assert!(store.take(&consumer, &stranger).is_none());
        stranger.network_document_token = Some(owner);
        stranger.origin =
            Origin::Origin(ServoUrl::parse("https://other.example/").unwrap().origin());
        assert!(store.take(&consumer, &stranger).is_none());
        let mut different = consumer.clone();
        different.credentials_mode = net_traits::request::CredentialsMode::Include;
        let mut map = client.clone();
        map.preloaded_resources
            .insert(DocumentPreloads::key(&different), id);
        assert!(store.take(&different, &map).is_none());
        let mut first = store.take(&consumer, &client).unwrap();
        assert!(store.take(&consumer, &client).is_none());
        let reused = store.register(&producer).unwrap();
        assert!(
            sender
                .send(Response::network_error(NetworkError::LoadCancelled))
                .is_ok()
        );
        assert!(first.try_recv().unwrap().is_network_error());
        store.revoke(owner);
        assert!(reused.is_closed());
        assert!(store.take(&consumer, &client).is_none());
    }

    #[test]
    fn content_request_uses_browser_attested_document_security_state() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{Destination, Origin as RequestOrigin, RequestMode};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let token = NetworkDocumentToken::issue();
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'none'"),
        );
        let mut policy_container = PolicyContainer::default();
        policy_container.csp_list = parse_csp_list_from_metadata(Some(&headers));
        policy_container.referrer_policy = ReferrerPolicy::Origin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container,
                insecure_requests_policy: InsecureRequestsPolicy::Upgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: true,
                referrer_source: Some(document.clone()),
            }),
        );
        let forged_client = RequestClient {
            network_worker_token: None,
            network_document_token: Some(token),
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site),
        };
        let target = ServoUrl::parse("https://evil.example/collect").unwrap();
        let forged_referrer = ServoUrl::parse("https://victim.example/secret?token=value").unwrap();
        let mut request = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                target,
            ),
            Referrer::ReferrerUrl(forged_referrer),
        )
        .origin(origin.clone())
        .client(forged_client)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::CorsMode)
        .destination(Destination::None)
        .referrer_policy(ReferrerPolicy::UnsafeUrl)
        .build();
        request.require_network_client = true;

        assert!(store.authorize_network_request(&mut request));
        let trusted_policy = request
            .policy_container
            .policy_container()
            .expect("authorized request has a concrete policy container");
        assert!(trusted_policy.csp_list.is_some());
        assert_eq!(trusted_policy.get_referrer_policy(), ReferrerPolicy::Origin);
        let client = request.client.as_ref().unwrap();
        assert!(client.policy_container.csp_list.is_some());
        assert!(client.has_trustworthy_ancestor_origin);
        assert_eq!(
            client.insecure_requests_policy,
            InsecureRequestsPolicy::Upgrade
        );
        assert!(client.is_nested_browsing_context);
        assert_eq!(
            request.referrer,
            net_traits::request::Referrer::ReferrerUrl(document)
        );
        assert_eq!(request.referrer_policy, ReferrerPolicy::Origin);
    }

    #[test]
    fn dedicated_worker_response_policy_is_browser_attested() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{Destination, Origin as RequestOrigin, RequestMode};
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let worker_token = NetworkWorkerToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        let client = RequestClient {
            network_worker_token: Some(worker_token),
            network_document_token: Some(document_token),
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site),
        };
        let worker_url = ServoUrl::parse("https://docs.example/worker.js").unwrap();
        let make_request = |destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                    target,
                ),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client.clone())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::CorsMode)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };

        // The initial worker script request is still authorized under the
        // creator document policy; a narrower renderer worker policy (for
        // example the parent worker's CSP) is combined with it.
        let mut script_request = make_request(Destination::Worker, worker_url.clone());
        let mut renderer_headers = HeaderMap::new();
        renderer_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("script-src 'none'"),
        );
        let mut renderer_policy = PolicyContainer::default();
        renderer_policy.csp_list = parse_csp_list_from_metadata(Some(&renderer_headers));
        script_request.policy_container =
            net_traits::policy_container::RequestPolicyContainer::PolicyContainer(Arc::new(
                renderer_policy,
            ));
        assert!(store.authorize_network_request(&mut script_request));
        let csp = script_request
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("script-src 'none'"), "{csp}");

        let mut response = Response::new(
            worker_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        response
            .headers
            .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        response.headers.insert(
            "permissions-policy",
            HeaderValue::from_static("geolocation=()"),
        );
        store.record_worker_script_response(&script_request, &response);

        let mut probe = make_request(
            Destination::None,
            ServoUrl::parse("https://evil.example/probe").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("dedicated worker request has a concrete policy container");
        let csp = trusted.csp_list.as_ref().unwrap().to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert_eq!(trusted.get_referrer_policy(), ReferrerPolicy::NoReferrer);
        assert!(!trusted.permissions_policy.allows("geolocation", &origin));
        assert_eq!(probe.referrer, Referrer::ReferrerUrl(worker_url));
        assert_eq!(probe.referrer_policy, ReferrerPolicy::NoReferrer);

        // A renderer-supplied referrer policy cannot widen either the document
        // policy or the worker response policy.
        let mut widened = make_request(
            Destination::None,
            ServoUrl::parse("https://evil.example/widened").unwrap(),
        );
        widened.referrer_policy = ReferrerPolicy::UnsafeUrl;
        assert!(store.authorize_network_request(&mut widened));
        assert_eq!(widened.referrer_policy, ReferrerPolicy::NoReferrer);

        // An unbound worker token on a non-worker destination fails closed.
        let mut forged_client = client.clone();
        forged_client.network_worker_token = Some(NetworkWorkerToken::issue());
        let mut forged = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                ServoUrl::parse("https://evil.example/forged").unwrap(),
            ),
            Referrer::NoReferrer,
        )
        .origin(origin)
        .client(forged_client)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::CorsMode)
        .destination(Destination::None)
        .build();
        forged.require_network_client = true;
        assert!(!store.authorize_network_request(&mut forged));
    }

    #[test]
    fn managed_worker_response_policy_is_browser_attested() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::policy_container::{
            PermissionsPolicy, PolicyContainer, parse_csp_list_from_metadata,
        };
        use net_traits::request::{Destination, Origin as RequestOrigin, RequestMode};
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let manager_token = NetworkWorkerToken::issue();
        let context_token = NetworkWorkerToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        document_policy.permissions_policy = PermissionsPolicy::from_headers(None, &document);
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        store.set_worker(
            manager_token,
            Some(NetworkClientContext {
                origin: origin.clone(),
                top_level_site: site.clone(),
                cross_site: false,
            }),
        );
        let worker_url = ServoUrl::parse("https://docs.example/shared.js").unwrap();
        assert!(store.expect_worker_context(
            manager_token,
            context_token,
            worker_url.clone(),
            Some(document_token),
        ));
        let make_client = |context: Option<NetworkWorkerToken>,
                           document: Option<NetworkDocumentToken>| {
            RequestClient {
            network_worker_token: Some(manager_token),
            network_document_token: document,
            network_worker_context_token: context,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
            }
        };
        let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                    target,
                ),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::CorsMode)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };
        let mut minted_context = make_request(
            make_client(Some(NetworkWorkerToken::issue()), Some(document_token)),
            Destination::SharedWorker,
            worker_url.clone(),
        );
        assert!(!store.authorize_network_request(&mut minted_context));
        let mut minted_manager_script = make_request(
            make_client(Some(NetworkWorkerToken::issue()), None),
            Destination::SharedWorker,
            worker_url.clone(),
        );
        assert!(!store.authorize_network_request(&mut minted_manager_script));
        let mut manager_only = make_request(
            make_client(None, Some(document_token)),
            Destination::None,
            ServoUrl::parse("https://evil.example/manager-only").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut manager_only));
        let mut script_request = make_request(
            make_client(Some(context_token), Some(document_token)),
            Destination::SharedWorker,
            worker_url.clone(),
        );
        let mut renderer_headers = HeaderMap::new();
        renderer_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("script-src 'none'"),
        );
        let renderer_policy = PolicyContainer {
            csp_list: parse_csp_list_from_metadata(Some(&renderer_headers)),
            ..Default::default()
        };
        script_request.policy_container =
            net_traits::policy_container::RequestPolicyContainer::PolicyContainer(Arc::new(
                renderer_policy,
            ));
        assert!(store.authorize_network_request(&mut script_request));
        let script_csp = script_request
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(script_csp.contains("default-src 'self'"), "{script_csp}");
        assert!(script_csp.contains("script-src 'none'"), "{script_csp}");

        let mut response = Response::new(
            worker_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        response
            .headers
            .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        response.headers.insert(
            "permissions-policy",
            HeaderValue::from_static("geolocation=()"),
        );
        store.record_worker_script_response(&script_request, &response);

        let mut probe = make_request(
            make_client(Some(context_token), None),
            Destination::None,
            ServoUrl::parse("https://evil.example/probe").unwrap(),
        );
        probe.referrer_policy = ReferrerPolicy::UnsafeUrl;
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("managed worker request has a concrete policy container");
        let csp = trusted.csp_list.as_ref().unwrap().to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert_eq!(trusted.get_referrer_policy(), ReferrerPolicy::NoReferrer);
        assert!(!trusted.permissions_policy.allows("geolocation", &origin));
        assert_eq!(probe.referrer_policy, ReferrerPolicy::NoReferrer);

        let mut script_with_document = make_request(
            make_client(Some(context_token), Some(document_token)),
            Destination::SharedWorker,
            worker_url.clone(),
        );
        assert!(store.authorize_network_request(&mut script_with_document));
        let script_policy = script_with_document
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(
            script_policy.contains("connect-src 'none'"),
            "{script_policy}"
        );

        let mut permissive_response = Response::new(
            worker_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        permissive_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src *"),
        );
        store.record_worker_script_response(&script_request, &permissive_response);
        let mut probe_after_rewrite = make_request(
            make_client(Some(context_token), None),
            Destination::None,
            ServoUrl::parse("https://evil.example/probe-again").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe_after_rewrite));
        let csp = probe_after_rewrite
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert!(!csp.contains("connect-src *"), "{csp}");

        let mut unbound = make_request(
            make_client(Some(NetworkWorkerToken::issue()), None),
            Destination::None,
            ServoUrl::parse("https://evil.example/unbound").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut unbound));

        store.set_worker(
            manager_token,
            Some(NetworkClientContext {
                origin: origin.clone(),
                top_level_site: site.clone(),
                cross_site: true,
            }),
        );
        let mut rebound = make_request(
            make_client(Some(context_token), None),
            Destination::None,
            ServoUrl::parse("https://evil.example/rebound").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut rebound));

        store.set_worker(manager_token, None);
        let mut revoked = make_request(
            make_client(Some(context_token), None),
            Destination::None,
            ServoUrl::parse("https://evil.example/revoked").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut revoked));
    }

    #[test]
    fn managed_nested_dedicated_worker_response_policy_is_browser_attested() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::policy_container::{
            PermissionsPolicy, PolicyContainer, parse_csp_list_from_metadata,
        };
        use net_traits::request::{Destination, Origin as RequestOrigin, RequestMode};
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let manager_token = NetworkWorkerToken::issue();
        let parent_context = NetworkWorkerToken::issue();
        let child_context = NetworkWorkerToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        document_policy.permissions_policy = PermissionsPolicy::from_headers(None, &document);
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        store.set_worker(
            manager_token,
            Some(NetworkClientContext {
                origin: origin.clone(),
                top_level_site: site.clone(),
                cross_site: false,
            }),
        );
        let parent_url = ServoUrl::parse("https://docs.example/shared.js").unwrap();
        assert!(store.expect_worker_context(
            manager_token,
            parent_context,
            parent_url.clone(),
            Some(document_token),
        ));
        let make_client =
            |context: Option<NetworkWorkerToken>,
                           document: Option<NetworkDocumentToken>,
                           creator: Option<NetworkWorkerToken>| RequestClient {
            network_worker_token: Some(manager_token),
            network_document_token: document,
            network_worker_context_token: context,
            network_creator_worker_token: creator,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
        };
        let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                    target,
                ),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::CorsMode)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };

        let mut parent_request = make_request(
            make_client(Some(parent_context), Some(document_token), None),
            Destination::SharedWorker,
            parent_url.clone(),
        );
        assert!(store.authorize_network_request(&mut parent_request));
        let mut parent_response = Response::new(
            parent_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        parent_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'self'"),
        );
        parent_response.headers.insert(
            "permissions-policy",
            HeaderValue::from_static("geolocation=*"),
        );
        store.record_worker_script_response(&parent_request, &parent_response);

        // A fresh managed child context cannot be used without its creator
        // managed context on the initial worker-script fetch.
        let child_url = ServoUrl::parse("https://docs.example/child.js").unwrap();
        let mut unbound_child = make_request(
            make_client(Some(child_context), None, None),
            Destination::Worker,
            child_url.clone(),
        );
        assert!(!store.authorize_network_request(&mut unbound_child));

        let mut child_request = make_request(
            make_client(Some(child_context), None, Some(parent_context)),
            Destination::Worker,
            child_url.clone(),
        );
        assert!(store.authorize_network_request(&mut child_request));
        let initial_csp = child_request
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(initial_csp.contains("default-src 'self'"), "{initial_csp}");
        assert!(initial_csp.contains("connect-src 'self'"), "{initial_csp}");

        let mut child_response = Response::new(
            child_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        child_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        child_response
            .headers
            .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        child_response.headers.insert(
            "permissions-policy",
            HeaderValue::from_static("geolocation=()"),
        );
        store.record_worker_script_response(&child_request, &child_response);

        let mut probe = make_request(
            make_client(Some(child_context), None, None),
            Destination::None,
            ServoUrl::parse("https://evil.example/child-probe").unwrap(),
        );
        probe.referrer_policy = ReferrerPolicy::UnsafeUrl;
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("managed child worker request has a concrete policy container");
        let csp = trusted.csp_list.as_ref().unwrap().to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert!(!csp.contains("connect-src *"), "{csp}");
        assert_eq!(trusted.get_referrer_policy(), ReferrerPolicy::NoReferrer);
        assert!(!trusted.permissions_policy.allows("geolocation", &origin));
        assert_eq!(probe.referrer_policy, ReferrerPolicy::NoReferrer);

        let mut permissive_response = Response::new(
            child_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        permissive_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src *"),
        );
        store.record_worker_script_response(&child_request, &permissive_response);
        let mut probe_after_rewrite = make_request(
            make_client(Some(child_context), None, None),
            Destination::None,
            ServoUrl::parse("https://evil.example/child-probe-again").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe_after_rewrite));
        let csp = probe_after_rewrite
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(!csp.contains("connect-src *"), "{csp}");
    }

    #[test]
    fn expected_manager_worker_contexts_are_bounded() {
        let origin = ServoUrl::parse("https://docs.example/").unwrap().origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let manager = NetworkWorkerToken::issue();
        let script_url = ServoUrl::parse("https://docs.example/worker.js").unwrap();
        let mut store = DocumentPreloads::default();
        store.set_worker(
            manager,
            Some(NetworkClientContext {
                origin: origin.clone(),
                top_level_site: site,
                cross_site: false,
            }),
        );
        for _ in 0..256 {
            assert!(store.expect_worker_context(
                manager,
                NetworkWorkerToken::issue(),
                script_url.clone(),
                None,
            ));
            let pending = store
                .expected_manager_workers
                .values()
                .filter(|expected| expected.manager == manager)
                .count();
            assert!(pending <= 64);
        }
        assert_eq!(
            store
                .expected_manager_workers
                .values()
                .filter(|expected| expected.manager == manager)
                .count(),
            64
        );
        store.set_worker(manager, None);
        assert!(store.expected_manager_workers.is_empty());
    }

    #[test]
    fn manager_worker_response_cannot_drop_document_ceiling_without_document_token() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{Destination, Origin as RequestOrigin, RequestMode};
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let manager_token = NetworkWorkerToken::issue();
        let context_token = NetworkWorkerToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'none'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        store.set_worker(
            manager_token,
            Some(NetworkClientContext {
                origin: origin.clone(),
                top_level_site: site.clone(),
                cross_site: false,
            }),
        );
        let worker_url = ServoUrl::parse("https://docs.example/worker.js").unwrap();
        assert!(store.expect_worker_context(
            manager_token,
            context_token,
            worker_url.clone(),
            Some(document_token),
        ));
        let make_client = |context: Option<NetworkWorkerToken>,
                           document: Option<NetworkDocumentToken>| {
            RequestClient {
            network_worker_token: Some(manager_token),
            network_document_token: document,
            network_worker_context_token: context,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
            }
        };
        let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                    target,
                ),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::CorsMode)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };
        let make_response = |url: ServoUrl, csp: &'static str| {
            let mut response = Response::new(
                url,
                ResourceFetchTiming::new(ResourceTimingType::Navigation),
            );
            response
                .headers
                .insert("content-security-policy", HeaderValue::from_static(csp));
            response
        };

        // Omitting the creator document token must not record an empty-ceiling policy.
        let poison_without_document = make_request(
            make_client(Some(context_token), None),
            Destination::SharedWorker,
            worker_url.clone(),
        );
        store.record_worker_script_response(
            &poison_without_document,
            &make_response(worker_url.clone(), "connect-src *"),
        );
        assert!(!store.manager_workers.contains_key(&context_token));

        // A different same-origin resource cannot satisfy the expected worker URL.
        let attacker_url = ServoUrl::parse("https://docs.example/static.js").unwrap();
        let poison_wrong_url = make_request(
            make_client(Some(context_token), Some(document_token)),
            Destination::SharedWorker,
            attacker_url.clone(),
        );
        store.record_worker_script_response(
            &poison_wrong_url,
            &make_response(attacker_url, "connect-src *"),
        );
        assert!(!store.manager_workers.contains_key(&context_token));

        // The genuine expected response combines the document ceiling with worker CSP.
        let mut worker_request = make_request(
            make_client(Some(context_token), Some(document_token)),
            Destination::SharedWorker,
            worker_url.clone(),
        );
        assert!(store.authorize_network_request(&mut worker_request));
        store.record_worker_script_response(
            &worker_request,
            &make_response(worker_url, "connect-src 'self'"),
        );
        let mut probe = make_request(
            make_client(Some(context_token), None),
            Destination::None,
            ServoUrl::parse("https://docs.example/probe").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe));
        let csp = probe
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(csp.contains("default-src 'none'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        assert!(!csp.contains("connect-src *"), "{csp}");
    }

    #[test]
    fn nested_dedicated_worker_inherits_creator_worker_policy() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{Destination, Origin as RequestOrigin, RequestMode};
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let parent_token = NetworkWorkerToken::issue();
        let child_token = NetworkWorkerToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        let make_client =
            |worker_token: NetworkWorkerToken, creator_worker_token: Option<NetworkWorkerToken>| {
                RequestClient {
            network_worker_token: Some(worker_token),
            network_document_token: Some(document_token),
            network_worker_context_token: None,
            network_creator_worker_token: creator_worker_token,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
                }
        };
        let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
                    target,
                ),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::CorsMode)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };
        let parent_url = ServoUrl::parse("https://docs.example/parent.js").unwrap();
        let mut parent_request = make_request(
            make_client(parent_token, None),
            Destination::Worker,
            parent_url.clone(),
        );
        assert!(store.authorize_network_request(&mut parent_request));
        let mut parent_response = Response::new(
            parent_url,
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        parent_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        store.record_worker_script_response(&parent_request, &parent_response);

        let child_url = ServoUrl::parse("https://docs.example/child.js").unwrap();
        let mut child_request = make_request(
            make_client(child_token, Some(parent_token)),
            Destination::Worker,
            child_url,
        );
        assert!(store.authorize_network_request(&mut child_request));
        let child_csp = child_request
            .policy_container
            .policy_container()
            .unwrap()
            .csp_list
            .as_ref()
            .unwrap()
            .to_string();
        assert!(child_csp.contains("default-src 'self'"), "{child_csp}");
        assert!(child_csp.contains("connect-src 'none'"), "{child_csp}");
        let mut child_response = Response::new(
            ServoUrl::parse("https://docs.example/child.js").unwrap(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        child_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'self'"),
        );
        child_response
            .headers
            .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        store.record_worker_script_response(&child_request, &child_response);
        let mut probe = make_request(
            make_client(child_token, None),
            Destination::None,
            ServoUrl::parse("https://evil.example/nested").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("nested worker request has a concrete policy container");
        let csp = trusted.csp_list.as_ref().unwrap().to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        assert_eq!(probe.referrer_policy, ReferrerPolicy::NoReferrer);
    }
}

#[cfg(test)]
mod keepalive_tests {
    use servo_base::id::TEST_PIPELINE_ID;

    use super::*;

    fn test_key() -> KeepAliveQuotaKey {
        KeepAliveQuotaKey::Pipeline(TEST_PIPELINE_ID)
    }

    #[test]
    fn simultaneous_reservations_share_one_budget_and_release_it() {
        let totals = InFlightKeepAliveBytes::default();
        let key = test_key();
        let reservation = totals.reserve(key, MAX_KEEPALIVE_BYTES - 1).unwrap();
        let concurrent = totals.clone();
        let last = std::thread::spawn(move || concurrent.reserve(key, 1).unwrap())
            .join()
            .unwrap();
        assert!(totals.reserve(key, 1).is_err());
        assert!(totals.reserve(key, u64::MAX).is_err());
        assert_eq!(totals.total(key), MAX_KEEPALIVE_BYTES);
        drop(reservation);
        assert_eq!(totals.total(key), 1);
        drop(last);
        assert!(totals.0.lock().is_empty());
    }

    #[test]
    fn empty_beacons_and_fetch_requests_share_the_request_limit() {
        let totals = InFlightKeepAliveBytes::default();
        let key = test_key();
        let reservations: Vec<_> = (0..MAX_KEEPALIVE_REQUESTS)
            .map(|_| totals.reserve(key, 0).unwrap())
            .collect();
        assert_eq!(totals.total(key), 0);
        assert!(matches!(
            totals.reserve(key, 0),
            Err(NetworkError::TooManyInFlightKeepAliveRequests)
        ));
        assert!(matches!(
            totals.reserve(key, 1),
            Err(NetworkError::TooManyInFlightKeepAliveRequests)
        ));
        drop(reservations);
        assert!(totals.0.lock().is_empty());
        assert!(totals.reserve(key, 0).is_ok());
    }

    #[test]
    fn keepalive_quota_requires_authorized_tokens_and_rejects_missing_groups() {
        use net_traits::blob_url_store::UrlWithBlobClaim;
        use net_traits::request::{
            InsecureRequestsPolicy, NetworkDocumentToken, Origin, Referrer, RequestBuilder,
            RequestClient,
        };
        use net_traits::{ResourceFetchTiming, ResourceTimingType};
        use servo_url::ServoUrl;

        let totals = InFlightKeepAliveBytes::default();
        let url = ServoUrl::parse("https://worker.test/upload").unwrap();
        let origin = url.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let token = NetworkDocumentToken::issue();
        let client = RequestClient {
            network_worker_token: None,
            network_document_token: Some(token),
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site),
        };
        let make_request =
            |client: Option<RequestClient>,
                            require_network_client: bool,
                            pipeline_id: Option<servo_base::id::PipelineId>| {
            let mut request = RequestBuilder::new(
                None,
                UrlWithBlobClaim::new(url.clone(), None),
                Referrer::NoReferrer,
            )
            .origin(origin.clone())
            .keep_alive(true)
            .pipeline_id(pipeline_id)
            .build();
            request.client = client;
            request.require_network_client = require_network_client;
            request
        };

        let mut params = FetchParams::new(
            make_request(Some(client), true, None),
            ResourceFetchTiming::new(ResourceTimingType::Resource).into(),
        );
        params.reserve_keepalive_body(&totals).unwrap();
        assert!(matches!(
            totals.0.lock().get(&KeepAliveQuotaKey::Document(token)),
            Some(usage) if usage.bytes == 0 && usage.requests == 1
        ));
        drop(params);
        assert!(totals.0.lock().is_empty());

        let mut missing_token = FetchParams::new(
            make_request(None, true, Some(TEST_PIPELINE_ID)),
            ResourceFetchTiming::new(ResourceTimingType::Resource).into(),
        );
        assert!(missing_token.reserve_keepalive_body(&totals).is_err());
        assert!(totals.0.lock().is_empty());

        let mut missing_group = FetchParams::new(
            make_request(None, false, None),
            ResourceFetchTiming::new(ResourceTimingType::Resource).into(),
        );
        assert!(missing_group.reserve_keepalive_body(&totals).is_err());
    }
}

#[cfg(test)]
mod dedicated_worker_process_tests {
    use net_traits::request::{InsecureRequestsPolicy, Referrer, RequestBuilder};
    use servo_base::id::{PipelineNamespaceId, TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_url::ServoUrl;

    use super::*;

    #[test]
    fn dedicated_worker_process_token_is_bound_to_creator_and_channel() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::blob_url_store::{BlobBuf, UrlWithBlobClaim};
        use net_traits::filemanager_thread::{BlobClient, FileManagerThreadMsg};
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{
            DedicatedWorkerCreator, Destination, Origin as RequestOrigin, RequestMode,
        };
        use net_traits::{
            CoreResourceMsg, FetchChannels, FetchResponseMsg, ResourceFetchTiming,
            ResourceTimingType,
        };
        use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
        use servo_base::generic_channel::GenericCallback;
        use uuid::Uuid;

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        let worker_url = ServoUrl::parse("https://docs.example/worker.js").unwrap();
        let worker_token = NetworkWorkerToken::issue();
        assert!(!store.register_dedicated_worker_process(
            worker_token,
            DedicatedWorkerCreator::Document(NetworkDocumentToken::issue()),
            &worker_url,
        ));
        assert!(!store.register_dedicated_worker_process(
            worker_token,
            DedicatedWorkerCreator::Document(document_token),
            &ServoUrl::parse("https://other.example/worker.js").unwrap(),
        ));
        assert!(store.register_dedicated_worker_process(
            worker_token,
            DedicatedWorkerCreator::Document(document_token),
            &worker_url,
        ));
        assert!(store.is_dedicated_worker_process_token(worker_token));
        assert!(!store.register_dedicated_worker_process(
            worker_token,
            DedicatedWorkerCreator::Document(document_token),
            &worker_url,
        ));

        let worker_client = RequestClient {
            network_worker_token: Some(worker_token),
            network_document_token: None,
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
        };
        let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                UrlWithBlobClaim::from_url_without_having_claimed_blob(target),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::SameOrigin)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };
        let make_message = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let builder = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                UrlWithBlobClaim::from_url_without_having_claimed_blob(target),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::SameOrigin)
            .destination(destination);
            let callback = GenericCallback::<FetchResponseMsg>::new(|_| {}).expect("callback");
            CoreResourceMsg::Fetch(
                Box::new(builder),
                FetchChannels::ResponseMsg(callback, None),
            )
        };

        let mut wrong_page = make_request(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        wrong_page.pipeline_id = Some(PipelineId {
            namespace_id: PipelineNamespaceId(123),
            ..TEST_PIPELINE_ID
        });
        assert!(!store.authorize_network_request(&mut wrong_page));
        let prefetch_builder = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            UrlWithBlobClaim::from_url_without_having_claimed_blob(worker_url.clone()),
            Referrer::ReferrerUrl(document.clone()),
        )
        .origin(origin.clone())
        .client(worker_client.clone())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::SameOrigin)
        .destination(Destination::Worker);
        let mut prefetch =
            CoreResourceMsg::Fetch(Box::new(prefetch_builder), FetchChannels::Prefetch);
        assert!(!store.authorize_worker_process_message(worker_token, &mut prefetch));

        let mut wrong_url = make_request(
            worker_client.clone(),
            Destination::Worker,
            ServoUrl::parse("https://docs.example/other.js").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut wrong_url));
        let mut wrong_destination =
            make_request(worker_client.clone(), Destination::None, worker_url.clone());
        assert!(!store.authorize_network_request(&mut wrong_destination));

        let mut script_request = make_request(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(store.authorize_network_request(&mut script_request));
        let initial_policy = script_request
            .policy_container
            .policy_container()
            .expect("initial worker policy");
        let initial_csp = initial_policy.csp_list.as_ref().expect("csp").to_string();
        assert!(initial_csp.contains("default-src 'self'"), "{initial_csp}");

        let mut message = make_message(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(store.authorize_worker_process_message(worker_token, &mut message));

        let mut post_message = make_message(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        if let CoreResourceMsg::Fetch(request, _) = &mut post_message {
            request.method = http::Method::POST;
        }
        assert!(!store.authorize_worker_process_message(worker_token, &mut post_message));

        let mut body_message = make_message(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        let (body_sender, _body_receiver) =
            ipc_channel::ipc::channel::<net_traits::request::BodyChunkRequest>().unwrap();
        if let CoreResourceMsg::Fetch(request, _) = &mut body_message {
            request.body = Some(net_traits::request::RequestBody::new(
                body_sender,
                net_traits::request::BodySource::Object,
                Some(0),
            ));
        }
        assert!(!store.authorize_worker_process_message(worker_token, &mut body_message));

        let ws_url = ServoUrl::parse("wss://docs.example/socket").unwrap();
        let make_websocket = |client: RequestClient, webview_id: Option<servo_base::id::WebViewId>| {
            let event_sender = ProfileGenericCallback::<net_traits::WebSocketNetworkEvent>::new(
                |_| {},
            )
            .unwrap();
            let (_action, action_receiver) =
                servo_base::generic_channel::lazy_callback::<net_traits::WebSocketDomAction>();
            let builder = RequestBuilder::new(
                webview_id,
                UrlWithBlobClaim::from_url_without_having_claimed_blob(ws_url.clone()),
                Referrer::NoReferrer,
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::WebSocket {
                protocols: vec![],
                original_url: ws_url.clone(),
            });
            CoreResourceMsg::Fetch(
                Box::new(builder),
                FetchChannels::WebSocket {
                    event_sender,
                    action_receiver,
                },
            )
        };
        let make_promote = |blob_id: Uuid, client: BlobClient, msg_origin: servo_url::ImmutableOrigin| {
            CoreResourceMsg::ClientFileManager(
                client,
                FileManagerThreadMsg::PromoteMemory(
                    blob_id,
                    BlobBuf {
                        filename: None,
                        type_string: "text/plain".into(),
                        size: 1,
                        bytes: vec![b'x'],
                    },
                    true,
                    msg_origin,
                ),
            )
        };
        // Before the worker response policy is recorded, WebSocket and
        // FileManager messages are rejected on the worker channel.
        let mut pending_ws = make_websocket(worker_client.clone(), Some(TEST_WEBVIEW_ID));
        assert!(!store.authorize_worker_process_message(worker_token, &mut pending_ws));
        let mut pending_promote =
            make_promote(Uuid::new_v4(), BlobClient::Worker(worker_token), origin.clone());
        assert!(!store.authorize_worker_process_message(worker_token, &mut pending_promote));
        assert!(store.blob_owner(BlobClient::Worker(worker_token)).is_none());
        let mut wrong_channel = make_message(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(
            !store
                .authorize_worker_process_message(NetworkWorkerToken::issue(), &mut wrong_channel,)
        );
        let mut missing_token_client = worker_client.clone();
        missing_token_client.network_worker_token = None;
        let mut missing_token = make_message(
            missing_token_client,
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(!store.authorize_worker_process_message(worker_token, &mut missing_token));
        let mut document_token_client = worker_client.clone();
        document_token_client.network_document_token = Some(document_token);
        let mut with_document = make_message(
            document_token_client,
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(!store.authorize_worker_process_message(worker_token, &mut with_document));
        let mut manager_token_client = worker_client.clone();
        manager_token_client.network_worker_context_token = Some(NetworkWorkerToken::issue());
        let mut with_manager = make_message(
            manager_token_client,
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(!store.authorize_worker_process_message(worker_token, &mut with_manager));
        let mut cancel = CoreResourceMsg::Cancel(vec![]);
        assert!(store.authorize_worker_process_message(worker_token, &mut cancel));
        let mut register = CoreResourceMsg::RegisterNetworkWorkerContext(
            worker_token,
            NetworkWorkerToken::issue(),
            worker_url.clone(),
            None,
        );
        assert!(!store.authorize_worker_process_message(worker_token, &mut register));
        let mut explicit_revoke = CoreResourceMsg::RevokeDedicatedWorkerProcess(worker_token);
        assert!(!store.authorize_worker_process_message(worker_token, &mut explicit_revoke));
        let mut closed = CoreResourceMsg::DedicatedWorkerProcessClosed(worker_token);
        assert!(!store.authorize_worker_process_message(worker_token, &mut closed));

        let mut both_client = worker_client.clone();
        both_client.network_document_token = Some(document_token);
        let mut both = make_request(both_client, Destination::Worker, worker_url.clone());
        assert!(!store.authorize_network_request(&mut both));

        let mut response = Response::new(
            worker_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        response.headers.insert(
            "permissions-policy",
            HeaderValue::from_static("geolocation=()"),
        );
        response
            .headers
            .insert("referrer-policy", HeaderValue::from_static("no-referrer"));
        store.record_worker_script_response(&script_request, &response);
        let mut permissive = Response::new(
            worker_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        permissive.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src *"),
        );
        store.record_worker_script_response(&script_request, &permissive);
        let mut recorded_worker = make_message(
            worker_client.clone(),
            Destination::Worker,
            worker_url.clone(),
        );
        assert!(!store.authorize_worker_process_message(worker_token, &mut recorded_worker));
        let module_dep_builder = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            UrlWithBlobClaim::from_url_without_having_claimed_blob(
                ServoUrl::parse("https://docs.example/module-dep.js").unwrap(),
            ),
            Referrer::ReferrerUrl(document.clone()),
        )
        .origin(origin.clone())
        .client(worker_client.clone())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::CorsMode)
        .destination(Destination::Worker);
        let module_dep_callback =
            GenericCallback::<FetchResponseMsg>::new(|_| {}).expect("callback");
        let mut module_dep = CoreResourceMsg::Fetch(
            Box::new(module_dep_builder),
            FetchChannels::ResponseMsg(module_dep_callback, None),
        );
        assert!(store.authorize_worker_process_message(worker_token, &mut module_dep));
        let mut recorded_script = make_message(
            worker_client.clone(),
            Destination::Script,
            ServoUrl::parse("https://docs.example/imported.js").unwrap(),
        );
        assert!(store.authorize_worker_process_message(worker_token, &mut recorded_script));

        // Once the process-bound response policy is recorded, the worker
        // channel accepts its own Blob/FileManager operations and WebSocket
        // handshakes, while foreign clients, origins, pages and channels stay
        // rejected.
        assert_eq!(
            store
                .blob_owner(BlobClient::Worker(worker_token))
                .map(|owner| &owner.origin),
            Some(&origin)
        );
        let blob_id = Uuid::new_v4();
        let mut promote =
            make_promote(blob_id, BlobClient::Worker(worker_token), origin.clone());
        assert!(store.authorize_worker_process_message(worker_token, &mut promote));
        let mut wrong_blob_owner =
            make_promote(blob_id, BlobClient::Worker(NetworkWorkerToken::issue()), origin.clone());
        assert!(!store.authorize_worker_process_message(worker_token, &mut wrong_blob_owner));
        let wrong_origin = ServoUrl::parse("https://evil.example/").unwrap().origin();
        let mut wrong_blob_origin =
            make_promote(blob_id, BlobClient::Worker(worker_token), wrong_origin);
        assert!(!store.authorize_worker_process_message(worker_token, &mut wrong_blob_origin));
        let data_url =
            ServoUrl::parse("data:application/javascript,postMessage('data')").unwrap();
        let data_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            data_token,
            DedicatedWorkerCreator::Document(document_token),
            &data_url,
        ));
        let mut data_client = worker_client.clone();
        data_client.network_worker_token = Some(data_token);
        let mut data_script = make_request(data_client, Destination::Worker, data_url.clone());
        assert!(store.authorize_network_request(&mut data_script));
        let data_response = Response::new(
            data_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        store.record_worker_script_response(&data_script, &data_response);
        let opaque_origin = servo_url::ImmutableOrigin::new_opaque();
        assert!(store
            .blob_owner_for_origin(BlobClient::Worker(data_token), Some(&opaque_origin))
            .is_some());
        assert!(store
            .blob_owner_for_origin(BlobClient::Worker(data_token), Some(&origin))
            .is_none());
        let mut data_promote =
            make_promote(Uuid::new_v4(), BlobClient::Worker(data_token), opaque_origin);
        assert!(store.authorize_worker_process_message(data_token, &mut data_promote));
        let mut data_tuple_promote =
            make_promote(Uuid::new_v4(), BlobClient::Worker(data_token), origin.clone());
        assert!(!store.authorize_worker_process_message(data_token, &mut data_tuple_promote));
        let mut websocket = make_websocket(worker_client.clone(), Some(TEST_WEBVIEW_ID));
        assert!(store.authorize_worker_process_message(worker_token, &mut websocket));
        let mut wrong_ws_page = make_websocket(worker_client.clone(), None);
        assert!(!store.authorize_worker_process_message(worker_token, &mut wrong_ws_page));
        let mut wrong_ws_channel = make_websocket(worker_client.clone(), Some(TEST_WEBVIEW_ID));
        assert!(!store.authorize_worker_process_message(
            NetworkWorkerToken::issue(),
            &mut wrong_ws_channel
        ));
        let wrong_original_url = ServoUrl::parse("wss://docs.example/other").unwrap();
        let mismatch_builder = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            UrlWithBlobClaim::from_url_without_having_claimed_blob(ws_url.clone()),
            Referrer::NoReferrer,
        )
        .origin(origin.clone())
        .client(worker_client.clone())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::WebSocket {
            protocols: vec![],
            original_url: wrong_original_url,
        });
        let mismatch_sender =
            ProfileGenericCallback::<net_traits::WebSocketNetworkEvent>::new(|_| {}).unwrap();
        let (_mismatch_action, mismatch_receiver) =
            servo_base::generic_channel::lazy_callback::<net_traits::WebSocketDomAction>();
        let mut mismatched_ws = CoreResourceMsg::Fetch(
            Box::new(mismatch_builder),
            FetchChannels::WebSocket {
                event_sender: mismatch_sender,
                action_receiver: mismatch_receiver,
            },
        );
        assert!(!store.authorize_worker_process_message(worker_token, &mut mismatched_ws));

        let mut probe = make_request(
            worker_client.clone(),
            Destination::None,
            ServoUrl::parse("https://evil.example/probe").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("process worker policy");
        let csp = trusted.csp_list.as_ref().expect("csp").to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert!(!csp.contains("connect-src *"), "{csp}");
        assert!(!trusted.permissions_policy.allows("geolocation", &origin));
        assert_eq!(probe.referrer, Referrer::ReferrerUrl(worker_url.clone()));

        let explicit_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            explicit_token,
            DedicatedWorkerCreator::Document(document_token),
            &worker_url,
        ));
        store.revoke_dedicated_worker_process(explicit_token);
        assert!(!store.is_dedicated_worker_process_token(explicit_token));

        let revoked = store.revoke(document_token);
        assert!(revoked.contains(&worker_token));
        assert!(!store.is_dedicated_worker_process_token(worker_token));
        let mut revoked = make_request(
            worker_client,
            Destination::None,
            ServoUrl::parse("https://evil.example/after-revoke").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut revoked));
    }

    #[test]
    fn managed_dedicated_worker_process_uses_parent_ceiling() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::blob_url_store::UrlWithBlobClaim;
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{
            DedicatedWorkerCreator, Destination, Origin as RequestOrigin, RequestMode,
        };
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let manager_token = NetworkWorkerToken::issue();
        let parent_context = NetworkWorkerToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        store.set_worker(
            manager_token,
            Some(NetworkClientContext {
                origin: origin.clone(),
                top_level_site: site.clone(),
                cross_site: false,
            }),
        );
        let parent_url = ServoUrl::parse("https://docs.example/shared.js").unwrap();
        assert!(store.expect_worker_context(
            manager_token,
            parent_context,
            parent_url.clone(),
            Some(document_token),
        ));
        let make_manager_client = |context: Option<NetworkWorkerToken>| RequestClient {
            network_worker_token: Some(manager_token),
            network_document_token: Some(document_token),
            network_worker_context_token: context,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
        };
        let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                UrlWithBlobClaim::from_url_without_having_claimed_blob(target),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::SameOrigin)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };
        let mut parent_script = make_request(
            make_manager_client(Some(parent_context)),
            Destination::SharedWorker,
            parent_url.clone(),
        );
        assert!(store.authorize_network_request(&mut parent_script));
        let mut parent_response = Response::new(
            parent_url,
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        parent_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'self'"),
        );
        store.record_worker_script_response(&parent_script, &parent_response);
        let local_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            local_token,
            DedicatedWorkerCreator::Manager {
                manager: manager_token,
                context: parent_context,
            },
            &ServoUrl::parse("data:text/javascript,postMessage(1)").unwrap(),
        ));

        let child_url = ServoUrl::parse("https://docs.example/child.js").unwrap();
        let child_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            child_token,
            DedicatedWorkerCreator::Manager {
                manager: manager_token,
                context: parent_context,
            },
            &child_url,
        ));
        let child_client = RequestClient {
            network_worker_token: Some(child_token),
            network_document_token: None,
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site.clone()),
        };
        let mut child_script =
            make_request(child_client.clone(), Destination::Worker, child_url.clone());
        assert!(store.authorize_network_request(&mut child_script));
        let child_initial = child_script
            .policy_container
            .policy_container()
            .expect("child initial policy");
        let initial_csp = child_initial.csp_list.as_ref().expect("csp").to_string();
        assert!(initial_csp.contains("default-src 'self'"), "{initial_csp}");
        assert!(initial_csp.contains("connect-src 'self'"), "{initial_csp}");
        let mut child_response = Response::new(
            child_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        child_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        store.record_worker_script_response(&child_script, &child_response);

        let mut probe = make_request(
            child_client,
            Destination::None,
            ServoUrl::parse("https://evil.example/child-probe").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("managed child worker policy");
        let csp = trusted.csp_list.as_ref().expect("csp").to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");
        assert_eq!(probe.referrer, Referrer::ReferrerUrl(child_url));

        let grandchild_url = ServoUrl::parse("https://docs.example/grandchild.js").unwrap();
        let grandchild_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            grandchild_token,
            DedicatedWorkerCreator::Worker(child_token),
            &grandchild_url,
        ));
        let mut grandchild_client = probe.client.clone().expect("probe client");
        grandchild_client.network_worker_token = Some(grandchild_token);
        let mut grandchild_script =
            make_request(grandchild_client, Destination::Worker, grandchild_url.clone());
        assert!(store.authorize_network_request(&mut grandchild_script));
        let mut grandchild_response = Response::new(
            grandchild_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        grandchild_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'self'"),
        );
        store.record_worker_script_response(&grandchild_script, &grandchild_response);
        let great_grandchild_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            great_grandchild_token,
            DedicatedWorkerCreator::Worker(grandchild_token),
            &ServoUrl::parse("https://docs.example/great-grandchild.js").unwrap(),
        ));

        let revoked = store.set_worker(manager_token, None);
        for token in [
            local_token,
            child_token,
            grandchild_token,
            great_grandchild_token,
        ] {
            assert!(revoked.contains(&token));
        }
        assert!(!store.is_dedicated_worker_process_token(local_token));
        assert!(!store.is_dedicated_worker_process_token(child_token));
        assert!(!store.is_dedicated_worker_process_token(grandchild_token));
        assert!(!store.is_dedicated_worker_process_token(great_grandchild_token));
        assert!(store.expected_dedicated_workers.is_empty());
        assert!(store.dedicated_workers.is_empty());
    }

    #[test]
    fn nested_process_dedicated_worker_inherits_parent_ceiling_and_revokes_recursively() {
        use http::header::{HeaderMap, HeaderValue};
        use net_traits::ReferrerPolicy;
        use net_traits::blob_url_store::UrlWithBlobClaim;
        use net_traits::policy_container::{PolicyContainer, parse_csp_list_from_metadata};
        use net_traits::request::{
            DedicatedWorkerCreator, Destination, Origin as RequestOrigin, RequestMode,
        };
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        let document = ServoUrl::parse("https://docs.example/page").unwrap();
        let origin = document.origin();
        let site = net_traits::pub_domains::Site::from_origin(&origin);
        let document_token = NetworkDocumentToken::issue();
        let mut document_headers = HeaderMap::new();
        document_headers.insert(
            "content-security-policy",
            HeaderValue::from_static("default-src 'self'"),
        );
        let mut document_policy = PolicyContainer::default();
        document_policy.csp_list = parse_csp_list_from_metadata(Some(&document_headers));
        document_policy.referrer_policy = ReferrerPolicy::StrictOrigin;
        let mut store = DocumentPreloads::default();
        store.set_document(
            document_token,
            Some(NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: document_policy,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(document.clone()),
            }),
        );
        let make_request = |worker_token: NetworkWorkerToken,
                            destination: Destination,
                            target: ServoUrl| {
            let client = RequestClient {
                network_worker_token: Some(worker_token),
                network_document_token: None,
                network_worker_context_token: None,
                network_creator_worker_token: None,
                preloaded_resources: Default::default(),
                policy_container: Default::default(),
                origin: RequestOrigin::Origin(origin.clone()),
                is_nested_browsing_context: false,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                upgrade_insecure_navigations_set: Default::default(),
                has_trustworthy_ancestor_origin: false,
                network_partition_key: Some(site.clone()),
            };
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                UrlWithBlobClaim::from_url_without_having_claimed_blob(target),
                Referrer::ReferrerUrl(document.clone()),
            )
            .origin(origin.clone())
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::SameOrigin)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };

        let parent_url = ServoUrl::parse("https://docs.example/parent.js").unwrap();
        let child_url = ServoUrl::parse("https://docs.example/child.js").unwrap();
        let grandchild_url = ServoUrl::parse("https://docs.example/grandchild.js").unwrap();
        let parent_token = NetworkWorkerToken::issue();
        let child_token = NetworkWorkerToken::issue();
        let grandchild_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            parent_token,
            DedicatedWorkerCreator::Document(document_token),
            &parent_url,
        ));
        let mut parent_script =
            make_request(parent_token, Destination::Worker, parent_url.clone());
        assert!(store.authorize_network_request(&mut parent_script));
        let mut parent_response = Response::new(
            parent_url,
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        parent_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'self'"),
        );
        store.record_worker_script_response(&parent_script, &parent_response);

        assert!(!store.register_dedicated_worker_process(
            grandchild_token,
            DedicatedWorkerCreator::Worker(NetworkWorkerToken::issue()),
            &grandchild_url,
        ));
        assert!(store.register_dedicated_worker_process(
            child_token,
            DedicatedWorkerCreator::Worker(parent_token),
            &child_url,
        ));
        assert!(!store.register_dedicated_worker_process(
            grandchild_token,
            DedicatedWorkerCreator::Worker(child_token),
            &grandchild_url,
        ));

        let mut child_script =
            make_request(child_token, Destination::Worker, child_url.clone());
        assert!(store.authorize_network_request(&mut child_script));
        let initial_policy = child_script
            .policy_container
            .policy_container()
            .expect("nested initial worker policy");
        let initial_csp = initial_policy.csp_list.as_ref().expect("csp").to_string();
        assert!(initial_csp.contains("default-src 'self'"), "{initial_csp}");
        assert!(initial_csp.contains("connect-src 'self'"), "{initial_csp}");
        let mut child_response = Response::new(
            child_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        child_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'none'"),
        );
        store.record_worker_script_response(&child_script, &child_response);
        assert!(store.register_dedicated_worker_process(
            grandchild_token,
            DedicatedWorkerCreator::Worker(child_token),
            &grandchild_url,
        ));
        let mut probe = make_request(
            child_token,
            Destination::None,
            ServoUrl::parse("https://docs.example/probe").unwrap(),
        );
        assert!(store.authorize_network_request(&mut probe));
        let trusted = probe
            .policy_container
            .policy_container()
            .expect("nested worker policy");
        let csp = trusted.csp_list.as_ref().expect("csp").to_string();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        assert!(csp.contains("connect-src 'none'"), "{csp}");

        store.revoke_dedicated_worker_process(child_token);
        assert!(store.is_dedicated_worker_process_token(parent_token));
        assert!(!store.is_dedicated_worker_process_token(child_token));
        assert!(!store.is_dedicated_worker_process_token(grandchild_token));

        let second_child_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            second_child_token,
            DedicatedWorkerCreator::Worker(parent_token),
            &child_url,
        ));
        let mut second_child_script =
            make_request(second_child_token, Destination::Worker, child_url.clone());
        assert!(store.authorize_network_request(&mut second_child_script));
        let mut second_child_response = Response::new(
            child_url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        second_child_response.headers.insert(
            "content-security-policy",
            HeaderValue::from_static("connect-src 'self'"),
        );
        store.record_worker_script_response(&second_child_script, &second_child_response);
        let second_grandchild_token = NetworkWorkerToken::issue();
        assert!(store.register_dedicated_worker_process(
            second_grandchild_token,
            DedicatedWorkerCreator::Worker(second_child_token),
            &grandchild_url,
        ));
        store.revoke_dedicated_worker_process(parent_token);
        assert!(!store.is_dedicated_worker_process_token(parent_token));
        assert!(!store.is_dedicated_worker_process_token(second_child_token));
        assert!(!store.is_dedicated_worker_process_token(second_grandchild_token));
        assert!(
            !store
                .expected_dedicated_workers
                .contains_key(&second_grandchild_token)
        );
        assert!(
            !store
                .dedicated_workers
                .contains_key(&second_grandchild_token)
        );
        let mut orphan = make_request(
            second_grandchild_token,
            Destination::None,
            ServoUrl::parse("https://evil.example/orphan").unwrap(),
        );
        assert!(!store.authorize_network_request(&mut orphan));
    }
}
