/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use content_security_policy::PolicyDisposition;
use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use embedder_traits::{AnimationState, FocusSequenceNumber};
use layout_api::ScriptThreadFactory;
use log::{debug, warn};
use net_traits::pub_domains::Site;
use net_traits::request::{BackpressureMode, RequestBuilder, RequestId};
use net_traits::{
    CoreResourceMsg, CoreResourceThread, FetchChannels, FetchResponseMsg, NavigationHandoff,
    NavigationObserver, NavigationReady, NavigationResponse, NetworkError, ResourceFetchTiming,
    ResourceTimingType,
};
use paint_api::{CompositionPipeline, PaintMessage, PaintProxy};
use rustc_hash::FxHashSet;
use script_traits::{
    DiscardBrowsingContext, DocumentActivity, NewPipelineInfo, ScriptThreadMessage,
};
use servo_base::generic_channel::{self, GenericCallback, GenericReceiver, SendError};
use servo_base::id::{BrowsingContextId, PipelineId, WebViewId, WorkerId};
use servo_constellation_traits::{LoadData, LoadOrigin, ServiceWorkerManagerFactory};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::webstorage_thread::{WebStorageArea, WebStorageType};

use crate::Constellation;
use crate::event_loop::EventLoop;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DocumentStorageKey {
    pub(crate) is_private: bool,
    pub(crate) origin: ImmutableOrigin,
    pub(crate) top_level_site: Site,
    /// The document or at least one ancestor is cross-site with the top-level document.
    pub(crate) cross_site: bool,
}

impl DocumentStorageKey {
    pub(crate) fn site_names(&self) -> Vec<String> {
        [Site::from_origin(&self.origin), self.top_level_site.clone()]
            .into_iter()
            .filter_map(|site| match site {
                Site::Tuple { host, .. } => Some(host.to_string()),
                Site::Opaque(_) => None,
            })
            .collect()
    }

    pub(crate) fn network_context(&self) -> net_traits::request::NetworkClientContext {
        net_traits::request::NetworkClientContext {
            origin: self.origin.clone(),
            top_level_site: self.top_level_site.clone(),
            cross_site: self.cross_site,
        }
    }

    pub(crate) fn cookie_registration_key(
        &self,
        scope: ServoUrl,
        registration: servo_base::id::ServiceWorkerRegistrationId,
    ) -> net_traits::CookieRegistrationKey {
        net_traits::CookieRegistrationKey {
            scope,
            registration,
            top_level_site: self.top_level_site.clone(),
            cross_site: self.cross_site,
        }
    }

    pub(crate) fn web_storage_area(&self, storage: WebStorageType) -> Option<WebStorageArea> {
        if matches!(self.origin, ImmutableOrigin::Opaque(_)) {
            return None;
        }
        Some(WebStorageArea {
            origin: self.origin.clone(),
            top_level_site: (storage == WebStorageType::Local && self.cross_site)
                .then(|| self.top_level_site.clone()),
        })
    }
}

pub(crate) struct ServiceWorkerAncestors {
    top_level_site: Site,
    cross_site: bool,
    trustworthy: bool,
}

/// Navigation authority and the embedding site's snapshot for this document.
pub(crate) struct ServiceWorkerDocument {
    is_private: bool,
    navigation_origin: Option<ImmutableOrigin>,
    pub(crate) inherited_cookie_url: Option<ServoUrl>,
    pub(crate) committed_origin: Option<ImmutableOrigin>,
    pub(crate) capture_policy: net_traits::CapturePolicy,
    /// Intersected Permissions-Policy from the response header and any
    /// inherited iframe policy for the document currently owned by this
    /// pipeline.
    pub(crate) permissions_policy: net_traits::policy_container::PermissionsPolicy,
    /// Browser-parsed response policy container (CSP, referrer policy, and
    /// response Permissions-Policy) for the committed network document.
    pub(crate) response_policy_container: Option<net_traits::policy_container::PolicyContainer>,
    /// Browser-approved insecure-requests policy inherited by this document
    /// from its parent or creator.
    pub(crate) inherited_insecure_requests_policy: net_traits::request::InsecureRequestsPolicy,
    /// Effective browser-approved insecure-requests policy for this document.
    pub(crate) insecure_requests_policy: net_traits::request::InsecureRequestsPolicy,
    closed: bool,
    ancestors: Option<ServiceWorkerAncestors>,
    pub(crate) partition: Option<DocumentStorageKey>,
}

