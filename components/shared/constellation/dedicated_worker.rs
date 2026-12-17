/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Serializable types used by the process-isolated dedicated worker runtime
//! and its parent-child proxy protocol.

use std::collections::HashSet;
use std::sync::Arc;

use content_security_policy::Violation;
#[cfg(feature = "devtools")]
use devtools_traits::{DevtoolScriptControlMsg, ScriptToDevtoolsControlMsg};
use embedder_traits::ScriptToEmbedderChan;
use fonts_traits::SystemFontServiceProxySender;
use net_traits::ResourceThreads;
use net_traits::blob_url_store::TransferableUrlWithBlobClaim;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{
    CredentialsMode, DedicatedWorkerCreator, InsecureRequestsPolicy, NetworkDocumentToken,
    NetworkPartitionKey, NetworkWorkerToken, Referrer, UpgradeInsecureNavigations,
};
use paint_api::CrossProcessPaintApi;
use profile_traits::{mem, time as profile_time};
#[cfg(feature = "webgl")]
use servo_canvas_traits::webgl::WebGLChan;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{GenericReceiver, GenericSender};
#[cfg(feature = "devtools")]
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{
    BrowsingContextId, PipelineId, PipelineNamespaceRequest, WebViewId, WorkerId,
};
use servo_url::ImmutableOrigin;

use crate::{ScriptToConstellationSender, StructuredSerializedData, WorkerScriptLoadOrigin};

/// Progress of the process-isolated dedicated worker bootstrap.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DedicatedWorkerBootstrapStatus {
    /// The initial worker script fetch completed successfully and its response
    /// policy was recorded by the network process.
    ScriptLoaded,
    /// The initial worker script fetch failed or the bootstrap was rejected.
    Failed,
}

/// Control messages sent by the browser/creator process to the event loop of a
/// process-isolated dedicated worker.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DedicatedWorkerProcessControlMsg {
    /// Shut down the dedicated worker process event loop.
    Exit,
    /// Terminate the worker and interrupt any running script.
    Terminate,
}

/// Serializable error details forwarded from a worker to its parent `Worker`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DedicatedWorkerErrorInfo {
    pub message: String,
    pub filename: String,
    pub lineno: u32,
    pub column: u32,
}

/// Serializable messages sent from the parent content process to the dedicated
/// worker runtime (in a separate process or in-process thread).
#[derive(Deserialize, Serialize)]
pub enum DedicatedWorkerChildMsg {
    PostMessage {
        origin: ImmutableOrigin,
        data: Box<StructuredSerializedData>,
        pipeline_id: PipelineId,
    },
    SetNetworkOnlineState(bool),
    AnimationFrameProviderUnsupported,
    Terminate,
}

/// Serializable messages sent from the dedicated worker runtime back to the
/// parent content process.
#[derive(Deserialize, Serialize)]
pub enum DedicatedWorkerParentMsg {
    PostMessage {
        origin: ImmutableOrigin,
        data: Box<StructuredSerializedData>,
        pipeline_id: PipelineId,
    },
    ForwardError(DedicatedWorkerErrorInfo),
    ForwardSimpleError,
    ReportCspViolations(Vec<Violation>),
}

/// How the dedicated worker runtime identifies itself to the network process.
#[derive(Deserialize, Serialize)]
pub enum DedicatedWorkerNetworkIdentity {
    /// A browser-issued process-bound worker token, used by process-isolated
    /// dedicated workers. Creator document and manager tokens are absent.
    ProcessBound(NetworkWorkerToken),
    /// Legacy in-process worker tokens, only used when process isolation is
    /// disabled.
    Legacy {
        worker_token: NetworkWorkerToken,
        document_token: Option<NetworkDocumentToken>,
        worker_context_token: Option<NetworkWorkerToken>,
        creator_worker_token: Option<NetworkWorkerToken>,
    },
}

