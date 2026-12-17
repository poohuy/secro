/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex};

use content_security_policy as csp;
use headers::{HeaderMapExt, ReferrerPolicy as ReferrerPolicyHeader};
use http::header::{self, HeaderMap, HeaderName};
use net_traits::fetch::fetch_controller::{FetchController, FetchControllerState};
use net_traits::request::{
    MAX_KEEPALIVE_BYTES, MAX_KEEPALIVE_REQUESTS, NetworkClientContext, NetworkDocumentContext,
    NetworkDocumentToken, NetworkWorkerToken, Origin, PreloadId, PreloadKey, Request, RequestClient,
    get_cors_unsafe_header_names,
};
use net_traits::response::Response;
use net_traits::{NetworkError, ResourceFetchTimingContainer};
use rustc_hash::FxHashMap;
use servo_base::id::PipelineId;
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
pub struct InFlightKeepAliveBytes(Arc<parking_lot::Mutex<FxHashMap<KeepAliveQuotaKey, KeepAliveUsage>>>);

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
        if bytes > MAX_KEEPALIVE_BYTES.saturating_sub(existing.bytes) ||
            existing.requests >= MAX_KEEPALIVE_REQUESTS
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

/// Browser-parsed policy state of one dedicated worker, bound to its creator
/// document and populated from the worker script's final network response.
struct DedicatedWorkerContext {
    document: NetworkDocumentToken,
    policy_container: net_traits::policy_container::PolicyContainer,
    insecure_requests_policy: net_traits::request::InsecureRequestsPolicy,
    referrer_source: Option<servo_url::ServoUrl>,
}