impl ServiceWorkerDocument {
    pub(crate) fn new(
        load: &LoadData,
        creator: Option<&ImmutableOrigin>,
        ancestors: Option<ServiceWorkerAncestors>,
        is_private: bool,
    ) -> Self {
        let navigation_origin = if load
            .creation_sandboxing_flag_set
            .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG)
        {
            None
        } else if load.js_eval_result.is_none() && matches!(load.url.scheme(), "https" | "http") {
            Some(load.url.origin())
        } else if (load.url.matches_about_blank() || load.url.matches_about_srcdoc())
            && let LoadOrigin::Script(snapshot) = &load.load_origin
        {
            creator
                .filter(|origin| *origin == snapshot.immutable())
                .cloned()
        } else {
            None
        };
        Self {
            is_private,
            navigation_origin,
            inherited_cookie_url: None,
            committed_origin: None,
            capture_policy: Default::default(),
            permissions_policy: Default::default(),
            response_policy_container: None,
            inherited_insecure_requests_policy: load
                .inherited_insecure_requests_policy
                .unwrap_or(net_traits::request::InsecureRequestsPolicy::DoNotUpgrade),
            insecure_requests_policy: load
                .inherited_insecure_requests_policy
                .unwrap_or(net_traits::request::InsecureRequestsPolicy::DoNotUpgrade),
            closed: false,
            ancestors,
            partition: None,
        }
    }

    pub(crate) fn commit(&mut self, origin: &ImmutableOrigin, is_top_level: bool) {
        if !self.begin_commit(origin) {
            return;
        }
        if self.navigation_origin.as_ref() != Some(origin) {
            return;
        }
        self.confirm_origin(origin, is_top_level);
    }

    fn commit_network(
        &mut self,
        origin: &ImmutableOrigin,
        reported_url: Option<&ServoUrl>,
        response: Option<&NavigationResponse>,
        is_top_level: bool,
    ) {
        if !self.begin_commit(origin) {
            return;
        }
        let (Some(initial), Some(response)) = (&self.navigation_origin, response) else {
            return;
        };
        // The independently observed response must belong to the site assigned to this renderer.
        if response.origin_sandboxed
            || Some(&response.url) != reported_url
            || response.url.origin() != *origin
            || Site::from_origin(initial) != Site::from_origin(origin)
        {
            return;
        }
        self.confirm_origin(origin, is_top_level);
        if is_top_level && self.committed_origin.is_some() {
            self.capture_policy = response.capture_policy;
        }
        self.permissions_policy = response.permissions_policy.clone();
        self.response_policy_container = Some(net_traits::policy_container::PolicyContainer {
            csp_list: response.csp_list.clone(),
            embedder_policy: Default::default(),
            referrer_policy: response.referrer_policy,
            permissions_policy: response.permissions_policy.clone(),
        });
        let response_upgrades_insecure_requests = response.csp_list.as_ref().is_some_and(|list| {
            list.0.iter().any(|policy| {
                policy.disposition == PolicyDisposition::Enforce
                    && policy.contains_a_directive_whose_name_is("upgrade-insecure-requests")
            })
        });
        self.insecure_requests_policy = if response_upgrades_insecure_requests {
            net_traits::request::InsecureRequestsPolicy::Upgrade
        } else {
            self.inherited_insecure_requests_policy
        };
    }

    fn begin_commit(&mut self, reported: &ImmutableOrigin) -> bool {
        if self.closed {
            return false;
        }
        self.partition = None;
        self.capture_policy = Default::default();
        self.permissions_policy = Default::default();
        self.response_policy_container = None;
        self.insecure_requests_policy = self.inherited_insecure_requests_policy;
        self.committed_origin =
            matches!(reported, ImmutableOrigin::Opaque(_)).then(ImmutableOrigin::new_opaque);
        true
    }

    fn revoke(&mut self) {
        self.closed = true;
        self.capture_policy = Default::default();
        self.permissions_policy = Default::default();
        self.response_policy_container = None;
        self.insecure_requests_policy = self.inherited_insecure_requests_policy;
        self.committed_origin = None;
        self.partition = None;
    }

    fn confirm_origin(&mut self, origin: &ImmutableOrigin, is_top_level: bool) {
        self.committed_origin = Some(origin.clone());
        let site = Site::from_origin(origin);
        let (top_level_site, cross_site) = if is_top_level {
            (site, false)
        } else if let Some(ancestors) = &self.ancestors {
            (
                ancestors.top_level_site.clone(),
                ancestors.cross_site || ancestors.top_level_site != site,
            )
        } else {
            return;
        };
        self.partition = Some(DocumentStorageKey {
            is_private: self.is_private,
            origin: origin.clone(),
            top_level_site,
            cross_site,
        });
    }

    pub(crate) fn network_client_context(
        &self,
    ) -> Option<net_traits::request::NetworkClientContext> {
        if let Some(partition) = &self.partition {
            return Some(partition.network_context());
        }
        let origin = self.committed_origin.as_ref()?;
        if origin.is_tuple() {
            return None;
        }
        Some(net_traits::request::NetworkClientContext {
            origin: origin.clone(),
            top_level_site: Site::from_origin(origin),
            cross_site: true,
        })
    }

    pub(crate) fn navigation_cookie_partition(&self) -> Option<net_traits::CookiePartitionKey> {
        let parent = self.ancestors.as_ref()?;
        net_traits::CookiePartitionKey::new(&parent.top_level_site, parent.cross_site)
    }

    pub(crate) fn navigation_partition(&self, nested: bool) -> Option<Site> {
        nested.then(|| {
            self.ancestors.as_ref().map_or_else(
                || Site::Opaque(ImmutableOrigin::new_opaque()),
                |parent| parent.top_level_site.clone(),
            )
        })
    }

    pub(crate) fn storage_key_for_origin(
        &self,
        origin: &ImmutableOrigin,
    ) -> Option<&DocumentStorageKey> {
        self.partition.as_ref().filter(|key| &key.origin == origin)
    }

    pub(crate) fn ancestors_are_trustworthy(&self) -> bool {
        self.ancestors
            .as_ref()
            .is_none_or(|ancestor| ancestor.trustworthy)
    }

    pub(crate) fn registration_partition(&self) -> Option<&DocumentStorageKey> {
        self.partition.as_ref().filter(|partition| {
            partition.origin.is_potentially_trustworthy() && self.ancestors_are_trustworthy()
        })
    }

    pub(crate) fn child_ancestry(&self) -> Option<ServiceWorkerAncestors> {
        if let Some(partition) = &self.partition {
            Some(ServiceWorkerAncestors {
                top_level_site: partition.top_level_site.clone(),
                cross_site: partition.cross_site,
                trustworthy: self.registration_partition().is_some(),
            })
        } else {
            self.ancestors
                .as_ref()
                .map(|ancestors| ServiceWorkerAncestors {
                    top_level_site: ancestors.top_level_site.clone(),
                    cross_site: true,
                    trustworthy: false,
                })
        }
    }
}

/// One network fetch and one renderer binding for the entire navigation, including redirects.
pub(crate) struct BrowserNavigation {
    pub(crate) cross_site_for_cookies: bool,
    pub(crate) direct_local: Option<(ImmutableOrigin, Vec<std::net::SocketAddr>)>,
    pub(crate) id: RequestId,
    network: CoreResourceThread,
    binding: Option<GenericCallback<GenericCallback<FetchResponseMsg>>>,
    observation: Option<GenericReceiver<NavigationResponse>>,
    closed: bool,
}