/// Serializable initialization payload for a dedicated worker runtime.
///
/// Process-isolated workers only carry [`DedicatedWorkerNetworkIdentity::ProcessBound`],
/// so creator document and manager/context tokens never enter the worker
/// process.
#[derive(Deserialize, Serialize)]
pub struct DedicatedWorkerProcessInit {
    pub worker_url: TransferableUrlWithBlobClaim,
    pub origin: ImmutableOrigin,
    pub network_identity: DedicatedWorkerNetworkIdentity,
    pub network_partition_key: NetworkPartitionKey,
    pub policy_container: Arc<PolicyContainer>,
    pub insecure_requests_policy: InsecureRequestsPolicy,
    pub has_trustworthy_ancestor_origin: bool,
    pub is_nested_browsing_context: bool,
    pub is_module: bool,
    pub worker_name: String,
    pub credentials: CredentialsMode,
    pub webview_id: WebViewId,
    pub pipeline_id: PipelineId,
    pub worker_id: WorkerId,
    pub resource_threads: ResourceThreads,
    pub parent_to_worker: GenericReceiver<DedicatedWorkerChildMsg>,
    pub worker_to_parent: GenericSender<DedicatedWorkerParentMsg>,
    pub process_control_receiver: Option<GenericReceiver<DedicatedWorkerProcessControlMsg>>,
    pub bootstrap_status: Option<GenericSender<DedicatedWorkerBootstrapStatus>>,
    pub worker_load_origin: WorkerScriptLoadOrigin,
    pub referrer: Referrer,
    pub browsing_context: Option<BrowsingContextId>,
    pub inherited_secure_context: Option<bool>,
    pub upgrade_insecure_navigations_set: HashSet<UpgradeInsecureNavigations>,
    pub unminify_js: bool,
    pub online: bool,
    pub animation_frame_provider_supported: bool,
    pub script_to_constellation_chan: ScriptToConstellationSender,
    pub script_to_embedder_chan: ScriptToEmbedderChan,
    pub mem_profiler_chan: mem::ProfilerChan,
    pub time_profiler_chan: profile_time::ProfilerChan,
    pub paint_api: Option<CrossProcessPaintApi>,
    pub system_font_service_sender: Option<SystemFontServiceProxySender>,
    pub namespace_request_sender: Option<GenericSender<PipelineNamespaceRequest>>,
    #[cfg(feature = "devtools")]
    pub to_devtools_sender: Option<GenericCallback<ScriptToDevtoolsControlMsg>>,
    #[cfg(feature = "devtools")]
    pub from_devtools_sender: Option<GenericSender<DevtoolScriptControlMsg>>,
    #[cfg(feature = "devtools")]
    pub devtools_receiver: Option<GenericReceiver<DevtoolScriptControlMsg>>,
    #[cfg(feature = "webgl")]
    pub webgl_chan: Option<WebGLChan>,
}

/// Serializable parent-to-browser request for creating a process-isolated
/// dedicated worker.
#[derive(Deserialize, Serialize)]
pub struct DedicatedWorkerCreationRequest {
    pub worker_id: WorkerId,
    pub webview_id: WebViewId,
    pub pipeline_id: PipelineId,
    pub creator: DedicatedWorkerCreator,
    pub worker_url: TransferableUrlWithBlobClaim,
    pub origin: ImmutableOrigin,
    pub network_partition_key: NetworkPartitionKey,
    pub policy_container: Arc<PolicyContainer>,
    pub insecure_requests_policy: InsecureRequestsPolicy,
    pub has_trustworthy_ancestor_origin: bool,
    pub is_nested_browsing_context: bool,
    pub is_module: bool,
    pub worker_name: String,
    pub credentials: CredentialsMode,
    pub worker_load_origin: WorkerScriptLoadOrigin,
    pub referrer: Referrer,
    pub browsing_context: Option<BrowsingContextId>,
    pub inherited_secure_context: Option<bool>,
    pub upgrade_insecure_navigations_set: HashSet<UpgradeInsecureNavigations>,
    pub unminify_js: bool,
    pub online: bool,
    pub animation_frame_provider_supported: bool,
    pub parent_to_worker: GenericReceiver<DedicatedWorkerChildMsg>,
    pub worker_to_parent: GenericSender<DedicatedWorkerParentMsg>,
    #[cfg(feature = "devtools")]
    pub to_devtools_sender: Option<GenericCallback<ScriptToDevtoolsControlMsg>>,
    #[cfg(feature = "devtools")]
    pub from_devtools_sender: Option<GenericSender<DevtoolScriptControlMsg>>,
    #[cfg(feature = "devtools")]
    pub devtools_receiver: Option<GenericReceiver<DevtoolScriptControlMsg>>,
    #[cfg(feature = "webgl")]
    pub webgl_chan: Option<WebGLChan>,
}