enum TrustedSecurityState<'a> {
    Document(&'a NetworkDocumentContext),
    InitialDedicatedWorker(&'a NetworkDocumentContext),
    DedicatedWorker {
        document: &'a NetworkDocumentContext,
        worker: &'a DedicatedWorkerContext,
    },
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

impl TrustedSecurityState<'_> {
    fn document(&self) -> &NetworkDocumentContext {
        match self {
            TrustedSecurityState::Document(document) => document,
            TrustedSecurityState::InitialDedicatedWorker(document) => document,
            TrustedSecurityState::DedicatedWorker { document, .. } => document,
        }
    }

    fn policy_container(&self) -> &net_traits::policy_container::PolicyContainer {
        match self {
            TrustedSecurityState::Document(document) => &document.policy_container,
            TrustedSecurityState::InitialDedicatedWorker(document) => &document.policy_container,
            TrustedSecurityState::DedicatedWorker { worker, .. } => &worker.policy_container,
        }
    }

    fn insecure_requests_policy(&self) -> net_traits::request::InsecureRequestsPolicy {
        match self {
            TrustedSecurityState::Document(document) => document.insecure_requests_policy,
            TrustedSecurityState::InitialDedicatedWorker(document) => {
                document.insecure_requests_policy
            },
            TrustedSecurityState::DedicatedWorker { worker, .. } => worker.insecure_requests_policy,
        }
    }

    fn referrer_source(&self) -> Option<&servo_url::ServoUrl> {
        match self {
            TrustedSecurityState::Document(document) => document.referrer_source.as_ref(),
            TrustedSecurityState::InitialDedicatedWorker(document) => {
                document.referrer_source.as_ref()
            },
            TrustedSecurityState::DedicatedWorker { worker, .. } => worker.referrer_source.as_ref(),
        }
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
    ) {
        if self.documents.get(&token) != context.as_ref() {
            self.revoke(token);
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
        if !self.dedicated_worker_allowed(request, client, token) {
            return None;
        }
        let context = self.documents.get(&token)?;
        (request.target_webview_id == Some(context.webview)
            && request.pipeline_id == Some(context.pipeline))
        .then_some((token, context))
    }

    fn dedicated_worker_allowed(
        &self,
        request: &Request,
        client: &RequestClient,
        document: NetworkDocumentToken,
    ) -> bool {
        match client.network_worker_token {
            None => true,
            Some(worker_token) => match self.dedicated_workers.get(&worker_token) {
                Some(worker) => worker.document == document,
                None => request.destination == net_traits::request::Destination::Worker,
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
            BlobClient::Worker(token) => self.workers.get(&token),
            BlobClient::Unbound => None,
        }
    }

    pub(crate) fn owner(&self, request: &Request) -> Option<&NetworkClientContext> {
        let client = request.client.as_ref()?;
        match (client.network_document_token, client.network_worker_token) {
            (Some(_), None) => self
                .document_owner(request, client)
                .map(|(_, owner)| &owner.client),
            (Some(document), Some(_)) => self
                .dedicated_worker_allowed(request, client, document)
                .then(|| self.document_owner(request, client))
                .flatten()
                .map(|(_, owner)| &owner.client),
            (None, Some(token)) => self.workers.get(&token),
            _ => None,
        }
    }

    /// Browser-attested security state for a content request, if it carries a
    /// live document token (and, for dedicated workers, a bound worker token).
    fn trusted_security_state(&self, request: &Request) -> Option<TrustedSecurityState<'_>> {
        let client = request.client.as_ref()?;
        let document_token = client.network_document_token?;
        let (_, document) = self.document_owner(request, client)?;
        match client.network_worker_token {
            None => Some(TrustedSecurityState::Document(document)),
            Some(worker_token) => {
                if let Some(worker) = self.dedicated_workers.get(&worker_token) {
                    if worker.document != document_token {
                        return None;
                    }
                    Some(TrustedSecurityState::DedicatedWorker { document, worker })
                } else if request.destination == net_traits::request::Destination::Worker {
                    // The initial dedicated worker script request is authorized
                    // under the creator document policy until its response
                    // headers are parsed into a dedicated worker context.
                    Some(TrustedSecurityState::InitialDedicatedWorker(document))
                } else {
                    None
                }
            },
        }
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
        let requested_policy = if matches!(state, TrustedSecurityState::InitialDedicatedWorker(_)) {
            request.policy_container.policy_container().cloned()
        } else {
            None
        };
        let mut effective_policy = state.policy_container().clone();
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
            client.policy_container = trusted_policy.clone();
            client.has_trustworthy_ancestor_origin =
                state.document().has_trustworthy_ancestor_origin;
            client.insecure_requests_policy = state.insecure_requests_policy();
            client.is_nested_browsing_context = state.document().is_nested_browsing_context;
        }
        let Some(trusted_source) = state.referrer_source().cloned() else {
            request.referrer = net_traits::request::Referrer::NoReferrer;
            return;
        };
        if !matches!(request.referrer, net_traits::request::Referrer::NoReferrer) {
            request.referrer = net_traits::request::Referrer::ReferrerUrl(trusted_source.clone());
        }
        let target = request.current_url().clone();
        let (base_policy, requested_policy) = match state {
            TrustedSecurityState::DedicatedWorker { document, .. } => {
                let document_policy = document.policy_container.get_referrer_policy();
                let worker_policy = trusted_policy.get_referrer_policy();
                let document_referrer = crate::http_loader::determine_requests_referrer(
                    document_policy,
                    trusted_source.clone(),
                    target.clone(),
                );
                let worker_referrer = crate::http_loader::determine_requests_referrer(
                    worker_policy,
                    trusted_source.clone(),
                    target.clone(),
                );
                let base_policy = if referrer_is_no_more_wide(&worker_referrer, &document_referrer)
                {
                    worker_policy
                } else {
                    document_policy
                };
                let requested_policy =
                    if request.referrer_policy == net_traits::ReferrerPolicy::EmptyString {
                        base_policy
                    } else {
                        request.referrer_policy
                    };
                (base_policy, requested_policy)
            },
            _ => {
                let base_policy = trusted_policy.get_referrer_policy();
                let requested_policy =
                    if request.referrer_policy == net_traits::ReferrerPolicy::EmptyString {
                        requested_policy
                            .as_ref()
                            .map_or(base_policy, |policy| policy.get_referrer_policy())
                    } else {
                        request.referrer_policy
                    };
                (base_policy, requested_policy)
            },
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
        // browser-attested document and worker policy.
        let allowed = referrer_is_no_more_wide(&requested_referrer, &base_referrer);
        request.referrer_policy = if allowed {
            requested_policy
        } else {
            base_policy
        };
    }

    pub(crate) fn record_dedicated_worker_response(
        &mut self,
        request: &Request,
        response: &Response,
    ) {
        use net_traits::request::Destination;

        if request.destination != Destination::Worker || response.is_network_error() {
            return;
        }
        let Some(client) = request.client.as_ref() else {
            return;
        };
        let (Some(document_token), Some(worker_token)) =
            (client.network_document_token, client.network_worker_token)
        else {
            return;
        };
        if self
            .dedicated_workers
            .get(&worker_token)
            .is_some_and(|worker| worker.document != document_token)
        {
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
        let actual = response.actual_response();
        let final_url = actual
            .url()
            .cloned()
            .unwrap_or_else(|| request.current_url().clone());
        let headers = &actual.headers;
        let (policy_container, insecure_requests_policy) = if final_url.is_local_scheme() {
            (
                document_context.policy_container.clone(),
                document_context.insecure_requests_policy,
            )
        } else {
            let response_csp =
                net_traits::policy_container::parse_csp_list_from_metadata(Some(headers));
            let csp_list = combine_csp_lists(
                document_context.policy_container.csp_list.as_ref(),
                response_csp.as_ref(),
            );
            let response_permissions = net_traits::policy_container::PermissionsPolicy::from_headers(
                Some(headers),
                &final_url,
            );
            let referrer_policy =
                net_traits::ReferrerPolicy::from(headers.typed_get::<ReferrerPolicyHeader>());
            let response_upgrades_insecure_requests = response_csp.as_ref().is_some_and(|list| {
                list.0.iter().any(|policy| {
                    policy.disposition == csp::PolicyDisposition::Enforce
                        && policy.contains_a_directive_whose_name_is("upgrade-insecure-requests")
                })
            });
            let insecure_requests_policy = if response_upgrades_insecure_requests {
                net_traits::request::InsecureRequestsPolicy::Upgrade
            } else {
                document_context.insecure_requests_policy
            };
            (
                net_traits::policy_container::PolicyContainer {
                    csp_list,
                    embedder_policy: document_context.policy_container.embedder_policy.clone(),
                    referrer_policy,
                    permissions_policy: document_context
                        .policy_container
                        .permissions_policy
                        .intersect(&response_permissions),
                },
                insecure_requests_policy,
            )
        };
        self.dedicated_workers.insert(
            worker_token,
            DedicatedWorkerContext {
                document: document_token,
                policy_container,
                insecure_requests_policy,
                referrer_source: Some(final_url),
            },
        );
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
            } else if request
                .client
                .as_ref()
                .is_some_and(|client| client.network_document_token.is_some())
                && !request.has_valid_keepalive_authorization()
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
        } else if request
            .client
            .as_ref()
            .is_some_and(|client| client.network_document_token.is_some())
            && !request.has_valid_keepalive_authorization()
        {
            return false;
        }
        true
    }

    pub(crate) fn set_worker(
        &mut self,
        token: NetworkWorkerToken,
        context: Option<NetworkClientContext>,
    ) {
        if let Some(context) = context {
            self.workers.insert(token, context);
        } else {
            self.worker_navigations
                .retain(|_, (worker, _, _)| *worker != token);
            self.workers.remove(&token);
        }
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

    pub(crate) fn revoke(&mut self, token: NetworkDocumentToken) {
        self.file_documents.remove(&token);
        self.controllers.remove(&token);
        self.dedicated_workers
            .retain(|_, worker| worker.document != token);
        self.documents.remove(&token);
        self.entries.retain(|_, entry| entry.document != token);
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
        response.headers.insert(
            "referrer-policy",
            HeaderValue::from_static("no-referrer"),
        );
        response.headers.insert(
            "permissions-policy",
            HeaderValue::from_static("geolocation=()"),
        );
        store.record_dedicated_worker_response(&script_request, &response);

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
        let reservation = totals
            .reserve(key, MAX_KEEPALIVE_BYTES - 1)
            .unwrap();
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
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site),
        };
        let make_request = |client: Option<RequestClient>,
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