impl BrowserNavigation {
    pub(crate) fn begin(
        mut request: RequestBuilder,
        network: CoreResourceThread,
        ancestors: Vec<ImmutableOrigin>,
        target_sandbox_flags: SandboxingFlagSet,
        ready: GenericCallback<NavigationReady>,
    ) -> Result<Self, SendError> {
        let (sender, observation) = generic_channel::channel().ok_or(SendError::Disconnected)?;
        let id = request.id;
        // HTTP may read one chunk while the browser starts the final renderer. Integrity
        // validation consumes the entire body independently before selecting a renderer.
        if request.integrity_metadata.is_empty() {
            request.backpressure_mode = BackpressureMode::Controlled { initial_bytes: 0 };
        }
        let observer = NavigationObserver {
            sender,
            handoff: Some(NavigationHandoff::new(ready)),
            ancestors,
            target_sandbox_flags,
        };
        let pre_headers = GenericCallback::new(|_| {})?;
        network.send(CoreResourceMsg::Fetch(
            Box::new(request),
            FetchChannels::ResponseMsg(pre_headers, Some(observer)),
        ))?;
        Ok(Self {
            id,
            network,
            binding: None,
            observation: Some(observation),
            direct_local: None,
            cross_site_for_cookies: true,
            closed: false,
        })
    }

    pub(crate) fn select(&mut self, ready: NavigationReady) {
        self.binding = Some(ready.bind);
    }

    pub(crate) fn start(&mut self, id: RequestId, callback: GenericCallback<FetchResponseMsg>) {
        if id != self.id || self.closed {
            return;
        }
        let Some(binding) = self.binding.take() else {
            return;
        };
        if binding.send(callback.clone()).is_ok() {
            let _ = self
                .network
                .send(CoreResourceMsg::SetResponseBackpressure(id, u64::MAX));
        } else {
            let _ = callback.send(FetchResponseMsg::ProcessResponse(
                id,
                Err(NetworkError::ConnectionFailure),
            ));
            let _ = callback.send(FetchResponseMsg::ProcessResponseEOF(
                id,
                Err(NetworkError::ConnectionFailure),
                ResourceFetchTiming::new(ResourceTimingType::Navigation),
            ));
        }
    }

    fn take_response(&mut self) -> Option<NavigationResponse> {
        if self.closed {
            return None;
        }
        let observation = self.observation.take().and_then(|rx| rx.try_recv().ok());
        self.cross_site_for_cookies = observation
            .as_ref()
            .is_none_or(|response| response.cross_site_for_cookies);
        if observation.as_ref().is_none_or(|response| {
            response.redirected
                || response.origin_sandboxed
                || self
                    .direct_local
                    .as_ref()
                    .is_none_or(|(origin, _)| origin != &response.url.origin())
        }) {
            self.direct_local = None;
        }
        observation
    }

    pub(crate) fn close(&mut self) {
        if !self.closed {
            let _ = self.network.send(CoreResourceMsg::Cancel(vec![self.id]));
        }
        self.binding = None;
        self.direct_local = None;
        self.observation = None;
        self.closed = true;
    }
}

impl Drop for BrowserNavigation {
    fn drop(&mut self) {
        self.close();
    }
}

/// The network already owns the HTTP request. Only document creation state is
/// needed by the renderer. In particular, document.referrer comes from the response.
fn http_document_load(
    load: &LoadData,
    destination: &ServoUrl,
    same_origin_parent: bool,
) -> LoadData {
    let url = if matches!(destination.scheme(), "http" | "https") {
        destination
    } else {
        &load.url
    };
    let mut document = LoadData::new_for_new_unrelated_webview(url.clone());
    document.history_navigation = load.history_navigation;
    document.creation_sandboxing_flag_set = load.creation_sandboxing_flag_set;
    document.inherited_secure_context = load.inherited_secure_context;
    document.inherited_insecure_requests_policy = load.inherited_insecure_requests_policy;
    document.inherited_upgrade_insecure_navigations_set =
        load.inherited_upgrade_insecure_navigations_set.clone();
    document.has_trustworthy_ancestor_origin = load.has_trustworthy_ancestor_origin;
    // Preserve the inherited Permissions-Policy container so the renderer can
    // intersect it with the response header instead of treating the final
    // response as an unrestricted top-level policy.
    document.policy_container = load.policy_container.clone();
    if same_origin_parent {
        document.container_document_encoding = load.container_document_encoding;
    }
    document
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum InternalPage {
    Display,
    Privileged,
}

/// A `Pipeline` is the constellation's view of a `Window`. Each pipeline has an event loop
/// (executed by a script thread). A script thread may be responsible for many pipelines.
pub struct Pipeline {
    pub(crate) selection_group:
        Option<std::rc::Weak<std::cell::RefCell<crate::constellation::BrowsingContextGroup>>>,
    pub(crate) opener_policy: net_traits::OpenerPolicy,
    pub(crate) cookie_creation_url: Option<ServoUrl>,
    pub(crate) network_document_token: Option<net_traits::request::NetworkDocumentToken>,
    pub(crate) page_metadata_token: Option<net_traits::request::PageMetadataToken>,
    pub(crate) internal_page: Option<InternalPage>,
    pub(crate) committed_file_navigation: Option<RequestId>,
    pub(crate) controller_manager: Option<
        servo_base::generic_channel::GenericSender<servo_constellation_traits::ServiceWorkerMsg>,
    >,
    /// The ID of the pipeline.
    pub id: PipelineId,

    /// The ID of the browsing context that contains this Pipeline.
    pub browsing_context_id: BrowsingContextId,

    /// The [`WebViewId`] of the `WebView` that contains this Pipeline.
    pub webview_id: WebViewId,

    pub opener: Option<BrowsingContextId>,

    /// Effective opener policy inherited by an auxiliary (popup) browsing
    /// context. This is preserved across popup navigations so a popup cannot
    /// widen the policy of its creator.
    pub(crate) inherited_permissions_policy:
        Option<net_traits::policy_container::PermissionsPolicy>,

    /// The event loop handling this pipeline.
    pub event_loop: Rc<EventLoop>,

    /// A channel to `Paint`.
    pub paint_proxy: PaintProxy,

    /// The most recently loaded URL in this pipeline.
    /// Note that this URL can change, for example if the page navigates
    /// to a hash URL.
    pub url: ServoUrl,

    /// Whether this pipeline is currently running animations. Pipelines that are running
    /// animations cause composites to be continually scheduled.
    pub animation_state: AnimationState,

    /// Whether the document for this pipeline has active animation frame callbacks.
    pub document_callbacks_active: bool,

    /// Workers in this pipeline with active animation frame callbacks.
    pub worker_callbacks_active: FxHashSet<WorkerId>,

    /// The last aggregate animation-callback state sent to Paint.
    pub last_callbacks_active_sent_to_paint: bool,

    /// The child browsing contexts of this pipeline (these are iframes in the document).
    pub children: Vec<BrowsingContextId>,

    /// The Load Data used to create this pipeline.
    pub load_data: LoadData,

    pub(crate) service_worker_document: ServiceWorkerDocument,
    pub(crate) navigation: Option<BrowserNavigation>,

    /// The active history state for this pipeline.
    pub(crate) history_owner: Rc<()>,
    pub history_state: Option<Rc<crate::session_history::StoredHistoryState>>,

    /// Has this pipeline received a notification that it is completely loaded?
    pub completely_loaded: bool,

    /// Has this pipeline reported the end of its load? (No matter aborted or not)
    pub load_finished: bool,

    /// The title of this pipeline's document.
    pub title: Option<String>,
    pub favicon: Option<embedder_traits::Image>,

    /// The [`FocusSequenceNumber`] of this [`Pipeline`].
    pub focus_sequence: FocusSequenceNumber,

    /// Whether or not this [`Pipeline`] has an actively loading/loaded document. When there is
    /// no active document, the [`Pipeline`] will never be unthrottled. Throttled pipelines do
    /// not update animations and their timers are slowed.
    has_active_document: bool,
}

impl Pipeline {
    pub(crate) fn is_closing(&self) -> bool {
        self.service_worker_document.closed
    }

    /// Browser-effective policy container for network requests made by this
    /// document. A missing inherited container on a nested pipeline fails
    /// closed; a fresh top-level navigation keeps the default container.
    pub(crate) fn effective_policy_container(
        &self,
    ) -> net_traits::policy_container::PolicyContainer {
        let nested = self.browsing_context_id != self.webview_id;
        let mut container = match self.load_data.policy_container.as_ref() {
            Some(container) => (**container).clone(),
            None if nested => net_traits::policy_container::PolicyContainer::deny_all_permissions(),
            None => net_traits::policy_container::PolicyContainer::default(),
        };
        if let Some(response) = &self.service_worker_document.response_policy_container {
            container.csp_list = response.csp_list.clone();
            container.embedder_policy = response.embedder_policy.clone();
            container.referrer_policy = response.referrer_policy;
            container.permissions_policy = container
                .permissions_policy
                .intersect(&response.permissions_policy);
        }
        if container.referrer_policy == net_traits::ReferrerPolicy::EmptyString {
            container.referrer_policy = net_traits::ReferrerPolicy::default();
        }
        container
    }

    pub(crate) fn cookie_url(&self) -> Option<&ServoUrl> {
        (matches!(self.url.scheme(), "http" | "https" | "ftp")
            && self.service_worker_document.committed_origin.as_ref() == Some(&self.url.origin()))
        .then_some(&self.url)
    }

    pub(crate) fn close_navigation(&mut self) {
        self.service_worker_document.revoke();
        if let Some(navigation) = &mut self.navigation {
            navigation.close();
        }
    }

    pub(crate) fn document_created(
        &mut self,
        origin: &ImmutableOrigin,
        reported_url: Option<ServoUrl>,
        request_id: Option<RequestId>,
        internal_page: Option<InternalPage>,
    ) -> bool {
        if self.service_worker_document.closed {
            return false;
        }
        let top_level = self.browsing_context_id == self.webview_id;
        if let Some(nav) = &mut self.navigation {
            if Some(nav.id) != request_id || nav.closed || nav.observation.is_none() {
                return false;
            }
            let observation = nav.take_response();
            self.committed_file_navigation = observation
                .as_ref()
                .filter(|response| {
                    self.load_data.url.scheme() == "file"
                        && self.load_data.creation_sandboxing_flag_set.is_empty()
                        && !response.origin_sandboxed
                        && !response.redirected
                        && response
                            .url
                            .is_equal_excluding_fragments(&self.load_data.url)
                        && reported_url
                            .as_ref()
                            .is_some_and(|url| url.is_equal_excluding_fragments(&response.url))
                })
                .map(|_| nav.id);
            self.internal_page = internal_page.filter(|_| {
                top_level
                    && self.load_data.creation_sandboxing_flag_set.is_empty()
                    && self.load_data.js_eval_result.is_none()
                    && observation.as_ref().is_some_and(|response| {
                        !response.origin_sandboxed
                            && !response.redirected
                            && response
                                .url
                                .is_equal_excluding_fragments(&self.load_data.url)
                            && reported_url
                                .as_ref()
                                .is_some_and(|url| url.is_equal_excluding_fragments(&response.url))
                    })
            });
            self.service_worker_document.commit_network(
                origin,
                reported_url.as_ref(),
                observation.as_ref(),
                top_level,
            );
            if let Some(response) = observation {
                self.url = response.url;
            }
        } else {
            self.internal_page = None;
            self.committed_file_navigation = None;
            self.service_worker_document.commit(origin, top_level);
            if let Some(url) = reported_url
                && self.url.is_equal_excluding_fragments(&url)
            {
                self.url = url;
            }
        }
        self.cookie_creation_url = self.cookie_url().cloned().or_else(|| {
            let document = &self.service_worker_document;
            document
                .inherited_cookie_url
                .as_ref()
                .filter(|url| {
                    (self.url.matches_about_blank() || self.url.matches_about_srcdoc())
                        && document.committed_origin.as_ref() == Some(&url.origin())
                })
                .cloned()
        });
        self.history_owner = Rc::new(());
        true
    }

    /// Possibly starts a script thread, in a new process if requested.
    pub(crate) fn spawn<STF: ScriptThreadFactory, SWF: ServiceWorkerManagerFactory>(
        mut new_pipeline_info: NewPipelineInfo,
        event_loop: Rc<EventLoop>,
        constellation: &Constellation<STF, SWF>,
        webview_hidden: bool,
        selected: Option<(BrowserNavigation, ServoUrl, bool)>,
    ) -> Result<Self, SendError> {
        let service_worker_document = constellation.service_worker_document(
            &new_pipeline_info.load_data,
            new_pipeline_info.parent_info,
            new_pipeline_info.parent_info,
            event_loop.is_private(),
        );
        let mut document = service_worker_document;
        let original_load = if let Some((ref navigation, ref destination, isolate)) = selected {
            new_pipeline_info.navigation_request = Some(navigation.id);
            let same_origin_parent = !isolate
                && new_pipeline_info
                    .parent_info
                    .and_then(|id| constellation.committed_document_origin(id))
                    .is_some_and(|origin| *origin == destination.origin());
            let renderer_load = http_document_load(
                &new_pipeline_info.load_data,
                destination,
                same_origin_parent,
            );
            // An origin may be granted only within the site selected by the network.
            if isolate {
                document.navigation_origin = None;
            } else if document.navigation_origin.is_some()
                || (destination.scheme() == "blob"
                    && new_pipeline_info.load_data.url == *destination
                    && new_pipeline_info.load_data.js_eval_result.is_none()
                    && !new_pipeline_info
                        .load_data
                        .creation_sandboxing_flag_set
                        .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG))
            {
                document.navigation_origin = Some(destination.origin());
            }
            std::mem::replace(&mut new_pipeline_info.load_data, renderer_load)
        } else {
            new_pipeline_info.load_data.clone()
        };
        let mut pipeline = Self::new_already_spawned(
            new_pipeline_info.new_pipeline_id,
            new_pipeline_info.browsing_context_id,
            new_pipeline_info.webview_state.id,
            new_pipeline_info.opener,
            event_loop,
            constellation.paint_proxy.clone(),
            webview_hidden,
            original_load,
            document,
        );
        pipeline.url = new_pipeline_info.load_data.url.clone();
        pipeline.navigation = selected.map(|(navigation, _, _)| navigation);
        pipeline
            .event_loop
            .send(ScriptThreadMessage::SpawnPipeline(new_pipeline_info))?;
        Ok(pipeline)
    }

    /// Creates a new `Pipeline`, after it has been spawned in its [`EventLoop`].
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new_already_spawned(
        id: PipelineId,
        browsing_context_id: BrowsingContextId,
        webview_id: WebViewId,
        opener: Option<BrowsingContextId>,
        event_loop: Rc<EventLoop>,
        paint_proxy: PaintProxy,
        webview_hidden: bool,
        load_data: LoadData,
        service_worker_document: ServiceWorkerDocument,
    ) -> Self {
        let pipeline = Self {
            id,
            browsing_context_id,
            webview_id,
            opener,
            inherited_permissions_policy: None,
            event_loop,
            paint_proxy,
            url: load_data.url.clone(),
            service_worker_document,
            selection_group: None,
            opener_policy: Default::default(),
            navigation: None,
            children: vec![],
            animation_state: AnimationState::NoAnimationsPresent,
            document_callbacks_active: false,
            worker_callbacks_active: FxHashSet::default(),
            last_callbacks_active_sent_to_paint: false,
            load_data,
            history_owner: Rc::new(()),
            network_document_token: None,
            page_metadata_token: None,
            internal_page: None,
            committed_file_navigation: None,
            controller_manager: None,
            cookie_creation_url: None,
            history_state: None,
            completely_loaded: false,
            load_finished: false,
            title: None,
            favicon: None,
            focus_sequence: FocusSequenceNumber::default(),
            // Assume that every new Pipeline has an active document until told otherwise.
            has_active_document: true,
        };

        if webview_hidden {
            pipeline.send_throttle_messages(true);
        }

        pipeline
    }

    /// Let the `ScriptThread` for this [`Pipeline`] know that it has exited. If the `ScriptThread` hasn't
    /// panicked and is still alive, it will send a `PipelineExited` message back to the `Constellation`
    /// when it finishes cleaning up.
    ///
    /// Returns `true` if the channel is still alive or `false` otherwise.
    pub fn send_exit_message_to_script(&self, discard_bc: DiscardBrowsingContext) -> bool {
        debug!("{:?} Sending exit message to script", self.id);

        // Script thread handles shutting down layout, and layout handles shutting down the painter.
        // For now, if the script thread has failed, we give up on clean shutdown.
        let result = self
            .event_loop
            .send(ScriptThreadMessage::ExitPipeline(
                self.webview_id,
                self.id,
                discard_bc,
            ))
            .inspect_err(|error| warn!("Sending script exit message failed ({error})."));
        !matches!(result, Err(SendError::Disconnected))
    }

    /// Notify this pipeline of its activity.
    pub fn set_activity(&self, activity: DocumentActivity) {
        let msg = ScriptThreadMessage::SetDocumentActivity(self.id, activity);
        if let Err(e) = self.event_loop.send(msg) {
            warn!("Sending activity message failed ({}).", e);
        }
    }

    /// `Paint`'s view of a pipeline.
    pub fn to_sendable(&self) -> CompositionPipeline {
        CompositionPipeline {
            id: self.id,
            webview_id: self.webview_id,
        }
    }

    /// Add a new child browsing context.
    pub fn add_child(&mut self, browsing_context_id: BrowsingContextId) {
        self.children.push(browsing_context_id);
    }

    /// Remove a child browsing context.
    pub fn remove_child(&mut self, browsing_context_id: BrowsingContextId) {
        match self
            .children
            .iter()
            .position(|id| *id == browsing_context_id)
        {
            None => {
                warn!(
                    "Pipeline remove child already removed ({:?}).",
                    browsing_context_id
                )
            },
            Some(index) => {
                self.children.remove(index);
            },
        }
    }

    /// Set whether or not this [`Pipeline`] has an active document.
    pub(crate) fn set_has_active_document(&mut self, has_active_document: bool) {
        if self.has_active_document == has_active_document {
            return;
        }

        self.has_active_document = has_active_document;

        // If the active document has gone away, throttle the WebView.
        if !self.has_active_document {
            self.send_throttle_messages(true);
        }
    }

    /// Set whether this [`Pipeline`] is throttled or unthrottled. If the Pipeline
    /// does not have an active Document, it will not be unthrottled until it does.
    pub(crate) fn send_throttle_messages(&self, throttled: bool) {
        // Never unthrottle Pipelines that do not have an active Document.
        let throttled = !self.has_active_document || throttled;

        if let Err(error) = self
            .event_loop
            .send(ScriptThreadMessage::SetThrottled(self.id, throttled))
        {
            warn!("Sending SetThrottled to script failed ({error}).");
        }
        self.paint_proxy.send(PaintMessage::SetThrottled(
            self.webview_id,
            self.id,
            throttled,
        ));
    }
}

#[cfg(test)]
mod service_worker_partition_tests {
    use servo_url::MutableOrigin;

    use super::*;

    fn load(url: &str) -> LoadData {
        LoadData::new_for_new_unrelated_webview(ServoUrl::parse(url).expect("valid test URL"))
    }

    fn document(url: &str, parent: Option<&ServiceWorkerDocument>) -> ServiceWorkerDocument {
        let load = load(url);
        let mut document = ServiceWorkerDocument::new(
            &load,
            None,
            parent.and_then(ServiceWorkerDocument::child_ancestry),
            false,
        );
        document.commit(&load.url.origin(), parent.is_none());
        document
    }

    #[test]
    fn final_http_renderer_receives_document_creation_state_without_the_initiators_request() {
        let mut initial = load("https://source.test/private?query=one");
        initial.history_navigation = true;
        initial.referrer = net_traits::request::Referrer::ReferrerUrl(initial.url.clone());
        initial.headers.insert(
            "authorization",
            "fixture".parse().expect("valid header value"),
        );
        initial.data = Some(net_traits::request::create_request_body_with_content(
            "submitted".to_owned(),
        ));
        initial.policy_container = Some(Default::default());
        initial.about_base_url = Some(initial.url.clone());
        initial.srcdoc = "source text".to_owned();
        initial.crash = Some("internal details".to_owned());
        let destination = ServoUrl::parse("https://destination.test/page").expect("valid test URL");
        let delivered = http_document_load(&initial, &destination, false);
        assert!(delivered.history_navigation);
        assert_eq!(delivered.url, destination);
        assert!(delivered.headers.is_empty() && delivered.data.is_none());
        assert!(matches!(
            delivered.referrer,
            net_traits::request::Referrer::NoReferrer
        ));
        assert!(delivered.about_base_url.is_none());
        assert!(
            delivered.policy_container.is_some(),
            "inherited Permissions-Policy must survive navigation delivery"
        );
        assert!(delivered.srcdoc.is_empty() && delivered.crash.is_none());
        assert!(initial.headers.contains_key("authorization") && initial.data.is_some());
    }

    #[test]
    fn same_origin_frame_registrations_are_scoped_to_the_embedding_site() {
        let first = document("https://shop.example.org", None);
        let same_site = document("https://news.example.org:8443", None);
        let other_site = document("https://example.net", None);
        let other_scheme = document("http://shop.example.org", None);
        let frame = |parent| {
            document("https://widget.example.com", Some(parent))
                .partition
                .expect("document has a storage partition")
        };
        assert_eq!(frame(&first), frame(&same_site));
        assert_ne!(frame(&first), frame(&other_site));
        assert_ne!(frame(&first), frame(&other_scheme));
        let other_port = document("https://widget.example.com:8443", Some(&first));
        assert_ne!(
            frame(&first),
            other_port
                .partition
                .expect("document has a storage partition")
        );
    }

    #[test]
    fn cross_site_and_opaque_ancestors_separate_nested_same_origin_documents() {
        let top = document("https://example.org", None);
        let local = document("https://cdn.example.org", Some(&top));
        let foreign = document("https://example.net", Some(&top));
        let mut opaque = document("https://cdn.example.org", Some(&top));
        opaque.commit(&ImmutableOrigin::new_opaque(), false);
        let inner = |parent| {
            document("https://example.org", Some(parent))
                .partition
                .expect("document has a storage partition")
        };
        assert_eq!(top.partition.as_ref(), Some(&inner(&local)));
        assert_ne!(inner(&local), inner(&foreign));
        assert_eq!(inner(&foreign), inner(&opaque));
        let nested = document("https://example.net", Some(&foreign));
        assert_eq!(inner(&foreign), inner(&nested));
    }

    #[test]
    fn web_storage_uses_the_legacy_area_only_in_a_first_party_chain() {
        let top = document("https://widget.example.org", None);
        let same = document("https://cdn.example.org", Some(&top));
        let cross = document("https://other.test", Some(&top));
        let area = |doc: &ServiceWorkerDocument, storage| {
            doc.partition
                .as_ref()
                .expect("document has a storage partition")
                .web_storage_area(storage)
                .expect("storage area for the document")
        };
        let direct = area(&top, WebStorageType::Local);
        assert!(direct.top_level_site.is_none());
        let nested = |parent| document("https://widget.example.org", Some(parent));
        assert_eq!(direct, area(&nested(&same), WebStorageType::Local));
        assert_ne!(direct, area(&nested(&cross), WebStorageType::Local));
        assert_eq!(direct, area(&nested(&cross), WebStorageType::Session));
        let shop = document("https://shop.test", None);
        let insecure = document("http://shop.test", None);
        assert_ne!(
            area(&nested(&shop), WebStorageType::Local),
            area(&nested(&insecure), WebStorageType::Local)
        );
        let mut stale = nested(&shop);
        assert!(
            stale
                .storage_key_for_origin(
                    &cross
                        .partition
                        .expect("document has a storage partition")
                        .origin
                )
                .is_none()
        );
        stale.revoke();
        assert!(stale.storage_key_for_origin(&direct.origin).is_none());
    }

    #[test]
    fn public_and_private_documents_do_not_share_registration_keys() {
        let load = load("https://example.org");
        let public = document("https://example.org", None);
        let mut private = ServiceWorkerDocument::new(&load, None, None, true);
        private.commit(&load.url.origin(), true);
        assert!(private.registration_partition().is_some());
        assert_ne!(
            private.registration_partition(),
            public.registration_partition()
        );
    }

    #[test]
    fn nested_registration_requires_a_trustworthy_chain() {
        let insecure_top = document("http://example.org", None);
        let middle = document("https://example.net", Some(&insecure_top));
        let inner = document("https://example.org", Some(&middle));
        assert!(middle.registration_partition().is_none());
        assert!(inner.registration_partition().is_none());
        let local = document("http://localhost", None);
        assert!(
            document("https://example.org", Some(&local))
                .registration_partition()
                .is_some()
        );
    }

    #[test]
    fn inherited_origin_requires_matching_creator_and_commit() {
        let creator = document("https://example.org", None);
        let origin = &creator
            .partition
            .as_ref()
            .expect("document has a storage partition")
            .origin;
        let foreign = load("https://example.net").url.origin();
        for url in ["about:blank", "about:srcdoc"] {
            let mut inherited = load(url);
            inherited.load_origin =
                LoadOrigin::Script(MutableOrigin::new(origin.clone()).snapshot());
            for (source, expected) in [(Some(origin), true), (None, false), (Some(&foreign), false)]
            {
                let mut doc = ServiceWorkerDocument::new(&inherited, source, None, false);
                assert!(doc.partition.is_none());
                doc.commit(origin, true);
                assert_eq!(doc.partition.is_some(), expected);
                doc.commit(&foreign, true);
                assert!(doc.partition.is_none());
            }
        }
    }

    #[test]
    fn network_commit_requires_the_final_response_and_the_preselected_site() {
        let load = load("https://example.org/start");
        let mut doc = ServiceWorkerDocument::new(&load, None, None, false);
        let final_url =
            ServoUrl::parse("https://www.example.org:8443/final").expect("valid test URL");
        let mut response = NavigationResponse {
            cross_site_for_cookies: false,
            redirected: false,
            url: final_url.clone(),
            origin_sandboxed: false,
            capture_policy: Default::default(),
            permissions_policy: Default::default(),
            csp_list: None,
            referrer_policy: Default::default(),
        };
        let origin = final_url.origin();
        doc.commit_network(&origin, Some(&final_url), Some(&response), true);
        assert_eq!(
            doc.registration_partition()
                .expect("document has a storage partition")
                .origin,
            origin
        );
        for (reported, reported_url, observation) in [
            (&origin, Some(&final_url), None),
            (&origin, Some(&load.url), Some(&response)),
            (&origin, None, Some(&response)),
            (&load.url.origin(), Some(&final_url), Some(&response)),
        ] {
            doc.commit_network(reported, reported_url, observation, true);
            assert!(doc.partition.is_none());
        }
        response.origin_sandboxed = true;
        doc.commit_network(&origin, Some(&final_url), Some(&response), true);
        assert!(doc.partition.is_none());
        for url in ["https://example.net/final", "http://example.org/final"] {
            let url = ServoUrl::parse(url).expect("valid test URL");
            response = NavigationResponse {
                cross_site_for_cookies: false,
                redirected: false,
                url: url.clone(),
                origin_sandboxed: false,
                capture_policy: Default::default(),
                permissions_policy: Default::default(),
                csp_list: None,
                referrer_policy: Default::default(),
            };
            doc.commit_network(&url.origin(), Some(&url), Some(&response), true);
            assert!(doc.partition.is_none());
        }
    }

    #[test]
    fn network_commit_records_and_resets_response_permissions_policy() {
        let load = load("https://example.org/start");
        let mut doc = ServiceWorkerDocument::new(&load, None, None, false);
        let url = ServoUrl::parse("https://example.org/final").expect("valid test URL");
        let origin = url.origin();
        let response = NavigationResponse {
            cross_site_for_cookies: false,
            redirected: false,
            url: url.clone(),
            origin_sandboxed: false,
            capture_policy: Default::default(),
            permissions_policy: net_traits::policy_container::PermissionsPolicy::deny_all(),
            csp_list: None,
            referrer_policy: Default::default(),
        };
        doc.commit_network(&origin, Some(&url), Some(&response), true);
        assert!(!doc.permissions_policy.allows("geolocation", &origin));
        assert!(!doc.permissions_policy.allows("camera", &origin));

        // A new commit clears the previous response policy before the next one is applied.
        doc.commit(&origin, true);
        assert!(doc.permissions_policy.allows("geolocation", &origin));
    }

    #[test]
    fn nested_network_navigation_uses_the_parent_site_or_a_fresh_opaque_partition() {
        let child = load("https://embedded.example/");
        let unknown = ServiceWorkerDocument::new(&child, None, None, false);
        assert!(unknown.navigation_cookie_partition().is_none());
        assert!(unknown.navigation_partition(false).is_none());
        assert!(matches!(
            unknown.navigation_partition(true),
            Some(Site::Opaque(_))
        ));
        assert_ne!(
            unknown.navigation_partition(true),
            unknown.navigation_partition(true)
        );
        let site = Site::from_origin(&load("https://shop.example/").url.origin());
        let parent = ServiceWorkerAncestors {
            top_level_site: site.clone(),
            cross_site: true,
            trustworthy: true,
        };
        let known = ServiceWorkerDocument::new(&child, None, Some(parent), false);
        assert_eq!(
            known.navigation_cookie_partition(),
            net_traits::CookiePartitionKey::new(&site, true)
        );
        assert_eq!(known.navigation_partition(true), Some(site));
    }

    #[test]
    fn window_messages_require_proof_before_attributing_a_tuple_origin() {
        let navigation = load("https://shop.example.org/");
        let origin = navigation.url.origin();
        let mut doc = ServiceWorkerDocument::new(&navigation, None, None, false);
        assert!(doc.committed_origin.is_none());
        doc.commit(&ImmutableOrigin::new_opaque(), true);
        assert!(matches!(
            doc.committed_origin,
            Some(ImmutableOrigin::Opaque(_))
        ));
        doc.commit(&origin, false);
        assert_eq!(doc.committed_origin.as_ref(), Some(&origin));
        assert!(doc.partition.is_none());
        doc.commit(&load("https://other.example.org/").url.origin(), true);
        assert!(doc.committed_origin.is_none());
        doc.revoke();
        doc.commit(&origin, true);
        assert!(doc.committed_origin.is_none());
    }

    #[test]
    fn direct_local_navigation_only_retains_the_observed_original_origin()
    -> Result<(), &'static str> {
        use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
        let url = ServoUrl::parse("http://localhost:8123/index").expect("valid test URL");
        for (final_url, redirected, sandboxed, retain) in [
            (Some(url.clone()), false, false, true),
            (Some(url.clone()), true, false, false),
            (Some(url.clone()), false, true, false),
            (
                Some(ServoUrl::parse("http://localhost:8124").expect("valid test URL")),
                false,
                false,
                false,
            ),
            (None, false, false, false),
        ] {
            let request = load(url.as_str()).navigation_request(
                TEST_WEBVIEW_ID,
                TEST_PIPELINE_ID,
                false,
                None,
            );
            let (network, messages) = generic_channel::channel().expect("create test channel");
            let ready = GenericCallback::new(|_| {}).expect("create test callback");
            let mut navigation = BrowserNavigation::begin(
                request,
                network,
                vec![],
                SandboxingFlagSet::empty(),
                ready,
            )
            .expect("start browser-owned navigation");
            navigation.direct_local = Some((
                url.origin(),
                vec!["127.0.0.1:8123".parse().expect("valid loopback address")],
            ));
            let Ok(CoreResourceMsg::Fetch(_, FetchChannels::ResponseMsg(_, Some(observer)))) =
                messages.try_recv()
            else {
                return Err("expected browser-owned navigation");
            };
            if let Some(url) = final_url {
                observer
                    .sender
                    .send(NavigationResponse {
                        cross_site_for_cookies: false,
                        url,
                        redirected,
                        origin_sandboxed: sandboxed,
                        capture_policy: Default::default(),
                        permissions_policy: Default::default(),
                        csp_list: None,
                        referrer_policy: Default::default(),
                    })
                    .expect("deliver navigation response");
            }
            let _ = navigation.take_response();
            assert_eq!(navigation.direct_local.is_some(), retain);
            navigation.close();
            assert!(navigation.direct_local.is_none());
        }
        Ok(())
    }

    #[test]
    fn navigation_capability_starts_once_and_is_revoked_at_close() -> Result<(), &'static str> {
        use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
        let request = load("https://example.org/").navigation_request(
            TEST_WEBVIEW_ID,
            TEST_PIPELINE_ID,
            false,
            None,
        );
        let id = request.id;
        let (network, messages) = generic_channel::channel().expect("create test channel");
        let ready = GenericCallback::new(|_| {}).expect("create test callback");
        let mut navigation =
            BrowserNavigation::begin(request, network, vec![], SandboxingFlagSet::empty(), ready)
                .expect("start browser-owned navigation");
        let Ok(CoreResourceMsg::Fetch(actual, FetchChannels::ResponseMsg(_, Some(observer)))) =
            messages.try_recv()
        else {
            return Err("expected browser-owned navigation fetch");
        };
        assert_eq!(actual.id, id);
        assert!(observer.handoff.is_some());
        let (bind, bound) = GenericCallback::new_blocking().expect("create test callback");
        navigation.select(NavigationReady {
            opener_policy: Default::default(),
            url: actual.url.url(),
            isolate: false,
            bind,
        });
        let callback = GenericCallback::new(|_| {}).expect("create test callback");
        navigation.start(RequestId::default(), callback.clone());
        assert!(bound.try_recv().is_err());
        navigation.start(id, callback.clone());
        assert!(bound.try_recv().is_ok());
        assert!(
            matches!(messages.try_recv(), Ok(CoreResourceMsg::SetResponseBackpressure(sent, u64::MAX)) if sent == id)
        );
        navigation.start(id, callback.clone());
        assert!(bound.try_recv().is_err());
        observer
            .sender
            .send(NavigationResponse {
                cross_site_for_cookies: false,
                redirected: false,
                url: actual.url.url(),
                origin_sandboxed: false,
                capture_policy: Default::default(),
                permissions_policy: Default::default(),
                csp_list: None,
                referrer_policy: Default::default(),
            })
            .expect("deliver navigation response");
        assert_eq!(
            navigation
                .take_response()
                .expect("recorded navigation response")
                .url,
            actual.url.url()
        );
        assert!(navigation.take_response().is_none());
        navigation.close();
        assert!(matches!(messages.try_recv(), Ok(CoreResourceMsg::Cancel(ids)) if ids == vec![id]));
        navigation.start(id, callback);
        navigation.close();
        assert!(messages.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn unconfirmed_sandboxed_and_detached_documents_have_no_shared_partition() {
        let load = load("https://example.org");
        let origin = load.url.origin();
        let mut doc = ServiceWorkerDocument::new(&load, None, None, false);
        doc.commit(&origin, false);
        assert!(doc.partition.is_none());
        doc.commit(&origin, true);
        assert!(doc.partition.is_some());
        doc.commit(
            &ServoUrl::parse("https://redirect.example.net")
                .expect("valid test URL")
                .origin(),
            true,
        );
        assert!(doc.partition.is_none());
        assert!(doc.child_ancestry().is_none());
        let mut sandboxed = load;
        sandboxed
            .creation_sandboxing_flag_set
            .insert(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG);
        let mut doc = ServiceWorkerDocument::new(&sandboxed, None, None, false);
        doc.commit(&origin, true);
        assert!(doc.partition.is_none());
    }
}
