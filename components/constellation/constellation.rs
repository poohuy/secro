/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `Constellation`, Servo's Grand Central Station
//!
//! The constellation tracks all information kept globally by the
//! browser engine, which includes:
//!
//! * The set of all `EventLoop` objects. Each event loop is
//!   the constellation's view of a script thread. The constellation
//!   interacts with a script thread by message-passing.
//!
//! * The set of all `Pipeline` objects.  Each pipeline gives the
//!   constellation's view of a `Window`, with its script thread and
//!   layout.  Pipelines may share script threads.
//!
//! * The set of all `BrowsingContext` objects. Each browsing context
//!   gives the constellation's view of a `WindowProxy`.
//!   Each browsing context stores an independent
//!   session history, created by navigation. The session
//!   history can be traversed, for example by the back and forwards UI,
//!   so each session history maintains a list of past and future pipelines,
//!   as well as the current active pipeline.
//!
//! There are two kinds of browsing context: top-level ones (for
//! example tabs in a browser UI), and nested ones (typically caused
//! by `iframe` elements). Browsing contexts have a hierarchy
//! (typically caused by `iframe`s containing `iframe`s), giving rise
//! to a forest whose roots are top-level browsing context.  The logical
//! relationship between these types is:
//!
//! ```text
//! +------------+                      +------------+                 +---------+
//! |  Browsing  | ------parent?------> |  Pipeline  | --event_loop--> |  Event  |
//! |  Context   | ------current------> |            |                 |  Loop   |
//! |            | ------prev*--------> |            | <---pipeline*-- |         |
//! |            | ------next*--------> |            |                 +---------+
//! |            |                      |            |
//! |            | <-top_level--------- |            |
//! |            | <-browsing_context-- |            |
//! +------------+                      +------------+
//! ```
//
//! The constellation also maintains channels to other parts of Servo, including:
//!
//! * The script thread.
//! * The `Paint` subsystem, which runs in the same thread as the `Servo` instance.
//! * The font cache, image cache, and resource manager, which load
//!   and cache shared fonts, images, or other resources.
//! * The service worker manager.
//! * The devtools and webdriver servers.
//!
//! The constellation passes messages between the threads, and updates its state
//! to track the evolving state of the browsing context tree.
//!
//! The constellation acts as a logger, tracking any `warn!` messages from threads,
//! and converting any `error!` or `panic!` into a crash report.
//!
//! Since there is only one constellation, and its responsibilities include crash reporting,
//! it is very important that it does not panic.
//!
//! It's also important that the constellation not deadlock. In particular, we need
//! to be careful that we don't introduce any cycles in the can-block-on relation.
//! Blocking is typically introduced by `receiver.recv()`, which blocks waiting for the
//! sender to send some data. Servo tries to achieve deadlock-freedom by using the following
//! can-block-on relation:
//!
//! * Constellation can block on `Paint`
//! * Constellation can block on embedder
//! * Script can block on anything (other than script)
//! * Blocking is transitive (if T1 can block on T2 and T2 can block on T3 then T1 can block on T3)
//! * Nothing can block on itself!
//!
//! There is a complexity intoduced by IPC channels, since they do not support
//! non-blocking send. This means that as well as `receiver.recv()` blocking,
//! `sender.send(data)` can also block when the IPC buffer is full. For this reason it is
//! very important that all IPC receivers where we depend on non-blocking send
//! use a router to route IPC messages to an mpsc channel. The reason why that solves
//! the problem is that under the hood, the router uses a dedicated thread to forward
//! messages, and:
//!
//! * Anything (other than a routing thread) can block on a routing thread
//!
//! See <https://github.com/servo/servo/issues/14704>

use std::borrow::ToOwned;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::mem::replace;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::{process, thread};

use accesskit::{ActionRequest, TreeId};
use background_hang_monitor_api::{
    BackgroundHangMonitorControlMsg, BackgroundHangMonitorRegister, HangAlert, HangAnnotation,
    ResourceLimitKind,
};
use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use crossbeam_channel::{Receiver, Select, Sender, unbounded};
#[cfg(feature = "devtools")]
use devtools_traits::{
    ChromeToDevtoolsControlMsg, DevtoolsControlMsg, DevtoolsPageInfo, NavigationState,
    ScriptToDevtoolsControlMsg,
};
#[cfg(feature = "multiprocess")]
use embedder_traits::resources::ResourceBytes;
use embedder_traits::resources::{self, Resource};
use embedder_traits::user_contents::{UserContentManagerId, UserContents};
use embedder_traits::{
    AnimationState, EmbedderControlId, EmbedderControlResponse, EmbedderProxy, FocusSequenceNumber,
    GenericEmbedderProxy, InputEvent, InputEventAndId, InputEventOutcome, JSValue,
    JavaScriptEvaluationError, JavaScriptEvaluationId, KeyboardEvent, MediaSessionActionType,
    MediaSessionEvent, MediaSessionPlaybackState, MouseButtonAction, MouseButtonEvent,
    NewWebViewDetails, PaintHitTestResult, Theme, ViewportDetails, WakeLockDelegate, WakeLockType,
    WebDriverCommandMsg, WebDriverLoadStatus, WebDriverLoadStatusMessage, WebDriverScriptCommand,
};
use euclid::default::Size2D as UntypedSize2D;
use fonts::SystemFontServiceProxy;
use ipc_channel::router::ROUTER;
use keyboard_types::{Key, KeyState, Modifiers, NamedKey};
use layout_api::{LayoutFactory, ScriptThreadFactory};
use log::{debug, error, info, trace, warn};
use media::WindowGLContext;
use net::image_cache::ImageCacheFactoryImpl;
use net_traits::pub_domains::Site;
#[cfg(feature = "multiprocess")]
use net_traits::request::{DedicatedWorkerCreator, NetworkWorkerToken};
use net_traits::request::{RequestId, UpgradeInsecureNavigations};
use net_traits::{self, AsyncRuntime, BrowserResourceThreads, FetchThread, NavigationReady};
use paint_api::{
    PaintMessage, PaintProxy, PinchZoomInfos, PipelineExitSource, SendableFrameTree,
    WebRenderExternalImageIdManager,
};
use profile_traits::mem::ProfilerMsg;
use profile_traits::{mem, time};
use rand::rngs::SmallRng;
use rand::seq::IndexedRandom;
use rand::{RngExt, SeedableRng, make_rng};
use rustc_hash::{FxHashMap, FxHashSet};
use script_traits::{
    ConstellationInputEvent, DiscardBrowsingContext, DocumentActivity, MouseButtons,
    NewPipelineInfo, ScriptThreadMessage, UpdatePipelineIdReason,
};
use servo_background_hang_monitor::HangMonitorRegister;
use servo_base::generic_channel;
use servo_base::generic_channel::{
    GenericCallback, GenericSend, GenericSender, RoutedReceiver, SendError,
};
use servo_base::id::{
    BrowsingContextId, CONSTELLATION_PIPELINE_NAMESPACE_ID, FIRST_CONTENT_PIPELINE_NAMESPACE_ID,
    PainterId, PipelineId, PipelineNamespace, PipelineNamespaceId, PipelineNamespaceRequest,
    ScriptEventLoopId, ServiceWorkerId, WebViewId, WorkerId,
};
use servo_base::threadboost::{BoostAffinity, ThreadPriority};
#[cfg(feature = "bluetooth")]
use servo_bluetooth_traits::BluetoothRequest;
use servo_canvas::canvas_paint_thread::CanvasPaintThread;
use servo_canvas_traits::ConstellationCanvasMsg;
use servo_canvas_traits::canvas::{CanvasId, CanvasMsg};
use servo_config::{opts, pref};
#[cfg(feature = "multiprocess")]
use servo_constellation_traits::DedicatedWorkerCreationRequest;
use servo_constellation_traits::{
    AuxiliaryWebViewCreationRequest, AuxiliaryWebViewCreationResponse, ConstellationInterest,
    DedicatedWorkerParentMsg,
    EmbedderToConstellationMessage, HistoryTraversalSource, IFrameLoadInfo, IFrameLoadInfoWithData,
    IFrameSizeMsg, JobError, JobResult, LoadData, LogEntry, NavigationHistoryBehavior,
    PaintMetricEvent, RemoteFocusOperation, SWManagerSenders, ScreenshotReadinessResponse,
    ScriptToConstellationMessage, ScriptToConstellationSender, ScrollStateUpdate,
    ServiceWorkerAlgorithm, ServiceWorkerAlgorithmResult, ServiceWorkerManagerFactory,
    ServiceWorkerManagerMsg, ServiceWorkerMsg, SessionHistoryTraversalRequest,
    SharedWorkerClientMessage, SharedWorkerConnect, SharedWorkerManagerMessage, StorageRequest,
    StructuredSerializedData, TargetSnapshotParams, TraversalDirection, UserContentManagerAction,
    WindowSizeType, WorkerAnimationFrameTick,
};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::StorageThreads;
use storage_traits::cache_storage::CacheStorageThreadMessage;
use storage_traits::client_storage::ClientStorageThreadMessage;
use storage_traits::indexeddb::IndexedDBCommand;
use storage_traits::webstorage_thread::{WebStorageThreadMsg, WebStorageType};
#[cfg(feature = "webgpu")]
use webgpu::canvas_context::WebGpuExternalImageMap;
#[cfg(feature = "webgpu")]
use webgpu_traits::{WebGPU, WebGPURequest};

use super::embedder::ConstellationToEmbedderMsg;
use crate::broadcastchannel::BroadcastChannels;
use crate::browsingcontext::{
    AllBrowsingContextsIterator, BrowsingContext, FullyActiveBrowsingContextsIterator,
    NewBrowsingContextInfo,
};
use crate::constellation_webview::{ConstellationWebView, OngoingHistoryTraversalRequest};
#[cfg(feature = "multiprocess")]
use crate::dedicatedworker::{
    DedicatedWorkerBrowserResources, DedicatedWorkerHost, DedicatedWorkerProcess,
    reject_dedicated_worker_creation,
};
use crate::event_loop::EventLoop;
use crate::messageport::{MessagePorts, RouterOwner};
use crate::pipeline::{
    BrowserNavigation, DocumentStorageKey, InternalPage, Pipeline, ServiceWorkerDocument,
};
use crate::serviceworker::ServiceWorkerUnprivilegedContent;
use crate::session_history::{
    NeedsToReload, SessionHistoryChange, SessionHistoryDiff, StoredHistoryState,
};
use crate::sharedworker::{SharedWorkerManagerHost, SharedWorkerUnprivilegedContent};

struct PendingHttpNavigation {
    info: NewPipelineInfo,
    is_private: bool,
    request: RequestId,
    navigation: Option<BrowserNavigation>,
    history_state: Option<Rc<StoredHistoryState>>,
    certificate_retry: Option<net_traits::CertificateNavigationRetry>,
}

/// Created by Constellation, private to one browser-initiated fetch.
#[derive(Debug)]
enum NavigationResult {
    Response(PipelineId, RequestId, Option<NavigationReady>),
    ApprovedCertificate(
        WebViewId,
        PipelineId,
        net_traits::CertificateNavigationRetry,
    ),
}

struct NavigationNotifier {
    pipeline: PipelineId,
    request: RequestId,
    events: Option<Sender<NavigationResult>>,
}

impl NavigationNotifier {
    fn finish(&mut self, ready: Option<NavigationReady>) {
        if let Some(events) = self.events.take() {
            let _ = events.send(NavigationResult::Response(
                self.pipeline,
                self.request,
                ready,
            ));
        }
    }
}

impl Drop for NavigationNotifier {
    fn drop(&mut self) {
        self.finish(None);
    }
}

struct PendingApprovalNavigation {
    load_data: LoadData,
    history_behaviour: NavigationHistoryBehavior,
    target_snapshot_params: TargetSnapshotParams,
}

type PendingApprovalNavigations = FxHashMap<PipelineId, PendingApprovalNavigation>;

#[cfg(feature = "webgpu")]
/// WebRender related objects required by WebGPU threads
struct WebRenderWGPU {
    /// Each script event loop has one device ID hub and one backend event receiver.
    backends: HashMap<ScriptEventLoopId, WebGPU>,
    /// List of Webrender external images
    webrender_external_image_id_manager: WebRenderExternalImageIdManager,

    /// WebGPU data that supplied to Webrender for rendering
    wgpu_image_map: WebGpuExternalImageMap,
}

/// Storage events must have the same visibility as the underlying data.
fn storage_event_shares_area(
    storage: WebStorageType,
    (source, source_view): (&DocumentStorageKey, WebViewId),
    (target, target_view): (&DocumentStorageKey, WebViewId),
) -> bool {
    match storage {
        WebStorageType::Local => source == target,
        WebStorageType::Session => {
            source_view == target_view
                && source.is_private == target.is_private
                && source.origin == target.origin
        },
    }
}

#[test]
fn storage_event_delivery_respects_mode_origin_partition_and_webview() {
    use servo_base::id::{Index, PipelineNamespaceId};
    let view = |index| {
        WebViewId::mock_for_testing(BrowsingContextId {
            namespace_id: PipelineNamespaceId(1),
            index: Index::new(index).expect("nonzero test index"),
        })
    };
    let origin = ServoUrl::parse("https://widget.test")
        .expect("valid test URL")
        .origin();
    let shop = |name| Site::from_origin(&ServoUrl::parse(name).expect("valid test URL").origin());
    let first = DocumentStorageKey {
        is_private: false,
        origin: origin.clone(),
        top_level_site: shop("https://shop.test"),
        cross_site: true,
    };
    let other_shop = DocumentStorageKey {
        top_level_site: shop("https://other.test"),
        ..first.clone()
    };
    let nested = DocumentStorageKey {
        top_level_site: Site::from_origin(&origin),
        ..first.clone()
    };
    let direct = DocumentStorageKey {
        cross_site: false,
        ..nested.clone()
    };
    let private = DocumentStorageKey {
        is_private: true,
        ..first.clone()
    };
    let foreign = DocumentStorageKey {
        origin: ServoUrl::parse("https://cdn.widget.test")
            .expect("valid test URL")
            .origin(),
        ..first.clone()
    };
    for storage in [WebStorageType::Local, WebStorageType::Session] {
        let shares = |a, b, target_view| {
            storage_event_shares_area(storage, (a, view(1)), (b, view(target_view)))
        };
        assert!(shares(&first, &first, 1));
        assert!(!shares(&first, &private, 1));
        assert!(!shares(&first, &foreign, 1));
        assert_eq!(shares(&first, &first, 2), storage == WebStorageType::Local);
        assert_eq!(
            shares(&first, &other_shop, 1),
            storage == WebStorageType::Session
        );
        assert_eq!(
            shares(&nested, &direct, 1),
            storage == WebStorageType::Session
        );
    }
}

/// A browsing context group.
///
/// <https://html.spec.whatwg.org/multipage/#browsing-context-group>
#[derive(Default)]
pub(crate) struct BrowsingContextGroup {
    /// Documents that can relax document.domain share their schemeful site and mode.
    event_loops: HashMap<(Site, bool), Weak<EventLoop>>,
}

fn reusable_event_loop_site(url: &ServoUrl) -> Option<Site> {
    match Site::from_origin(&url.origin()) {
        site @ Site::Tuple { .. } => Some(site),
        Site::Opaque(_) => None,
    }
}

#[cfg(feature = "webgpu")]
fn request_webgpu_exit(webgpu: WebGPU) -> Option<generic_channel::GenericOneshotReceiver<()>> {
    let (sender, receiver) = generic_channel::oneshot()?;
    webgpu.exit(sender).ok()?;
    Some(receiver)
}

#[derive(Clone, Debug)]
pub(crate) enum ScriptSource {
    EventLoop(ScriptEventLoopId, PipelineNamespaceId),
    Worker(
        WebViewId,
        PipelineId,
        Arc<DocumentStorageKey>,
        Option<Arc<net_traits::CookieStoreContext>>,
    ),
}

type ScriptEnvelope = (WebViewId, PipelineId, ScriptToConstellationMessage);
type IncomingScriptMessage = (ScriptSource, Arc<()>, ScriptEnvelope);

impl ScriptSource {
    fn event_loop(&self) -> Option<ScriptEventLoopId> {
        match self {
            Self::EventLoop(id, _) => Some(*id),
            Self::Worker(..) => None,
        }
    }

    fn accepts(
        &self,
        view: WebViewId,
        pipeline: PipelineId,
        owner: Option<(WebViewId, ScriptEventLoopId, Option<&DocumentStorageKey>)>,
        msg: &ScriptToConstellationMessage,
    ) -> bool {
        use ScriptToConstellationMessage as Msg;
        match self {
            Self::EventLoop(id, namespace) => {
                owner.is_some_and(|(webview, event_loop, _)| webview == view && event_loop == *id)
                    && match msg {
                        Msg::ScriptNewIFrame(load) => {
                            load.info.new_pipeline_id.namespace_id == *namespace
                                && load.info.browsing_context_id.namespace_id == *namespace
                        },
                        Msg::ScriptLoadedURLInIFrame(load) => {
                            load.info.new_pipeline_id.namespace_id == *namespace
                        },
                        // Service-worker-only forwarding is sent through the worker
                        // script source, never through a document event loop.
                        Msg::ForwardDOMMessage(..) => false,
                        // Every other message currently has a legitimate event-loop
                        // sender. Keep this match exhaustive so new variants fail
                        // closed until explicitly classified.
                        Msg::ConnectSharedWorker(..)
                        | Msg::CreateDedicatedWorker(..)
                        | Msg::TerminateDedicatedWorker(..)
                        | Msg::ServiceWorkerStateUpdateDone(..)
                        | Msg::ServiceWorkerAlgorithm(..)
                        | Msg::CompleteMessagePortTransfer(..)
                        | Msg::NewMessagePort(..)
                        | Msg::NewMessagePortRouter(..)
                        | Msg::RemoveMessagePortRouter(..)
                        | Msg::PostPortMessage(..)
                        | Msg::DiscardPortTransfers(..)
                        | Msg::EnablePortQueue(..)
                        | Msg::TakePortMessage(..)
                        | Msg::MessagePortShipped(..)
                        | Msg::EntanglePorts(..)
                        | Msg::DisentanglePorts(..)
                        | Msg::NewBroadcastChannelRouter(..)
                        | Msg::RemoveBroadcastChannelRouter(..)
                        | Msg::NewBroadcastChannelNameInRouter(..)
                        | Msg::RemoveBroadcastChannelNameInRouter(..)
                        | Msg::ScheduleBroadcast(..)
                        | Msg::RegisterInterest(..)
                        | Msg::UnregisterInterest(..)
                        | Msg::Storage(..)
                        | Msg::RegistrationCookieSubscriptions(..)
                        | Msg::OpenCookieStore(..)
                        | Msg::DocumentCookie(..)
                        | Msg::WebStorage(..)
                        | Msg::BroadcastStorageEvent(..)
                        | Msg::ChangeRunningAnimationsState(..)
                        | Msg::RegisterWorkerAnimationFrameProvider(..)
                        | Msg::UnregisterWorkerAnimationFrameProvider(..)
                        | Msg::ChangeWorkerAnimationFrameProviderState(..)
                        | Msg::CreateCanvasPaintThread(..)
                        | Msg::FocusAncestorBrowsingContextsForFocusingSteps(..)
                        | Msg::FocusRemoteBrowsingContext(..)
                        | Msg::GetTopForBrowsingContext(..)
                        | Msg::GetBrowsingContextInfo(..)
                        | Msg::GetChildBrowsingContextCount(..)
                        | Msg::GetChildBrowsingContextId(..)
                        | Msg::IsCurrentlyFullyActive(..)
                        | Msg::GetDocumentOriginDetails(..)
                        | Msg::LoadFinished { .. }
                        | Msg::LoadUrl(..)
                        | Msg::AbortLoadUrl
                        | Msg::PostMessage { .. }
                        | Msg::NavigatedToFragment(..)
                        | Msg::TraverseHistory(..)
                        | Msg::PushHistoryState(..)
                        | Msg::ReplaceHistoryState(..)
                        | Msg::JointSessionHistoryLength(..)
                        | Msg::RemoveIFrame(..)
                        | Msg::CreateAuxiliaryWebView(..)
                        | Msg::ActivateDocument
                        | Msg::ApproveCertificate(..)
                        | Msg::StartNavigationFetch(..)
                        | Msg::DocumentCreated(..)
                        | Msg::LogEntry(..)
                        | Msg::DiscardDocument
                        | Msg::DiscardTopLevelBrowsingContext
                        | Msg::PipelineExited
                        | Msg::MediaSessionEvent(..)
                        | Msg::TitleChanged(..)
                        | Msg::FaviconChanged(..)
                        | Msg::UpdateCursor(..)
                        | Msg::IFrameSizes(..)
                        | Msg::ReportMemory(..)
                        | Msg::FinishJavaScriptEvaluation(..)
                        | Msg::ForwardKeyboardScroll(..)
                        | Msg::RespondToScreenshotReadinessRequest(..)
                        | Msg::TriggerGarbageCollection(..)
                        | Msg::AcquireWakeLock(..)
                        | Msg::ReleaseWakeLock(..)
                        | Msg::AddTupleToUpgradeInsecureNavigationsSet(..)
                        | Msg::RequestClipboardText(..)
                        | Msg::RequestMediaCapture(..)
                        | Msg::RequestNotificationPermission(..)
                        | Msg::RequestGeolocationPermission(..)
                        | Msg::RequestWakeLockPermission(..)
                        | Msg::EditClipboard(..)
                        | Msg::RequestFilePicker(..) => true,
                        #[cfg(feature = "webgpu")]
                        Msg::RequestAdapter(..) | Msg::GetWebGPUChan(..) => true,
                    }
            },
            Self::Worker(bound_view, bound_pipeline, key, cookie_context) => {
                if (view, pipeline) != (*bound_view, *bound_pipeline)
                    || owner.is_some_and(|(live_view, _, partition)| {
                        live_view != view || partition.is_some_and(|live| live != key.as_ref())
                    })
                {
                    return false;
                }
                let document_bound_access =
                    owner.is_none_or(|(_, _, partition)| partition.is_some());
                match msg {
                    // Port operations authenticate their own router or transfer token
                    // even while the original document is being removed.
                    Msg::CompleteMessagePortTransfer(..)
                    | Msg::NewMessagePort(..)
                    | Msg::NewMessagePortRouter(..)
                    | Msg::RemoveMessagePortRouter(_)
                    | Msg::PostPortMessage(..)
                    | Msg::DiscardPortTransfers(..)
                    | Msg::EnablePortQueue(..)
                    | Msg::TakePortMessage(..)
                    | Msg::MessagePortShipped(..)
                    | Msg::EntanglePorts(..)
                    | Msg::DisentanglePorts(..) => true,
                    Msg::OpenCookieStore(..) | Msg::RegistrationCookieSubscriptions(..) => {
                        cookie_context.is_some()
                    },
                    Msg::Storage(_)
                    | Msg::ConnectSharedWorker(_)
                    | Msg::CreateDedicatedWorker(..)
                    | Msg::TerminateDedicatedWorker(..)
                    | Msg::RegisterWorkerAnimationFrameProvider(..)
                    | Msg::UnregisterWorkerAnimationFrameProvider(..)
                    | Msg::ChangeWorkerAnimationFrameProviderState(..)
                    | Msg::ServiceWorkerAlgorithm(_)
                    | Msg::ForwardDOMMessage(..)
                    | Msg::NewBroadcastChannelRouter(..)
                    | Msg::RemoveBroadcastChannelRouter(..)
                    | Msg::NewBroadcastChannelNameInRouter(..)
                    | Msg::RemoveBroadcastChannelNameInRouter(..)
                    | Msg::ScheduleBroadcast(..)
                    | Msg::CreateCanvasPaintThread(..) => document_bound_access,
                    #[cfg(feature = "webgpu")]
                    Msg::RequestAdapter(..) | Msg::GetWebGPUChan(_) => document_bound_access,
                    _ => false,
                }
            },
        }
    }
}

#[test]
fn script_channels_are_bound_to_their_owner_and_role() {
    use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID, WorkerId};
    let id = ScriptEventLoopId::new();
    let sender = ScriptSource::EventLoop(id, TEST_PIPELINE_ID.namespace_id);
    let view = TEST_WEBVIEW_ID;
    let pipeline = TEST_PIPELINE_ID;
    let origin = ServoUrl::parse("https://example.org/")
        .expect("valid test URL")
        .origin();
    let partition = Arc::new(DocumentStorageKey {
        top_level_site: Site::from_origin(&origin),
        origin: origin.clone(),
        cross_site: false,
        is_private: false,
    });
    let owner = Some((view, id, Some(partition.as_ref())));
    let msg = ScriptToConstellationMessage::ActivateDocument;
    assert!(sender.accepts(view, pipeline, owner, &msg));
    assert!(!sender.accepts(
        view,
        pipeline,
        Some((view, ScriptEventLoopId::new(), None)),
        &msg
    ));
    assert!(!sender.accepts(view, pipeline, None, &msg));
    let worker = ScriptSource::Worker(view, pipeline, partition.clone(), None);
    assert!(worker.event_loop().is_none());
    assert!(!worker.accepts(view, pipeline, owner, &msg));
    let edit = ScriptToConstellationMessage::EditClipboard(embedder_traits::ClipboardEdit::Clear);
    assert!(!worker.accepts(view, pipeline, owner, &edit));
    let (callback, _receiver) = GenericCallback::new_blocking().expect("create test callback");
    let read = ScriptToConstellationMessage::RequestClipboardText(
        embedder_traits::ClipboardTextRequest::Read(callback),
    );
    assert!(!worker.accepts(view, pipeline, owner, &read));
    let (reply, _) = GenericCallback::new_blocking().expect("create test callback");
    let capture = ScriptToConstellationMessage::RequestMediaCapture(
        embedder_traits::CaptureInputs::Video,
        reply,
    );
    assert!(!worker.accepts(view, pipeline, owner, &capture));
    let (reply, _) = GenericCallback::new_blocking().expect("create test callback");
    let notification = ScriptToConstellationMessage::RequestNotificationPermission(reply);
    assert!(!worker.accepts(view, pipeline, owner, &notification));

    let (reply, _) = generic_channel::channel().expect("create test channel");
    let canvas = ScriptToConstellationMessage::CreateCanvasPaintThread(
        euclid::default::Size2D::new(1, 1),
        reply,
    );
    assert!(worker.accepts(view, pipeline, owner, &canvas));
    let mut private_partition = partition.as_ref().clone();
    private_partition.is_private = true;
    assert!(!worker.accepts(
        view,
        pipeline,
        Some((view, id, Some(&private_partition))),
        &canvas
    ));
    let mut other = pipeline;
    other.namespace_id = PipelineNamespaceId(5);
    assert!(!worker.accepts(view, other, owner, &canvas));
    let other_view = WebViewId::mock_for_testing(BrowsingContextId {
        namespace_id: other.namespace_id,
        index: servo_base::id::Index::new(7).expect("nonzero test index"),
    });
    assert!(!sender.accepts(other_view, pipeline, owner, &msg));
    assert!(!worker.accepts(other_view, pipeline, owner, &canvas));

    let dom_message = servo_constellation_traits::DOMMessage {
        target: ServiceWorkerId {
            namespace_id: TEST_PIPELINE_ID.namespace_id,
            index: servo_base::id::Index::new(1).expect("nonzero test index"),
        },
        source: None,
        origin,
        pipeline_id: pipeline,
        data: Default::default(),
    };
    let forwarded = ScriptToConstellationMessage::ForwardDOMMessage(
        dom_message,
        ServoUrl::parse("https://example.org/sw.js").expect("valid test URL"),
    );
    assert!(!sender.accepts(view, pipeline, owner, &forwarded));
    assert!(worker.accepts(view, pipeline, owner, &forwarded));

    let terminate = ScriptToConstellationMessage::TerminateDedicatedWorker(WorkerId::issue());
    assert!(sender.accepts(view, pipeline, owner, &terminate));
    assert!(worker.accepts(view, pipeline, owner, &terminate));
    let (tick_sender, _tick_receiver) = generic_channel::channel().expect("create tick channel");
    let animation_frame = ScriptToConstellationMessage::RegisterWorkerAnimationFrameProvider(
        WorkerId::issue(),
        tick_sender,
    );
    assert!(sender.accepts(view, pipeline, owner, &animation_frame));
    assert!(worker.accepts(view, pipeline, owner, &animation_frame));
}

type ServiceWorkerManagerEvent = (
    DocumentStorageKey,
    net_traits::request::NetworkWorkerToken,
    Option<ServiceWorkerManagerMsg>,
);

struct ServiceWorkerManagerRoute {
    key: DocumentStorageKey,
    token: net_traits::request::NetworkWorkerToken,
    events: Sender<ServiceWorkerManagerEvent>,
}

impl ServiceWorkerManagerRoute {
    fn send(&self, message: Option<ServiceWorkerManagerMsg>) {
        let _ = self.events.send((self.key.clone(), self.token, message));
    }
}

impl Drop for ServiceWorkerManagerRoute {
    fn drop(&mut self) {
        self.send(None);
    }
}

/// Owns the manager's profile-scoped network authority independently of its creator document.
struct WorkerManagerConnection<M: serde::Serialize> {
    sender: GenericSender<M>,
    restored_registrations: bool,
    network: net_traits::CoreResourceThread,
    token: net_traits::request::NetworkWorkerToken,
}

impl<M: serde::Serialize> WorkerManagerConnection<M> {
    fn register(
        sender: GenericSender<M>,
        browser: &BrowserResourceThreads,
        key: &DocumentStorageKey,
    ) -> Option<Self> {
        let token = net_traits::request::NetworkWorkerToken::issue();
        let network = browser.browser.core_thread.clone();
        let (ready, received) = generic_channel::channel()?;
        let connection = Self {
            sender,
            restored_registrations: false,
            network,
            token,
        };
        connection
            .network
            .send(net_traits::CoreResourceMsg::SetNetworkWorkerContext(
                token,
                Some(key.network_context()),
                Some(ready),
            ))
            .ok()?;
        received
            .try_recv_timeout(std::time::Duration::from_secs(5))
            .ok()?;
        Some(connection)
    }
}

impl<M: serde::Serialize> Drop for WorkerManagerConnection<M> {
    fn drop(&mut self) {
        let _ = self
            .network
            .send(net_traits::CoreResourceMsg::SetNetworkWorkerContext(
                self.token, None, None,
            ));
    }
}

#[test]
fn worker_registration_revokes_unacknowledged_network_authority() -> Result<(), &'static str> {
    use net_traits::{CoreResourceMsg, ResourceThreads};

    let (network, requests) = generic_channel::channel().ok_or("network channel unavailable")?;
    let browser = BrowserResourceThreads {
        browser: ResourceThreads::new(network.clone()),
        content: ResourceThreads::new(network),
    };
    let origin = ServoUrl::parse("https://example.org/")
        .expect("valid test URL")
        .origin();
    let key = DocumentStorageKey {
        is_private: false,
        top_level_site: Site::from_origin(&origin),
        origin,
        cross_site: false,
    };
    let (manager, _messages) =
        generic_channel::channel::<()>().ok_or("manager channel unavailable")?;
    assert!(WorkerManagerConnection::register(manager, &browser, &key).is_none());
    let Ok(CoreResourceMsg::SetNetworkWorkerContext(token, Some(_), Some(late_reply))) =
        requests.try_recv()
    else {
        return Err("expected worker registration");
    };
    assert!(late_reply.send(()).is_err());
    assert!(matches!(
        requests.try_recv(),
        Ok(CoreResourceMsg::SetNetworkWorkerContext(revoked, None, None)) if revoked == token
    ));
    Ok(())
}

#[test]
fn event_loop_reuse_respects_scheme_and_registrable_site() {
    let site = |url| reusable_event_loop_site(&ServoUrl::parse(url).expect("valid test URL"));
    assert_eq!(
        site("https://a.example.org:8443"),
        site("https://b.example.org")
    );
    assert_ne!(site("http://example.org"), site("https://example.org"));
    assert_ne!(site("https://127.0.0.1"), site("https://127.0.0.2"));
    assert!(site("data:text/plain,x").is_none());
    assert!(site("about:blank").is_none());
}

struct WorkerAnimationFrameProvider {
    webview_id: WebViewId,
    pipeline_id: PipelineId,
    sender: GenericSender<WorkerAnimationFrameTick>,
    tick_pending: bool,
}

/// Information about service workers that are pending a state update script task,
/// on which we have to wait at step 21 of <https://w3c.github.io/ServiceWorker/#installation-algorithm>.
struct ServiceWorkerPendingUpdate {
    pipelines: HashMap<PipelineId, usize>,
    manager_key: DocumentStorageKey,
    installed: bool,
}

/// The `Constellation` itself. In the servo browser, there is one
/// constellation, which maintains all of the browser global data.
/// In embedded applications, there may be more than one constellation,
/// which are independent of each other.
///
/// The constellation may be in a different process from the pipelines,
/// and communicates using IPC.
///
/// It is parameterized over a `LayoutThreadFactory` and a
/// `ScriptThreadFactory` (which in practice are implemented by
/// `LayoutThread` in the `layout` crate, and `ScriptThread` in
/// the `script` crate). Script and layout communicate using a `Message`
/// type.
pub struct Constellation<STF, SWF> {
    /// An ipc-sender/threaded-receiver pair
    /// to facilitate installing pipeline namespaces in threads
    /// via a per-process installer.
    namespace_receiver: RoutedReceiver<PipelineNamespaceRequest>,
    pub(crate) namespace_ipc_sender: GenericSender<PipelineNamespaceRequest>,

    /// A [`Vec`] of all [`EventLoop`]s that have been created for this [`Constellation`].
    /// This will be cleaned up periodically. This stores weak references so that [`EventLoop`]s
    /// can be stopped when they are no longer used.
    event_loops: Vec<Weak<EventLoop>>,

    /// Only browser-owned callbacks can attach a sender identity to this queue.
    script_sender: Sender<Result<IncomingScriptMessage, SendError>>,
    script_receiver: Receiver<Result<IncomingScriptMessage, SendError>>,

    /// A handle to register components for hang monitoring.
    /// None when in multiprocess mode.
    pub(crate) background_monitor_register: Option<Box<dyn BackgroundHangMonitorRegister>>,

    /// In single process mode, a join handle on the BHM worker thread.
    background_monitor_register_join_handle: Option<JoinHandle<()>>,

    /// When running in single-process mode, this is a channel to the shared BackgroundHangMonitor
    /// for all [`EventLoop`]s. This will be `None` in multiprocess mode.
    background_monitor_control_sender: Option<GenericSender<BackgroundHangMonitorControlMsg>>,

    /// A channel for the background hang monitor to send messages
    /// to the constellation.
    #[cfg_attr(not(feature = "multiprocess"), expect(unused))]
    pub(crate) background_hang_monitor_sender: GenericSender<HangAlert>,

    /// A channel for the constellation to receiver messages
    /// from the background hang monitor.
    background_hang_monitor_receiver: RoutedReceiver<HangAlert>,

    /// Receiver of messages from the service worker manager.
    sw_manager_receiver: Receiver<ServiceWorkerManagerEvent>,

    /// Sender of messages from the service worker manager.
    /// Necessary for algorithms like <https://w3c.github.io/ServiceWorker/#update-state-algorithm>,
    /// which broadcast messages to multiple pipelines.
    sw_manager_sender: Sender<ServiceWorkerManagerEvent>,

    /// Service workers waiting for their state update tasks to complete at step 21 of
    /// <https://w3c.github.io/ServiceWorker/#installation-algorithm>.
    service_workers_pending_update: HashMap<ServiceWorkerId, ServiceWorkerPendingUpdate>,

    /// A factory for creating layouts. This allows customizing the kind
    /// of layout created for a [`Constellation`] and prevents a circular crate
    /// dependency between script and layout.
    pub(crate) layout_factory: Arc<dyn LayoutFactory>,

    /// A channel for the embedder (renderer and libservo) to send messages to the [`Constellation`].
    embedder_to_constellation_receiver: Receiver<EmbedderToConstellationMessage>,

    /// A channel through which messages can be sent to the embedder. This is not used by the `Constellation`
    /// itself but only needed to create an `EventLoop`.
    /// Messages from the `Constellation` to the embedder are sent using the `constellation_to_embedder_proxy`
    pub(crate) embedder_proxy: EmbedderProxy,

    /// A channel through which messages can be sent to the embedder.
    pub(crate) constellation_to_embedder_proxy: GenericEmbedderProxy<ConstellationToEmbedderMsg>,

    /// A channel (the implementation of which is port-specific) for the
    /// constellation to send messages to `Paint`.
    pub(crate) paint_proxy: PaintProxy,

    /// Bookkeeping data for all webviews in the constellation.
    webviews: FxHashMap<WebViewId, ConstellationWebView>,

    /// Channels for the constellation to send messages to the public
    /// resource-related threads. There are two groups of resource threads: one
    /// for public browsing, and one for private browsing.
    pub(crate) public_resource_threads: BrowserResourceThreads,

    /// Channels for the constellation to send messages to the private
    /// resource-related threads.  There are two groups of resource
    /// threads: one for public browsing, and one for private
    /// browsing.
    pub(crate) private_resource_threads: BrowserResourceThreads,

    /// Channels for the constellation to send messages to the public
    /// storage-related threads. There are two groups of storage threads: one
    /// for public browsing, and one for private browsing.
    pub(crate) public_storage_threads: StorageThreads,
    worker_store: Box<dyn storage_traits::service_worker::WorkerRegistrationStore>,

    /// Channels for the constellation to send messages to the private
    /// storage-related threads.  There are two groups of storage
    /// threads: one for public browsing, and one for private
    /// browsing.
    pub(crate) private_storage_threads: StorageThreads,

    /// A channel for the constellation to send messages to the font
    /// cache thread.
    pub(crate) system_font_service: Arc<SystemFontServiceProxy>,

    /// A channel for the constellation to send messages to the
    /// devtools thread.
    #[cfg(feature = "devtools")]
    pub(crate) devtools_sender: Option<Sender<DevtoolsControlMsg>>,

    /// A (potentially) IPC-based channel to the developer tools, if enabled. This allows
    /// `EventLoop`s to send messages to then. Shared with all `EventLoop`s.
    #[cfg(feature = "devtools")]
    pub script_to_devtools_callback: OnceCell<Option<GenericCallback<ScriptToDevtoolsControlMsg>>>,

    /// An IPC channel for the constellation to send messages to the
    /// bluetooth thread.
    #[cfg(feature = "bluetooth")]
    pub(crate) bluetooth_ipc_sender: GenericSender<BluetoothRequest>,

    /// A map of origin to sender to a Service worker manager.
    sw_managers: HashMap<DocumentStorageKey, WorkerManagerConnection<ServiceWorkerMsg>>,
    /// Maps service worker manager storage keys to their content-process monitoring ids.
    sw_manager_process_ids: HashMap<DocumentStorageKey, ScriptEventLoopId>,
    worker_scopes:
        HashMap<DocumentStorageKey, HashMap<ServoUrl, servo_base::id::ServiceWorkerRegistrationId>>,

    /// <https://html.spec.whatwg.org/multipage/#shared-worker-manager>
    shared_worker_managers: HashMap<
        DocumentStorageKey,
        (
            ScriptEventLoopId,
            WorkerManagerConnection<SharedWorkerManagerMessage>,
        ),
    >,
    shared_worker_manager_hosts: HashMap<ScriptEventLoopId, SharedWorkerManagerHost>,
    shared_worker_exit_sender: Sender<ScriptEventLoopId>,
    shared_worker_exit_receiver: Receiver<ScriptEventLoopId>,
    shared_worker_owner_activity: HashMap<PipelineId, bool>,
    shared_worker_has_loading_document: bool,

    /// A channel for the constellation to send messages to the
    /// time profiler thread.
    pub(crate) time_profiler_chan: time::ProfilerChan,

    /// A channel for the constellation to send messages to the
    /// memory profiler thread.
    pub(crate) mem_profiler_chan: mem::ProfilerChan,

    /// WebRender related objects required by WebGPU threads
    #[cfg(feature = "webgpu")]
    webrender_wgpu: WebRenderWGPU,

    message_ports: MessagePorts,

    /// Bookkeeping for BroadcastChannel functionnality.
    broadcast_channels: BroadcastChannels,

    /// Tracks which pipelines have registered interest in each notification category.
    pipeline_interests: FxHashMap<ConstellationInterest, FxHashSet<PipelineId>>,

    /// The set of all the pipelines in the browser.  (See the `pipeline` module
    /// for more details.)
    pipelines: FxHashMap<PipelineId, Pipeline>,
    pending_http: FxHashMap<PipelineId, PendingHttpNavigation>,
    navigation_sender: Sender<NavigationResult>,
    navigation_receiver: Receiver<NavigationResult>,

    worker_animation_frame_providers: FxHashMap<WorkerId, WorkerAnimationFrameProvider>,

    /// Browser-owned dedicated worker processes, keyed by their `WorkerId`.
    #[cfg(feature = "multiprocess")]
    dedicated_worker_hosts: FxHashMap<WorkerId, DedicatedWorkerHost>,

    /// The set of all the browsing contexts in the browser.
    browsing_contexts: FxHashMap<BrowsingContextId, BrowsingContext>,

    /// Pipeline IDs are namespaced in order to avoid name collisions,
    /// and the namespaces are allocated by the constellation.
    next_pipeline_namespace_id: Cell<PipelineNamespaceId>,

    /// Senders to notify WebDriver of navigation events, keyed by webview.
    webdriver_load_status_senders: FxHashMap<WebViewId, GenericSender<WebDriverLoadStatusMessage>>,

    /// The top-level browsing contexts with a navigation in progress, as last reported to
    /// WebDriver.
    webdriver_navigating_webviews: FxHashSet<WebViewId>,

    /// Are we shutting down?
    shutting_down: bool,

    /// Have we seen any warnings? Hopefully always empty!
    /// The buffer contains `(thread_name, reason)` entries.
    handled_warnings: VecDeque<(Option<String>, String)>,

    /// The random number generator and probability for closing pipelines.
    /// This is for testing the hardening of the constellation.
    random_pipeline_closure: Option<(SmallRng, f32)>,

    /// Phantom data that keeps the Rust type system happy.
    phantom: PhantomData<(STF, SWF)>,

    /// Entry point to create and get channels to a WebGLThread.
    #[cfg(feature = "webgl")]
    pub(crate) webgl_threads: Option<servo_canvas_traits::webgl::WebGLThreads>,

    /// The XR device registry
    pub(crate) webxr_registry: Option<webxr_api::Registry>,

    /// Lazily initialized channels for canvas paint thread.
    canvas: OnceCell<(Sender<ConstellationCanvasMsg>, GenericSender<CanvasMsg>)>,

    /// Navigation requests from script awaiting approval from the embedder.
    pending_approval_navigations: PendingApprovalNavigations,

    /// Bitmask which indicates which combination of mouse buttons are
    /// currently being pressed.
    pressed_mouse_buttons: MouseButtons,

    /// The currently activated keyboard modifiers.
    active_keyboard_modifiers: Modifiers,

    /// If True, exits on thread failure instead of displaying about:failure
    hard_fail: bool,

    /// Pipeline ID of the active media session.
    active_media_session: Option<PipelineId>,

    /// Aggregate screen wake lock count across all webviews. The provider is notified
    /// only when this transitions 0→1 (acquire) or N→0 (release).
    screen_wake_lock_count: u32,

    /// Provider for OS-level screen wake lock acquisition and release.
    wake_lock_provider: Box<dyn WakeLockDelegate>,

    /// The image bytes associated with the BrokenImageIcon embedder resource.
    /// Read during startup and provided to image caches that are created
    /// on an as-needed basis, rather than retrieving it every time.
    #[cfg(feature = "multiprocess")]
    pub(crate) broken_image_icon_data: ResourceBytes,

    /// The process manager.
    #[cfg(feature = "multiprocess")]
    pub(crate) process_manager: crate::process_manager::ProcessManager,

    /// The async runtime.
    async_runtime: Box<dyn AsyncRuntime>,

    /// A vector of [`JoinHandle`]s used to ensure full termination of threaded [`EventLoop`]s
    /// which are runnning in the same process.
    event_loop_join_handles: Vec<JoinHandle<()>>,

    /// A list of URLs that can access privileged internal APIs.
    pub(crate) privileged_urls: Vec<ServoUrl>,
    pub(crate) unprivileged_document_urls: Vec<ServoUrl>,
    /// Custom URL schemes registered by the embedder that may be loaded as
    /// browser-owned navigations.
    registered_schemes: Vec<String>,

    /// The [`ImageCacheFactory`] to use for all `ScriptThread`s when we are running in
    /// single-process mode. In multi-process mode, each process will create its own
    /// [`ImageCacheFactoryImpl`].
    pub(crate) image_cache_factory: Arc<ImageCacheFactoryImpl>,

    /// A map from `UserContentManagerId` to the `UserContents` for that manager.
    /// Multiple `WebView`s can share the same `UserContentManager` and any mutations
    /// to the `UserContents` need to be forwared to all the `ScriptThread`s that host
    /// the relevant `WebView`.
    pub(crate) user_contents_for_manager_id: FxHashMap<UserContentManagerId, UserContents>,

    /// Whether Servo is online or not. This is controlled by the embedder.
    online: bool,
}

/// State needed to construct a constellation.
pub struct InitialConstellationState {
    /// A channel through which messages can be sent to the embedder. This is not used by the `Constellation`
    /// itself but only needed to create an `EventLoop`.
    /// Messages from the `Constellation` to the embedder are sent using the `constellation_to_embedder_proxy`
    pub embedder_proxy: EmbedderProxy,

    /// A channel through which messages can be sent to the embedder.
    pub constellation_to_embedder_proxy: GenericEmbedderProxy<ConstellationToEmbedderMsg>,

    /// A channel through which messages can be sent to `Paint` in-process.
    pub paint_proxy: PaintProxy,

    /// A channel to the developer tools, if applicable.
    #[cfg(feature = "devtools")]
    pub devtools_sender: Option<Sender<DevtoolsControlMsg>>,

    /// A channel to the bluetooth thread.
    #[cfg(feature = "bluetooth")]
    pub bluetooth_thread: GenericSender<BluetoothRequest>,

    /// A proxy to the `SystemFontService` which manages the list of system fonts.
    pub system_font_service: Arc<SystemFontServiceProxy>,

    /// A channel to the resource thread.
    pub public_resource_threads: BrowserResourceThreads,

    /// A channel to the resource thread.
    pub private_resource_threads: BrowserResourceThreads,

    /// A channel to the storage thread.
    pub public_storage_threads: StorageThreads,
    pub worker_store: Box<dyn storage_traits::service_worker::WorkerRegistrationStore>,

    /// A channel to the storage thread.
    pub private_storage_threads: StorageThreads,

    /// A channel to the time profiler thread.
    pub time_profiler_chan: time::ProfilerChan,

    /// A channel to the memory profiler thread.
    pub mem_profiler_chan: mem::ProfilerChan,

    /// A [`WebRenderExternalImageIdManager`] used to lazily start up the WebGPU threads.
    pub webrender_external_image_id_manager: WebRenderExternalImageIdManager,

    /// Entry point to create and get channels to a WebGLThread.
    #[cfg(feature = "webgl")]
    pub webgl_threads: Option<servo_canvas_traits::webgl::WebGLThreads>,

    /// The XR device registry
    pub webxr_registry: Option<webxr_api::Registry>,

    #[cfg(feature = "webgpu")]
    pub wgpu_image_map: WebGpuExternalImageMap,

    /// A list of URLs that can access privileged internal APIs.
    pub privileged_urls: Vec<ServoUrl>,
    pub unprivileged_document_urls: Vec<ServoUrl>,
    /// Custom URL schemes registered by the embedder that may be loaded as
    /// browser-owned navigations.
    pub registered_schemes: Vec<String>,

    /// The async runtime.
    pub async_runtime: Box<dyn AsyncRuntime>,

    /// The wake lock provider for acquiring and releasing OS-level screen wake locks.
    pub wake_lock_provider: Box<dyn WakeLockDelegate>,
}

/// The number of warnings to include in each crash report.
const WARNINGS_BUFFER_SIZE: usize = 32;

impl<STF, SWF> Constellation<STF, SWF>
where
    STF: ScriptThreadFactory,
    SWF: ServiceWorkerManagerFactory,
{
    /// Create a new constellation thread.
    #[servo_tracing::instrument(skip(state, layout_factory))]
    pub fn start(
        embedder_to_constellation_receiver: Receiver<EmbedderToConstellationMessage>,
        state: InitialConstellationState,
        layout_factory: Arc<dyn LayoutFactory>,
        random_pipeline_closure_probability: Option<f32>,
        random_pipeline_closure_seed: Option<usize>,
        hard_fail: bool,
    ) {
        thread::Builder::new()
            .name("Constellation".to_owned())
            .spawn(move || {
                servo_base::threadboost::boost_thread(ThreadPriority::Elevated, BoostAffinity::Boost);
                let (script_sender, script_receiver) = unbounded();
                let (navigation_sender, navigation_receiver) = unbounded();

                let (namespace_ipc_sender, namespace_ipc_receiver) =
                    generic_channel::channel().expect("ipc channel failure");
                let namespace_receiver = namespace_ipc_receiver.route_preserving_errors();

                let (background_hang_monitor_ipc_sender, background_hang_monitor_ipc_receiver) =
                    generic_channel::channel().expect("ipc channel failure");
                let background_hang_monitor_receiver =
                    background_hang_monitor_ipc_receiver.route_preserving_errors();

                let (sw_manager_sender, sw_manager_receiver) = unbounded();
                let (shared_worker_exit_sender, shared_worker_exit_receiver) = unbounded();

                // If we are in multiprocess mode,
                // a dedicated per-process hang monitor will be initialized later inside the content process.
                // See run_content_process in servo/lib.rs

                let (
                    background_monitor_register,
                    background_monitor_register_join_handle,
                    background_monitor_control_sender
                ) = if opts::get().multiprocess {
                    (None, None, None)
                } else {
                    let (
                        background_hang_monitor_control_ipc_sender,
                        background_hang_monitor_control_ipc_receiver,
                    ) = generic_channel::channel().expect("ipc channel failure");
                    let (register, join_handle) = HangMonitorRegister::init(
                        background_hang_monitor_ipc_sender.clone(),
                        background_hang_monitor_control_ipc_receiver,
                        opts::get().background_hang_monitor,
                    );
                    (
                        Some(register),
                        Some(join_handle),
                        Some(background_hang_monitor_control_ipc_sender),
                    )
                };

                PipelineNamespace::install(CONSTELLATION_PIPELINE_NAMESPACE_ID);

                #[cfg(feature = "webgpu")]
                let webrender_wgpu = WebRenderWGPU {
                    backends: HashMap::new(),
                    webrender_external_image_id_manager: state.webrender_external_image_id_manager,
                    wgpu_image_map: state.wgpu_image_map,
                };

                let broken_image_icon_data = resources::read_bytes(Resource::BrokenImageIcon);

                let mut constellation: Constellation<STF, SWF> = Constellation {
                    event_loops: Default::default(),
                    sw_manager_sender,
                    sw_manager_receiver,
                    shared_worker_managers: Default::default(),
                    shared_worker_manager_hosts: HashMap::new(),
                    shared_worker_exit_sender,
                    shared_worker_exit_receiver,
                    shared_worker_owner_activity: Default::default(),
                    shared_worker_has_loading_document: false,
                    service_workers_pending_update: Default::default(),
                    namespace_receiver,
                    namespace_ipc_sender,
                    script_sender,
                    background_hang_monitor_sender: background_hang_monitor_ipc_sender.clone(),
                    background_hang_monitor_receiver,
                    background_monitor_register,
                    background_monitor_register_join_handle,
                    background_monitor_control_sender,
                    script_receiver,
                    embedder_to_constellation_receiver,
                    layout_factory,
                    embedder_proxy: state.embedder_proxy,
                    constellation_to_embedder_proxy: state.constellation_to_embedder_proxy,
                    paint_proxy: state.paint_proxy,
                    webviews: Default::default(),
                    #[cfg(feature = "devtools")]
                    devtools_sender: state.devtools_sender,
                    #[cfg(feature = "devtools")]
                    script_to_devtools_callback: Default::default(),
                    #[cfg(feature = "bluetooth")]
                    bluetooth_ipc_sender: state.bluetooth_thread,
                    public_resource_threads: state.public_resource_threads,
                    private_resource_threads: state.private_resource_threads,
                    public_storage_threads: state.public_storage_threads,
                    worker_store: state.worker_store,
                    private_storage_threads: state.private_storage_threads,
                    system_font_service: state.system_font_service,
                    sw_managers: Default::default(),
                    sw_manager_process_ids: Default::default(),
                    worker_scopes: Default::default(),
                    message_ports: Default::default(),
                    broadcast_channels: Default::default(),
                    pipeline_interests: Default::default(),
                    pipelines: Default::default(),
                    pending_http: Default::default(),
                    navigation_sender,
                    navigation_receiver,
                    worker_animation_frame_providers: Default::default(),
                    #[cfg(feature = "multiprocess")]
                    dedicated_worker_hosts: Default::default(),
                    browsing_contexts: Default::default(),
                    next_pipeline_namespace_id: Cell::new(FIRST_CONTENT_PIPELINE_NAMESPACE_ID),
                    time_profiler_chan: state.time_profiler_chan,
                    mem_profiler_chan: state.mem_profiler_chan.clone(),
                    phantom: PhantomData,
                    webdriver_load_status_senders: Default::default(),
                    webdriver_navigating_webviews: Default::default(),
                    #[cfg(feature = "webgpu")]
                    webrender_wgpu,
                    shutting_down: false,
                    handled_warnings: VecDeque::new(),
                    random_pipeline_closure: random_pipeline_closure_probability.map(|probability| {
                        let rng = random_pipeline_closure_seed
                            .map(|seed| SmallRng::seed_from_u64(seed as u64))
                            .unwrap_or_else(make_rng);
                        warn!("Randomly closing pipelines using seed {random_pipeline_closure_seed:?}.");
                        (rng, probability)
                    }),
                    #[cfg(feature = "webgl")]
                    webgl_threads: state.webgl_threads,
                    webxr_registry: state.webxr_registry,
                    canvas: OnceCell::new(),
                    pending_approval_navigations: Default::default(),
                    pressed_mouse_buttons: MouseButtons::empty(),
                    active_keyboard_modifiers: Modifiers::empty(),
                    hard_fail,
                    active_media_session: None,
                    screen_wake_lock_count: 0,
                    wake_lock_provider: state.wake_lock_provider,
                    #[cfg(feature = "multiprocess")]
                    broken_image_icon_data: broken_image_icon_data.clone(),
                    #[cfg(feature = "multiprocess")]
                    process_manager: crate::process_manager::ProcessManager::new(
                        background_hang_monitor_ipc_sender.clone(),
                    ),
                    async_runtime: state.async_runtime,
                    event_loop_join_handles: Default::default(),
                    privileged_urls: state.privileged_urls,
                    unprivileged_document_urls: state.unprivileged_document_urls,
                    registered_schemes: state.registered_schemes,
                    image_cache_factory: Arc::new(ImageCacheFactoryImpl::new(
                        broken_image_icon_data,
                    )),
                    user_contents_for_manager_id: Default::default(),
                    // Servo is online by default.
                    online: true,
                };

                constellation.run();
            })
            .expect("Thread spawning failed");
    }

    /// Whether or not the embedder has put Servo in online mode or offline mode.
    pub(crate) fn online(&self) -> bool {
        self.online
    }

    fn has_dedicated_worker_hosts(&self) -> bool {
        #[cfg(feature = "multiprocess")]
        {
            !self.dedicated_worker_hosts.is_empty()
        }
        #[cfg(not(feature = "multiprocess"))]
        {
            false
        }
    }

    fn event_loops(&self) -> Vec<Rc<EventLoop>> {
        self.event_loops
            .iter()
            .filter_map(|weak_event_loop| weak_event_loop.upgrade())
            .collect()
    }

    pub(crate) fn add_event_loop(&mut self, event_loop: &Rc<EventLoop>) {
        self.event_loops.push(Rc::downgrade(event_loop));
    }

    pub(crate) fn add_event_loop_join_handle(&mut self, join_handle: JoinHandle<()>) {
        self.event_loop_join_handles.push(join_handle);
    }

    fn clean_up_finished_script_event_loops(&mut self) {
        self.event_loop_join_handles
            .retain(|join_handle| !join_handle.is_finished());
        self.event_loops
            .retain(|event_loop| event_loop.upgrade().is_some());
    }

    /// The main event loop for the constellation.
    fn run(&mut self) {
        while !self.shutting_down
            || !self.pipelines.is_empty()
            || !self.pending_http.is_empty()
            || !self.shared_worker_manager_hosts.is_empty()
            || self.has_dedicated_worker_hosts()
        {
            // Randomly close a pipeline if --random-pipeline-closure-probability is set
            // This is for testing the hardening of the constellation.
            self.maybe_close_random_pipeline();
            self.handle_request();
            self.finish_completed_session_history_traversal_requests();
            self.update_shared_worker_lifetimes();
            self.clean_up_finished_script_event_loops();
        }
        self.handle_shutdown();

        if !opts::get().multiprocess {
            style::global_style_data::StyleThreadPool::shutdown();
        }

        // Shut down the `FetchThread` if it has been started at any time.
        FetchThread::exit();

        // Note: the last thing the constellation does, is asking the embedder to
        // shut down. This helps ensure we've shut down all our internal threads before
        // de-initializing Servo (see the `thread_count` warning on MacOS).
        debug!("Asking embedding layer to complete shutdown.");
        self.constellation_to_embedder_proxy
            .send(ConstellationToEmbedderMsg::ShutdownComplete);
    }

    /// Helper that sends a message to the event loop of a given pipeline, logging the
    /// given failure message and returning `false` on failure.
    fn send_message_to_pipeline(
        &mut self,
        pipeline_id: PipelineId,
        message: ScriptThreadMessage,
        failure_message: &str,
    ) -> bool {
        let result = match self.pipelines.get(&pipeline_id) {
            Some(pipeline) => pipeline.event_loop.send(message),
            None => {
                warn!("{pipeline_id}: {failure_message}");
                return false;
            },
        };
        if let Err(err) = result {
            self.handle_send_error(pipeline_id, err);
        }
        true
    }

    /// Generate a new pipeline id namespace.
    pub(crate) fn next_pipeline_namespace_id(&self) -> PipelineNamespaceId {
        let pipeline_namespace_id = self.next_pipeline_namespace_id.get();
        self.next_pipeline_namespace_id
            .set(PipelineNamespaceId(pipeline_namespace_id.0 + 1));
        pipeline_namespace_id
    }

    fn browsing_context_group_for_webview_id(
        &self,
        webview_id: &WebViewId,
    ) -> Option<Rc<RefCell<BrowsingContextGroup>>> {
        self.webviews
            .get(webview_id)
            .map(ConstellationWebView::browsing_context_group)
    }

    fn get_event_loop_for_new_pipeline(
        &self,
        load_data: &LoadData,
        group: &Rc<RefCell<BrowsingContextGroup>>,
        parent_pipeline_id: Option<PipelineId>,
        site: Option<&Site>,
        is_private: bool,
    ) -> Option<Rc<EventLoop>> {
        // Never reuse an existing EventLoop when requesting a sandboxed origin.
        if load_data
            .creation_sandboxing_flag_set
            .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG)
        {
            return None;
        }

        // If this is an about:blank or about:srcdoc load, it must share the creator's
        // event loop. This must match the logic in the ScriptThread when determining
        // the proper origin.
        if load_data.url.as_str() == "about:blank" || load_data.url.as_str() == "about:srcdoc" {
            if let Some(parent) =
                parent_pipeline_id.and_then(|pipeline_id| self.pipelines.get(&pipeline_id))
            {
                return (parent.event_loop.is_private() == is_private
                    && Rc::ptr_eq(&parent.event_loop.group, group))
                .then(|| parent.event_loop.clone());
            }

            if let Some(creator) = load_data
                .creator_pipeline_id
                .and_then(|pipeline_id| self.pipelines.get(&pipeline_id))
            {
                return (creator.event_loop.is_private() == is_private
                    && Rc::ptr_eq(&creator.event_loop.group, group))
                .then(|| creator.event_loop.clone());
            }

            // This might happen if a new Pipeline is requested and in the meantime the parent
            // Pipeline has shut down. In this case, just make a new ScriptThread.
            return None;
        }

        group
            .borrow()
            .event_loops
            .get(&(site?.clone(), is_private))?
            .upgrade()
    }

    fn get_or_create_event_loop_for_new_pipeline(
        &mut self,
        group: &Rc<RefCell<BrowsingContextGroup>>,
        parent_pipeline_id: Option<PipelineId>,
        load_data: &LoadData,
        is_private: bool,
    ) -> Result<Rc<EventLoop>, SendError> {
        let site = if load_data
            .creation_sandboxing_flag_set
            .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG)
        {
            None
        } else {
            reusable_event_loop_site(&load_data.url)
        };

        if let Some(event_loop) = self.get_event_loop_for_new_pipeline(
            load_data,
            group,
            parent_pipeline_id,
            site.as_ref(),
            is_private,
        ) {
            return Ok(event_loop);
        }

        let event_loop = EventLoop::spawn(self, is_private, group.clone())?;
        if let Some(site) = site {
            group
                .borrow_mut()
                .event_loops
                .insert((site, is_private), Rc::downgrade(&event_loop));
        }
        Ok(event_loop)
    }

    fn internal_page(&self, url: &ServoUrl) -> Option<InternalPage> {
        if url.is_browser_internal_page(&self.privileged_urls) {
            Some(InternalPage::Privileged)
        } else if self
            .unprivileged_document_urls
            .iter()
            .any(|page| url.is_equal_excluding_fragments(page))
        {
            Some(InternalPage::Display)
        } else {
            None
        }
    }

    /// Helper function for creating a pipeline
    #[expect(clippy::too_many_arguments)]
    fn new_pipeline(
        &mut self,
        new_pipeline_id: PipelineId,
        browsing_context_id: BrowsingContextId,
        webview_id: WebViewId,
        parent_pipeline_id: Option<PipelineId>,
        opener: Option<BrowsingContextId>,
        initial_viewport_details: ViewportDetails,
        // TODO: we have to provide ownership of the LoadData
        // here, because it will be send on an ipc channel,
        // and ipc channels take onership of their data.
        // https://github.com/servo/ipc-channel/issues/138
        mut load_data: LoadData,
        is_private: bool,
        target_snapshot_params: TargetSnapshotParams,
        name: Option<String>,
    ) {
        if self.shutting_down {
            return;
        }

        debug!("Creating new pipeline ({new_pipeline_id:?}) in {browsing_context_id}");
        let (webview_hidden, webview_state) = {
            let Some(webview) = self.webviews.get(&webview_id) else {
                warn!("Tried to create Pipeline for unknown WebViewId: {webview_id:?}");
                return;
            };
            (webview.hidden(), webview.state())
        };

        load_data.creation_sandboxing_flag_set |= target_snapshot_params.sandboxing_flags;

        // Browser-side policy inheritance: nested documents inherit the effective
        // policy of their active parent pipeline, and auxiliary popup documents
        // inherit the effective policy of their opener. Renderer-supplied state
        // can only narrow that policy, never widen it; unrelated top-level
        // navigations drop any renderer-supplied policy container.
        if let Some(parent_id) = parent_pipeline_id {
            let parent_container = self
                .effective_policy_container_for_pipeline(parent_id)
                .unwrap_or_else(
                    net_traits::policy_container::PolicyContainer::deny_all_permissions,
                );
            let mut container = load_data
                .policy_container
                .as_ref()
                .map(|container| (**container).clone())
                .unwrap_or_else(
                    net_traits::policy_container::PolicyContainer::deny_all_permissions,
                );
            container.csp_list = parent_container.csp_list;
            container.referrer_policy = parent_container.referrer_policy;
            container.permissions_policy = container
                .permissions_policy
                .intersect(&parent_container.permissions_policy);
            load_data.policy_container = Some(std::sync::Arc::new(container));
        } else if let Some(inherited_container) =
            self.auxiliary_policy_container(browsing_context_id, opener)
        {
            let mut container = load_data
                .policy_container
                .as_ref()
                .map(|container| (**container).clone())
                .unwrap_or_default();
            container.csp_list = inherited_container.csp_list;
            container.referrer_policy = inherited_container.referrer_policy;
            container.permissions_policy = container
                .permissions_policy
                .intersect(&inherited_container.permissions_policy);
            load_data.policy_container = Some(std::sync::Arc::new(container));
        } else {
            load_data.policy_container = None;
        }

        // Browser-attested trust flags for navigation requests and committed
        // documents. A compromised renderer must not be able to lower these.
        load_data.has_trustworthy_ancestor_origin = parent_pipeline_id
            .is_some_and(|parent_id| self.ancestors_include_trustworthy_origin(parent_id));
        if let Some(policy) = parent_pipeline_id
            .and_then(|id| self.pipelines.get(&id))
            .map(|pipeline| pipeline.service_worker_document.insecure_requests_policy)
            .or_else(|| {
                self.browsing_contexts
                    .get(&browsing_context_id)
                    .and_then(|ctx| self.pipelines.get(&ctx.pipeline_id))
                    .map(|pipeline| pipeline.service_worker_document.insecure_requests_policy)
            })
            .or_else(|| {
                opener
                    .and_then(|id| self.browsing_contexts.get(&id))
                    .map(|ctx| ctx.pipeline_id)
                    .and_then(|id| self.pipelines.get(&id))
                    .map(|pipeline| pipeline.service_worker_document.insecure_requests_policy)
            })
        {
            load_data.inherited_insecure_requests_policy = Some(policy);
        }

        let user_content_manager_id = self
            .webviews
            .get(&webview_id)
            .and_then(|webview| webview.user_content_manager_id);

        let new_pipeline_info = NewPipelineInfo {
            navigation_request: None,
            webview_state,
            parent_info: parent_pipeline_id,
            new_pipeline_id,
            browsing_context_id,
            opener,
            load_data,
            viewport_details: initial_viewport_details,
            user_content_manager_id,
            target_snapshot_params,
            frame_name: name,
        };
        let scheme = new_pipeline_info.load_data.url.scheme();
        // Browser-owned navigations are limited to an explicit set of standard
        // and internal schemes, internal pages, or schemes explicitly
        // registered by the embedder. `registered_schemes` excludes Servo's
        // internal protocols, so adding a new internal protocol cannot
        // accidentally make content navigation trust it.
        let is_browser_owned_navigation =
            matches!(scheme, "http" | "https" | "file" | "blob" | "data")
                || self
                    .registered_schemes
                    .iter()
                    .any(|registered| registered == scheme)
                || self
                    .internal_page(&new_pipeline_info.load_data.url)
                    .is_some();
        if is_browser_owned_navigation && new_pipeline_info.load_data.js_eval_result.is_none() {
            let load = &new_pipeline_info.load_data;
            let mut document = self.service_worker_document(
                load,
                parent_pipeline_id,
                parent_pipeline_id,
                is_private,
            );
            let nested = parent_pipeline_id.is_some();
            let mut request = load.navigation_request(
                webview_id,
                new_pipeline_id,
                nested,
                document.navigation_partition(nested),
            );
            if pref!(dom_serviceworker_enabled) && matches!(load.url.scheme(), "https" | "http") {
                document.commit(&load.url.origin(), !nested);
                if let Some(key) = document.registration_partition() {
                    self.restore_workers_for_client(
                        key,
                        new_pipeline_id,
                        webview_id,
                        browsing_context_id,
                    );
                    if let Some(manager) = self.sw_managers.get(key) {
                        let sender = manager.sender.clone();
                        if let Ok(route) = GenericCallback::new(move |result| {
                            if let Ok(fetch) = result {
                                let _ = sender.send(ServiceWorkerMsg::Fetch(None, Box::new(fetch)));
                            }
                        }) {
                            request.navigation_controller = Some((manager.token, route));
                        }
                    }
                }
            }
            request.navigation_cookie_partition = document.navigation_cookie_partition();
            let initiator = load.creator_pipeline_id.or(parent_pipeline_id);
            if matches!(load.url.scheme(), "file" | "blob") {
                use net_traits::request::LocalNavigationSource;
                let source = match initiator {
                    Some(id) => self
                        .pipelines
                        .get(&id)
                        .filter(|p| !p.is_closing() && p.event_loop.is_private() == is_private)
                        .and_then(|p| p.network_document_token)
                        .map_or(
                            LocalNavigationSource::Denied,
                            LocalNavigationSource::FromDocument,
                        ),
                    None if !nested
                        && matches!(
                            load.load_origin,
                            servo_constellation_traits::LoadOrigin::Constellation
                                | servo_constellation_traits::LoadOrigin::WebDriver
                        ) =>
                    {
                        LocalNavigationSource::Selected
                    },
                    None => LocalNavigationSource::Denied,
                };
                if load.url.scheme() == "file" {
                    request.file_navigation = Some(source);
                } else {
                    request.blob_navigation = Some(source);
                }
            }
            if initiator.is_some()
                || matches!(
                    load.load_origin,
                    servo_constellation_traits::LoadOrigin::Script(_)
                )
            {
                request.navigation_cookie_site = Some(
                    initiator
                        .and_then(|id| self.pipelines.get(&id))
                        .filter(|pipeline| {
                            pipeline.event_loop.is_private() == is_private && !pipeline.is_closing()
                        })
                        .filter(|pipeline| {
                            !load.reload_from_ui
                                || !load.reload_navigation
                                || pipeline
                                    .navigation
                                    .as_ref()
                                    .is_some_and(|navigation| !navigation.cross_site_for_cookies)
                        })
                        .and_then(|pipeline| pipeline.service_worker_document.partition.as_ref())
                        .filter(|key| !key.cross_site)
                        .map_or_else(
                            || Site::Opaque(ImmutableOrigin::new_opaque()),
                            |key| key.top_level_site.clone(),
                        ),
                );
            }
            let request_id = request.id;
            let mut notifier = NavigationNotifier {
                pipeline: new_pipeline_id,
                request: request_id,
                events: Some(self.navigation_sender.clone()),
            };
            let ready = GenericCallback::new(move |result| notifier.finish(result.ok()));
            let network = if is_private {
                &self.private_resource_threads.browser
            } else {
                &self.public_resource_threads.browser
            };
            let navigation = ready.and_then(|ready| {
                BrowserNavigation::begin(
                    request,
                    network.core_thread.clone(),
                    self.navigation_ancestors(parent_pipeline_id),
                    load.creation_sandboxing_flag_set,
                    ready,
                )
            });
            self.pending_http.insert(
                new_pipeline_id,
                PendingHttpNavigation {
                    info: new_pipeline_info,
                    is_private,
                    request: request_id,
                    navigation: navigation.ok(),
                    history_state: None,
                    certificate_retry: None,
                },
            );
            return;
        }
        self.spawn_selected_pipeline(
            new_pipeline_info,
            is_private,
            webview_hidden,
            None,
            Default::default(),
        );
    }

    fn finish_navigation_selection(
        &mut self,
        id: PipelineId,
        request: RequestId,
        result: Option<NavigationReady>,
    ) {
        let Some(pending) = self.pending_http.get(&id) else {
            return;
        };
        if pending.request != request {
            return;
        }
        let webview_id = pending.info.webview_state.id;
        let valid_parent = pending.info.parent_info.is_none_or(|parent| {
            self.pipelines
                .get(&parent)
                .is_some_and(|p| p.webview_id == webview_id && !p.is_closing())
        });
        if result.is_none()
            || !valid_parent
            || self.shutting_down
            || !self.webviews.contains_key(&webview_id)
        {
            self.handle_abort_load_url_msg(webview_id, id);
            self.pending_http.remove(&id);
            return;
        }
        let Some(mut ready) = result else {
            return;
        };
        let Some(mut pending) = self.pending_http.remove(&id) else {
            return;
        };
        let Some(mut navigation) = pending.navigation.take() else {
            return;
        };
        let Some(webview) = self.webviews.get(&webview_id) else {
            return;
        };
        pending.info.webview_state = webview.state();
        let hidden = webview.hidden();
        let destination = ready.url.clone();
        let isolate = ready.isolate;
        let opener_policy = std::mem::take(&mut ready.opener_policy);
        navigation.select(ready);
        self.spawn_selected_pipeline(
            pending.info,
            pending.is_private,
            hidden,
            Some((navigation, destination, isolate)),
            opener_policy,
        );
        if let Some(pipeline) = self.pipelines.get_mut(&id) {
            pipeline.history_state = pending.history_state;
        }
    }

    fn browser_internal_pipeline(
        &self,
        id: PipelineId,
        token: net_traits::request::NetworkDocumentToken,
    ) -> Option<&Pipeline> {
        self.pipelines.get(&id).filter(|pipeline| {
            pipeline.network_document_token == Some(token)
                && !pipeline.is_closing()
                && (pipeline.internal_page == Some(InternalPage::Privileged)
                    || pref!(expose_servointernals_globally))
                && self.get_activity(id) == DocumentActivity::FullyActive
        })
    }

    pub(crate) fn committed_document_origin(&self, id: PipelineId) -> Option<&ImmutableOrigin> {
        self.pipelines
            .get(&id)?
            .service_worker_document
            .committed_origin
            .as_ref()
    }

    fn spawn_selected_pipeline(
        &mut self,
        mut info: NewPipelineInfo,
        is_private: bool,
        hidden: bool,
        selected: Option<(BrowserNavigation, ServoUrl, bool)>,
        mut opener_policy: net_traits::NavigationOpenerPolicy,
    ) {
        let id = info.new_pipeline_id;
        let webview_id = info.webview_state.id;
        let Some(mut group) = self.browsing_context_group_for_webview_id(&webview_id) else {
            return;
        };
        let selection_group = Rc::downgrade(&group);
        if info.parent_info.is_none() {
            let active = self
                .browsing_contexts
                .get(&info.browsing_context_id)
                .and_then(|bc| self.pipelines.get(&bc.pipeline_id));
            let inherited = selected.is_none() && info.load_data.url.matches_about_blank();
            let destination_origin = if inherited {
                info.load_data
                    .creator_pipeline_id
                    .and_then(|id| self.pipelines.get(&id))
                    .and_then(|creator| {
                        opener_policy.final_policy = creator.opener_policy;
                        creator.service_worker_document.committed_origin.clone()
                    })
            } else {
                Some(
                    selected
                        .as_ref()
                        .map_or(&info.load_data.url, |(_, url, _)| url)
                        .origin(),
                )
            };
            if let Some(active) = active {
                let destination_origin = destination_origin
                    .as_ref()
                    .filter(|_| !selected.as_ref().is_some_and(|(_, _, isolate)| *isolate));
                if opener_policy.requires_switch(
                    active.opener_policy,
                    active.service_worker_document.committed_origin.as_ref(),
                    destination_origin,
                    active.load_data.is_initial_about_blank,
                ) {
                    group = Rc::new(RefCell::new(BrowsingContextGroup::default()));
                    info.opener = None;
                    info.frame_name = None;
                }
            }
        }
        let inherited_permissions_policy =
            self.auxiliary_permissions_policy(info.browsing_context_id, info.opener);
        let result = if let Some((_, destination, isolate)) = &selected {
            // Only the network determines the destination. A CSP-sandboxed response or a
            // response without a verified site must not reuse an existing site's process.
            if *isolate
                || info
                    .load_data
                    .creation_sandboxing_flag_set
                    .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG)
            {
                EventLoop::spawn(self, is_private, group.clone())
            } else {
                let mut load = info.load_data.clone();
                load.url = destination.clone();
                self.get_or_create_event_loop_for_new_pipeline(
                    &group,
                    info.parent_info,
                    &load,
                    is_private,
                )
            }
        } else {
            self.get_or_create_event_loop_for_new_pipeline(
                &group,
                info.parent_info,
                &info.load_data,
                is_private,
            )
        };
        match result
            .and_then(|event_loop| Pipeline::spawn(info, event_loop, self, hidden, selected))
        {
            Ok(mut pipeline) => {
                pipeline.selection_group = Some(selection_group);
                pipeline.opener_policy = opener_policy.final_policy;
                pipeline.inherited_permissions_policy = inherited_permissions_policy;
                self.pipelines.insert(id, pipeline);
            },
            Err(error) => {
                self.handle_send_error(id, error);
                self.handle_abort_load_url_msg(webview_id, id);
            },
        }
    }

    /// Get an iterator for the fully active browsing contexts in a subtree.
    fn fully_active_descendant_browsing_contexts_iter(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> FullyActiveBrowsingContextsIterator<'_> {
        FullyActiveBrowsingContextsIterator::new(
            browsing_context_id,
            &self.browsing_contexts,
            &self.pipelines,
        )
    }

    /// Get an iterator for the fully active browsing contexts in a tree.
    fn fully_active_browsing_contexts_iter(
        &self,
        webview_id: WebViewId,
    ) -> FullyActiveBrowsingContextsIterator<'_> {
        self.fully_active_descendant_browsing_contexts_iter(BrowsingContextId::from(webview_id))
    }

    /// Get an iterator for the browsing contexts in a subtree.
    fn all_descendant_browsing_contexts_iter(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> AllBrowsingContextsIterator<'_> {
        AllBrowsingContextsIterator {
            stack: vec![browsing_context_id],
            pipelines: &self.pipelines,
            browsing_contexts: &self.browsing_contexts,
        }
    }

    /// Enumerate the specified browsing context's ancestor pipelines up to
    /// the top-level pipeline.
    fn ancestor_pipelines_of_browsing_context_iter(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> impl Iterator<Item = &Pipeline> + '_ {
        let mut state: Option<PipelineId> = self
            .browsing_contexts
            .get(&browsing_context_id)
            .and_then(|browsing_context| browsing_context.parent_pipeline_id);
        std::iter::from_fn(move || {
            if let Some(pipeline_id) = state {
                let pipeline = self.pipelines.get(&pipeline_id)?;
                let browsing_context = self.browsing_contexts.get(&pipeline.browsing_context_id)?;
                state = browsing_context.parent_pipeline_id;
                Some(pipeline)
            } else {
                None
            }
        })
    }

    /// Enumerate the specified browsing context's ancestor-or-self pipelines up
    /// to the top-level pipeline.
    fn ancestor_or_self_pipelines_of_browsing_context_iter(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> impl Iterator<Item = &Pipeline> + '_ {
        let this_pipeline = self
            .browsing_contexts
            .get(&browsing_context_id)
            .map(|browsing_context| browsing_context.pipeline_id)
            .and_then(|pipeline_id| self.pipelines.get(&pipeline_id));
        this_pipeline
            .into_iter()
            .chain(self.ancestor_pipelines_of_browsing_context_iter(browsing_context_id))
    }

    /// Create a new browsing context and update the internal bookkeeping.
    #[expect(clippy::too_many_arguments)]
    fn new_browsing_context(
        &mut self,
        browsing_context_id: BrowsingContextId,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        parent_pipeline_id: Option<PipelineId>,
        viewport_details: ViewportDetails,
        is_private: bool,
        inherited_secure_context: Option<bool>,
        inherited_upgrade_insecure_navigations_set: HashSet<UpgradeInsecureNavigations>,
    ) {
        debug!("{browsing_context_id}: Creating new browsing context");
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            println!("Adding BrowsingContext for unknown WebView: {webview_id:?}");
            return;
        };

        // Override the viewport details if we have a pending change for that browsing context.
        let viewport_details = webview
            .take_pending_viewport_details(&browsing_context_id)
            .unwrap_or(viewport_details);
        let browsing_context = BrowsingContext::new(
            browsing_context_id,
            webview_id,
            pipeline_id,
            parent_pipeline_id,
            viewport_details,
            is_private,
            inherited_secure_context,
            inherited_upgrade_insecure_navigations_set,
        );
        self.browsing_contexts
            .insert(browsing_context_id, browsing_context);

        // If this context is a nested container, attach it to parent pipeline.
        if let Some(parent_pipeline_id) = parent_pipeline_id
            && let Some(parent) = self.pipelines.get_mut(&parent_pipeline_id)
        {
            parent.add_child(browsing_context_id);
        }
    }

    /// Handles loading pages, navigation, and granting access to `Paint`.
    #[servo_tracing::instrument(skip_all)]
    fn handle_request(&mut self) {
        #[expect(clippy::large_enum_variant)]
        #[derive(Debug)]
        enum Request {
            ServiceWorkerManager(ServiceWorkerManagerEvent),
            SharedWorkerManagerExited(ScriptEventLoopId),
            Navigation(NavigationResult),
            PipelineNamespace(PipelineNamespaceRequest),
            Script(IncomingScriptMessage),
            BackgroundHangMonitor(HangAlert),
            Embedder(EmbedderToConstellationMessage),
            #[cfg_attr(not(feature = "multiprocess"), expect(unused))]
            RemoveProcess(usize),
        }
        // Get one incoming request.
        // This is one of the few places where `Paint` is
        // allowed to panic. If one of the receiver.recv() calls
        // fails, it is because the matching sender has been
        // reclaimed, but this can't happen in normal execution
        // because the constellation keeps a pointer to the sender,
        // so it should never be reclaimed. A possible scenario in
        // which receiver.recv() fails is if some unsafe code
        // produces undefined behaviour, resulting in the destructor
        // being called. If this happens, there's not much we can do
        // other than panic.
        let mut sel = Select::new();
        sel.recv(&self.sw_manager_receiver);
        sel.recv(&self.namespace_receiver);
        sel.recv(&self.script_receiver);
        sel.recv(&self.background_hang_monitor_receiver);
        sel.recv(&self.embedder_to_constellation_receiver);
        sel.recv(&self.shared_worker_exit_receiver);
        sel.recv(&self.navigation_receiver);

        #[cfg(feature = "multiprocess")]
        self.process_manager.register(&mut sel);

        let request = {
            let oper = {
                let _span = profile_traits::trace_span!("handle_request::select").entered();
                sel.select()
            };
            let index = oper.index();

            match index {
                0 => Ok(Request::ServiceWorkerManager(
                    oper.recv(&self.sw_manager_receiver)
                        .expect("Unexpected service worker manager channel disconnect"),
                )),
                1 => oper
                    .recv(&self.namespace_receiver)
                    .expect("Unexpected script channel panic in constellation")
                    .map(Request::PipelineNamespace),
                2 => oper
                    .recv(&self.script_receiver)
                    .expect("Unexpected script channel panic in constellation")
                    .map(Request::Script),
                3 => oper
                    .recv(&self.background_hang_monitor_receiver)
                    .expect("Unexpected BHM channel panic in constellation")
                    .map(Request::BackgroundHangMonitor),
                4 => Ok(Request::Embedder(
                    oper.recv(&self.embedder_to_constellation_receiver)
                        .expect("Unexpected embedder channel panic in constellation"),
                )),
                5 => Ok(Request::SharedWorkerManagerExited(
                    oper.recv(&self.shared_worker_exit_receiver)
                        .expect("Unexpected shared worker exit channel disconnect"),
                )),
                6 => Ok(Request::Navigation(
                    oper.recv(&self.navigation_receiver)
                        .expect("navigation sender is retained by Constellation"),
                )),
                _ => {
                    // This can only be a error reading on a closed lifeline receiver.
                    let process_index = index - 7;
                    #[cfg(feature = "multiprocess")]
                    let _ = oper.recv(self.process_manager.receiver_at(process_index));
                    Ok(Request::RemoveProcess(process_index))
                },
            }
        };

        let request = match request {
            Ok(request) => request,
            Err(err) => return error!("Deserialization failed ({}).", err),
        };

        match request {
            Request::Navigation(NavigationResult::Response(id, request, ready)) => {
                self.finish_navigation_selection(id, request, ready)
            },
            Request::Navigation(NavigationResult::ApprovedCertificate(view, owner, retry)) => {
                self.retry_certificate_navigation(view, owner, retry)
            },
            Request::SharedWorkerManagerExited(manager_id) => {
                #[cfg(feature = "multiprocess")]
                let manager_tokens = self
                    .shared_worker_managers
                    .iter()
                    .filter_map(|(_, (id, connection))| {
                        (*id == manager_id).then_some(connection.token)
                    })
                    .collect::<Vec<_>>();
                if let Some(host) = self.shared_worker_manager_hosts.remove(&manager_id) {
                    self.shared_worker_managers
                        .retain(|_, (id, _)| *id != manager_id);
                    #[cfg(feature = "multiprocess")]
                    for token in manager_tokens {
                        self.terminate_dedicated_workers_for_manager_token(token);
                    }
                    match host {
                        SharedWorkerManagerHost::Thread(handle) => {
                            if handle.join().is_err() {
                                error!("Failed to join SharedWorker manager");
                            }
                        },
                        #[cfg(feature = "multiprocess")]
                        SharedWorkerManagerHost::Process(process) => {
                            self.process_manager.reap(process)
                        },
                        #[cfg(feature = "multiprocess")]
                        SharedWorkerManagerHost::RegisteredProcess => {
                            if let Some(process) = self.process_manager.remove_named(manager_id) {
                                self.process_manager.reap(process);
                            }
                        },
                    }
                }
            },
            Request::ServiceWorkerManager((key, token, message)) => {
                if self
                    .sw_managers
                    .get(&key)
                    .is_some_and(|manager| manager.token == token)
                {
                    if let Some(message) = message {
                        self.handle_request_from_service_worker_manager(key, message);
                    } else {
                        self.drop_sw_manager(&key);
                    }
                }
            },
            Request::PipelineNamespace(message) => {
                self.handle_request_for_pipeline_namespace(message)
            },
            Request::Embedder(message) => self.handle_request_from_embedder(message),
            Request::Script(message) => {
                self.handle_request_from_script(message);
            },
            Request::BackgroundHangMonitor(message) => {
                self.handle_request_from_background_hang_monitor(message);
            },
            #[cfg(feature = "multiprocess")]
            Request::RemoveProcess(index) => self.process_manager.remove(index),
            #[cfg(not(feature = "multiprocess"))]
            Request::RemoveProcess(_) => {},
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_request_for_pipeline_namespace(&mut self, request: PipelineNamespaceRequest) {
        let PipelineNamespaceRequest(sender) = request;
        let _ = sender.send(self.next_pipeline_namespace_id());
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_request_from_background_hang_monitor(&mut self, message: HangAlert) {
        warn!("Component hang alert: {:?}", message);
        let HangAlert::Permanent(component_id, annotation, _) = message else {
            return;
        };
        let reason = match annotation {
            HangAnnotation::ResourceLimit(ResourceLimitKind::Memory) => {
                "Content process exceeded its memory resource limit and was terminated".to_owned()
            },
            HangAnnotation::ResourceLimit(ResourceLimitKind::Cpu) => {
                "Content process exceeded its CPU resource limit and was terminated".to_owned()
            },
            HangAnnotation::Script(_) => "Content process hung and was terminated".to_owned(),
        };
        #[cfg(feature = "multiprocess")]
        {
            let event_loop_id = component_id.0;
            if self.process_manager.kill_event_loop(event_loop_id) {
                self.handle_terminated_content_process(event_loop_id, reason);
            }
        }
        #[cfg(not(feature = "multiprocess"))]
        let _ = (component_id, reason);
    }

    #[cfg(feature = "multiprocess")]
    fn handle_terminated_content_process(
        &mut self,
        event_loop_id: ScriptEventLoopId,
        reason: String,
    ) {
        #[cfg(feature = "multiprocess")]
        if let Some(worker_id) = self
            .dedicated_worker_hosts
            .iter()
            .find_map(|(id, host)| (host.monitor_id == event_loop_id).then_some(*id))
        {
            self.terminate_dedicated_worker_and_children(worker_id);
            return;
        }
        if let Some(key) = self
            .sw_manager_process_ids
            .iter()
            .find_map(|(key, id)| (*id == event_loop_id).then(|| key.clone()))
        {
            self.drop_sw_manager(&key);
            return;
        }
        if self
            .shared_worker_manager_hosts
            .contains_key(&event_loop_id)
        {
            let manager_tokens = self
                .shared_worker_managers
                .iter()
                .filter_map(|(_, (id, connection))| {
                    (*id == event_loop_id).then_some(connection.token)
                })
                .collect::<Vec<_>>();
            self.shared_worker_managers
                .retain(|_, (id, _)| *id != event_loop_id);
            #[cfg(feature = "multiprocess")]
            for token in manager_tokens {
                self.terminate_dedicated_workers_for_manager_token(token);
            }
            if let Some(host) = self.shared_worker_manager_hosts.remove(&event_loop_id) {
                match host {
                    SharedWorkerManagerHost::Thread(handle) => {
                        if handle.join().is_err() {
                            error!("Failed to join SharedWorker manager");
                        }
                    },
                    SharedWorkerManagerHost::Process(process) => {
                        self.process_manager.reap(process);
                    },
                    SharedWorkerManagerHost::RegisteredProcess => {
                        if let Some(process) = self.process_manager.remove_named(event_loop_id) {
                            self.process_manager.reap(process);
                        }
                    },
                }
            }
            return;
        }
        self.handle_panic(Some(event_loop_id), reason, None);
    }

    fn handle_request_from_service_worker_manager(
        &mut self,
        manager_key: DocumentStorageKey,
        message: ServiceWorkerManagerMsg,
    ) {
        match message {
            ServiceWorkerManagerMsg::RegistrationPresent(scope, id) => {
                if scope.origin() == manager_key.origin && scope.is_service_worker_url() {
                    self.worker_scopes
                        .entry(manager_key)
                        .or_default()
                        .insert(scope, id);
                }
            },
            ServiceWorkerManagerMsg::StoreRegistration(scope, record, deadline, reply) => {
                let owner = manager_key.network_context();
                let result = if manager_key.is_private || scope.origin() != owner.origin {
                    false
                } else if let Some(worker) = record {
                    worker.scope == scope
                        && self.worker_store.save(&owner, &worker, deadline).is_ok()
                } else {
                    self.worker_store.remove(&owner, &scope, deadline).is_ok()
                };
                if reply.send(result).is_err() && result {
                    // A disconnected manager cannot reconcile a committed mutation. Its next
                    // generation restores the partition from durable storage.
                    self.drop_sw_manager(&manager_key);
                }
            },
            ServiceWorkerManagerMsg::CookieSubscriptions(request) => {
                let scope = request.scope;
                let registration = request.registration;
                let Some(manager) = self
                    .sw_managers
                    .get(&manager_key)
                    .map(|manager| &manager.sender)
                    .filter(|_| {
                        scope.origin() == manager_key.origin && pref!(dom_cookiestore_enabled)
                    })
                    .cloned()
                else {
                    let _ = request.reply.send(Err(()));
                    return;
                };
                let event_scope = scope.clone();
                let Ok(events) = GenericCallback::new(move |result| {
                    if let Ok(changes) = result {
                        let _ = manager.send(ServiceWorkerMsg::CookieChanged(
                            event_scope.clone(),
                            registration,
                            changes,
                        ));
                    }
                }) else {
                    let _ = request.reply.send(Err(()));
                    return;
                };
                let network = if manager_key.is_private {
                    &self.private_resource_threads.browser
                } else {
                    &self.public_resource_threads.browser
                };
                let key = manager_key.cookie_registration_key(scope, registration);
                if network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::WorkerCookieSubscriptions(
                        key,
                        request.operation,
                        request.reply.clone(),
                        events,
                    ))
                    .is_err()
                {
                    let _ = request.reply.send(Err(()));
                }
            },
            ServiceWorkerManagerMsg::ForgetCookieSubscriptions(scope, registration) => {
                if let Some(scopes) = self.worker_scopes.get_mut(&manager_key)
                    && scopes.get(&scope) == Some(&registration)
                {
                    scopes.remove(&scope);
                }
                if scope.origin() == manager_key.origin {
                    let network = if manager_key.is_private {
                        &self.private_resource_threads.browser
                    } else {
                        &self.public_resource_threads.browser
                    };
                    let _ = network.core_thread.send(
                        net_traits::CoreResourceMsg::ForgetWorkerCookieSubscriptions(
                            manager_key.cookie_registration_key(scope, registration),
                        ),
                    );
                }
            },
            ServiceWorkerManagerMsg::UpdateWorkerState { worker_id, state } => {
                // Continuation of <https://w3c.github.io/ServiceWorker/#update-state-algorithm>
                // Step 4: For each settingsObject of settingsObjects, queue a task on settingsObject’s responsible event loop

                // Note: we need to track queued tasks per worker because of the "Wait for all the tasks queued"
                // happening at Step 21 of <https://w3c.github.io/ServiceWorker/#installation-algorithm>.
                let pending_update = self
                    .service_workers_pending_update
                    .entry(worker_id)
                    .or_insert_with(|| ServiceWorkerPendingUpdate {
                        manager_key: manager_key.clone(),
                        pipelines: Default::default(),
                        installed: false,
                    });
                if pending_update.manager_key != manager_key {
                    return;
                }
                pending_update.installed |=
                    state == servo_constellation_traits::ServiceWorkerState::Installed;
                self.pipelines
                    .values()
                    .filter(|pipeline| {
                        pipeline.service_worker_document.registration_partition()
                            == Some(&manager_key)
                    })
                    .for_each(|pipeline| {
                        if pipeline
                            .event_loop
                            .send(ScriptThreadMessage::UpdateServiceWorkerState {
                                webview_id: pipeline.webview_id,
                                pipeline_id: pipeline.id,
                                worker_id,
                                state: state.clone(),
                            })
                            .is_err()
                        {
                            error!(
                                "Failed to send UpdateServiceWorkerState to pipeline {}",
                                pipeline.id
                            );
                        } else {
                            let entry = pending_update.pipelines.entry(pipeline.id).or_insert(0);
                            *entry = entry.checked_add(1).unwrap_or(*entry);
                        }
                    });
                if pending_update.pipelines.is_empty() {
                    let installed = pending_update.installed;
                    self.service_workers_pending_update.remove(&worker_id);
                    if !installed {
                        return;
                    }
                    if let Some(manager) = self.sw_managers.get(&manager_key) {
                        if manager
                            .sender
                            .send(ServiceWorkerMsg::FinishInstall(worker_id))
                            .is_err()
                        {
                            error!("Failed to send FinishInstall for worker {}", worker_id);
                        }
                    } else {
                        warn!("Unable to send FinishInstall for worker {}", worker_id);
                    }
                }
            },
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_request_from_embedder(&mut self, message: EmbedderToConstellationMessage) {
        trace_msg_from_embedder!(message, "Received embedder message");
        match message {
            EmbedderToConstellationMessage::WorkerRegistrationSites(reply) => {
                let Ok(mut sites) = self.worker_store.sites() else {
                    let _ = reply.send(Err(net_traits::SiteDataError::Storage));
                    return;
                };
                for (key, scopes) in &self.worker_scopes {
                    if !scopes.is_empty() {
                        sites.extend(key.site_names());
                    }
                }
                sites.sort();
                sites.dedup();
                let _ = reply.send(Ok(sites));
            },
            EmbedderToConstellationMessage::ClearWorkerRegistrationSites(sites, reply) => {
                if self.worker_store.clear_sites(&sites).is_err() {
                    let _ = reply.send(Err(net_traits::SiteDataError::Storage));
                    return;
                }
                let keys: Vec<_> = self
                    .sw_managers
                    .keys()
                    .filter(|key| key.site_names().iter().any(|site| sites.contains(site)))
                    .cloned()
                    .collect();
                for key in keys {
                    self.drop_sw_manager(&key);
                }
                let _ = reply.send(Ok(()));
            },
            EmbedderToConstellationMessage::CheckLocalNetwork(access, reply) => {
                self.check_local_network(access, reply);
            },
            EmbedderToConstellationMessage::ResolveLocalNetwork(id, token, allow) => {
                let active = self
                    .webviews
                    .get(&id)
                    .and_then(|view| view.local_network.owner(&token))
                    .is_some_and(|key| {
                        self.pending_http
                            .get(&key.pipeline)
                            .is_some_and(|p| p.info.webview_state.id == id)
                            || (self.committed_document_origin(key.pipeline) == Some(&key.source)
                                && self.get_activity(key.pipeline) == DocumentActivity::FullyActive)
                    });
                if let Some(view) = self.webviews.get_mut(&id) {
                    view.local_network
                        .resolve(&token, allow && active && view.can_prompt_user());
                }
            },
            EmbedderToConstellationMessage::Exit => {
                self.handle_exit();
            },
            EmbedderToConstellationMessage::ConfirmFilePicker(id, origin, token, reply) => {
                if self.committed_document_origin(id.pipeline_id) == Some(&origin)
                    && self.get_activity(id.pipeline_id) == DocumentActivity::FullyActive
                    && let Some((request, active)) = self
                        .webviews
                        .get_mut(&id.webview_id)
                        .and_then(|view| view.confirm_file_picker(id, token))
                {
                    self.constellation_to_embedder_proxy.send(
                        ConstellationToEmbedderMsg::ShowFilePicker(id, request, active, reply),
                    );
                } else {
                    let _ = reply.send(None);
                }
            },
            EmbedderToConstellationMessage::ResolveClipboardPermission(id, token, decision) => {
                if let Some((pipeline, origin, request)) = self
                    .webviews
                    .get_mut(&id)
                    .and_then(|webview| webview.take_clipboard(&token))
                {
                    if matches!(decision, embedder_traits::AllowOrDeny::Allow)
                        && self.foreground_document_origin(id, pipeline).as_ref() == Some(&origin)
                    {
                        if let Some(view) = self.webviews.get(&id) {
                            self.constellation_to_embedder_proxy.send(
                                ConstellationToEmbedderMsg::AccessClipboardText(
                                    id,
                                    view.clipboard_epoch(),
                                    request,
                                ),
                            );
                        }
                    } else {
                        request.deny();
                    }
                }
            },
            EmbedderToConstellationMessage::AllowNavigationResponse(pipeline_id, allowed) => {
                self.handle_allow_navigation_response(pipeline_id, allowed);
            },
            // Load a new page from a typed url
            // If there is already a pending page (self.pending_changes), it will not be overridden;
            // However, if the id is not encompassed by another change, it will be.
            EmbedderToConstellationMessage::LoadUrl(webview_id, url_request) => {
                let mut load_data = LoadData::new_for_new_unrelated_webview(url_request.url);

                if !url_request.headers.is_empty() {
                    load_data.headers.extend(url_request.headers);
                }

                let ctx_id = BrowsingContextId::from(webview_id);
                let pipeline_id = match self.browsing_contexts.get(&ctx_id) {
                    Some(ctx) => ctx.pipeline_id,
                    None => {
                        return warn!("{}: LoadUrl for unknown browsing context", webview_id);
                    },
                };
                // Since this is a top-level load, initiated by the embedder, go straight to load_url,
                // bypassing schedule_navigation.
                self.load_url(
                    webview_id,
                    pipeline_id,
                    load_data,
                    NavigationHistoryBehavior::Push,
                    TargetSnapshotParams::default(),
                );
            },
            // Create a new top level browsing context. Will use response_chan to return
            // the browsing context id.
            EmbedderToConstellationMessage::NewWebView(url, new_webview_details, is_private) => {
                self.handle_new_top_level_browsing_context(url, new_webview_details, is_private);
            },
            // Close a top level browsing context.
            EmbedderToConstellationMessage::CloseWebView(webview_id) => {
                self.handle_close_top_level_browsing_context(webview_id);
            },
            EmbedderToConstellationMessage::SetWebViewHasSystemFocus(
                webview_id,
                has_system_focus,
            ) => {
                self.handle_set_has_system_focus(webview_id, has_system_focus);
            },
            // Handle a forward or back request
            EmbedderToConstellationMessage::TraverseHistory(request) => {
                self.handle_traverse_session_history_msg(request);
            },
            EmbedderToConstellationMessage::ChangeViewportDetails(
                webview_id,
                new_viewport_details,
                size_type,
            ) => {
                self.handle_change_viewport_details_msg(
                    webview_id,
                    new_viewport_details,
                    size_type,
                );
            },
            EmbedderToConstellationMessage::ThemeChange(webview_id, theme) => {
                self.handle_theme_change(webview_id, theme);
            },
            EmbedderToConstellationMessage::TickAnimation(webview_ids) => {
                self.handle_tick_animation(webview_ids)
            },
            EmbedderToConstellationMessage::NoLongerWaitingOnAsynchronousImageUpdates(
                pipeline_ids,
            ) => self.handle_no_longer_waiting_on_asynchronous_image_updates(pipeline_ids),
            EmbedderToConstellationMessage::WebDriverCommand(command) => {
                self.handle_webdriver_msg(command);
            },
            EmbedderToConstellationMessage::Reload(webview_id) => {
                self.handle_reload_msg(webview_id);
            },
            EmbedderToConstellationMessage::LogEntry(event_loop_id, thread_name, entry) => {
                self.handle_log_entry(event_loop_id, thread_name, entry);
            },
            EmbedderToConstellationMessage::ForwardInputEvent(webview_id, event, hit_test) => {
                self.forward_input_event(webview_id, event, hit_test);
            },
            EmbedderToConstellationMessage::RefreshCursor(pipeline_id) => {
                self.handle_refresh_cursor(pipeline_id)
            },
            EmbedderToConstellationMessage::ExitFullScreen(webview_id) => {
                self.handle_exit_fullscreen_msg(webview_id);
            },
            EmbedderToConstellationMessage::MediaSessionAction(action) => {
                self.handle_media_session_action_msg(action);
            },
            EmbedderToConstellationMessage::SetWebViewHidden(webview_id, hidden) => {
                self.set_webview_hidden(webview_id, hidden);
            },
            EmbedderToConstellationMessage::SetScrollStates(pipeline_id, scroll_states) => {
                self.handle_set_scroll_states(pipeline_id, scroll_states)
            },
            EmbedderToConstellationMessage::PaintMetric(pipeline_id, paint_metric_event) => {
                self.handle_paint_metric(pipeline_id, paint_metric_event);
            },
            EmbedderToConstellationMessage::EvaluateJavaScript(
                webview_id,
                evaluation_id,
                script,
            ) => {
                self.handle_evaluate_javascript(webview_id, evaluation_id, script);
            },
            EmbedderToConstellationMessage::CreateMemoryReport(sender) => {
                self.mem_profiler_chan
                    .send(ProfilerMsg::Report(mem::ReportScope::Browser, sender));
            },
            EmbedderToConstellationMessage::SendImageKeysForPipeline(pipeline_id, image_keys) => {
                if let Some(pipeline) = self.pipelines.get(&pipeline_id) {
                    if pipeline
                        .event_loop
                        .send(ScriptThreadMessage::SendImageKeysBatch(
                            pipeline_id,
                            image_keys,
                        ))
                        .is_err()
                    {
                        warn!("Could not send image keys to pipeline {:?}", pipeline_id);
                    }
                } else {
                    warn!(
                        "Keys were generated for a pipeline ({:?}) that was
                            closed before the request could be fulfilled.",
                        pipeline_id
                    )
                }
            },
            EmbedderToConstellationMessage::PreferencesUpdated(updates) => {
                let event_loops = self
                    .pipelines
                    .values()
                    .map(|pipeline| pipeline.event_loop.clone());
                for event_loop in event_loops {
                    let _ = event_loop.send(ScriptThreadMessage::PreferencesUpdated(
                        updates
                            .iter()
                            .map(|(name, value)| (String::from(*name), value.clone()))
                            .collect(),
                    ));
                }
            },
            EmbedderToConstellationMessage::RequestScreenshotReadiness(webview_id) => {
                if let Some(webview) = self.webviews.get_mut(&webview_id) {
                    webview.handle_screenshot_readiness_request(
                        &self.browsing_contexts,
                        &self.pipelines,
                    );
                }
            },
            EmbedderToConstellationMessage::EmbedderControlResponse(id, response) => {
                self.handle_embedder_control_response(id, response);
            },
            EmbedderToConstellationMessage::UserContentManagerAction(
                user_content_manager_id,
                action,
            ) => {
                self.handle_user_content_manager_action(user_content_manager_id, action);
            },
            EmbedderToConstellationMessage::UpdatePinchZoomInfos(pipeline_id, pinch_zoom) => {
                self.handle_update_pinch_zoom_infos(pipeline_id, pinch_zoom);
            },
            EmbedderToConstellationMessage::SetAccessibilityActive(webview_id, active) => {
                self.set_accessibility_active(webview_id, active);
            },
            EmbedderToConstellationMessage::ForwardAccessibilityAction(action_request) => {
                self.forward_accessibility_action(action_request);
            },
            EmbedderToConstellationMessage::ClearSessionHistory(webview_id) => {
                self.handle_clear_session_history(webview_id);
            },
            EmbedderToConstellationMessage::SetNetworkOnlineState(online) => {
                self.handle_set_network_online_state(online);
            },
            EmbedderToConstellationMessage::StoreCacheToDisk(sender) => {
                self.public_resource_threads
                    .browser
                    .store_cache_to_disk(sender);
            },
        }
    }

    fn mutate_user_contents_for_manager_id_and_notify_script_threads(
        &mut self,
        user_content_manager_id: UserContentManagerId,
        callback: impl FnOnce(&mut UserContents),
    ) {
        let event_loops = self.event_loops();
        let user_contents = self
            .user_contents_for_manager_id
            .entry(user_content_manager_id)
            .or_default();

        callback(user_contents);

        for event_loop in event_loops {
            let _ = event_loop.send(ScriptThreadMessage::SetUserContents(
                user_content_manager_id,
                user_contents.clone(),
            ));
        }
    }

    fn handle_user_content_manager_action(
        &mut self,
        user_content_manager_id: UserContentManagerId,
        action: UserContentManagerAction,
    ) {
        match action {
            UserContentManagerAction::AddUserScript(user_script) => {
                self.mutate_user_contents_for_manager_id_and_notify_script_threads(
                    user_content_manager_id,
                    |user_contents| {
                        user_contents.scripts.push(user_script);
                    },
                );
            },
            UserContentManagerAction::RemoveUserScript(user_script_id) => {
                self.mutate_user_contents_for_manager_id_and_notify_script_threads(
                    user_content_manager_id,
                    |user_contents| {
                        user_contents
                            .scripts
                            .retain(|user_script| user_script.id() != user_script_id);
                    },
                );
            },
            UserContentManagerAction::AddUserStyleSheet(user_stylesheet) => {
                self.mutate_user_contents_for_manager_id_and_notify_script_threads(
                    user_content_manager_id,
                    |user_contents| {
                        user_contents.stylesheets.push(user_stylesheet);
                    },
                );
            },
            UserContentManagerAction::RemoveUserStyleSheet(user_stylesheet_id) => {
                self.mutate_user_contents_for_manager_id_and_notify_script_threads(
                    user_content_manager_id,
                    |user_contents| {
                        user_contents
                            .stylesheets
                            .retain(|user_stylesheet| user_stylesheet.id() != user_stylesheet_id);
                    },
                );
            },
            UserContentManagerAction::DestroyUserContentManager => {
                self.user_contents_for_manager_id
                    .remove(&user_content_manager_id);

                for event_loop in self.event_loops() {
                    let _ = event_loop.send(ScriptThreadMessage::DestroyUserContentManager(
                        user_content_manager_id,
                    ));
                }
            },
        }
    }

    fn send_message_to_all_background_hang_monitors(
        &self,
        message: BackgroundHangMonitorControlMsg,
    ) {
        if let Some(background_monitor_control_sender) = &self.background_monitor_control_sender
            && let Err(error) = background_monitor_control_sender.send(message.clone())
        {
            error!("Could not send message ({message:?}) to BHM: {error}");
        }
        for event_loop in self.event_loops() {
            event_loop.send_message_to_background_hang_monitor(&message);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_evaluate_javascript(
        &mut self,
        webview_id: WebViewId,
        evaluation_id: JavaScriptEvaluationId,
        script: String,
    ) {
        let browsing_context_id = BrowsingContextId::from(webview_id);
        let Some(pipeline) = self
            .browsing_contexts
            .get(&browsing_context_id)
            .and_then(|browsing_context| self.pipelines.get(&browsing_context.pipeline_id))
        else {
            self.handle_finish_javascript_evaluation(
                evaluation_id,
                Err(JavaScriptEvaluationError::InternalError),
            );
            return;
        };

        if pipeline
            .event_loop
            .send(ScriptThreadMessage::EvaluateJavaScript(
                webview_id,
                pipeline.id,
                evaluation_id,
                script,
            ))
            .is_err()
        {
            self.handle_finish_javascript_evaluation(
                evaluation_id,
                Err(JavaScriptEvaluationError::InternalError),
            );
        }
    }

    /// Browser-side effective Permissions-Policy for a pipeline.
    ///
    /// Nested documents must have an inherited policy container; a missing one
    /// fails closed. The policy is intersected with the response policy and every
    /// active ancestor's response/inherited policy so a renderer cannot enlarge a
    /// parent restriction.
    fn permissions_policy_for_pipeline(
        &self,
        pipeline_id: PipelineId,
    ) -> Option<net_traits::policy_container::PermissionsPolicy> {
        let pipeline = self.pipelines.get(&pipeline_id)?;
        let mut policy = pipeline.service_worker_document.permissions_policy.clone();
        let inherited = pipeline.load_data.policy_container.as_ref();
        if let Some(policy_container) = inherited {
            policy = policy.intersect(&policy_container.permissions_policy);
        } else if pipeline.browsing_context_id != pipeline.webview_id {
            return None;
        } else if let Some(inherited) = &pipeline.inherited_permissions_policy {
            policy = policy.intersect(inherited);
        }
        let webview_id = pipeline.webview_id;
        let mut visited = FxHashSet::default();
        let mut current_pipeline_id = pipeline_id;
        loop {
            let current = self.pipelines.get(&current_pipeline_id)?;
            if !visited.insert(current.browsing_context_id) || current.webview_id != webview_id {
                return None;
            }
            let context = self.browsing_contexts.get(&current.browsing_context_id)?;
            if context.pipeline_id != current_pipeline_id {
                return None;
            }
            let Some(parent_pipeline_id) = context.parent_pipeline_id else {
                break;
            };
            let parent = self.pipelines.get(&parent_pipeline_id)?;
            if parent.webview_id != webview_id {
                return None;
            }
            let parent_context = self.browsing_contexts.get(&parent.browsing_context_id)?;
            if parent_context.pipeline_id != parent_pipeline_id {
                return None;
            }
            policy = policy.intersect(&parent.service_worker_document.permissions_policy);
            if let Some(policy_container) = &parent.load_data.policy_container {
                policy = policy.intersect(&policy_container.permissions_policy);
            } else if parent.browsing_context_id != parent.webview_id {
                return None;
            }
            current_pipeline_id = parent_pipeline_id;
        }
        Some(policy)
    }

    /// Effective Permissions-Policy inherited by an auxiliary popup context,
    /// if this navigation belongs to one. The active pipeline value is kept
    /// across popup navigations; an opener browsing context is used when a new
    /// auxiliary pipeline is being created.
    fn auxiliary_permissions_policy(
        &self,
        browsing_context_id: BrowsingContextId,
        opener: Option<BrowsingContextId>,
    ) -> Option<net_traits::policy_container::PermissionsPolicy> {
        let active = self
            .browsing_contexts
            .get(&browsing_context_id)
            .and_then(|ctx| self.pipelines.get(&ctx.pipeline_id))
            .and_then(|pipeline| pipeline.inherited_permissions_policy.clone());
        active.or_else(|| {
            opener
                .and_then(|id| self.browsing_contexts.get(&id))
                .map(|ctx| ctx.pipeline_id)
                .and_then(|id| self.permissions_policy_for_pipeline(id))
        })
    }

    /// Browser-effective policy container for a pipeline, or `None` if its
    /// inherited policy state is missing or stale (fail closed).
    fn effective_policy_container_for_pipeline(
        &self,
        pipeline_id: PipelineId,
    ) -> Option<net_traits::policy_container::PolicyContainer> {
        let pipeline = self.pipelines.get(&pipeline_id)?;
        let permissions_policy = self.permissions_policy_for_pipeline(pipeline_id)?;
        let mut container = pipeline.effective_policy_container();
        container.permissions_policy = permissions_policy;
        Some(container)
    }

    /// Policy container inherited by an auxiliary (popup) browsing context
    /// navigation from its current document or its opener. Returns `None` for
    /// unrelated top-level browsing contexts.
    fn auxiliary_policy_container(
        &self,
        browsing_context_id: BrowsingContextId,
        opener: Option<BrowsingContextId>,
    ) -> Option<net_traits::policy_container::PolicyContainer> {
        let inherited_permissions =
            self.auxiliary_permissions_policy(browsing_context_id, opener)?;
        let active_id = self
            .browsing_contexts
            .get(&browsing_context_id)
            .map(|context| context.pipeline_id);
        let mut container = active_id
            .and_then(|id| self.effective_policy_container_for_pipeline(id))
            .or_else(|| {
                opener
                    .and_then(|id| self.browsing_contexts.get(&id))
                    .map(|context| context.pipeline_id)
                    .and_then(|id| self.effective_policy_container_for_pipeline(id))
            })
            .unwrap_or_default();
        container.permissions_policy = container
            .permissions_policy
            .intersect(&inherited_permissions);
        Some(container)
    }

    /// Whether any active ancestor pipeline of `parent_pipeline_id` (including
    /// itself) has a committed document with a potentially trustworthy origin.
    /// Unknown or cyclic ancestry fails closed as trustworthy.
    fn ancestors_include_trustworthy_origin(&self, parent_pipeline_id: PipelineId) -> bool {
        let mut visited = FxHashSet::default();
        let mut current = Some(parent_pipeline_id);
        while let Some(pipeline_id) = current {
            if !visited.insert(pipeline_id) {
                return true;
            }
            let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
                return true;
            };
            if pipeline
                .service_worker_document
                .committed_origin
                .as_ref()
                .is_some_and(|origin| origin.is_potentially_trustworthy())
            {
                return true;
            }
            current = self
                .browsing_contexts
                .get(&pipeline.browsing_context_id)
                .and_then(|context| context.parent_pipeline_id);
        }
        false
    }

    fn browsing_context_ancestors_include_trustworthy_origin(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> bool {
        self.browsing_contexts
            .get(&browsing_context_id)
            .and_then(|context| context.parent_pipeline_id)
            .is_some_and(|parent_id| self.ancestors_include_trustworthy_origin(parent_id))
    }

    /// Browser-attested referrer URL for a local-scheme document created by
    /// `pipeline`: its parent's or creator's committed HTTP(S) URL.
    fn local_document_referrer_source(&self, pipeline: &Pipeline) -> Option<ServoUrl> {
        let parent_pipeline_id = self
            .browsing_contexts
            .get(&pipeline.browsing_context_id)
            .and_then(|context| context.parent_pipeline_id);
        let creator_pipeline_id = if let Some(parent_id) = parent_pipeline_id {
            Some(parent_id)
        } else if let Some(opener_id) = pipeline.opener {
            self.browsing_contexts
                .get(&opener_id)
                .map(|context| context.pipeline_id)
        } else if pipeline.load_data.is_initial_about_blank {
            // A noopener popup starts with an about:blank document that has no
            // creator and therefore no referrer.
            None
        } else {
            pipeline.load_data.creator_pipeline_id
        };
        creator_pipeline_id
            .and_then(|id| self.pipelines.get(&id))
            .filter(|creator| matches!(creator.url.scheme(), "http" | "https"))
            .map(|creator| creator.url.clone())
    }

    /// Whether the pipeline's effective Permissions-Policy allows `feature`.
    fn pipeline_allows_feature(&self, pipeline_id: PipelineId, feature: &str) -> bool {
        let Some(origin) = self.committed_document_origin(pipeline_id) else {
            return false;
        };
        let Some(policy) = self.permissions_policy_for_pipeline(pipeline_id) else {
            return false;
        };
        policy.allows(feature, &origin)
    }

    fn foreground_document_origin(&self, id: WebViewId, pipeline: PipelineId) -> Option<String> {
        let webview = self.webviews.get(&id)?;
        let origin = self.committed_document_origin(pipeline)?;
        if !webview.accepts_foreground_request(pipeline)
            || !origin.is_tuple()
            || !origin.is_potentially_trustworthy()
        {
            return None;
        }
        Some(origin.ascii_serialization().into_owned())
    }

    /// A child can ask on behalf of its own origin only when every active ancestor
    /// belongs to that origin. Use the browser's committed documents for attribution.
    fn notification_prompt_origin(&self, id: WebViewId, source: PipelineId) -> Option<String> {
        let view = self.webviews.get(&id)?;
        let origin = self.committed_document_origin(source)?;
        if !pref!(dom_notification_enabled)
            || !view.can_prompt_user()
            || !origin.is_tuple()
            || !origin.is_potentially_trustworthy()
        {
            return None;
        }
        let focused_browsing_context_id = view.focused_browsing_context_id;
        let mut focus_in_ancestor_chain = false;
        let mut current = source;
        let mut visited = FxHashSet::default();
        loop {
            let pipeline = self.pipelines.get(&current)?;
            let context = self.browsing_contexts.get(&pipeline.browsing_context_id)?;
            if !visited.insert(current)
                || pipeline.is_closing()
                || pipeline.webview_id != id
                || context.pipeline_id != current
                || self.committed_document_origin(current)? != origin
            {
                return None;
            }
            if pipeline.browsing_context_id == focused_browsing_context_id {
                focus_in_ancestor_chain = true;
            }
            match context.parent_pipeline_id {
                Some(parent) => current = parent,
                None => {
                    return (focus_in_ancestor_chain
                        && pipeline.browsing_context_id == id
                        && view.active_top_level_pipeline_id == Some(current))
                    .then(|| origin.ascii_serialization().into_owned());
                },
            }
        }
    }

    fn prompt_document_permission(
        &mut self,
        view: WebViewId,
        origin: Option<String>,
        feature: embedder_traits::PermissionFeature,
        reply: GenericCallback<embedder_traits::AllowOrDeny>,
    ) {
        if let Some(origin) = origin
            && let Some(pending) = self
                .webviews
                .get_mut(&view)
                .and_then(|view| view.reserve_document_permission())
        {
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::PromptDocumentPermission(
                    view, origin, feature, pending, reply,
                ),
            );
        } else if !matches!(feature, embedder_traits::PermissionFeature::Notifications) {
            // Dropping the notification reply reports an unavailable prompt without
            // recording a user denial when a tab is in the background.
            let _ = reply.send(embedder_traits::AllowOrDeny::Deny);
        }
    }

    fn retry_certificate_navigation(
        &mut self,
        view: WebViewId,
        owner: PipelineId,
        retry: net_traits::CertificateNavigationRetry,
    ) {
        let Some(pipeline) = self.pipelines.get(&owner) else {
            return;
        };
        if pipeline.webview_id != view
            || pipeline.browsing_context_id != view
            || pipeline.is_closing()
            || self.get_activity(owner) != DocumentActivity::FullyActive
        {
            return;
        }
        // Preserve the original navigation's policies without replaying a form or custom headers.
        let original = &pipeline.load_data;
        let mut load = LoadData::new_for_new_unrelated_webview(retry.url.clone());
        load.load_origin = original.load_origin.clone();
        // A local endpoint reached by redirect did not receive a direct-navigation grant.
        load.creator_pipeline_id = original
            .creator_pipeline_id
            .or(retry.followed_redirect.then_some(owner));
        load.policy_container = original.policy_container.clone();
        load.creation_sandboxing_flag_set = original.creation_sandboxing_flag_set;
        load.inherited_insecure_requests_policy = original.inherited_insecure_requests_policy;
        load.inherited_secure_context = original.inherited_secure_context;
        load.has_trustworthy_ancestor_origin = original.has_trustworthy_ancestor_origin;
        load.reload_navigation = true;
        if let Some(id) = self.load_url(
            view,
            owner,
            load,
            NavigationHistoryBehavior::Replace,
            TargetSnapshotParams::default(),
        ) && let Some(pending) = self.pending_http.get_mut(&id)
        {
            pending.certificate_retry = Some(retry);
        }
    }

    fn check_local_network(
        &mut self,
        access: net_traits::request::LocalNetworkAccess,
        reply: tokio::sync::oneshot::Sender<bool>,
    ) {
        use servo_constellation_traits::LoadOrigin;
        let id = access.webview;
        let (owner, source) = if let Some(pending) = self.pending_http.get(&access.pipeline) {
            if pending.request != access.request
                || pending.is_private != access.private_profile
                || pending.info.webview_state.id != id
            {
                return;
            }
            let load = &pending.info.load_data;
            let creator = load.creator_pipeline_id.or(pending.info.parent_info);
            if pending
                .certificate_retry
                .as_ref()
                .is_some_and(|retry| !retry.permits_local_retry(&access))
            {
                if access.first_hop && access.destination != load.url.origin() {
                    return;
                }
                // Redirects, changed addresses and proxy-side DNS need fresh consent.
                // Attribute that consent to the verified initiator; never to the
                // navigation target, whose origin could otherwise reuse the answer.
                let Some(creator) = creator else {
                    return;
                };
                let Some(pipeline) = self.pipelines.get(&creator) else {
                    return;
                };
                if pipeline.webview_id != id
                    || self.get_activity(creator) != DocumentActivity::FullyActive
                    || pipeline.event_loop.is_private() != access.private_profile
                {
                    return;
                }
                let Some(origin) = self.committed_document_origin(creator) else {
                    return;
                };
                (creator, origin.clone())
            } else if pending.certificate_retry.is_some() && creator.is_some() {
                // A page-initiated navigation retains only this one connection permission.
                let _ = reply.send(true);
                return;
            } else if creator.is_none()
                && pending.info.parent_info.is_none()
                && matches!(
                    load.load_origin,
                    LoadOrigin::Constellation | LoadOrigin::WebDriver
                )
            {
                let origin = load.url.origin();
                if access.first_hop && origin == access.destination {
                    if !access.proxy_dns
                        && let Some(nav) = self
                            .pending_http
                            .get_mut(&access.pipeline)
                            .and_then(|p| p.navigation.as_mut())
                    {
                        nav.direct_local = Some((origin, access.peers));
                    }
                    let _ = reply.send(true);
                    return;
                }
                (access.pipeline, origin)
            } else {
                let Some(creator) = creator else {
                    return;
                };
                let Some(pipeline) = self.pipelines.get(&creator) else {
                    return;
                };
                if pipeline.webview_id != id
                    || self.get_activity(creator) != DocumentActivity::FullyActive
                    || pipeline.event_loop.is_private() != access.private_profile
                {
                    return;
                }
                let Some(origin) = self.committed_document_origin(creator) else {
                    return;
                };
                (creator, origin.clone())
            }
        } else {
            let Some(pipeline) = self.pipelines.get(&access.pipeline) else {
                return;
            };
            let Some(origin) = self.committed_document_origin(access.pipeline) else {
                return;
            };
            let worker_authorized = if access.document_token.is_some() {
                access.matches_document(pipeline.network_document_token, origin)
            } else {
                let Some(worker_token) = access.network_worker_token else {
                    return;
                };
                #[cfg(feature = "multiprocess")]
                let live_process_worker = self.dedicated_worker_hosts.values().any(|host| {
                    host.process.worker_token() == worker_token &&
                        host.webview_id == id &&
                        host.pipeline_id == access.pipeline
                });
                #[cfg(not(feature = "multiprocess"))]
                let live_process_worker = false;
                access.matches_process_dedicated_worker(worker_token, origin) &&
                    live_process_worker
            };
            if pipeline.webview_id != id
                || pipeline.event_loop.is_private() != access.private_profile
                || self.get_activity(access.pipeline) != DocumentActivity::FullyActive
                || !worker_authorized
            {
                return;
            }
            if !access.proxy_dns
                && origin == &access.destination
                && pipeline
                    .navigation
                    .as_ref()
                    .and_then(|n| n.direct_local.as_ref())
                    .is_some_and(|(local, peers)| local == origin && peers == &access.peers)
            {
                let _ = reply.send(true);
                return;
            }
            (access.pipeline, origin.clone())
        };
        let Some(view) = self.webviews.get_mut(&id) else {
            return;
        };
        if !view.can_prompt_user() || !source.is_tuple() {
            return;
        }
        let origin = source.ascii_serialization().into_owned();
        let mut destination = access.destination.ascii_serialization().into_owned();
        if matches!(access.destination.host(), Some(servo_url::Host::Domain(_)))
            && !access.peers.is_empty()
        {
            use std::fmt::Write;
            destination.push_str(" (");
            for (i, peer) in access.peers.iter().enumerate() {
                if i > 0 {
                    destination.push_str(", ");
                }
                let _ = write!(destination, "{peer}");
            }
            destination.push(')');
        }
        let key = crate::local_network::SitePermission {
            peers: access.peers,
            pipeline: owner,
            source,
            destination: access.destination,
            proxy_dns: access.proxy_dns,
        };
        if let Some(token) = view.local_network.request(key, reply) {
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::PromptLocalNetwork(
                    id,
                    token,
                    origin,
                    destination,
                    access.proxy_dns,
                ),
            );
        }
    }

    pub(crate) fn script_endpoint(
        &self,
        source: ScriptSource,
    ) -> Result<ScriptToConstellationSender, SendError> {
        self.script_endpoint_for(source, Arc::new(()))
    }

    pub(crate) fn script_endpoint_for(
        &self,
        source: ScriptSource,
        endpoint: Arc<()>,
    ) -> Result<ScriptToConstellationSender, SendError> {
        let sender = self.script_sender.clone();
        GenericCallback::new(move |message| {
            let _ =
                sender.send(message.map(|envelope| (source.clone(), endpoint.clone(), envelope)));
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_request_from_script(&mut self, (source, endpoint, message): IncomingScriptMessage) {
        let (webview_id, source_pipeline_id, mut content) = message;
        if let ScriptToConstellationMessage::LogEntry(thread_name, entry) = content {
            self.handle_log_entry(source.event_loop(), thread_name, entry);
            return;
        }
        let owner = self.pipelines.get(&source_pipeline_id).map(|pipeline| {
            (
                pipeline.webview_id,
                pipeline.event_loop.id(),
                pipeline.service_worker_document.partition.as_ref(),
            )
        });
        if !source.accepts(webview_id, source_pipeline_id, owner, &content) {
            match content {
                ScriptToConstellationMessage::Storage(request) => request.reject(),
                ScriptToConstellationMessage::RegistrationCookieSubscriptions(_, request) => {
                    let _ = request.reply.send(Err(()));
                },
                ScriptToConstellationMessage::RequestMediaCapture(_, reply)
                | ScriptToConstellationMessage::RequestNotificationPermission(reply)
                | ScriptToConstellationMessage::RequestGeolocationPermission(reply)
                | ScriptToConstellationMessage::RequestWakeLockPermission(_, reply) => {
                    let _ = reply.send(embedder_traits::AllowOrDeny::Deny);
                },
                ScriptToConstellationMessage::RequestFilePicker(_, _, reply) => {
                    let _ = reply.send(embedder_traits::EmbedderControlResponse::FilePicker(None));
                },
                ScriptToConstellationMessage::EditClipboard(edit) => edit.deny(),
                ScriptToConstellationMessage::RequestClipboardText(request) => request.deny(),
                ScriptToConstellationMessage::CreateDedicatedWorker(request) => {
                    let _ = request
                        .worker_to_parent
                        .send(DedicatedWorkerParentMsg::ForwardSimpleError);
                },
                _ => {},
            }
            return;
        }
        if matches!(
            &content,
            ScriptToConstellationMessage::NavigatedToFragment(..)
                | ScriptToConstellationMessage::TraverseHistory(..)
                | ScriptToConstellationMessage::PushHistoryState(..)
                | ScriptToConstellationMessage::ReplaceHistoryState(..)
        ) && self.get_activity(source_pipeline_id) != DocumentActivity::FullyActive
        {
            return;
        }
        // These navigations will use the browser-side network port. Apply the same
        // header checks as direct content Fetch before forwarding the request.
        let navigation = match &mut content {
            ScriptToConstellationMessage::LoadUrl(load, ..) => Some(load),
            ScriptToConstellationMessage::ScriptLoadedURLInIFrame(info)
            | ScriptToConstellationMessage::ScriptNewIFrame(info) => Some(&mut info.load_data),
            ScriptToConstellationMessage::CreateAuxiliaryWebView(info) => Some(&mut info.load_data),
            _ => None,
        };
        if let Some(load) = navigation {
            net_traits::fetch::headers::remove_forbidden_request_headers(&mut load.headers);
        }
        trace_script_msg!(content, "Received script message from {source_pipeline_id}");
        #[cfg(feature = "multiprocess")]
        let dedicated_endpoint = endpoint.clone();
        let owner = RouterOwner {
            endpoint,
            pipeline: source_pipeline_id,
            document_bound: source.event_loop().is_some(),
        };

        match content {
            ScriptToConstellationMessage::CreateDedicatedWorker(request) => {
                #[cfg(feature = "multiprocess")]
                self.handle_create_dedicated_worker(
                    webview_id,
                    source_pipeline_id,
                    &source,
                    dedicated_endpoint,
                    request,
                );
                #[cfg(not(feature = "multiprocess"))]
                {
                    let _ = request
                        .worker_to_parent
                        .send(DedicatedWorkerParentMsg::ForwardSimpleError);
                }
            },
            ScriptToConstellationMessage::TerminateDedicatedWorker(worker_id) => {
                #[cfg(feature = "multiprocess")]
                self.handle_terminate_dedicated_worker(
                    webview_id,
                    source_pipeline_id,
                    &dedicated_endpoint,
                    worker_id,
                );
                #[cfg(not(feature = "multiprocess"))]
                {
                    let _ = (webview_id, source_pipeline_id, worker_id);
                }
            },
            ScriptToConstellationMessage::ApproveCertificate(token) => {
                let Some(pipeline) = self.pipelines.get(&source_pipeline_id) else {
                    return;
                };
                if pipeline.browsing_context_id != webview_id
                    || pipeline.is_closing()
                    || self.get_activity(source_pipeline_id) != DocumentActivity::FullyActive
                {
                    return;
                }
                let network = if pipeline.event_loop.is_private() {
                    &self.private_resource_threads.browser
                } else {
                    &self.public_resource_threads.browser
                };
                let events = self.navigation_sender.clone();
                let Ok(reply) = GenericCallback::new(move |result| {
                    if let Ok(Some(retry)) = result {
                        let _ = events.send(NavigationResult::ApprovedCertificate(
                            webview_id,
                            source_pipeline_id,
                            retry,
                        ));
                    }
                }) else {
                    return;
                };
                let _ = network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::ApproveCertificate(
                        source_pipeline_id,
                        token,
                        reply,
                    ));
            },
            ScriptToConstellationMessage::RequestMediaCapture(inputs, reply) => {
                let policy_allows = match inputs {
                    embedder_traits::CaptureInputs::Audio => {
                        self.pipeline_allows_feature(source_pipeline_id, "microphone")
                    },
                    embedder_traits::CaptureInputs::Video => {
                        self.pipeline_allows_feature(source_pipeline_id, "camera")
                    },
                    embedder_traits::CaptureInputs::AudioVideo => {
                        self.pipeline_allows_feature(source_pipeline_id, "camera")
                            && self.pipeline_allows_feature(source_pipeline_id, "microphone")
                    },
                };
                if policy_allows
                    && self
                        .pipelines
                        .get(&source_pipeline_id)
                        .is_some_and(|pipeline| {
                            pipeline
                                .service_worker_document
                                .capture_policy
                                .allows(inputs)
                        })
                {
                    self.prompt_document_permission(
                        webview_id,
                        self.foreground_document_origin(webview_id, source_pipeline_id),
                        inputs.feature(),
                        reply,
                    );
                } else {
                    let _ = reply.send(embedder_traits::AllowOrDeny::Deny);
                }
            },
            ScriptToConstellationMessage::RequestNotificationPermission(reply) => {
                if self.pipeline_allows_feature(source_pipeline_id, "notifications") {
                    self.prompt_document_permission(
                        webview_id,
                        self.notification_prompt_origin(webview_id, source_pipeline_id),
                        embedder_traits::PermissionFeature::Notifications,
                        reply,
                    );
                } else {
                    let _ = reply.send(embedder_traits::AllowOrDeny::Deny);
                }
            },
            ScriptToConstellationMessage::RequestGeolocationPermission(reply) => {
                if self.pipeline_allows_feature(source_pipeline_id, "geolocation") {
                    self.prompt_document_permission(
                        webview_id,
                        self.foreground_document_origin(webview_id, source_pipeline_id),
                        embedder_traits::PermissionFeature::Geolocation,
                        reply,
                    );
                } else {
                    let _ = reply.send(embedder_traits::AllowOrDeny::Deny);
                }
            },
            ScriptToConstellationMessage::RequestWakeLockPermission(type_, reply) => {
                if self.pipeline_allows_feature(source_pipeline_id, "screen-wake-lock") {
                    self.prompt_document_permission(
                        webview_id,
                        self.foreground_document_origin(webview_id, source_pipeline_id),
                        embedder_traits::PermissionFeature::ScreenWakeLock(type_),
                        reply,
                    );
                } else {
                    let _ = reply.send(embedder_traits::AllowOrDeny::Deny);
                }
            },
            ScriptToConstellationMessage::RequestFilePicker(id, mut request, reply) => {
                use embedder_traits::{EmbedderControlResponse, FileSelectionSource};
                let cancelled = || {
                    let _ = reply.send(EmbedderControlResponse::FilePicker(None));
                };
                if id.webview_id != webview_id
                    || id.pipeline_id != source_pipeline_id
                    || self.committed_document_origin(id.pipeline_id) != Some(&request.origin)
                    || self.get_activity(id.pipeline_id) != DocumentActivity::FullyActive
                {
                    return cancelled();
                }
                let Some(context) = self
                    .pipelines
                    .get(&id.pipeline_id)
                    .and_then(|p| self.browsing_contexts.get(&p.browsing_context_id))
                else {
                    return cancelled();
                };
                let private = context.is_private;
                let Some(document) = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .and_then(|p| p.network_document_token)
                else {
                    return cancelled();
                };
                let Some(view) = self.webviews.get_mut(&webview_id) else {
                    return cancelled();
                };
                if view.hidden() {
                    return cancelled();
                }
                match request.selection_source {
                    FileSelectionSource::Native => request.current_paths.clear(),
                    FileSelectionSource::TestingApi
                        if servo_config::pref!(
                            dom_testing_html_input_element_select_files_enabled
                        ) => {},
                    FileSelectionSource::WebDriver(Some(key)) => {
                        let Some(paths) = view.claim_webdriver_files(id.pipeline_id, key) else {
                            return cancelled();
                        };
                        request.current_paths = paths;
                    },
                    _ => return cancelled(),
                }
                let origin = request.origin.clone();
                let token = view.begin_file_picker(id, request);
                let network = if private {
                    &self.private_resource_threads.browser
                } else {
                    &self.public_resource_threads.browser
                };
                let msg = net_traits::filemanager_thread::FileManagerThreadMsg::SelectFiles(
                    id,
                    token,
                    origin,
                    reply.clone(),
                );
                if network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::ClientFileManager(
                        net_traits::filemanager_thread::BlobClient::Document(document),
                        msg,
                    ))
                    .is_err()
                {
                    view.retire_file_access(id.pipeline_id);
                    cancelled();
                }
            },
            ScriptToConstellationMessage::EditClipboard(edit) => {
                let feature = match &edit {
                    embedder_traits::ClipboardEdit::Read(_) => "clipboard-read",
                    embedder_traits::ClipboardEdit::Write(_)
                    | embedder_traits::ClipboardEdit::Clear => "clipboard-write",
                };
                if !self.pipeline_allows_feature(source_pipeline_id, feature) {
                    return edit.deny();
                }
                let Some(pipeline) = self.pipelines.get(&source_pipeline_id) else {
                    return edit.deny();
                };
                let Some(view) = self.webviews.get_mut(&webview_id) else {
                    return edit.deny();
                };
                if view.focused_browsing_context_id != pipeline.browsing_context_id
                    || !self
                        .browsing_contexts
                        .get(&pipeline.browsing_context_id)
                        .is_some_and(|ctx| ctx.pipeline_id == source_pipeline_id)
                    || !view.claim_clipboard_gesture(
                        source_pipeline_id,
                        &edit,
                        std::time::Instant::now(),
                    )
                {
                    return edit.deny();
                }
                self.constellation_to_embedder_proxy.send(
                    ConstellationToEmbedderMsg::EditClipboard(
                        webview_id,
                        view.clipboard_epoch(),
                        edit,
                    ),
                );
            },
            ScriptToConstellationMessage::RequestClipboardText(request) => {
                let Some(origin) = self.foreground_document_origin(webview_id, source_pipeline_id)
                else {
                    return request.deny();
                };
                let feature = request.feature();
                let feature_name = match feature {
                    embedder_traits::PermissionFeature::ClipboardRead => "clipboard-read",
                    embedder_traits::PermissionFeature::ClipboardWrite => "clipboard-write",
                    _ => return request.deny(),
                };
                if !self.pipeline_allows_feature(source_pipeline_id, feature_name) {
                    return request.deny();
                }
                if let Some(webview) = self.webviews.get_mut(&webview_id)
                    && let Some(token) =
                        webview.reserve_clipboard(source_pipeline_id, origin.clone(), request)
                {
                    self.constellation_to_embedder_proxy.send(
                        ConstellationToEmbedderMsg::PromptClipboard(
                            webview_id, token, origin, feature,
                        ),
                    );
                }
            },
            ScriptToConstellationMessage::ConnectSharedWorker(request) => {
                self.connect_shared_worker(webview_id, source_pipeline_id, request);
            },
            ScriptToConstellationMessage::CompleteMessagePortTransfer(router, ports, reply) => {
                self.message_ports.claim(&owner, router, ports, reply);
            },
            ScriptToConstellationMessage::PostPortMessage(router, post, data) => {
                self.message_ports.post(&owner, router, post, data)
            },
            ScriptToConstellationMessage::DiscardPortTransfers(held) => {
                self.message_ports.discard_transfers(held);
            },
            ScriptToConstellationMessage::EnablePortQueue(router, id) => {
                self.message_ports.enable(&owner, router, id);
            },
            ScriptToConstellationMessage::TakePortMessage(router, id, reply) => {
                self.message_ports.take_task(&owner, router, id, reply)
            },
            ScriptToConstellationMessage::MessagePortShipped(
                router,
                id,
                ongoing,
                previous,
                reply,
            ) => {
                let token = self
                    .message_ports
                    .ship_from_router(&owner, router, id, previous, ongoing);
                if reply.send(token).is_err() {
                    self.message_ports.discard_transfer(id, token);
                }
            },
            ScriptToConstellationMessage::NewMessagePortRouter(id, callback) => {
                self.message_ports.add_router(owner, id, callback)
            },
            ScriptToConstellationMessage::RemoveMessagePortRouter(id) => {
                self.message_ports.remove_router(&owner, id)
            },
            ScriptToConstellationMessage::NewMessagePort(router, id, token) => {
                self.message_ports.add(&owner, router, id, token)
            },
            ScriptToConstellationMessage::EntanglePorts(first, second) => {
                self.message_ports.entangle(&owner, first, second)
            },
            ScriptToConstellationMessage::DisentanglePorts(first, peer, token) => {
                self.message_ports.disentangle(&owner, first, peer, token)
            },
            ScriptToConstellationMessage::NewBroadcastChannelRouter(
                router_id,
                response_sender,
                origin,
            ) => {
                let partition = match &source {
                    ScriptSource::Worker(_, _, key, _) => {
                        (key.origin == origin).then_some(key.as_ref())
                    },
                    ScriptSource::EventLoop(..) => self
                        .pipelines
                        .get(&source_pipeline_id)
                        .and_then(|pipeline| {
                            pipeline
                                .service_worker_document
                                .storage_key_for_origin(&origin)
                        }),
                };
                if let Some(key) = partition {
                    self.broadcast_channels.new_broadcast_channel_router(
                        router_id,
                        owner,
                        key.clone(),
                        response_sender,
                    );
                }
            },
            ScriptToConstellationMessage::NewBroadcastChannelNameInRouter(id, name, origin) => {
                self.broadcast_channels
                    .new_broadcast_channel_name_in_router(id, &owner, name, &origin);
            },
            ScriptToConstellationMessage::RemoveBroadcastChannelNameInRouter(id, name, origin) => {
                self.broadcast_channels
                    .remove_broadcast_channel_name_in_router(id, &owner, name, &origin);
            },
            ScriptToConstellationMessage::RemoveBroadcastChannelRouter(id, origin) => {
                self.broadcast_channels
                    .remove_broadcast_channel_router(id, &owner, &origin);
            },
            ScriptToConstellationMessage::ScheduleBroadcast(id, message) => {
                self.broadcast_channels
                    .schedule_broadcast(id, &owner, message);
            },
            ScriptToConstellationMessage::PipelineExited => {
                self.handle_pipeline_exited(source_pipeline_id, PipelineExitSource::Constellation);
            },
            ScriptToConstellationMessage::DiscardDocument => {
                self.handle_discard_document(webview_id, source_pipeline_id);
            },
            ScriptToConstellationMessage::DiscardTopLevelBrowsingContext => {
                self.handle_close_top_level_browsing_context(webview_id);
            },
            ScriptToConstellationMessage::ScriptLoadedURLInIFrame(mut load_info) => {
                if load_info.info.parent_pipeline_id == source_pipeline_id
                    && load_info.info.webview_id == webview_id
                    && !self
                        .pending_http
                        .contains_key(&load_info.info.new_pipeline_id)
                    && !self.pipelines.contains_key(&load_info.info.new_pipeline_id)
                {
                    load_info.load_data.creator_pipeline_id = Some(source_pipeline_id);
                    self.handle_script_loaded_url_in_iframe_msg(load_info);
                }
            },
            ScriptToConstellationMessage::ScriptNewIFrame(load_info) => {
                if load_info.info.parent_pipeline_id == source_pipeline_id
                    && load_info.info.webview_id == webview_id
                    && !self
                        .pending_http
                        .contains_key(&load_info.info.new_pipeline_id)
                    && !self.pipelines.contains_key(&load_info.info.new_pipeline_id)
                    && !self
                        .browsing_contexts
                        .contains_key(&load_info.info.browsing_context_id)
                {
                    self.handle_script_new_iframe(load_info);
                }
            },
            ScriptToConstellationMessage::CreateAuxiliaryWebView(load_info) => {
                self.handle_script_new_auxiliary(source_pipeline_id, load_info);
            },
            ScriptToConstellationMessage::ChangeRunningAnimationsState(animation_state) => {
                self.handle_change_running_animations_state(source_pipeline_id, animation_state)
            },
            ScriptToConstellationMessage::RegisterWorkerAnimationFrameProvider(
                worker_id,
                sender,
            ) => self.handle_register_worker_animation_frame_provider(
                webview_id,
                source_pipeline_id,
                worker_id,
                sender,
            ),
            ScriptToConstellationMessage::UnregisterWorkerAnimationFrameProvider(worker_id) => {
                self.handle_unregister_worker_animation_frame_provider(worker_id)
            },
            ScriptToConstellationMessage::ChangeWorkerAnimationFrameProviderState(
                worker_id,
                active,
            ) => self.handle_change_worker_animation_frame_provider_state(
                source_pipeline_id,
                worker_id,
                active,
            ),
            // Ask the embedder for permission to load a new page.
            ScriptToConstellationMessage::LoadUrl(
                mut load_data,
                history_handling,
                target_snapshot_params,
            ) => {
                // This navigation came from a renderer, regardless of its serialized LoadOrigin.
                load_data.creator_pipeline_id = Some(source_pipeline_id);
                self.schedule_navigation(
                    webview_id,
                    source_pipeline_id,
                    load_data,
                    history_handling,
                    target_snapshot_params,
                );
            },
            ScriptToConstellationMessage::AbortLoadUrl => {
                self.handle_abort_load_url_msg(webview_id, source_pipeline_id);
            },
            ScriptToConstellationMessage::LoadFinished {
                aborted,
                initial_about_blank,
            } => self.handle_load_finished_message(
                webview_id,
                source_pipeline_id,
                aborted,
                initial_about_blank,
            ),
            // Handle navigating to a fragment
            ScriptToConstellationMessage::NavigatedToFragment(new_url, replacement_enabled) => {
                self.handle_navigated_to_fragment(source_pipeline_id, new_url, replacement_enabled);
            },
            // Handle a forward or back request
            ScriptToConstellationMessage::TraverseHistory(direction) => {
                self.handle_traverse_session_history_msg(SessionHistoryTraversalRequest::new(
                    webview_id,
                    direction,
                    HistoryTraversalSource::Script,
                ));
            },
            // Handle a push history state request.
            ScriptToConstellationMessage::PushHistoryState(history_state_id, url) => {
                self.handle_history_state_msg(
                    source_pipeline_id,
                    history_state_id,
                    url,
                    NavigationHistoryBehavior::Push,
                );
            },
            ScriptToConstellationMessage::ReplaceHistoryState(history_state_id, url) => {
                self.handle_history_state_msg(
                    source_pipeline_id,
                    history_state_id,
                    url,
                    NavigationHistoryBehavior::Replace,
                );
            },
            // Handle a joint session history length request.
            ScriptToConstellationMessage::JointSessionHistoryLength(response_sender) => {
                self.handle_joint_session_history_length(webview_id, response_sender);
            },
            // Notification that the new document is ready to become active
            ScriptToConstellationMessage::ActivateDocument => {
                self.handle_activate_document_msg(webview_id, source_pipeline_id);
            },
            ScriptToConstellationMessage::StartNavigationFetch(id, callback) => {
                if let Some(pipeline) = self.pipelines.get_mut(&source_pipeline_id)
                    && pipeline.webview_id == webview_id
                    && let Some(navigation) = &mut pipeline.navigation
                {
                    navigation.start(id, callback);
                }
            },
            ScriptToConstellationMessage::DocumentCreated(
                origin,
                final_url,
                request_id,
                history_reply,
                network_ready,
                controller_reply,
            ) => {
                let internal = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .and_then(|pipeline| {
                        let load = &pipeline.load_data;
                        self.internal_page(&load.url).filter(|page| {
                            *page == InternalPage::Display
                                || match load.creator_pipeline_id {
                                    Some(creator) => {
                                        self.pipelines.get(&creator).is_some_and(|p| {
                                            p.internal_page == Some(InternalPage::Privileged)
                                                && !p.is_closing()
                                                && p.event_loop.is_private()
                                                    == pipeline.event_loop.is_private()
                                        })
                                    },
                                    None => !matches!(
                                        load.load_origin,
                                        servo_constellation_traits::LoadOrigin::Script(_)
                                    ),
                                }
                        })
                    });
                let trusted_trustworthy_ancestor = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .is_some_and(|pipeline| {
                        self.browsing_context_ancestors_include_trustworthy_origin(
                            pipeline.browsing_context_id,
                        )
                    });
                let local_referrer_source = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .filter(|pipeline| !matches!(pipeline.url.scheme(), "http" | "https"))
                    .and_then(|pipeline| self.local_document_referrer_source(pipeline));
                let mut controller_client = None;
                let restored = self
                    .pipelines
                    .get_mut(&source_pipeline_id)
                    .and_then(|pipeline| {
                        if pipeline.webview_id != webview_id
                            || !pipeline.document_created(&origin, final_url, request_id, internal)
                        {
                            return None;
                        }
                        let network = if pipeline.event_loop.is_private() {
                            &self.private_resource_threads.browser
                        } else {
                            &self.public_resource_threads.browser
                        };
                        let token = net_traits::request::NetworkDocumentToken::issue();
                        let page_metadata_token = net_traits::request::PageMetadataToken::issue();
                        if let Some(previous) =
                            pipeline.page_metadata_token.replace(page_metadata_token)
                        {
                            self.constellation_to_embedder_proxy.send(
                                ConstellationToEmbedderMsg::UpdateCursor(
                                    webview_id,
                                    previous,
                                    embedder_traits::CursorUpdate::Clear,
                                ),
                            );
                        }
                        let old_title = pipeline.title.take();
                        let old_icon = pipeline.favicon.take();
                        if self.webviews.get(&webview_id).is_some_and(|view| {
                            view.active_top_level_pipeline_id == Some(source_pipeline_id)
                        }) {
                            if old_title.is_some() {
                                self.constellation_to_embedder_proxy.send(
                                    ConstellationToEmbedderMsg::PageTitleChanged(webview_id, None),
                                );
                            }
                            if old_icon.is_some() {
                                self.constellation_to_embedder_proxy.send(
                                    ConstellationToEmbedderMsg::FaviconChanged(webview_id, None),
                                );
                            }
                        }
                        if let Some(previous) = pipeline.network_document_token.replace(token) {
                            if let Some(manager) = pipeline.controller_manager.take() {
                                let _ = manager.send(ServiceWorkerMsg::ReleaseClient(previous));
                            }
                            let _ = network.core_thread.send(
                                net_traits::CoreResourceMsg::RevokeDocumentResources(previous),
                            );
                        }
                        if let Some(reply) = controller_reply
                            && let Some(key) =
                                pipeline.service_worker_document.registration_partition()
                        {
                            controller_client =
                                Some((key.clone(), pipeline.url.clone(), token, reply));
                        }
                        let policy_container = pipeline.effective_policy_container();
                        let referrer_source = if matches!(pipeline.url.scheme(), "http" | "https") {
                            Some(pipeline.url.clone())
                        } else {
                            local_referrer_source.clone()
                        };
                        let context = pipeline
                            .service_worker_document
                            .network_client_context()
                            .map(|client| net_traits::request::NetworkDocumentContext {
                                file_navigation: pipeline.committed_file_navigation,
                                internal_document_url: pipeline
                                    .internal_page
                                    .map(|_| pipeline.load_data.url.clone()),
                                allows_browser_internals: pipeline.internal_page
                                    == Some(InternalPage::Privileged)
                                    || pref!(expose_servointernals_globally),
                                webview: pipeline.webview_id,
                                pipeline: pipeline.id,
                                client,
                                policy_container,
                                insecure_requests_policy: pipeline
                                    .service_worker_document
                                    .insecure_requests_policy,
                                has_trustworthy_ancestor_origin: trusted_trustworthy_ancestor,
                                is_nested_browsing_context: pipeline.browsing_context_id
                                    != pipeline.webview_id,
                                referrer_source,
                            });
                        let _ = network.core_thread.send(
                            net_traits::CoreResourceMsg::SetNetworkDocumentContext(
                                token,
                                context,
                                network_ready.map(|ready| (page_metadata_token, ready)),
                            ),
                        );
                        let state = pipeline.history_state.as_ref()?.restore_for(
                            &pipeline.history_owner,
                            pipeline.service_worker_document.partition.as_ref(),
                        );
                        if state.is_none() {
                            pipeline.history_state = None;
                        }
                        state
                    });
                if let Some((key, url, document, reply)) = controller_client
                    && pref!(dom_serviceworker_enabled)
                {
                    self.restore_service_workers(&key, source_pipeline_id);
                    if let Some(manager) = self.sw_managers.get(&key) {
                        let sender = manager.sender.clone();
                        let network = if key.is_private {
                            &self.private_resource_threads.browser
                        } else {
                            &self.public_resource_threads.browser
                        };
                        if let Ok(route) = GenericCallback::new(move |result| {
                            if let Ok(fetch) = result {
                                let _ = sender
                                    .send(ServiceWorkerMsg::Fetch(Some(document), Box::new(fetch)));
                            }
                        }) && network
                            .core_thread
                            .send(net_traits::CoreResourceMsg::SetDocumentWorker(
                                document,
                                Some(route),
                            ))
                            .is_ok()
                            && manager
                                .sender
                                .send(ServiceWorkerMsg::ControlClient {
                                    url,
                                    document,
                                    reply,
                                })
                                .is_ok()
                            && let Some(pipeline) = self.pipelines.get_mut(&source_pipeline_id)
                        {
                            pipeline.controller_manager = Some(manager.sender.clone());
                        }
                    }
                }
                if let Some(reply) = history_reply {
                    let _ = reply.send(restored);
                }
            },
            ScriptToConstellationMessage::PostMessage {
                target: browsing_context_id,
                target_origin: origin,
                data,
            } => {
                self.handle_post_message_msg(browsing_context_id, source_pipeline_id, origin, data);
            },
            ScriptToConstellationMessage::FocusAncestorBrowsingContextsForFocusingSteps(
                focused_child_browsing_context_id,
                sequence,
            ) => {
                self.handle_focus_ancestor_browsing_contexts_for_focusing_steps(
                    source_pipeline_id,
                    focused_child_browsing_context_id,
                    sequence,
                );
            },
            ScriptToConstellationMessage::FocusRemoteBrowsingContext(
                focused_browsing_context_id,
                remote_focus_operation,
            ) => {
                if self
                    .related_browsing_context(source_pipeline_id, focused_browsing_context_id)
                    .is_none()
                {
                    return;
                }
                self.handle_focus_remote_browsing_context(
                    focused_browsing_context_id,
                    remote_focus_operation,
                );
            },
            ScriptToConstellationMessage::RemoveIFrame(browsing_context_id, response_sender) => {
                let removed_pipeline_ids =
                    if self.owns_child_context(webview_id, source_pipeline_id, browsing_context_id)
                    {
                        self.handle_remove_iframe_msg(webview_id, browsing_context_id)
                    } else {
                        vec![]
                    };
                if let Err(e) = response_sender.send(removed_pipeline_ids) {
                    warn!("Error replying to remove iframe ({})", e);
                }
            },
            ScriptToConstellationMessage::CreateCanvasPaintThread(size, response_sender) => {
                self.handle_create_canvas_paint_thread_msg(size, response_sender)
            },
            ScriptToConstellationMessage::LogEntry(..) => unreachable!("handled above"),
            ScriptToConstellationMessage::GetBrowsingContextInfo(pipeline_id, response_sender) => {
                let result = self
                    .pipelines
                    .get(&pipeline_id)
                    .filter(|target| target.webview_id == webview_id)
                    .and_then(|pipeline| self.browsing_contexts.get(&pipeline.browsing_context_id))
                    .map(|ctx| (ctx.id, ctx.parent_pipeline_id));
                if let Err(e) = response_sender.send(result) {
                    warn!(
                        "Sending reply to get browsing context info failed ({:?}).",
                        e
                    );
                }
            },
            ScriptToConstellationMessage::GetTopForBrowsingContext(
                browsing_context_id,
                response_sender,
            ) => {
                let result = self
                    .related_browsing_context(source_pipeline_id, browsing_context_id)
                    .map(|bc| bc.webview_id);
                if let Err(e) = response_sender.send(result) {
                    warn!(
                        "Sending reply to get top for browsing context info failed ({:?}).",
                        e
                    );
                }
            },
            ScriptToConstellationMessage::GetChildBrowsingContextCount(
                browsing_context_id,
                response_sender,
            ) => {
                let count = self
                    .related_browsing_context(source_pipeline_id, browsing_context_id)
                    .and_then(|browsing_context| self.pipelines.get(&browsing_context.pipeline_id))
                    .map(|pipeline| pipeline.children.len())
                    .unwrap_or_default();
                if let Err(error) = response_sender.send(count) {
                    warn!("Sending reply to get child browsing context count failed ({error:?}).",);
                }
            },

            ScriptToConstellationMessage::GetChildBrowsingContextId(
                browsing_context_id,
                index,
                response_sender,
            ) => {
                let result = self
                    .related_browsing_context(source_pipeline_id, browsing_context_id)
                    .and_then(|bc| self.pipelines.get(&bc.pipeline_id))
                    .and_then(|pipeline| pipeline.children.get(index))
                    .copied();
                if let Err(error) = response_sender.send(result) {
                    warn!("Sending reply to get child browsing context ID failed ({error:?}).",);
                }
            },
            ScriptToConstellationMessage::IsCurrentlyFullyActive(pipeline_id, response_sender) => {
                let active_parent = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .is_some_and(|source| {
                        self.owns_child_context(webview_id, pipeline_id, source.browsing_context_id)
                    })
                    && self.get_activity(pipeline_id) == DocumentActivity::FullyActive;
                if let Err(error) = response_sender.send(active_parent) {
                    warn!("Sending reply to get document activity failed ({error:?}).");
                }
            },
            ScriptToConstellationMessage::GetDocumentOriginDetails(
                pipeline_id,
                response_sender,
            ) => {
                let ancestor = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .filter(|source| source.webview_id == webview_id)
                    .and_then(|source| {
                        self.ancestor_pipelines_of_browsing_context_iter(source.browsing_context_id)
                            .find(|ancestor| {
                                ancestor.id == pipeline_id
                                    && ancestor.webview_id == webview_id
                                    && ancestor.event_loop.is_private()
                                        == source.event_loop.is_private()
                            })
                    });
                if let Some(ancestor) = ancestor {
                    let message = ScriptThreadMessage::GetDocumentOriginDetails(
                        pipeline_id,
                        response_sender.clone(),
                    );
                    if ancestor.event_loop.send(message).is_ok() {
                        return;
                    }
                }
                let _ = response_sender.send(None);
            },
            ScriptToConstellationMessage::ServiceWorkerStateUpdateDone(worker_id) => {
                self.handle_service_worker_state_update_done(worker_id, source_pipeline_id);
            },
            ScriptToConstellationMessage::ServiceWorkerAlgorithm(algorithm) => {
                self.handle_serviceworker_algorithm(source_pipeline_id, algorithm);
            },
            ScriptToConstellationMessage::ForwardDOMMessage(msg_vec, scope_url) => {
                let origin = scope_url.origin();
                let Some(manager_key) = self.service_worker_key(source_pipeline_id, &origin) else {
                    return;
                };
                // The incumbent and the receiver can be different same-origin windows.
                if self
                    .service_worker_key(msg_vec.pipeline_id, &msg_vec.origin)
                    .as_ref()
                    != Some(&manager_key)
                {
                    return;
                }
                if let Some(mgr) = self.sw_managers.get(&manager_key) {
                    let _ = mgr.sender.send(ServiceWorkerMsg::ForwardDOMMessage(
                        Box::new(msg_vec),
                        scope_url,
                    ));
                } else {
                    warn!("Unable to forward DOMMessage for postMessage call");
                }
            },
            ScriptToConstellationMessage::RegisterInterest(interest) => {
                self.pipeline_interests
                    .entry(interest)
                    .or_default()
                    .insert(source_pipeline_id);
            },
            ScriptToConstellationMessage::UnregisterInterest(interest) => {
                if let Some(set) = self.pipeline_interests.get_mut(&interest) {
                    set.remove(&source_pipeline_id);
                    if set.is_empty() {
                        self.pipeline_interests.remove(&interest);
                    }
                }
            },
            ScriptToConstellationMessage::RegistrationCookieSubscriptions(token, request) => {
                let key = match &source {
                    ScriptSource::EventLoop(..) => self
                        .pipelines
                        .get(&source_pipeline_id)
                        .filter(|p| {
                            token.is_some()
                                && token == p.network_document_token
                                && !p.is_closing()
                                && self.get_activity(source_pipeline_id)
                                    == DocumentActivity::FullyActive
                        })
                        .and_then(|p| p.service_worker_document.registration_partition()),
                    ScriptSource::Worker(_, _, key, Some(context))
                        if context.change_url == request.scope =>
                    {
                        Some(key.as_ref())
                    },
                    ScriptSource::Worker(..) => None,
                };
                let manager = key
                    .filter(|k| {
                        k.origin == request.scope.origin() && pref!(dom_cookiestore_enabled)
                    })
                    .and_then(|k| self.sw_managers.get(k))
                    .map(|manager| &manager.sender);
                let reply = request.reply.clone();
                if manager.is_none_or(|manager| {
                    manager
                        .send(ServiceWorkerMsg::CookieSubscriptions(*request))
                        .is_err()
                }) {
                    let _ = reply.send(Err(()));
                }
            },
            ScriptToConstellationMessage::OpenCookieStore(token, callback, reply) => {
                if !pref!(dom_cookiestore_enabled) {
                    return;
                }
                let (context, private) = match &source {
                    ScriptSource::EventLoop(..) => {
                        let Some(pipeline) = self.pipelines.get(&source_pipeline_id) else {
                            return;
                        };
                        let Some(url) = pipeline.cookie_creation_url.as_ref() else {
                            return;
                        };
                        let Some(partition) =
                            pipeline.service_worker_document.registration_partition()
                        else {
                            return;
                        };
                        if token.is_none()
                            || token != pipeline.network_document_token
                            || pipeline.is_closing()
                            || self.get_activity(source_pipeline_id)
                                != DocumentActivity::FullyActive
                        {
                            return;
                        }
                        (
                            net_traits::CookieStoreContext {
                                top_level_site: partition.top_level_site.clone(),
                                creation_url: url.clone(),
                                change_url: url.clone(),
                                document: token,
                                cross_site: partition.cross_site,
                            },
                            pipeline.event_loop.is_private(),
                        )
                    },
                    ScriptSource::Worker(_, _, key, Some(context)) => {
                        ((**context).clone(), key.is_private)
                    },
                    ScriptSource::Worker(..) => return,
                };
                let network = if private {
                    &self.private_resource_threads.browser
                } else {
                    &self.public_resource_threads.browser
                };
                let _ = network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::NewCookieListener(
                        context, callback, reply,
                    ));
            },
            ScriptToConstellationMessage::DocumentCookie(token, request) => {
                let Some(pipeline) = self.pipelines.get(&source_pipeline_id) else {
                    return;
                };
                if pipeline.network_document_token != Some(token)
                    || pipeline.is_closing()
                    || self.get_activity(source_pipeline_id) != DocumentActivity::FullyActive
                {
                    return;
                }
                let Some(url) = pipeline.cookie_url() else {
                    return;
                };
                let network = if pipeline.event_loop.is_private() {
                    &self.private_resource_threads.browser
                } else {
                    &self.public_resource_threads.browser
                };
                let partition = pipeline
                    .service_worker_document
                    .partition
                    .as_ref()
                    .and_then(|key| {
                        net_traits::CookiePartitionKey::new(&key.top_level_site, key.cross_site)
                    });
                let _ = network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::DocumentCookies {
                        url: url.clone(),
                        partition,
                        request,
                    });
            },
            ScriptToConstellationMessage::Storage(request) => {
                let Some(pipeline) = self.pipelines.get(&source_pipeline_id) else {
                    return request.reject();
                };
                let Some(key) = request.content_origin().and_then(|origin| {
                    pipeline
                        .service_worker_document
                        .storage_key_for_origin(origin)
                }) else {
                    return request.reject();
                };
                let enabled = match request.as_ref() {
                    StorageRequest::IndexedDB(_) => pref!(dom_indexeddb_enabled),
                    StorageRequest::Cache(_) => {
                        pref!(dom_serviceworker_enabled)
                            && pipeline
                                .service_worker_document
                                .registration_partition()
                                .is_some()
                    },
                    _ => {
                        pref!(dom_storage_manager_api_enabled)
                            && pipeline
                                .service_worker_document
                                .registration_partition()
                                .is_some()
                    },
                };
                if !enabled
                    || pipeline.is_closing()
                    || !key.origin.is_tuple()
                    || self.get_activity(source_pipeline_id) != DocumentActivity::FullyActive
                {
                    return request.reject();
                }
                let threads = if key.is_private {
                    &self.private_storage_threads
                } else {
                    &self.public_storage_threads
                };
                let Some(area) = key.web_storage_area(WebStorageType::Local) else {
                    return request.reject();
                };
                match *request {
                    StorageRequest::IndexedDB(op) => threads.send_or_ignore(
                        IndexedDBCommand::Document(source_pipeline_id, op.in_area(area)),
                    ),
                    StorageRequest::Cache(op) => threads.send_or_ignore(op.in_area(area)),
                    StorageRequest::Persisted(_, reply) => {
                        let _ = threads.persisted(area, reply);
                    },
                    StorageRequest::Estimate(_, reply) => {
                        let _ = threads.estimate(area, reply);
                    },
                    StorageRequest::Persist(_, reply) => {
                        if !self.pipeline_allows_feature(source_pipeline_id, "persistent-storage") {
                            let _ = threads.persist(area, false, reply);
                            return;
                        }
                        let visible_origin =
                            self.foreground_document_origin(webview_id, source_pipeline_id);
                        let pending = visible_origin.and_then(|name| {
                            Some((
                                name,
                                self.webviews
                                    .get_mut(&webview_id)?
                                    .reserve_document_permission()?,
                            ))
                        });
                        let Some((name, pending)) = pending else {
                            let _ = threads.persist(area, false, reply);
                            return;
                        };
                        let client = threads.client_storage_handle();
                        let error_reply = reply.clone();
                        let Ok(callback) = GenericCallback::new_once(move |answer| {
                            let permitted =
                                matches!(answer, Ok(embedder_traits::AllowOrDeny::Allow));
                            let _ = client.persist(area, permitted, reply);
                        }) else {
                            let _ = error_reply.send(Err("Permission prompt unavailable".into()));
                            return;
                        };
                        self.constellation_to_embedder_proxy.send(
                            ConstellationToEmbedderMsg::PromptDocumentPermission(
                                webview_id,
                                name,
                                embedder_traits::PermissionFeature::PersistentStorage,
                                pending,
                                callback,
                            ),
                        );
                    },
                }
            },
            ScriptToConstellationMessage::WebStorage(storage, origin, operation) => {
                if let Some(key) = self
                    .pipelines
                    .get(&source_pipeline_id)
                    .and_then(|p| p.service_worker_document.storage_key_for_origin(&origin))
                    && let Some(area) = key.web_storage_area(storage)
                {
                    let threads = if key.is_private {
                        &self.private_storage_threads
                    } else {
                        &self.public_storage_threads
                    };
                    threads.send_or_ignore(WebStorageThreadMsg::Access(
                        storage, webview_id, area, operation,
                    ));
                }
            },
            ScriptToConstellationMessage::BroadcastStorageEvent(
                storage,
                url,
                key,
                old_value,
                new_value,
            ) => {
                self.handle_broadcast_storage_event(
                    source_pipeline_id,
                    storage,
                    url,
                    key,
                    old_value,
                    new_value,
                );
            },
            ScriptToConstellationMessage::MediaSessionEvent(pipeline_id, event) => {
                // Unlikely at this point, but we may receive events coming from
                // different media sessions, so we set the active media session based
                // on Playing events.
                // The last media session claiming to be in playing state is set to
                // the active media session.
                // Events coming from inactive media sessions are discarded.
                if self.active_media_session.is_some()
                    && let MediaSessionEvent::PlaybackStateChange(ref state) = event
                    && !matches!(
                        state,
                        MediaSessionPlaybackState::Playing | MediaSessionPlaybackState::Paused
                    )
                {
                    return;
                };
                self.active_media_session = Some(pipeline_id);
                self.constellation_to_embedder_proxy.send(
                    ConstellationToEmbedderMsg::MediaSessionEvent(webview_id, event),
                );
            },
            #[cfg(feature = "webgpu")]
            ScriptToConstellationMessage::RequestAdapter(response_sender, options, ids) => self
                .handle_wgpu_request(
                    source,
                    webview_id,
                    source_pipeline_id,
                    ScriptToConstellationMessage::RequestAdapter(response_sender, options, ids),
                ),
            #[cfg(feature = "webgpu")]
            ScriptToConstellationMessage::GetWebGPUChan(response_sender) => self
                .handle_wgpu_request(
                    source,
                    webview_id,
                    source_pipeline_id,
                    ScriptToConstellationMessage::GetWebGPUChan(response_sender),
                ),
            ScriptToConstellationMessage::TitleChanged(token, title) => {
                if let Some(pipeline) = self.pipelines.get_mut(&source_pipeline_id)
                    && pipeline.page_metadata_token == Some(token)
                {
                    if self.webviews.get(&webview_id).is_some_and(|view| {
                        view.active_top_level_pipeline_id == Some(source_pipeline_id)
                    }) {
                        self.constellation_to_embedder_proxy.send(
                            ConstellationToEmbedderMsg::PageTitleChanged(webview_id, title.clone()),
                        );
                    }
                    pipeline.title = title;
                }
            },
            ScriptToConstellationMessage::UpdateCursor(token, update) => {
                if let Some(pipeline) = self.pipelines.get(&source_pipeline_id)
                    && pipeline.page_metadata_token == Some(token)
                    && !pipeline.is_closing()
                    && (matches!(update, embedder_traits::CursorUpdate::Clear)
                        || self.get_activity(source_pipeline_id) == DocumentActivity::FullyActive)
                    && update.is_valid()
                {
                    self.constellation_to_embedder_proxy.send(
                        ConstellationToEmbedderMsg::UpdateCursor(
                            pipeline.webview_id,
                            token,
                            update,
                        ),
                    );
                }
            },
            ScriptToConstellationMessage::FaviconChanged(token, icon) => {
                if let Some(pipeline) = self.pipelines.get_mut(&source_pipeline_id)
                    && pipeline.page_metadata_token == Some(token)
                    && pipeline.browsing_context_id == webview_id
                    && icon
                        .as_ref()
                        .is_none_or(embedder_traits::Image::valid_for_favicon)
                {
                    if self.webviews.get(&webview_id).is_some_and(|view| {
                        view.active_top_level_pipeline_id == Some(source_pipeline_id)
                    }) {
                        self.constellation_to_embedder_proxy.send(
                            ConstellationToEmbedderMsg::FaviconChanged(webview_id, icon.clone()),
                        );
                    }
                    pipeline.favicon = icon;
                }
            },
            ScriptToConstellationMessage::IFrameSizes(iframe_sizes) => {
                self.handle_iframe_size_msg(webview_id, source_pipeline_id, iframe_sizes)
            },
            ScriptToConstellationMessage::ReportMemory(token, sender) => {
                if let Some(pipeline) = self.browser_internal_pipeline(source_pipeline_id, token) {
                    self.mem_profiler_chan.send(mem::ProfilerMsg::Report(
                        mem::ReportScope::Profile {
                            is_private: pipeline.event_loop.is_private(),
                        },
                        sender,
                    ));
                }
            },
            ScriptToConstellationMessage::FinishJavaScriptEvaluation(evaluation_id, result) => {
                self.handle_finish_javascript_evaluation(evaluation_id, result)
            },
            ScriptToConstellationMessage::ForwardKeyboardScroll(pipeline_id, scroll) => {
                if let Some(pipeline) = self.pipelines.get(&pipeline_id)
                    && let Err(error) =
                        pipeline
                            .event_loop
                            .send(ScriptThreadMessage::ForwardKeyboardScroll(
                                pipeline_id,
                                scroll,
                            ))
                {
                    warn!("Could not forward {scroll:?} to {pipeline_id}: {error:?}");
                }
            },
            ScriptToConstellationMessage::RespondToScreenshotReadinessRequest(response) => {
                if let Some(webview) = self.webviews.get_mut(&webview_id) {
                    webview.handle_screenshot_readiness_response(
                        source_pipeline_id,
                        response,
                        &self.paint_proxy,
                    );
                }
            },
            ScriptToConstellationMessage::TriggerGarbageCollection(token) => {
                if let Some(pipeline) = self.browser_internal_pipeline(source_pipeline_id, token) {
                    let is_private = pipeline.event_loop.is_private();
                    for event_loop in self
                        .event_loops()
                        .into_iter()
                        .filter(|event_loop| event_loop.is_private() == is_private)
                    {
                        let _ = event_loop.send(ScriptThreadMessage::TriggerGarbageCollection);
                    }
                }
            },
            ScriptToConstellationMessage::AcquireWakeLock(type_) => match type_ {
                WakeLockType::Screen => {
                    self.screen_wake_lock_count += 1;
                    if self.screen_wake_lock_count == 1
                        && let Err(e) = self.wake_lock_provider.acquire(type_)
                    {
                        warn!("Failed to acquire screen wake lock: {e}");
                    }
                },
            },
            ScriptToConstellationMessage::ReleaseWakeLock(type_) => match type_ {
                WakeLockType::Screen => {
                    self.screen_wake_lock_count = self.screen_wake_lock_count.saturating_sub(1);
                    if self.screen_wake_lock_count == 0
                        && let Err(e) = self.wake_lock_provider.release(type_)
                    {
                        warn!("Failed to release screen wake lock: {e}");
                    }
                },
            },
            ScriptToConstellationMessage::AddTupleToUpgradeInsecureNavigationsSet(tuple) => {
                let browsing_context_id = match self.pipelines.get(&source_pipeline_id) {
                    Some(pipeline) => pipeline.browsing_context_id,
                    None => {
                        warn!(
                            "{}: AddTupleToUpgradeInsecureNavigationsSet after closure",
                            source_pipeline_id
                        );
                        return;
                    },
                };
                let upgrade_insecure_navigations_set =
                    match self.browsing_contexts.get_mut(&browsing_context_id) {
                        Some(ctx) => &mut ctx.upgrade_insecure_navigations_set,
                        None => {
                            warn!(
                                "{}: AddTupleToUpgradeInsecureNavigationsSet in closed {}",
                                source_pipeline_id, browsing_context_id,
                            );
                            return;
                        },
                    };

                upgrade_insecure_navigations_set.insert(tuple);
            },
        }
    }

    fn reject_shared_worker_connection(&mut self, request: SharedWorkerConnect) {
        if let Err(error) = request.reply.send(SharedWorkerClientMessage::Error) {
            warn!("Failed to report SharedWorker connection failure: {error}");
        }
        self.message_ports
            .discard_transfer(*request.port.message_port_id(), request.port.transfer_token);
    }

    #[cfg(feature = "multiprocess")]
    fn dedicated_worker_creator_uses_token(
        creator: DedicatedWorkerCreator,
        token: NetworkWorkerToken,
    ) -> bool {
        match creator {
            DedicatedWorkerCreator::Worker(worker) => worker == token,
            DedicatedWorkerCreator::Manager { manager, context } => {
                manager == token || context == token
            },
            DedicatedWorkerCreator::Document(_) => false,
        }
    }

    #[cfg(feature = "multiprocess")]
    fn terminate_dedicated_worker_and_children(&mut self, worker_id: WorkerId) {
        let Some(host) = self.dedicated_worker_hosts.remove(&worker_id) else {
            return;
        };
        let token = host.process.worker_token();
        let monitor_id = host.monitor_id;
        let children = self
            .dedicated_worker_hosts
            .iter()
            .filter_map(|(id, child)| {
                Self::dedicated_worker_creator_uses_token(child.creator, token).then_some(*id)
            })
            .collect::<Vec<_>>();
        let _ = self.process_manager.remove_named(monitor_id);
        drop(host);
        for child_id in children {
            self.terminate_dedicated_worker_and_children(child_id);
        }
    }

    #[cfg(feature = "multiprocess")]
    fn terminate_dedicated_workers_for_manager_token(&mut self, manager_token: NetworkWorkerToken) {
        let worker_ids = self
            .dedicated_worker_hosts
            .iter()
            .filter_map(|(id, host)| match host.creator {
                DedicatedWorkerCreator::Manager { manager, context } => {
                    (manager == manager_token || context == manager_token).then_some(*id)
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        for worker_id in worker_ids {
            self.terminate_dedicated_worker_and_children(worker_id);
        }
    }

    #[cfg(feature = "multiprocess")]
    fn terminate_dedicated_workers_for_pipeline(&mut self, pipeline_id: PipelineId) {
        let worker_ids = self
            .dedicated_worker_hosts
            .iter()
            .filter_map(|(id, host)| (host.pipeline_id == pipeline_id).then_some(*id))
            .collect::<Vec<_>>();
        for worker_id in worker_ids {
            self.terminate_dedicated_worker_and_children(worker_id);
        }
    }

    #[cfg(feature = "multiprocess")]
    fn handle_terminate_dedicated_worker(
        &mut self,
        webview_id: WebViewId,
        source_pipeline_id: PipelineId,
        endpoint: &Arc<()>,
        worker_id: WorkerId,
    ) {
        let Some(host) = self.dedicated_worker_hosts.get(&worker_id) else {
            return;
        };
        if host.webview_id != webview_id ||
            host.pipeline_id != source_pipeline_id ||
            !Arc::ptr_eq(&host.creator_endpoint, endpoint)
        {
            warn!("Ignoring unauthorized dedicated worker termination: {worker_id:?}");
            return;
        }
        self.terminate_dedicated_worker_and_children(worker_id);
    }

    #[cfg(feature = "multiprocess")]
    fn handle_create_dedicated_worker(
        &mut self,
        webview_id: WebViewId,
        source_pipeline_id: PipelineId,
        source: &ScriptSource,
        endpoint: Arc<()>,
        request: Box<DedicatedWorkerCreationRequest>,
    ) {
        let mut request = *request;
        macro_rules! reject {
            ($reason:expr) => {{
                reject_dedicated_worker_creation(request, $reason);
                return;
            }};
        }

        let Some(pipeline) = self.pipelines.get(&source_pipeline_id) else {
            reject!("creator pipeline is not available");
        };
        if self.shutting_down ||
            request.webview_id != webview_id ||
            request.pipeline_id != source_pipeline_id ||
            pipeline.webview_id != webview_id ||
            pipeline.is_closing() ||
            request.inherited_secure_context.is_none() ||
            self.dedicated_worker_hosts.contains_key(&request.worker_id)
        {
            reject!("invalid dedicated worker creation request");
        }
        let worker_url = request.worker_url.url();
        if !worker_url.is_local_scheme() && worker_url.origin() != request.origin {
            reject!("worker script origin does not match the creator origin");
        }
        let parent_animation_frame_provider_supported = match request.creator {
            DedicatedWorkerCreator::Document(token) => {
                if source.event_loop().is_none() ||
                    pipeline.network_document_token != Some(token)
                {
                    reject!("document creator does not own the requesting endpoint");
                }
                true
            },
            DedicatedWorkerCreator::Manager { .. } => {
                if source.event_loop().is_some() {
                    reject!("managed worker creator cannot use a document endpoint");
                }
                false
            },
            DedicatedWorkerCreator::Worker(token) => {
                if source.event_loop().is_some() {
                    reject!("worker creator cannot use a document endpoint");
                }
                let Some(parent) = self.dedicated_worker_hosts.values().find(|host| {
                    host.process.worker_token() == token &&
                        host.webview_id == webview_id &&
                        host.pipeline_id == source_pipeline_id &&
                        Arc::ptr_eq(&host.endpoint, &endpoint)
                }) else {
                    reject!("worker creator token is not bound to the requesting endpoint");
                };
                parent.animation_frame_provider_supported
            },
        };
        let Some(permissions_policy) = self.permissions_policy_for_pipeline(source_pipeline_id)
        else {
            reject!("creator permissions policy is not available");
        };
        let Some(key) = pipeline
            .service_worker_document
            .storage_key_for_origin(&request.origin)
            .cloned()
        else {
            reject!("creator storage key is not available for the worker origin");
        };
        let mut policy_container = pipeline.effective_policy_container();
        policy_container.permissions_policy = policy_container
            .permissions_policy
            .intersect(&permissions_policy);
        policy_container.permissions_policy = policy_container
            .permissions_policy
            .intersect(&request.policy_container.permissions_policy);
        if let Some(requested_csp) = &request.policy_container.csp_list {
            match &mut policy_container.csp_list {
                Some(csp_list) => csp_list.append(requested_csp.clone()),
                None => policy_container.csp_list = Some(requested_csp.clone()),
            }
        }
        let is_private = pipeline.event_loop.is_private();
        let may_be_secure = pipeline
            .service_worker_document
            .registration_partition()
            .is_some();
        let ancestors_are_trustworthy = pipeline
            .service_worker_document
            .ancestors_are_trustworthy();
        let is_nested_browsing_context = pipeline.browsing_context_id != pipeline.webview_id;
        let insecure_requests_policy = pipeline.service_worker_document.insecure_requests_policy;
        let online = self.online;
        if !self.process_manager.has_capacity() {
            reject!("dedicated worker process capacity is exhausted");
        }
        request.network_partition_key = Some(key.top_level_site.clone());
        request.policy_container = Arc::new(policy_container);
        request.inherited_secure_context = request
            .inherited_secure_context
            .map(|secure| secure && may_be_secure);
        request.has_trustworthy_ancestor_origin &= ancestors_are_trustworthy;
        request.is_nested_browsing_context = is_nested_browsing_context;
        request.insecure_requests_policy = insecure_requests_policy;
        request.online = online;
        request.animation_frame_provider_supported &= parent_animation_frame_provider_supported;
        let animation_frame_provider_supported = request.animation_frame_provider_supported;
        let browser_network_sender = if is_private {
            self.private_resource_threads.browser.core_thread.clone()
        } else {
            self.public_resource_threads.browser.core_thread.clone()
        };
        let worker_endpoint = Arc::new(());
        let source_for_endpoint =
            ScriptSource::Worker(webview_id, source_pipeline_id, Arc::new(key), None);
        let Ok(script_to_constellation_chan) =
            self.script_endpoint_for(source_for_endpoint, worker_endpoint.clone())
        else {
            reject!("could not create dedicated worker script endpoint");
        };
        let script_to_embedder_chan = embedder_traits::ScriptToEmbedderChan::new(
            self.embedder_proxy.sender.clone(),
            self.embedder_proxy.event_loop_waker.clone(),
        );
        let Ok(mem_profiler_chan) = self.mem_profiler_chan.reporter_channel(is_private) else {
            reject!("could not create dedicated worker memory profiler channel");
        };
        let time_profiler_chan = if is_private {
            time::ProfilerChan(None)
        } else {
            self.time_profiler_chan.clone()
        };
        let resources = DedicatedWorkerBrowserResources {
            browser_network_sender,
            script_to_constellation_chan,
            script_to_embedder_chan,
            mem_profiler_chan,
            time_profiler_chan,
            paint_api: self.paint_proxy.cross_process_paint_api.clone(),
            system_font_service_sender: self.system_font_service.to_sender(),
            namespace_request_sender: self.namespace_ipc_sender.clone(),
        };
        let creator = request.creator;
        let worker_id = request.worker_id;
        let blob_transfer = request.worker_url.transfer_guard();
        let process = match DedicatedWorkerProcess::spawn_from_request(creator, request, resources) {
            Ok(process) => {
                blob_transfer.commit();
                process
            },
            Err(error) => {
                warn!("Failed to spawn dedicated worker process: {error}");
                return;
            },
        };
        let monitor_id = ScriptEventLoopId::new();
        let mut process = process;
        let Some(os_process) = process.take_process() else {
            warn!("Dedicated worker process was not available for registration");
            return;
        };
        self.process_manager.add_named(monitor_id, os_process);
        self.dedicated_worker_hosts.insert(
            worker_id,
            DedicatedWorkerHost {
                process,
                monitor_id,
                webview_id,
                pipeline_id: source_pipeline_id,
                creator,
                endpoint: worker_endpoint,
                creator_endpoint: endpoint,
                animation_frame_provider_supported,
            },
        );
    }

    /// <https://html.spec.whatwg.org/multipage/#shared-worker-managerr>
    /// Implementations could use one per origin; that would not be observably different and enables more concurrency.
    fn connect_shared_worker(
        &mut self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        mut request: Box<SharedWorkerConnect>,
    ) {
        if !self
            .message_ports
            .reserve_worker_port(&mut request.port, request.connection_id)
        {
            let _ = request.reply.send(SharedWorkerClientMessage::Error);
            return;
        }
        let Some(permissions_policy) = self.permissions_policy_for_pipeline(pipeline_id) else {
            self.reject_shared_worker_connection(*request);
            return;
        };
        let mut policy_container = (*request.creation.policy_container).clone();
        policy_container.permissions_policy = permissions_policy;
        request.creation.policy_container = Arc::new(policy_container);
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            self.reject_shared_worker_connection(*request);
            return;
        };
        if self.shutting_down
            || pipeline.webview_id != webview_id
            || request.creation.init.inherited_secure_context.is_none()
        {
            self.reject_shared_worker_connection(*request);
            return;
        }
        let origin = request.creation.init.origin.clone();
        let is_private = pipeline.event_loop.is_private();
        let Some(key) = pipeline
            .service_worker_document
            .storage_key_for_origin(&origin)
            .cloned()
        else {
            self.reject_shared_worker_connection(*request);
            return;
        };
        let may_be_secure = pipeline
            .service_worker_document
            .registration_partition()
            .is_some();
        request.creation.init.inherited_secure_context = request
            .creation
            .init
            .inherited_secure_context
            .map(|secure| secure && may_be_secure);
        request.creation.has_trustworthy_ancestor_origin &=
            pipeline.service_worker_document.ancestors_are_trustworthy();
        request.creation.is_nested_browsing_context =
            pipeline.browsing_context_id != pipeline.webview_id;
        request.creation.init.network_document_token = pipeline.network_document_token;
        request.creation.init.network_partition_key = Some(key.top_level_site.clone());
        let resource_threads = if is_private {
            self.private_resource_threads.content.clone()
        } else {
            self.public_resource_threads.content.clone()
        };
        request.creation.init.resource_threads = resource_threads.clone();
        let Ok(endpoint) = self.script_endpoint(ScriptSource::Worker(
            webview_id,
            pipeline_id,
            Arc::new(key.clone()),
            None,
        )) else {
            self.reject_shared_worker_connection(*request);
            return;
        };
        request.creation.init.script_to_constellation_chan = endpoint;
        request.creation.init.pipeline_id = pipeline_id;
        request.creation.init.online = self.online;
        request.creation.webview_id = webview_id;
        request.creation.browsing_context_id = pipeline.browsing_context_id;
        if !self.shared_worker_managers.contains_key(&key) {
            let manager_id = ScriptEventLoopId::new();
            let (sender, host) = match SharedWorkerUnprivilegedContent::spawn(
                self,
                origin,
                resource_threads,
                manager_id,
                self.shared_worker_exit_sender.clone(),
            ) {
                Ok(manager) => manager,
                Err(error) => {
                    warn!("Failed to start SharedWorker manager: {error}");
                    self.reject_shared_worker_connection(*request);
                    return;
                },
            };
            let host = match host {
                #[cfg(feature = "multiprocess")]
                SharedWorkerManagerHost::Process(process) => {
                    self.process_manager.add_named(manager_id, process);
                    SharedWorkerManagerHost::RegisteredProcess
                },
                host => host,
            };
            let browser = if is_private {
                &self.private_resource_threads
            } else {
                &self.public_resource_threads
            };
            let Some(connection) = WorkerManagerConnection::register(sender.clone(), browser, &key)
            else {
                let _ = sender.send(SharedWorkerManagerMessage::Exit);
                self.shared_worker_manager_hosts.insert(manager_id, host);
                self.reject_shared_worker_connection(*request);
                return;
            };
            let _ = sender.send(self.shared_worker_owner_state());
            let _ = sender.send(SharedWorkerManagerMessage::SetNetworkOnlineState(
                self.online,
            ));
            self.shared_worker_manager_hosts.insert(manager_id, host);
            self.shared_worker_managers
                .insert(key.clone(), (manager_id, connection));
        }
        let manager_token = self.shared_worker_managers[&key].1.token;
        let worker_context_token = net_traits::request::NetworkWorkerToken::issue();
        let worker_script_url = request.creation.url.url();
        let worker_document = request.creation.init.network_document_token;
        let registered = self.shared_worker_managers[&key]
            .1
            .network
            .send(net_traits::CoreResourceMsg::RegisterNetworkWorkerContext(
                manager_token,
                worker_context_token,
                worker_script_url,
                worker_document,
            ))
            .is_ok();
        if !registered {
            warn!("Failed to register shared worker network context");
            if let Some((manager_id, _)) = self.shared_worker_managers.remove(&key) {
                self.shared_worker_manager_hosts.remove(&manager_id);
            }
            self.reject_shared_worker_connection(*request);
            return;
        }
        request.creation.init.network_worker_context_token = Some(worker_context_token);
        request.creation.init.network_creator_worker_token = None;
        request.creation.init.resource_threads.worker_token = Some(manager_token);
        let failure_reply = request.reply.clone();
        let port_id = *request.port.message_port_id();
        let port_token = request.port.transfer_token;
        let blob_transfer = request.creation.url.transfer_guard();
        let manager_sender = self.shared_worker_managers[&key].1.sender.clone();
        // <https://html.spec.whatwg.org/multipage/#dom-sharedworker>
        // Step 11. Enqueue the following steps to the shared worker manager:
        match manager_sender.send(SharedWorkerManagerMessage::Connect(request)) {
            Ok(()) => blob_transfer.commit(),
            Err(error) => {
                warn!("Failed to send SharedWorker connection: {error}");
                if let Some((manager_id, _)) = self.shared_worker_managers.remove(&key) {
                    self.shared_worker_manager_hosts.remove(&manager_id);
                }
                let _ = failure_reply.send(SharedWorkerClientMessage::Error);
                self.message_ports.discard_transfer(port_id, port_token);
            },
        }
    }

    fn shared_worker_owner_state(&self) -> SharedWorkerManagerMessage {
        let fully_active = self
            .pipelines
            .keys()
            .map(|id| (*id, self.get_activity(*id) == DocumentActivity::FullyActive))
            .collect();
        // <https://html.spec.whatwg.org/multipage/#permissible-worker>
        // "the user agent has a navigable whose active document is not completely loaded"
        let has_loading_document = self.browsing_contexts.values().any(|context| {
            self.pipelines
                .get(&context.pipeline_id)
                .is_some_and(|pipeline| !pipeline.completely_loaded)
        });
        SharedWorkerManagerMessage::UpdateOwners {
            fully_active,
            has_loading_document,
        }
    }

    fn update_shared_worker_lifetimes(&mut self) {
        if self.shared_worker_managers.is_empty() || self.shutting_down {
            return;
        }
        let SharedWorkerManagerMessage::UpdateOwners {
            fully_active,
            has_loading_document,
        } = self.shared_worker_owner_state()
        else {
            unreachable!()
        };
        if self.shared_worker_owner_activity == fully_active
            && self.shared_worker_has_loading_document == has_loading_document
        {
            return;
        }
        for (_, manager) in self.shared_worker_managers.values() {
            if let Err(error) = manager
                .sender
                .send(SharedWorkerManagerMessage::UpdateOwners {
                    fully_active: fully_active.clone(),
                    has_loading_document,
                })
            {
                warn!("Failed to update SharedWorker owners: {error}");
            }
        }
        self.shared_worker_owner_activity = fully_active;
        self.shared_worker_has_loading_document = has_loading_document;
    }

    /// Returns `None` on every failure path, so callers can always reply to script.
    #[cfg(feature = "webgpu")]
    fn webgpu_chan_for_pipeline(
        &mut self,
        webview_id: WebViewId,
        source_pipeline_id: PipelineId,
    ) -> Option<WebGPU> {
        let pipeline = self.pipelines.get(&source_pipeline_id)?;
        if self.shutting_down || pipeline.webview_id != webview_id {
            return None;
        }
        pipeline.service_worker_document.registration_partition()?;
        match self.webrender_wgpu.backends.entry(pipeline.event_loop.id()) {
            Entry::Occupied(entry) => Some(entry.get().clone()),
            Entry::Vacant(entry) => {
                let (backend, port) = webgpu::start_webgpu_thread(
                    self.paint_proxy.cross_process_paint_api.clone(),
                    self.webrender_wgpu
                        .webrender_external_image_id_manager
                        .clone(),
                    self.webrender_wgpu.wgpu_image_map.clone(),
                )?;
                if pipeline
                    .event_loop
                    .send(ScriptThreadMessage::SetWebGPUPort(port))
                    .is_err()
                {
                    let _ = request_webgpu_exit(backend);
                    return None;
                }
                Some(entry.insert(backend).clone())
            },
        }
    }

    #[servo_tracing::instrument(skip_all)]
    #[cfg(feature = "webgpu")]
    fn handle_wgpu_request(
        &mut self,
        source: ScriptSource,
        webview_id: WebViewId,
        source_pipeline_id: PipelineId,
        request: ScriptToConstellationMessage,
    ) {
        // Independently hosted workers have their own device IDs and no backend event port yet.
        let webgpu_chan = source
            .event_loop()
            .and_then(|_| self.webgpu_chan_for_pipeline(webview_id, source_pipeline_id));
        match request {
            ScriptToConstellationMessage::RequestAdapter(response_sender, options, adapter_id) => {
                match webgpu_chan {
                    None => {
                        if let Err(e) = response_sender.send(None) {
                            warn!("Failed to send request adapter message: {}", e)
                        }
                    },
                    Some(webgpu_chan) => {
                        let adapter_request = WebGPURequest::RequestAdapter {
                            sender: response_sender.clone(),
                            options,
                            adapter_id,
                        };
                        if webgpu_chan.0.send(adapter_request).is_err() {
                            let _ = response_sender.send(None);
                        }
                    },
                }
            },
            ScriptToConstellationMessage::GetWebGPUChan(response_sender) => {
                if response_sender.send(webgpu_chan).is_err() {
                    warn!(
                        "{}: Failed to send WebGPU channel to pipeline",
                        source_pipeline_id
                    )
                }
            },
            _ => warn!("Wrong message type in handle_wgpu_request"),
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_service_worker_state_update_done(
        &mut self,
        worker_id: ServiceWorkerId,
        pipeline_id: PipelineId,
    ) {
        let (is_empty, installed, manager_key) = {
            let Some(pending) = self.service_workers_pending_update.get_mut(&worker_id) else {
                return;
            };
            let Some(count) = pending.pipelines.get_mut(&pipeline_id) else {
                return;
            };
            *count -= 1;
            if *count == 0 {
                pending.pipelines.remove(&pipeline_id);
            }
            (
                pending.pipelines.is_empty(),
                pending.installed,
                pending.manager_key.clone(),
            )
        };

        if is_empty {
            self.service_workers_pending_update.remove(&worker_id);
            if !installed {
                return;
            }
            let Some(manager) = self.sw_managers.get(&manager_key) else {
                error!("No service worker manager found for pending installation");
                return;
            };
            if manager
                .sender
                .send(ServiceWorkerMsg::FinishInstall(worker_id))
                .is_err()
            {
                warn!("Failed to send FinishInstall message to service worker manager");
            }
        }
    }

    /// <https://www.w3.org/TR/service-workers/#algorithms>
    /// Algorithms invoked from in-parallel steps run on the service worker mananager,
    /// per origin and routed by the constellation.
    #[servo_tracing::instrument(skip_all)]
    fn service_worker_key(
        &self,
        id: PipelineId,
        origin: &ImmutableOrigin,
    ) -> Option<DocumentStorageKey> {
        if !pref!(dom_serviceworker_enabled) {
            return None;
        }
        let pipeline = self.pipelines.get(&id)?;
        let partition = pipeline.service_worker_document.registration_partition()?;
        (partition.origin == *origin).then(|| partition.clone())
    }

    pub(crate) fn navigation_ancestors(
        &self,
        mut parent_id: Option<PipelineId>,
    ) -> Vec<ImmutableOrigin> {
        let mut origins = Vec::new();
        let mut visited = FxHashSet::default();
        while let Some(id) = parent_id {
            let Some(parent) = self.pipelines.get(&id).filter(|_| visited.insert(id)) else {
                origins.push(ImmutableOrigin::new_opaque());
                break;
            };
            origins.push(
                parent
                    .service_worker_document
                    .partition
                    .as_ref()
                    .map_or_else(ImmutableOrigin::new_opaque, |p| p.origin.clone()),
            );
            let Some(context) = self.browsing_contexts.get(&parent.browsing_context_id) else {
                origins.push(ImmutableOrigin::new_opaque());
                break;
            };
            parent_id = context.parent_pipeline_id;
        }
        origins
    }

    pub(crate) fn service_worker_document(
        &self,
        load: &LoadData,
        parent: Option<PipelineId>,
        creator: Option<PipelineId>,
        is_private: bool,
    ) -> ServiceWorkerDocument {
        let same_mode = |id: PipelineId| {
            self.pipelines
                .get(&id)
                .filter(|p| p.event_loop.is_private() == is_private)
        };
        let creator = creator
            .filter(|id| Some(*id) == load.creator_pipeline_id)
            .and_then(same_mode)
            .filter(|p| !p.is_closing());
        let creator_origin = creator
            .and_then(|p| p.service_worker_document.partition.as_ref())
            .map(|partition| &partition.origin);
        let parent_pipeline = parent.and_then(same_mode);
        let ancestors = parent_pipeline.and_then(|p| p.service_worker_document.child_ancestry());
        let inherited_insecure_requests_policy =
            parent_pipeline.map(|p| p.service_worker_document.insecure_requests_policy);
        let mut document = ServiceWorkerDocument::new(load, creator_origin, ancestors, is_private);
        if let Some(policy) = inherited_insecure_requests_policy {
            document.inherited_insecure_requests_policy = policy;
            document.insecure_requests_policy = policy;
        }
        if load.url.matches_about_blank() || load.url.matches_about_srcdoc() {
            document.inherited_cookie_url =
                creator.and_then(|parent| parent.cookie_creation_url.clone());
        }
        document
    }

    /// Reconstitute only this document's storage partition. No IPC endpoint or origin claim
    /// from a previous process survives opening the profile.
    fn restore_service_workers(&mut self, key: &DocumentStorageKey, id: PipelineId) {
        let Some(pipeline) = self.pipelines.get(&id) else {
            return;
        };
        self.restore_workers_for_client(key, id, pipeline.webview_id, pipeline.browsing_context_id);
    }

    fn restore_workers_for_client(
        &mut self,
        key: &DocumentStorageKey,
        id: PipelineId,
        view: WebViewId,
        context: BrowsingContextId,
    ) {
        if key.is_private
            || self
                .sw_managers
                .get(key)
                .is_some_and(|m| m.restored_registrations)
        {
            return;
        }
        let records = match self.worker_store.load(&key.network_context()) {
            Ok(records) if !records.is_empty() => records,
            Ok(_) => return,
            Err(_) => {
                warn!("Unable to load stored worker registrations");
                return;
            },
        };
        let Some(manager) = self.ensure_sw_manager(key) else {
            return;
        };
        let sender = manager.sender.clone();
        let network = manager.network.clone();
        let token = manager.token;
        let trustworthy_origin = key.origin.is_potentially_trustworthy();
        let mut resource_threads = self.public_resource_threads.content.clone();
        resource_threads.worker_token = Some(token);
        for record in records {
            let url = record.script_url.clone();
            let Ok(endpoint) = self.script_endpoint(ScriptSource::Worker(
                view,
                id,
                Arc::new(key.clone()),
                Some(Arc::new(net_traits::CookieStoreContext {
                    top_level_site: key.top_level_site.clone(),
                    creation_url: url.clone(),
                    change_url: record.scope.clone(),
                    document: None,
                    cross_site: key.cross_site,
                })),
            )) else {
                return;
            };
            let Ok(mem_profiler_chan) = self.mem_profiler_chan.reporter_channel(false) else {
                return;
            };
            let worker_id = WorkerId::issue();
            let worker_context_token = net_traits::request::NetworkWorkerToken::issue();
            if network
                .send(net_traits::CoreResourceMsg::RegisterNetworkWorkerContext(
                    token,
                    worker_context_token,
                    url.clone(),
                    None,
                ))
                .is_err()
            {
                warn!("Failed to register restored service worker network context");
                return;
            }
            let init = servo_constellation_traits::WorkerGlobalScopeInit {
                worker_id,
                network_document_token: None,
                network_worker_context_token: Some(worker_context_token),
                network_creator_worker_token: None,
                resource_threads: resource_threads.clone(),
                mem_profiler_chan,
                time_profiler_chan: self.time_profiler_chan.clone(),
                #[cfg(feature = "devtools")]
                to_devtools_sender: self.script_to_devtools_callback(),
                #[cfg(feature = "devtools")]
                from_devtools_sender: None,
                script_to_constellation_chan: endpoint,
                script_to_embedder_chan: embedder_traits::ScriptToEmbedderChan::new(
                    self.embedder_proxy.sender.clone(),
                    self.embedder_proxy.event_loop_waker.clone(),
                ),
                animation_frame_provider_supported: false,
                pipeline_id: id,
                origin: key.origin.clone(),
                network_partition_key: Some(key.top_level_site.clone()),
                inherited_secure_context: Some(trustworthy_origin),
                inherited_upgrade_insecure_navigations_set: Default::default(),
                unminify_js: false,
                #[cfg(feature = "webgl")]
                webgl_chan: self.webgl_threads.as_ref().map(|t| t.pipeline().channel()),
                online: self.online(),
            };
            let startup = servo_constellation_traits::ScopeThings {
                script_url: url.clone(),
                creator_client: net_traits::request::RequestClient {
                    network_worker_token: Some(token),
                    network_document_token: None,
                    network_worker_context_token: Some(worker_context_token),
                    network_creator_worker_token: None,
                    preloaded_resources: Default::default(),
                    policy_container: Arc::new(net_traits::policy_container::PolicyContainer {
                        permissions_policy:
                            net_traits::policy_container::PermissionsPolicy::deny_all(),
                        ..Default::default()
                    }),
                    origin: net_traits::request::Origin::Origin(key.origin.clone()),
                    is_nested_browsing_context: context != view,
                    insecure_requests_policy:
                        net_traits::request::InsecureRequestsPolicy::DoNotUpgrade,
                    upgrade_insecure_navigations_set: Default::default(),
                    has_trustworthy_ancestor_origin: trustworthy_origin,
                    network_partition_key: Some(key.top_level_site.clone()),
                },
                creator_csp_reports: None,
                worker_load_origin: servo_constellation_traits::WorkerScriptLoadOrigin {
                    pipeline_id: id,
                    referrer_url: Some(url),
                    referrer_policy: net_traits::ReferrerPolicy::EmptyString,
                },
                init,
                browsing_context_id: context,
                webview_id: view,
                #[cfg(feature = "devtools")]
                devtools_chan: self.script_to_devtools_callback(),
                #[cfg(feature = "devtools")]
                worker_id,
            };
            if sender
                .send(ServiceWorkerMsg::RestoreRegistration(
                    Box::new(startup),
                    Box::new(record),
                ))
                .is_err()
            {
                return;
            }
        }
        if let Some(manager) = self.sw_managers.get_mut(key) {
            manager.restored_registrations = true;
        }
    }

    fn drop_sw_manager(&mut self, key: &DocumentStorageKey) {
        #[cfg(feature = "multiprocess")]
        let manager_token = self.sw_managers.get(key).map(|manager| manager.token);
        self.sw_manager_process_ids.remove(key);
        if let Some(manager) = self.sw_managers.remove(key) {
            let _ = manager.sender.send(ServiceWorkerMsg::Exit);
        }
        #[cfg(feature = "multiprocess")]
        if let Some(token) = manager_token {
            self.terminate_dedicated_workers_for_manager_token(token);
        }
        let network = if key.is_private {
            &self.private_resource_threads.browser
        } else {
            &self.public_resource_threads.browser
        };
        if let Some(scopes) = self.worker_scopes.remove(key) {
            for (scope, id) in scopes {
                let _ = network.core_thread.send(
                    net_traits::CoreResourceMsg::ForgetWorkerCookieSubscriptions(
                        key.cookie_registration_key(scope, id),
                    ),
                );
            }
        }
        for pipeline in self.pipelines.values_mut() {
            if pipeline.service_worker_document.partition.as_ref() == Some(key)
                && pipeline.controller_manager.take().is_some()
                && let Some(token) = pipeline.network_document_token
            {
                let _ = network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::SetDocumentWorker(token, None));
                let _ = pipeline
                    .event_loop
                    .send(ScriptThreadMessage::ClearWorkerController(
                        pipeline.id,
                        token,
                    ));
            }
        }
        self.service_workers_pending_update
            .retain(|_, update| &update.manager_key != key);
    }

    fn ensure_sw_manager(
        &mut self,
        manager_key: &DocumentStorageKey,
    ) -> Option<&WorkerManagerConnection<ServiceWorkerMsg>> {
        if !self.sw_managers.contains_key(manager_key) {
            let (own_sender, receiver) = generic_channel::channel()?;

            let browser = if manager_key.is_private {
                &self.private_resource_threads
            } else {
                &self.public_resource_threads
            };
            let connection =
                WorkerManagerConnection::register(own_sender.clone(), browser, manager_key)?;
            let route = ServiceWorkerManagerRoute {
                key: manager_key.clone(),
                token: connection.token,
                events: self.sw_manager_sender.clone(),
            };
            let Ok(constellation_sender) = GenericCallback::new(move |result| {
                if let Ok(message) = result {
                    route.send(Some(message));
                }
            }) else {
                return None;
            };
            #[cfg(feature = "multiprocess")]
            if !self.process_manager.has_capacity() && opts::get().multiprocess {
                warn!("Content process limit reached; refusing to spawn SW manager.");
                return None;
            }
            let sw_senders = SWManagerSenders {
                namespace: self.next_pipeline_namespace_id(),
                namespace_request_sender: self.namespace_ipc_sender.clone(),
                constellation_sender,
                resource_threads: browser.content.clone(),
                persistent: !manager_key.is_private
                    && matches!(manager_key.top_level_site, Site::Tuple { .. }),
                own_sender: own_sender.clone(),
                receiver,
                paint_api: self.paint_proxy.cross_process_paint_api.clone(),
                system_font_service_sender: self.system_font_service.to_sender(),
            };

            #[cfg(feature = "multiprocess")]
            if opts::get().multiprocess {
                let (sender, receiver) = generic_channel::channel()?;
                let manager_id = ScriptEventLoopId::new();
                let content = ServiceWorkerUnprivilegedContent::new(sw_senders, Some(sender));

                if let Ok(process) = content.spawn_multiprocess() {
                    let crossbeam_receiver = receiver.route_preserving_errors();
                    self.process_manager
                        .add_event_loop(manager_id, crossbeam_receiver, process);
                    self.sw_manager_process_ids
                        .insert(manager_key.clone(), manager_id);
                } else {
                    warn!("Failed to spawn process for SW manager.");
                    return None;
                }
            } else {
                let content = ServiceWorkerUnprivilegedContent::new(sw_senders, None);
                content.start::<SWF>();
            }
            #[cfg(not(feature = "multiprocess"))]
            {
                let content = ServiceWorkerUnprivilegedContent::new(sw_senders, None);
                content.start::<SWF>();
            }

            self.sw_managers.insert(manager_key.clone(), connection);
        }
        self.sw_managers.get(manager_key)
    }

    fn handle_serviceworker_algorithm(
        &mut self,
        pipeline_id: PipelineId,
        mut algorithm: ServiceWorkerAlgorithm,
    ) {
        let (origin, request_id, callback) = match &algorithm {
            ServiceWorkerAlgorithm::StartRegister(job)
            | ServiceWorkerAlgorithm::Unregister(job) => {
                (job.storage_key.clone(), job.request_id, job.client.clone())
            },
            ServiceWorkerAlgorithm::MatchServiceWorkerRegistration {
                storage_key,
                request_id,
                result_handler,
                ..
            } => (storage_key.clone(), *request_id, result_handler.clone()),
        };

        let reject = |error| {
            let _ = callback.send(ServiceWorkerAlgorithmResult::Job(
                request_id,
                JobResult::RejectPromise(error),
            ));
        };
        let valid = match &algorithm {
            ServiceWorkerAlgorithm::StartRegister(job) => {
                matches!(
                    job.job_type,
                    servo_constellation_traits::JobType::Register(_)
                        | servo_constellation_traits::JobType::Update(_)
                ) && job
                    .scope_things
                    .as_ref()
                    .is_some_and(|scope| scope.script_url.is_service_worker_url())
                    && job.scope_url.is_service_worker_url()
            },
            ServiceWorkerAlgorithm::Unregister(job) => {
                job.job_type == servo_constellation_traits::JobType::Unregister
                    && job.scope_things.is_none()
                    && job.scope_url.is_service_worker_url()
            },
            ServiceWorkerAlgorithm::MatchServiceWorkerRegistration { client_url, .. } => {
                client_url.origin() == origin
            },
        };
        if !valid {
            reject(JobError::SecurityError);
            return;
        }
        let Some(manager_key) = self.service_worker_key(pipeline_id, &origin) else {
            reject(JobError::SecurityError);
            return;
        };
        self.restore_service_workers(&manager_key, pipeline_id);
        let is_private = manager_key.is_private;
        let resource_threads = if is_private {
            self.private_resource_threads.content.clone()
        } else {
            self.public_resource_threads.content.clone()
        };
        if let ServiceWorkerAlgorithm::StartRegister(job) = &mut algorithm
            && let Some(scope) = &mut job.scope_things
        {
            let Some(permissions_policy) = self.permissions_policy_for_pipeline(pipeline_id) else {
                reject(JobError::SecurityError);
                return;
            };
            let mut policy_container = (*scope.creator_client.policy_container).clone();
            policy_container.permissions_policy = permissions_policy;
            scope.creator_client.policy_container = Arc::new(policy_container);
            let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
                reject(JobError::SecurityError);
                return;
            };
            scope.webview_id = pipeline.webview_id;
            scope.browsing_context_id = pipeline.browsing_context_id;
            scope.worker_load_origin.pipeline_id = pipeline_id;
            scope.init.pipeline_id = pipeline_id;
            if scope.script_url.origin() != manager_key.origin
                || job.scope_url.origin() != manager_key.origin
            {
                reject(JobError::SecurityError);
                return;
            }
            let Ok(endpoint) = self.script_endpoint(ScriptSource::Worker(
                pipeline.webview_id,
                pipeline_id,
                Arc::new(manager_key.clone()),
                Some(Arc::new(net_traits::CookieStoreContext {
                    top_level_site: manager_key.top_level_site.clone(),
                    creation_url: scope.script_url.clone(),
                    change_url: job.scope_url.clone(),
                    document: None,
                    cross_site: manager_key.cross_site,
                })),
            )) else {
                reject(JobError::SecurityError);
                return;
            };
            scope.init.script_to_constellation_chan = endpoint;
            // The registration owns the worker global. Only its initial script fetch
            // acts for the registering document and may use that document's token.
            scope.init.origin = manager_key.origin.clone();
            scope.init.network_document_token = None;
            scope.init.network_partition_key = Some(manager_key.top_level_site.clone());
            scope.creator_client.network_document_token = pipeline.network_document_token;
            scope.creator_client.network_partition_key = scope.init.network_partition_key.clone();
            scope.creator_client.origin = net_traits::request::Origin::Origin(origin);
            scope.creator_client.is_nested_browsing_context =
                pipeline.browsing_context_id != pipeline.webview_id;
            scope.creator_client.preloaded_resources.clear();
            scope.init.resource_threads = resource_threads.clone();
        }

        if !self.sw_managers.contains_key(&manager_key) {
            match &algorithm {
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistration { .. } => {
                    let _ = callback.send(
                        ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistration(
                            request_id, None,
                        ),
                    );
                    return;
                },
                ServiceWorkerAlgorithm::Unregister(_) => {
                    let _ = callback.send(ServiceWorkerAlgorithmResult::Job(
                        request_id,
                        JobResult::ResolvePromise(
                            servo_constellation_traits::JobResultValue::Unregister(false),
                        ),
                    ));
                    return;
                },
                ServiceWorkerAlgorithm::StartRegister(_) => {},
            }
        }
        let Some(sw_manager) = self.ensure_sw_manager(&manager_key) else {
            reject(JobError::TypeError);
            return;
        };
        let mut context_registration_failed = false;
        if let ServiceWorkerAlgorithm::StartRegister(job) = &mut algorithm
            && let Some(scope) = &mut job.scope_things
        {
            let worker_context_token = net_traits::request::NetworkWorkerToken::issue();
            if sw_manager
                .network
                .send(net_traits::CoreResourceMsg::RegisterNetworkWorkerContext(
                    sw_manager.token,
                    worker_context_token,
                    scope.script_url.clone(),
                    scope.creator_client.network_document_token,
                ))
                .is_err()
            {
                context_registration_failed = true;
            } else {
                scope.init.resource_threads.worker_token = Some(sw_manager.token);
                scope.init.network_worker_context_token = Some(worker_context_token);
                scope.init.network_creator_worker_token = None;
                scope.creator_client.network_worker_token = Some(sw_manager.token);
                scope.creator_client.network_worker_context_token = Some(worker_context_token);
                scope.creator_client.network_creator_worker_token = None;
            }
        }
        if context_registration_failed {
            self.drop_sw_manager(&manager_key);
            warn!("Failed to register service worker network context");
            reject(JobError::TypeError);
            return;
        }
        if sw_manager
            .sender
            .send(ServiceWorkerMsg::HandleAlgorithm(algorithm))
            .is_err()
        {
            self.drop_sw_manager(&manager_key);
            warn!("Failed to send algorithm to SW manager");
            reject(JobError::TypeError);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_broadcast_storage_event(
        &self,
        pipeline_id: PipelineId,
        storage: WebStorageType,
        url: ServoUrl,
        key: Option<String>,
        old_value: Option<String>,
        new_value: Option<String>,
    ) {
        let Some(source_pipeline) = self.pipelines.get(&pipeline_id) else {
            warn!("Received storage event broadcast request from closed pipeline.");
            return;
        };

        let Some(source_key) = source_pipeline.service_worker_document.partition.as_ref() else {
            return;
        };
        let key_origin = &source_key.origin;
        if &url.origin() != key_origin
            && !((url.matches_about_blank() || url.matches_about_srcdoc())
                && url == source_pipeline.url)
        {
            return;
        }

        let interested = match self
            .pipeline_interests
            .get(&ConstellationInterest::StorageEvent)
        {
            Some(set) => set,
            None => return,
        }
        .iter()
        .filter_map(|interested_id| self.pipelines.get(interested_id));

        for pipeline in interested {
            let Some(target_key) = pipeline
                .service_worker_document
                .storage_key_for_origin(key_origin)
            else {
                continue;
            };
            // https://html.spec.whatwg.org/multipage/#concept-storage-broadcast
            // "Step 3. Let remoteStorages be all Storage objects excluding storage whose:
            // type is storage's type
            // relevant settings object's origin is same origin with storage's relevant settings object's origin
            // and, if type is "session", whose relevant settings object's associated Document's
            // node navigable's traversable navigable is thisDocument's node navigable's
            // traversable navigable."
            if pipeline.id == pipeline_id
                || !storage_event_shares_area(
                    storage,
                    (source_key, source_pipeline.webview_id),
                    (target_key, pipeline.webview_id),
                )
            {
                continue;
            }

            let msg = ScriptThreadMessage::DispatchStorageEvent(
                pipeline.id,
                storage,
                url.clone(),
                key.clone(),
                old_value.clone(),
                new_value.clone(),
            );
            if let Err(err) = pipeline.event_loop.send(msg) {
                warn!(
                    "{}: Failed to broadcast storage event to pipeline ({:?}).",
                    pipeline.id, err
                );
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_exit(&mut self) {
        debug!("Handling exit.");

        // TODO: add a timer, which forces shutdown if threads aren't responsive.
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;

        for (_, manager) in self.shared_worker_managers.values() {
            if let Err(error) = manager.sender.send(SharedWorkerManagerMessage::Exit) {
                warn!("Failed to stop SharedWorker manager: {error}");
            }
        }

        // Tell all BHMs to exit, and to ensure their monitored components exit even when currently
        // hanging (on JS or sync XHR). This must be done before starting the process of closing all
        // pipelines.
        self.send_message_to_all_background_hang_monitors(BackgroundHangMonitorControlMsg::Exit);

        // Close the top-level browsing contexts
        let browsing_context_ids: Vec<_> = self
            .browsing_contexts
            .values()
            .filter(|browsing_context| browsing_context.is_top_level())
            .map(|browsing_context| (browsing_context.webview_id, browsing_context.id))
            .collect();
        for (webview_id, browsing_context_id) in browsing_context_ids {
            debug!(
                "{}: Removing top-level browsing context",
                browsing_context_id
            );
            self.close_browsing_context(webview_id, browsing_context_id);
        }

        // Close any pending changes and pipelines
        let pending_changes: Vec<_> = self
            .webviews
            .values_mut()
            .flat_map(|webview| webview.pending_changes.drain(..))
            .collect();
        for pending in pending_changes {
            debug!(
                "{}: Removing pending browsing context",
                pending.browsing_context_id
            );
            self.close_browsing_context(pending.webview_id, pending.browsing_context_id);
            debug!("{}: Removing pending pipeline", pending.new_pipeline_id);
            self.close_pipeline(pending.new_pipeline_id, DiscardBrowsingContext::Yes);
        }

        self.pending_http.clear();

        // In case there are browsing contexts which weren't attached, we close them.
        let browsing_context_ids: Vec<_> = self
            .browsing_contexts
            .iter()
            .map(|(browsing_context_id, browsing_context)| {
                (*browsing_context_id, browsing_context.webview_id)
            })
            .collect();

        for (browsing_context_id, webview_id) in browsing_context_ids {
            debug!(
                "{}: Removing detached browsing context",
                browsing_context_id
            );
            self.close_browsing_context(webview_id, browsing_context_id);
        }

        // In case there are pipelines which weren't attached to the pipeline tree, we close them.
        let pipeline_ids: Vec<PipelineId> = self.pipelines.keys().cloned().collect();
        for pipeline_id in pipeline_ids {
            debug!("{}: Removing detached pipeline", pipeline_id);
            self.close_pipeline(pipeline_id, DiscardBrowsingContext::Yes);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_shutdown(&mut self) {
        debug!("Handling shutdown.");

        #[cfg(feature = "multiprocess")]
        {
            let hosts = self
                .dedicated_worker_hosts
                .drain()
                .collect::<Vec<_>>();
            for (_, mut host) in hosts {
                let _ = self.process_manager.remove_named(host.monitor_id);
                host.process.terminate_and_revoke();
            }
        }

        for join_handle in self.event_loop_join_handles.drain(..) {
            if join_handle.join().is_err() {
                error!("Failed to join on a script-thread.");
            }
        }

        self.mem_profiler_chan.send(mem::ProfilerMsg::Exit);

        // In single process mode, join on the background hang monitor worker thread.
        drop(self.background_monitor_register.take());
        if let Some(join_handle) = self.background_monitor_register_join_handle.take()
            && join_handle.join().is_err()
        {
            error!("Failed to join on the bhm background thread.");
        }

        // At this point, there are no active pipelines,
        // so we can safely block on other threads, without worrying about deadlock.
        // Channels to receive signals when threads are done exiting.
        let (core_ipc_sender, core_ipc_receiver) =
            generic_channel::oneshot().expect("Failed to create IPC channel!");
        let (public_client_storage_generic_sender, public_client_storage_generic_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (private_client_storage_generic_sender, private_client_storage_generic_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (private_cache_storage_generic_sender, private_cache_storage_generic_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (public_cache_storage_generic_sender, public_cache_storage_generic_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (public_indexeddb_ipc_sender, public_indexeddb_ipc_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (private_indexeddb_ipc_sender, private_indexeddb_ipc_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (public_web_storage_generic_sender, public_web_storage_generic_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");
        let (private_web_storage_generic_sender, private_web_storage_generic_receiver) =
            generic_channel::channel().expect("Failed to create generic channel!");

        debug!("Exiting core resource threads.");
        if let Err(e) = self
            .public_resource_threads
            .browser
            .send(net_traits::CoreResourceMsg::Exit(core_ipc_sender))
        {
            warn!("Exit resource thread failed ({})", e);
        }

        #[cfg(feature = "devtools")]
        if let Some(ref chan) = self.devtools_sender {
            debug!("Exiting devtools.");
            let msg = DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::ServerExitMsg);
            if let Err(e) = chan.send(msg) {
                warn!("Exit devtools failed ({:?})", e);
            }
        }

        debug!("Exiting public cache storage thread.");
        if let Err(e) = generic_channel::GenericSend::send(
            &self.public_storage_threads,
            CacheStorageThreadMessage::Exit(public_cache_storage_generic_sender),
        ) {
            warn!("Exit public cache storage thread failed ({})", e);
        }
        debug!("Exiting private cache storage thread.");
        if let Err(e) = generic_channel::GenericSend::send(
            &self.private_storage_threads,
            CacheStorageThreadMessage::Exit(private_cache_storage_generic_sender),
        ) {
            warn!("Exit private cache storage thread failed ({})", e);
        }

        debug!("Exiting public indexeddb resource threads.");
        if let Err(e) = self
            .public_storage_threads
            .send(IndexedDBCommand::Exit(public_indexeddb_ipc_sender))
        {
            warn!("Exit public indexeddb thread failed ({})", e);
        }

        debug!("Exiting private indexeddb resource threads.");
        if let Err(e) = self
            .private_storage_threads
            .send(IndexedDBCommand::Exit(private_indexeddb_ipc_sender))
        {
            warn!("Exit private indexeddb thread failed ({})", e);
        }

        debug!("Exiting public web storage thread.");
        if let Err(e) = generic_channel::GenericSend::send(
            &self.public_storage_threads,
            WebStorageThreadMsg::Exit(public_web_storage_generic_sender),
        ) {
            warn!("Exit public web storage thread failed ({})", e);
        }

        debug!("Exiting private web storage thread.");
        if let Err(e) = generic_channel::GenericSend::send(
            &self.private_storage_threads,
            WebStorageThreadMsg::Exit(private_web_storage_generic_sender),
        ) {
            warn!("Exit private web storage thread failed ({})", e);
        }

        #[cfg(feature = "bluetooth")]
        {
            debug!("Exiting bluetooth thread.");
            if let Err(e) = self.bluetooth_ipc_sender.send(BluetoothRequest::Exit) {
                warn!("Exit bluetooth thread failed ({})", e);
            }
        }

        debug!("Exiting service worker manager thread.");
        for (_, mgr) in self.sw_managers.drain() {
            if let Err(e) = mgr.sender.send(ServiceWorkerMsg::Exit) {
                warn!("Exit service worker manager failed ({})", e);
            }
        }

        let canvas_exit_receiver = if let Some((canvas_sender, _)) = self.canvas.get() {
            debug!("Exiting Canvas Paint thread.");
            let (canvas_exit_sender, canvas_exit_receiver) = unbounded();
            if let Err(e) = canvas_sender.send(ConstellationCanvasMsg::Exit(canvas_exit_sender)) {
                warn!("Exit Canvas Paint thread failed ({})", e);
            }
            Some(canvas_exit_receiver)
        } else {
            None
        };

        debug!("Exiting WebGPU threads.");
        #[cfg(feature = "webgpu")]
        {
            let receivers: Vec<_> = self
                .webrender_wgpu
                .backends
                .drain()
                .filter_map(|(_, backend)| request_webgpu_exit(backend))
                .collect();

            for receiver in receivers {
                if let Err(error) = receiver.recv() {
                    warn!("Failed to receive exit response from WebGPU: {error:?}.");
                }
            }
        }

        debug!("Exiting GLPlayer thread.");
        WindowGLContext::get().exit();

        // Wait for the canvas thread to exit before shutting down the font service, as
        // canvas might still be using the system font service before shutting down.
        if let Some(canvas_exit_receiver) = canvas_exit_receiver {
            let _ = canvas_exit_receiver.recv();
        }

        debug!("Exiting the system font service thread.");
        self.system_font_service.exit();

        // Receive exit signals from threads.
        if let Err(e) = core_ipc_receiver.recv() {
            warn!("Exit resource thread failed ({:?})", e);
        }
        if let Err(e) = private_cache_storage_generic_receiver.recv() {
            warn!("Exit private cache storage thread failed ({:?})", e);
        }
        if let Err(e) = public_cache_storage_generic_receiver.recv() {
            warn!("Exit public cache storage thread failed ({:?})", e);
        }
        if let Err(e) = public_indexeddb_ipc_receiver.recv() {
            warn!("Exit public indexeddb thread failed ({:?})", e);
        }
        if let Err(e) = private_indexeddb_ipc_receiver.recv() {
            warn!("Exit private indexeddb thread failed ({:?})", e);
        }
        if let Err(e) = public_web_storage_generic_receiver.recv() {
            warn!("Exit public web storage thread failed ({:?})", e);
        }
        if let Err(e) = private_web_storage_generic_receiver.recv() {
            warn!("Exit private web storage thread failed ({:?})", e);
        }

        // IndexedDB and Cache Storage resolve their bottles through client storage.
        debug!("Exiting public client storage thread.");
        if let Err(e) = generic_channel::GenericSend::send(
            &self.public_storage_threads,
            ClientStorageThreadMessage::Exit(public_client_storage_generic_sender),
        ) {
            warn!("Exit public client storage thread failed ({})", e);
        }
        debug!("Exiting private client storage thread.");
        if let Err(e) = generic_channel::GenericSend::send(
            &self.private_storage_threads,
            ClientStorageThreadMessage::Exit(private_client_storage_generic_sender),
        ) {
            warn!("Exit private client storage thread failed ({})", e);
        }

        if let Err(e) = public_client_storage_generic_receiver.recv() {
            warn!("Exit public client storage thread failed ({:?})", e);
        }
        if let Err(e) = private_client_storage_generic_receiver.recv() {
            warn!("Exit private client storage thread failed ({:?})", e);
        }

        debug!("Shutting-down IPC router thread in constellation.");
        ROUTER.shutdown();

        debug!("Shutting-down the async runtime in constellation.");
        self.async_runtime.shutdown();
    }

    /// Stops waiting for all pending service worker state updates for the given pipeline.
    fn stop_waiting_for_pending_service_worker_state_update(&mut self, pipeline_id: &PipelineId) {
        // loop over all service_workers_pending_update and remove the pipeline,
        // message the sw manager if no pipelines are left.
        self.service_workers_pending_update
            .retain(|worker_id, pending| {
                pending.pipelines.remove(pipeline_id);
                if pending.pipelines.is_empty() {
                    // message sw manager
                    if !pending.installed {
                        return false;
                    }
                    if let Some(manager) = self.sw_managers.get(&pending.manager_key) {
                        if manager
                            .sender
                            .send(ServiceWorkerMsg::FinishInstall(*worker_id))
                            .is_err()
                        {
                            error!("Failed to send FinishInstall for worker {}", worker_id);
                        }
                    } else {
                        warn!("Unable to send FinishInstall for worker {}", worker_id);
                    }
                    false
                } else {
                    true
                }
            });
    }

    fn handle_pipeline_exited(&mut self, pipeline_id: PipelineId, exit_source: PipelineExitSource) {
        debug!("{}: Exited", pipeline_id);
        #[cfg(feature = "multiprocess")]
        self.terminate_dedicated_workers_for_pipeline(pipeline_id);
        for (_, manager) in self.shared_worker_managers.values() {
            if let Err(error) = manager
                .sender
                .send(SharedWorkerManagerMessage::RemoveOwner(pipeline_id))
            {
                warn!("Failed to remove SharedWorker owner: {error}");
            }
        }
        self.remove_worker_animation_frame_providers_for_pipeline(pipeline_id);

        self.message_ports.close_document(pipeline_id);
        self.broadcast_channels.close_document(pipeline_id);
        let Some(pipeline) = self.pipelines.remove(&pipeline_id) else {
            return;
        };
        if let Some(token) = pipeline.network_document_token {
            if let Some(manager) = &pipeline.controller_manager {
                let _ = manager.send(ServiceWorkerMsg::ReleaseClient(token));
            }
            let network = if pipeline.event_loop.is_private() {
                &self.private_resource_threads.browser
            } else {
                &self.public_resource_threads.browser
            };
            let _ = network
                .core_thread
                .send(net_traits::CoreResourceMsg::RevokeDocumentResources(token));
        }
        let threads = if pipeline.event_loop.is_private() {
            &self.private_storage_threads
        } else {
            &self.public_storage_threads
        };
        threads.send_or_ignore(IndexedDBCommand::Revoke(pipeline_id));

        #[cfg(feature = "webgpu")]
        if !self.shutting_down
            && self
                .webrender_wgpu
                .backends
                .contains_key(&pipeline.event_loop.id())
            && !self
                .pipelines
                .values()
                .any(|other| other.event_loop.id() == pipeline.event_loop.id())
            && let Some(backend) = self
                .webrender_wgpu
                .backends
                .remove(&pipeline.event_loop.id())
        {
            let _ = request_webgpu_exit(backend);
        }

        self.stop_waiting_for_pending_service_worker_state_update(&pipeline_id);

        // Let the embedding layer release resources it is holding on this pipeline's behalf.
        self.constellation_to_embedder_proxy
            .send(ConstellationToEmbedderMsg::PipelineExited(pipeline_id));

        // Clean up any registered interests for this pipeline.
        self.pipeline_interests.retain(|_, set| {
            set.remove(&pipeline_id);
            !set.is_empty()
        });

        // Now that the Script and Constellation parts of Servo no longer have a reference to
        // this pipeline, tell `Paint` that it has shut down. This is delayed until the
        // last moment.
        self.paint_proxy.send(PaintMessage::PipelineExited(
            pipeline.webview_id,
            pipeline.id,
            exit_source,
        ));
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_send_error(&mut self, pipeline_id: PipelineId, error: SendError) {
        error!("Error sending message to {pipeline_id:?}: {error}",);

        // Ignore errors from unknown Pipelines.
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            return;
        };

        // Treat send error the same as receiving a panic message
        self.handle_panic_in_webview(
            pipeline.webview_id,
            &format!("Send failed ({error})"),
            &None,
        );
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_panic(
        &mut self,
        event_loop_id: Option<ScriptEventLoopId>,
        reason: String,
        backtrace: Option<String>,
    ) {
        if self.hard_fail {
            // It's quite difficult to make Servo exit cleanly if some threads have failed.
            // Hard fail exists for test runners so we crash and that's good enough.
            error!("Pipeline failed in hard-fail mode.  Crashing!");
            process::exit(1);
        }

        let Some(event_loop_id) = event_loop_id else {
            return;
        };
        debug!("Panic handler for {event_loop_id:?}: {reason:?}",);

        let mut webview_ids = HashSet::new();
        let mut crashed_pipelines = Vec::new();
        for pipeline in self.pipelines.values() {
            if pipeline.event_loop.id() == event_loop_id {
                crashed_pipelines.push(pipeline.id);
                webview_ids.insert(pipeline.webview_id);
            }
        }

        for webview_id in webview_ids {
            self.handle_panic_in_webview(webview_id, &reason, &backtrace);
        }

        for pipeline_id in crashed_pipelines {
            self.close_pipeline(pipeline_id, DiscardBrowsingContext::No);
            // The pipeline is now unreachable, so we should consider it gone. We should
            // not try to send any subsequent messages to this pipeline. all() here ensures
            // that `Paint` cleans up the pipeline display immediately without waiting for
            // confirmation from the event loop.
            self.handle_pipeline_exited(pipeline_id, PipelineExitSource::all());
        }
    }

    fn handle_panic_in_webview(
        &mut self,
        webview_id: WebViewId,
        reason: &String,
        backtrace: &Option<String>,
    ) {
        self.constellation_to_embedder_proxy
            .send(ConstellationToEmbedderMsg::Panic(
                webview_id,
                reason.clone(),
                backtrace.clone(),
            ));

        let browsing_context_id = BrowsingContextId::from(webview_id);
        let Some(browsing_context) = self.browsing_contexts.get(&browsing_context_id) else {
            return warn!("failed browsing context is missing");
        };
        let viewport_details = browsing_context.viewport_details;
        let is_private = browsing_context.is_private;
        let pipeline_id = browsing_context.pipeline_id;

        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            return warn!("failed pipeline is missing");
        };
        let opener = pipeline.opener;

        let old_pipeline_id = pipeline_id;
        let Some(old_load_data) = self.refresh_load_data(pipeline_id) else {
            return warn!("failed pipeline is missing");
        };

        self.close_browsing_context_children(
            webview_id,
            browsing_context_id,
            DiscardBrowsingContext::No,
        );

        if old_load_data.crash.is_some() {
            return error!("crash page crashed");
        }

        warn!("creating replacement pipeline for crash page");

        let new_pipeline_id = PipelineId::new();
        let new_load_data = LoadData {
            crash: Some(
                backtrace
                    .clone()
                    .map(|backtrace| format!("{reason}\n{backtrace}"))
                    .unwrap_or_else(|| reason.clone()),
            ),
            creation_sandboxing_flag_set: SandboxingFlagSet::all(),
            ..old_load_data.clone()
        };

        self.new_pipeline(
            new_pipeline_id,
            browsing_context_id,
            webview_id,
            None,
            opener,
            viewport_details,
            new_load_data,
            is_private,
            TargetSnapshotParams::default(),
            None,
        );

        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return warn!("Adding pending change to unknown WebView: {webview_id:?}");
        };
        webview.add_pending_change(SessionHistoryChange {
            webview_id,
            browsing_context_id,
            new_pipeline_id,
            // Pipeline already closed by close_browsing_context_children, so we can pass Yes here
            // to avoid closing again in handle_activate_document_msg (though it would be harmless)
            replace: Some(NeedsToReload::Yes(old_pipeline_id, old_load_data, None)),
            new_browsing_context_info: None,
            viewport_details,
        });
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_set_has_system_focus(&mut self, webview_id: WebViewId, has_system_focus: bool) {
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return warn!("Tried to focus a nonexistent WebView: {webview_id:?}");
        };
        if !webview.set_has_system_focus(has_system_focus) {
            return;
        }

        let state = webview.state();
        for event_loop in self.event_loops() {
            if let Err(error) =
                event_loop.send(ScriptThreadMessage::UpdateWebViewState(state.clone()))
            {
                warn!(
                    "Sending to closed event loop ({:?}): {error}",
                    event_loop.id()
                );
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_log_entry(
        &mut self,
        event_loop_id: Option<ScriptEventLoopId>,
        thread_name: Option<String>,
        entry: LogEntry,
    ) {
        if let LogEntry::Panic(ref reason, ref backtrace) = entry {
            self.handle_panic(event_loop_id, reason.clone(), Some(backtrace.clone()));
        }

        match entry {
            LogEntry::Panic(reason, _) | LogEntry::Error(reason) | LogEntry::Warn(reason) => {
                // VecDeque::truncate is unstable
                if WARNINGS_BUFFER_SIZE <= self.handled_warnings.len() {
                    self.handled_warnings.pop_front();
                }
                self.handled_warnings.push_back((thread_name, reason));
            },
        }
    }

    fn update_pressed_mouse_buttons(&mut self, event: &MouseButtonEvent) {
        let Ok(buttons) = MouseButtons::try_from(event.button) else {
            return;
        };
        match event.action {
            MouseButtonAction::Down => {
                self.pressed_mouse_buttons |= buttons;
            },
            MouseButtonAction::Up => {
                self.pressed_mouse_buttons &= !(buttons);
            },
        }
    }

    #[expect(deprecated)]
    fn update_active_keybord_modifiers(&mut self, event: &KeyboardEvent) {
        self.active_keyboard_modifiers = event.event.modifiers;

        // `KeyboardEvent::modifiers` contains the pre-existing modifiers before this key was
        // either pressed or released, but `active_keyboard_modifiers` should track the subsequent
        // state. If this event will update that state, we need to ensure that we are tracking what
        // the event changes.
        let Key::Named(named_key) = event.event.key else {
            return;
        };

        let modified_modifier = match named_key {
            NamedKey::Alt => Modifiers::ALT,
            NamedKey::AltGraph => Modifiers::ALT_GRAPH,
            NamedKey::CapsLock => Modifiers::CAPS_LOCK,
            NamedKey::Control => Modifiers::CONTROL,
            NamedKey::Fn => Modifiers::FN,
            NamedKey::FnLock => Modifiers::FN_LOCK,
            NamedKey::Meta => Modifiers::META,
            NamedKey::NumLock => Modifiers::NUM_LOCK,
            NamedKey::ScrollLock => Modifiers::SCROLL_LOCK,
            NamedKey::Shift => Modifiers::SHIFT,
            NamedKey::Symbol => Modifiers::SYMBOL,
            NamedKey::SymbolLock => Modifiers::SYMBOL_LOCK,
            NamedKey::Hyper => Modifiers::HYPER,
            // The web doesn't make a distinction between these keys (there is only
            // "meta") so map "super" to "meta".
            NamedKey::Super => Modifiers::META,
            _ => return,
        };
        match event.event.state {
            KeyState::Down => self.active_keyboard_modifiers.insert(modified_modifier),
            KeyState::Up => self.active_keyboard_modifiers.remove(modified_modifier),
        }
    }

    fn set_accessibility_active(&mut self, webview_id: WebViewId, active: bool) {
        if !(pref!(accessibility_enabled)) {
            return;
        }

        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return;
        };

        webview.accessibility_active = active;
        let Some(pipeline_id) = webview.active_top_level_pipeline_id else {
            return;
        };
        let epoch = webview.active_top_level_pipeline_epoch;
        // Forward the activation to the webview’s active top-level pipeline, if any. For inactive
        // pipelines (documents in bfcache), we only need to forward the activation if and when they
        // become active (see set_frame_tree_for_webview()).
        // There are two sites like this; this is the a11y activation site.
        self.send_message_to_pipeline(
            pipeline_id,
            ScriptThreadMessage::SetAccessibilityActive(pipeline_id, active, epoch),
            "Set accessibility active after closure",
        );
    }

    fn forward_accessibility_action(&mut self, action_request: ActionRequest) {
        let Some(pipeline_id) = self
            .pipelines
            .keys()
            .copied()
            .find(|&pipeline_id| TreeId::from(pipeline_id) == action_request.target_tree)
        else {
            warn!(
                "Could not complete accessibility action {action_request:?}: no matching pipeline."
            );
            return;
        };

        self.send_message_to_pipeline(
            pipeline_id,
            ScriptThreadMessage::ForwardAccessibilityAction(pipeline_id, action_request),
            "Action request failed: sending message to pipeline failed.",
        );
    }

    fn handle_clear_session_history(&mut self, webview_id: WebViewId) {
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return;
        };
        webview.session_history.future.clear();
        webview.session_history.past.clear();
        self.notify_history_changed(webview_id);
    }

    fn forward_input_event(
        &mut self,
        webview_id: WebViewId,
        event: InputEventAndId,
        hit_test_result: Option<PaintHitTestResult>,
    ) {
        if let InputEvent::MouseButton(event) = &event.event {
            self.update_pressed_mouse_buttons(event);
        }

        if let InputEvent::Keyboard(event) = &event.event {
            self.update_active_keybord_modifiers(event);
        }

        // The constellation tracks the state of pressed mouse buttons and keyboard
        // modifiers and updates the event here to reflect the current state.
        let pressed_mouse_buttons = self.pressed_mouse_buttons;
        let active_keyboard_modifiers = self.active_keyboard_modifiers;

        let event_id = event.id;
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            warn!("Got input event for unknown WebViewId: {webview_id:?}");
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::InputEventsHandled(
                    webview_id,
                    vec![InputEventOutcome {
                        id: event_id,
                        result: Default::default(),
                    }],
                ),
            );
            return;
        };

        let event = ConstellationInputEvent {
            hit_test_result,
            pressed_mouse_buttons,
            active_keyboard_modifiers,
            event,
        };

        if !webview.forward_input_event(event, &self.pipelines, &self.browsing_contexts) {
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::InputEventsHandled(
                    webview_id,
                    vec![InputEventOutcome {
                        id: event_id,
                        result: Default::default(),
                    }],
                ),
            );
        }
    }

    /// Replace the private network profile and wait for the network thread to
    /// confirm the reset. This is a session boundary barrier: the first request
    /// of a new private session must never observe the previous HttpState.
    fn reset_private_network_state(&self) {
        let Some((sender, receiver)) = generic_channel::channel::<()>() else {
            return;
        };
        if self
            .private_resource_threads
            .browser
            .core_thread
            .send(net_traits::CoreResourceMsg::ClearPrivateSession(Some(
                sender,
            )))
            .is_err()
        {
            return;
        }
        if receiver
            .try_recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
        {
            warn!("Private network state reset did not complete in time");
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_new_top_level_browsing_context(
        &mut self,
        url: ServoUrl,
        NewWebViewDetails {
            webview_id,
            viewport_details,
            user_content_manager_id,
        }: NewWebViewDetails,
        is_private: bool,
    ) {
        let pipeline_id = PipelineId::new();
        let browsing_context_id = BrowsingContextId::from(webview_id);
        let load_data = LoadData::new_for_new_unrelated_webview(url);

        // Register this new top-level browsing context id as a webview and set
        // its focused browsing context to be itself.
        let mut new_webview = ConstellationWebView::new(
            webview_id,
            // https://html.spec.whatwg.org/multipage/#creating-a-new-browsing-context-group
            Rc::new(RefCell::new(BrowsingContextGroup::default())),
            browsing_context_id,
            user_content_manager_id,
        );
        new_webview.is_private = is_private;
        if is_private && !self.webviews.values().any(|view| view.is_private) {
            // 0 -> 1 private session transition: drop any state left by a
            // previous session before the new document starts loading.
            self.reset_private_network_state();
        }
        new_webview.add_pending_change(SessionHistoryChange {
            webview_id,
            browsing_context_id,
            new_pipeline_id: pipeline_id,
            replace: None,
            new_browsing_context_info: Some(NewBrowsingContextInfo {
                parent_pipeline_id: None,
                is_private,
                inherited_secure_context: None,
                upgrade_insecure_navigations_set: HashSet::new(),
            }),
            viewport_details,
        });
        self.webviews.insert(webview_id, new_webview);

        self.new_pipeline(
            pipeline_id,
            browsing_context_id,
            webview_id,
            None,
            None,
            viewport_details,
            load_data,
            is_private,
            TargetSnapshotParams::default(),
            None,
        );

        self.system_font_service
            .prefetch_font_keys_for_painter(PainterId::from(webview_id));
    }

    #[servo_tracing::instrument(skip_all)]
    /// <https://html.spec.whatwg.org/multipage/#destroy-a-top-level-traversable>
    fn handle_close_top_level_browsing_context(&mut self, webview_id: WebViewId) {
        debug!("{webview_id}: Closing");
        let closed_private = self
            .webviews
            .get(&webview_id)
            .is_some_and(|webview| webview.is_private);

        self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStop);
        self.webdriver_load_status_senders.remove(&webview_id);

        // Step 1. Let browsingContext be traversable's active browsing context.
        let browsing_context_id = BrowsingContextId::from(webview_id);
        // Step 2. For each historyEntry in traversable's session history
        // Step 2.1 Let document be historyEntry's document.
        // Step 2.2 If document is not null, then destroy a document and its
        // descendants given document.

        // Step 3. Remove browsingContext.
        self.close_browsing_context(webview_id, browsing_context_id);

        // Step 4. Remove traversable from the user interface (e.g., close or
        // hide its tab in a tabbed browser).
        self.constellation_to_embedder_proxy
            .send(ConstellationToEmbedderMsg::WebViewClosed(webview_id));

        // Step 5. Remove traversable from the user agent's top-level traversable set.
        if let Some(mut webview) = self.webviews.remove(&webview_id) {
            webview.revoke_document_access();
            // Any queued history traversal requests are never going to finish at this point,
            // so notify the embedder that they are now finished.
            if let Some(ongoing_request) = webview.ongoing_history_traversal_request {
                self.notify_embedder_of_completed_session_history_traversal_request(
                    &ongoing_request.traversal_request,
                );
            }
            for request in webview.session_history_traversal_request_queue.drain(..) {
                self.notify_embedder_of_completed_session_history_traversal_request(&request);
            }
        }
        if closed_private && !self.webviews.values().any(|view| view.is_private) {
            // 1 -> 0 private session transition: discard the private profile's
            // cookies, HSTS, caches, pools and pending client contexts.
            let _ = self
                .private_resource_threads
                .browser
                .core_thread
                .send(net_traits::CoreResourceMsg::ClearPrivateSession(None));
        }

        debug!("{webview_id}: Closed");
    }

    #[servo_tracing::instrument(skip_all)]
    fn owns_child_context(
        &self,
        view: WebViewId,
        parent: PipelineId,
        child: BrowsingContextId,
    ) -> bool {
        self.browsing_contexts
            .get(&child)
            .is_some_and(|ctx| ctx.webview_id == view && ctx.parent_pipeline_id == Some(parent))
    }

    fn handle_iframe_size_msg(
        &mut self,
        webview_id: WebViewId,
        parent: PipelineId,
        iframe_sizes: Vec<IFrameSizeMsg>,
    ) {
        for IFrameSizeMsg {
            browsing_context_id,
            size,
            type_,
        } in iframe_sizes
        {
            if self.owns_child_context(webview_id, parent, browsing_context_id) {
                self.resize_browsing_context(webview_id, size, type_, browsing_context_id);
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_finish_javascript_evaluation(
        &mut self,
        evaluation_id: JavaScriptEvaluationId,
        result: Result<JSValue, JavaScriptEvaluationError>,
    ) {
        self.constellation_to_embedder_proxy.send(
            ConstellationToEmbedderMsg::FinishJavaScriptEvaluation(evaluation_id, result),
        );
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_subframe_load_finished(
        &mut self,
        pipeline_id: PipelineId,
        aborted: bool,
        initial_about_blank: bool,
    ) {
        let browsing_context_id = match self.pipelines.get(&pipeline_id) {
            Some(pipeline) => pipeline.browsing_context_id,
            None => return warn!("Subframe ({pipeline_id:?}) load finished after closure"),
        };
        let parent_pipeline_id = match self.browsing_contexts.get(&browsing_context_id) {
            Some(browsing_context) => browsing_context.parent_pipeline_id,
            None => {
                return warn!(
                    "Subframe ({pipeline_id:?}) load finished in closed {browsing_context_id:?}",
                );
            },
        };
        let Some(parent_pipeline_id) = parent_pipeline_id else {
            return warn!("Subframe ({pipeline_id:?}) has no parent");
        };

        let msg = ScriptThreadMessage::IFrameLoadFinished {
            target: browsing_context_id,
            parent: parent_pipeline_id,
            child: pipeline_id,
            aborted,
            initial_about_blank,
        };

        let result = match self.pipelines.get(&parent_pipeline_id) {
            Some(parent) => parent.event_loop.send(msg),
            None => {
                return warn!(
                    "Parent pipeline ({parent_pipeline_id:?}) browsing context loaded after closure",
                );
            },
        };

        if let Err(e) = result {
            self.handle_send_error(parent_pipeline_id, e);
        }
    }

    /// The script thread associated with pipeline_id has loaded a URL in an
    /// iframe via script. This will result in a new pipeline being spawned and
    /// a child being added to the parent browsing context. This message is never
    /// the result of a page navigation.
    #[servo_tracing::instrument(skip_all)]
    fn handle_script_loaded_url_in_iframe_msg(&mut self, load_info: IFrameLoadInfoWithData) {
        let IFrameLoadInfo {
            parent_pipeline_id,
            browsing_context_id,
            webview_id,
            new_pipeline_id,
            is_private,
            mut history_handling,
            target_snapshot_params,
            name,
            ..
        } = load_info.info;

        // If no url is specified, reload.
        let old_pipeline = load_info
            .old_pipeline_id
            .and_then(|id| self.pipelines.get(&id));

        // Replacement enabled also takes into account whether the document is "completely loaded",
        // see https://html.spec.whatwg.org/multipage/#the-iframe-element:completely-loaded
        if let Some(old_pipeline) = old_pipeline {
            if !old_pipeline.completely_loaded {
                history_handling = NavigationHistoryBehavior::Replace;
            }
            debug!(
                "{:?}: Old pipeline is {}completely loaded",
                load_info.old_pipeline_id,
                if old_pipeline.completely_loaded {
                    ""
                } else {
                    "not "
                }
            );
        }

        let is_parent_private = {
            let parent_browsing_context_id = match self.pipelines.get(&parent_pipeline_id) {
                Some(pipeline) => pipeline.browsing_context_id,
                None => {
                    return warn!(
                        "{parent_pipeline_id}: Script loaded url in iframe \
                        {browsing_context_id} in closed parent pipeline",
                    );
                },
            };

            let Some(ctx) = self.browsing_contexts.get(&parent_browsing_context_id) else {
                return warn!(
                    "{parent_browsing_context_id}: Script loaded url in \
                     iframe {browsing_context_id} in closed parent browsing context",
                );
            };
            ctx.is_private
        };
        let is_private = is_private || is_parent_private;

        let Some(browsing_context) = self.browsing_contexts.get(&browsing_context_id) else {
            return warn!(
                "{browsing_context_id}: Script loaded url in iframe with closed browsing context",
            );
        };

        if browsing_context.parent_pipeline_id != Some(parent_pipeline_id)
            || browsing_context.webview_id != webview_id
        {
            return;
        }

        let replace = if history_handling == NavigationHistoryBehavior::Replace {
            Some(NeedsToReload::No(browsing_context.pipeline_id))
        } else {
            None
        };

        let browsing_context_size = browsing_context.viewport_details;

        // Create the new pipeline, attached to the parent and push to pending changes
        self.new_pipeline(
            new_pipeline_id,
            browsing_context_id,
            webview_id,
            Some(parent_pipeline_id),
            None,
            browsing_context_size,
            load_info.load_data,
            is_private,
            target_snapshot_params,
            name,
        );

        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            warn!("Could not find WebView for script-loaded iframe: ({webview_id:?})");
            return;
        };

        // This is a transitional implementation of
        // <https://html.spec.whatwg.org/multipage/#set-the-ongoing-navigation>
        // where setting the ongoing navigation should cancel any previously ongoing
        // navigation.
        let superseded_pending_changes =
            webview.remove_pending_changes_for_browsing_context_id(browsing_context_id);
        webview.add_pending_change(SessionHistoryChange {
            webview_id,
            browsing_context_id,
            new_pipeline_id,
            replace,
            // Browsing context for iframe already exists.
            new_browsing_context_info: None,
            viewport_details: load_info.viewport_details,
        });
        for change in superseded_pending_changes {
            self.close_pipeline(change.new_pipeline_id, DiscardBrowsingContext::No);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_script_new_iframe(&mut self, mut load_info: IFrameLoadInfoWithData) {
        if !load_info.load_data.url.matches_about_blank()
            || load_info.load_data.js_eval_result.is_some()
        {
            return;
        }
        let IFrameLoadInfo {
            parent_pipeline_id,
            new_pipeline_id,
            browsing_context_id,
            webview_id,
            is_private,
            ..
        } = load_info.info;
        let parent_container = self
            .effective_policy_container_for_pipeline(parent_pipeline_id)
            .unwrap_or_else(net_traits::policy_container::PolicyContainer::deny_all_permissions);
        let mut container = load_info
            .load_data
            .policy_container
            .as_ref()
            .map(|container| (**container).clone())
            .unwrap_or_else(net_traits::policy_container::PolicyContainer::deny_all_permissions);
        container.csp_list = parent_container.csp_list;
        container.referrer_policy = parent_container.referrer_policy;
        container.permissions_policy = container
            .permissions_policy
            .intersect(&parent_container.permissions_policy);
        load_info.load_data.policy_container = Some(std::sync::Arc::new(container));

        let (script_sender, parent_browsing_context_id) =
            match self.pipelines.get(&parent_pipeline_id) {
                Some(pipeline) => (pipeline.event_loop.clone(), pipeline.browsing_context_id),
                None => {
                    return warn!(
                        "{}: Script loaded url in closed iframe pipeline",
                        parent_pipeline_id
                    );
                },
            };
        let (is_parent_private, is_parent_secure, parent_upgrade_insecure_navigations_set) =
            match self.browsing_contexts.get(&parent_browsing_context_id) {
                Some(ctx) => (
                    ctx.is_private,
                    ctx.inherited_secure_context,
                    ctx.upgrade_insecure_navigations_set.clone(),
                ),
                None => {
                    return warn!(
                        "{}: New iframe {} loaded in closed parent browsing context",
                        parent_browsing_context_id, browsing_context_id,
                    );
                },
            };

        let webview_hidden = self
            .webviews
            .get(&webview_id)
            .is_none_or(|webview| webview.hidden());
        let is_private = is_private || is_parent_private;
        let sw_document = self.service_worker_document(
            &load_info.load_data,
            Some(parent_pipeline_id),
            Some(parent_pipeline_id),
            is_private,
        );
        let pipeline = Pipeline::new_already_spawned(
            new_pipeline_id,
            browsing_context_id,
            webview_id,
            None,
            script_sender,
            self.paint_proxy.clone(),
            webview_hidden,
            load_info.load_data,
            sw_document,
        );

        assert!(!self.pipelines.contains_key(&new_pipeline_id));
        self.pipelines.insert(new_pipeline_id, pipeline);

        // Per <https://html.spec.whatwg.org/multipage/#initialize-the-navigable>
        // we want to set the session history entry directly instead of adding
        // a pending operation.
        self.new_browsing_context(
            browsing_context_id,
            webview_id,
            new_pipeline_id,
            Some(parent_pipeline_id),
            load_info.viewport_details,
            is_private,
            is_parent_secure,
            parent_upgrade_insecure_navigations_set,
        );
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_script_new_auxiliary(
        &mut self,
        creator_id: PipelineId,
        load_info: AuxiliaryWebViewCreationRequest,
    ) {
        let AuxiliaryWebViewCreationRequest {
            mut load_data,
            has_opener,
            response_sender,
        } = load_info;
        let creator_container = self
            .effective_policy_container_for_pipeline(creator_id)
            .unwrap_or_else(net_traits::policy_container::PolicyContainer::deny_all_permissions);
        let creator_policy = creator_container.permissions_policy.clone();
        let Some(source) = self.pipelines.get(&creator_id) else {
            let _ = response_sender.send(None);
            return;
        };
        let inherited_insecure_requests_policy =
            source.service_worker_document.insecure_requests_policy;
        let inherited_opener_policy = source.opener_policy;
        let opener_webview_id = source.webview_id;
        let opener_browsing_context_id = source.browsing_context_id;
        let script_sender = source.event_loop.clone();
        let Some(ctx) = self
            .browsing_contexts
            .get(&opener_browsing_context_id)
            .filter(|ctx| ctx.pipeline_id == creator_id)
        else {
            let _ = response_sender.send(None);
            return;
        };
        let is_opener_private = ctx.is_private;
        let is_opener_secure = ctx.inherited_secure_context;
        let opener_upgrade_insecure_navigations_set = ctx.upgrade_insecure_navigations_set.clone();
        if !load_data.url.matches_about_blank() || load_data.js_eval_result.is_some() {
            let _ = response_sender.send(None);
            return;
        }
        let mut container = load_data
            .policy_container
            .as_ref()
            .map(|container| (**container).clone())
            .unwrap_or_default();
        container.csp_list = creator_container.csp_list;
        container.referrer_policy = creator_container.referrer_policy;
        container.permissions_policy = container.permissions_policy.intersect(&creator_policy);
        load_data.policy_container = Some(std::sync::Arc::new(container));

        let Some(browsing_context_group) =
            self.browsing_context_group_for_webview_id(&opener_webview_id)
        else {
            warn!("Opener WebView ({opener_webview_id:?}) not found for new auxiliary WebView");
            let _ = response_sender.send(None);
            return;
        };

        let Some((webview_id_sender, webview_id_receiver)) = generic_channel::channel() else {
            warn!("Failed to create channel");
            let _ = response_sender.send(None);
            return;
        };
        self.constellation_to_embedder_proxy
            .send(ConstellationToEmbedderMsg::AllowOpeningWebView(
                opener_webview_id,
                webview_id_sender,
            ));
        let NewWebViewDetails {
            webview_id: new_webview_id,
            viewport_details,
            user_content_manager_id,
        } = match webview_id_receiver.recv() {
            Ok(Some(new_webview_details)) => new_webview_details,
            Ok(None) | Err(_) => {
                let _ = response_sender.send(None);
                return;
            },
        };
        let new_browsing_context_id = BrowsingContextId::from(new_webview_id);

        let new_pipeline_id = PipelineId::new();
        let mut sw_document =
            self.service_worker_document(&load_data, None, Some(creator_id), is_opener_private);
        sw_document.inherited_insecure_requests_policy = inherited_insecure_requests_policy;
        sw_document.insecure_requests_policy = inherited_insecure_requests_policy;
        let mut pipeline = Pipeline::new_already_spawned(
            new_pipeline_id,
            new_browsing_context_id,
            new_webview_id,
            has_opener.then_some(opener_browsing_context_id),
            script_sender,
            self.paint_proxy.clone(),
            // New auxiliary WebViews start out as visible. The embedder can still
            // hide it with an explicit call to `WebView::hide()` in which case a
            // followup message will arrive to the Constellation to hide it.
            false, /* hidden */
            load_data,
            sw_document,
        );
        pipeline.opener_policy = inherited_opener_policy;
        pipeline.inherited_permissions_policy = Some(creator_policy);
        if has_opener {
            let threads = if is_opener_private {
                &self.private_storage_threads
            } else {
                &self.public_storage_threads
            };
            // All document accesses are forwarded by this thread, preserving clone order.
            if threads
                .send(WebStorageThreadMsg::Clone {
                    src: opener_webview_id,
                    dest: new_webview_id,
                })
                .is_err()
            {
                let _ = response_sender.send(None);
                return;
            }
        }
        let _ = response_sender.send(Some(AuxiliaryWebViewCreationResponse {
            new_webview_id,
            new_pipeline_id,
            user_content_manager_id,
        }));

        assert!(!self.pipelines.contains_key(&new_pipeline_id));
        self.pipelines.insert(new_pipeline_id, pipeline);

        let mut new_webview = ConstellationWebView::new(
            new_webview_id,
            browsing_context_group,
            new_browsing_context_id,
            user_content_manager_id,
        );
        new_webview.is_private = is_opener_private;
        if is_opener_private && !self.webviews.values().any(|view| view.is_private) {
            self.reset_private_network_state();
        }

        // Inherit the opener's theme, which is also what script does. This
        // ensures that the two states are in sync.
        let opener_theme = self
            .webviews
            .get(&opener_webview_id)
            .map_or(Theme::Light, |webview| webview.theme());
        new_webview.set_theme(opener_theme);

        // Per <https://html.spec.whatwg.org/multipage/#initialize-the-navigable>
        // we want to set the session history entry directly instead of adding
        // a pending operation.
        self.webviews.insert(new_webview_id, new_webview);
        self.new_browsing_context(
            new_browsing_context_id,
            new_webview_id,
            new_pipeline_id,
            None,
            viewport_details,
            is_opener_private,
            is_opener_secure,
            opener_upgrade_insecure_navigations_set,
        );
        self.set_frame_tree_for_webview(new_webview_id);
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_refresh_cursor(&self, pipeline_id: PipelineId) {
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            return;
        };

        if let Err(error) = pipeline
            .event_loop
            .send(ScriptThreadMessage::RefreshCursor(pipeline_id))
        {
            warn!("Could not send RefreshCursor message to pipeline: {error:?}");
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_change_running_animations_state(
        &mut self,
        pipeline_id: PipelineId,
        animation_state: AnimationState,
    ) {
        match animation_state {
            AnimationState::AnimationCallbacksPresent => {
                self.handle_change_document_animation_frame_provider_state(pipeline_id, true);
            },
            AnimationState::AnimationCallbacksAbsent => {
                self.handle_change_document_animation_frame_provider_state(pipeline_id, false);
            },
            AnimationState::AnimationsPresent | AnimationState::NoAnimationsPresent => {
                if let Some(pipeline) = self.pipelines.get_mut(&pipeline_id)
                    && pipeline.animation_state != animation_state
                {
                    pipeline.animation_state = animation_state;
                    self.paint_proxy
                        .send(PaintMessage::ChangeRunningAnimationsState(
                            pipeline.webview_id,
                            pipeline_id,
                            animation_state,
                        ))
                }
            },
        }
    }

    fn send_animation_frame_callbacks_state_if_changed(&mut self, pipeline_id: PipelineId) {
        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return;
        };

        // Paint only tracks per-pipeline callback state.
        let callbacks_active =
            pipeline.document_callbacks_active || !pipeline.worker_callbacks_active.is_empty();
        if pipeline.last_callbacks_active_sent_to_paint == callbacks_active {
            return;
        }

        pipeline.last_callbacks_active_sent_to_paint = callbacks_active;
        let animation_state = if callbacks_active {
            AnimationState::AnimationCallbacksPresent
        } else {
            AnimationState::AnimationCallbacksAbsent
        };

        self.paint_proxy
            .send(PaintMessage::ChangeRunningAnimationsState(
                pipeline.webview_id,
                pipeline_id,
                animation_state,
            ));
    }

    fn handle_change_document_animation_frame_provider_state(
        &mut self,
        pipeline_id: PipelineId,
        active: bool,
    ) {
        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return;
        };

        if pipeline.document_callbacks_active == active {
            return;
        }

        pipeline.document_callbacks_active = active;
        self.send_animation_frame_callbacks_state_if_changed(pipeline_id);
    }

    fn handle_register_worker_animation_frame_provider(
        &mut self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        worker_id: WorkerId,
        sender: GenericSender<WorkerAnimationFrameTick>,
    ) {
        if !self.pipelines.contains_key(&pipeline_id) {
            debug!(
                "Ignoring worker animation frame provider for closed pipeline: worker={worker_id:?}, pipeline={pipeline_id:?} ---->",
            );
            return;
        }

        debug!(
            "Registering worker animation frame provider: worker={worker_id:?}, pipeline={pipeline_id:?}---->",
        );
        self.worker_animation_frame_providers.insert(
            worker_id,
            WorkerAnimationFrameProvider {
                webview_id,
                pipeline_id,
                sender,
                tick_pending: false,
            },
        );
    }

    fn handle_unregister_worker_animation_frame_provider(&mut self, worker_id: WorkerId) {
        let Some(provider) = self.worker_animation_frame_providers.remove(&worker_id) else {
            return;
        };

        debug!(
            "Unregistering worker animation frame provider: worker={worker_id:?}, pipeline={:?}",
            provider.pipeline_id,
        );
        if let Some(pipeline) = self.pipelines.get_mut(&provider.pipeline_id) {
            pipeline.worker_callbacks_active.remove(&worker_id);
        }
        self.send_animation_frame_callbacks_state_if_changed(provider.pipeline_id);
    }

    fn remove_worker_animation_frame_providers_for_pipeline(&mut self, pipeline_id: PipelineId) {
        let worker_ids = self
            .worker_animation_frame_providers
            .iter()
            .filter_map(|(worker_id, provider)| {
                (provider.pipeline_id == pipeline_id).then_some(*worker_id)
            })
            .collect::<Vec<_>>();

        if worker_ids.is_empty() {
            return;
        }

        for worker_id in &worker_ids {
            self.worker_animation_frame_providers.remove(worker_id);
        }

        if let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) {
            let mut changed = false;
            for worker_id in &worker_ids {
                changed |= pipeline.worker_callbacks_active.remove(worker_id);
            }
            if changed {
                self.send_animation_frame_callbacks_state_if_changed(pipeline_id);
            }
        }
    }

    fn handle_change_worker_animation_frame_provider_state(
        &mut self,
        pipeline_id: PipelineId,
        worker_id: WorkerId,
        active: bool,
    ) {
        let Some(provider) = self.worker_animation_frame_providers.get_mut(&worker_id) else {
            return;
        };
        let provider_pipeline_id = provider.pipeline_id;
        let provider_webview_id = provider.webview_id;
        if provider_pipeline_id != pipeline_id {
            warn!("Worker animation frame state arrived for an unexpected pipeline --->");
            return;
        }
        let tick_was_pending = std::mem::take(&mut provider.tick_pending);

        if !self.pipelines.contains_key(&pipeline_id) {
            debug!(
                "Removing worker animation frame provider for closed pipeline: worker={worker_id:?}, pipeline={pipeline_id:?}",
            );
            self.worker_animation_frame_providers.remove(&worker_id);
            return;
        }

        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return;
        };

        let changed = if active {
            pipeline.worker_callbacks_active.insert(worker_id)
        } else {
            pipeline.worker_callbacks_active.remove(&worker_id)
        };
        debug!(
            "Worker animation frame provider state: worker={worker_id:?}, pipeline={pipeline_id:?}, active={active}, changed={changed}",
        );
        if changed {
            self.send_animation_frame_callbacks_state_if_changed(pipeline_id);
        } else if active && tick_was_pending {
            // Worker only rAF may not produce a display list so request a frame
            // for the next refresh-driver tick.
            self.paint_proxy
                .send(PaintMessage::GenerateFrame(vec![PainterId::from(
                    provider_webview_id,
                )]));
        }
    }

    fn deliver_rendering_opportunity_to_worker(&mut self, worker_id: WorkerId) {
        let mut send_failed = false;
        {
            let Some(provider) = self.worker_animation_frame_providers.get_mut(&worker_id) else {
                return;
            };
            if provider.tick_pending {
                debug!("Skipping pending rendering opportunity: worker={worker_id:?}");
                return;
            }
            if provider.sender.send(WorkerAnimationFrameTick).is_err() {
                send_failed = true;
            } else {
                debug!("Delivered rendering opportunity: worker={worker_id:?}");
                provider.tick_pending = true;
            }
        }

        if send_failed {
            self.handle_unregister_worker_animation_frame_provider(worker_id);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#rendering-opportunity>
    #[servo_tracing::instrument(skip_all)]
    fn handle_tick_animation(&mut self, webview_ids: Vec<WebViewId>) {
        let mut animating_event_loops = HashSet::new();
        let mut animating_workers = FxHashSet::default();

        for webview_id in webview_ids.iter() {
            for browsing_context in self.fully_active_browsing_contexts_iter(*webview_id) {
                let Some(pipeline) = self.pipelines.get(&browsing_context.pipeline_id) else {
                    continue;
                };

                animating_workers.extend(pipeline.worker_callbacks_active.iter().copied());

                // Window rAF still follows the existing script-thread path.
                let event_loop = &pipeline.event_loop;
                if !animating_event_loops.contains(&event_loop.id()) {
                    // No error handling here. It's unclear what to do when this fails as the error isn't associated
                    // with a particular pipeline. In addition, the danger of not progressing animations is pretty
                    // low, so it's probably safe to ignore this error and handle the crashed ScriptThread on
                    // some other message.
                    let _ = event_loop
                        .send(ScriptThreadMessage::TickAllAnimations(webview_ids.clone()));
                    animating_event_loops.insert(event_loop.id());
                }
            }
        }

        // Step 6.1.2 runs on the worker event loop; constellation only sends
        // tick messages for workers active on this refresh tick.
        for worker_id in animating_workers {
            let Some(provider) = self.worker_animation_frame_providers.get(&worker_id) else {
                error!(
                    "No animation frame provider found for active worker: worker={worker_id:?}, webviews={webview_ids:?}",
                );
                continue;
            };
            if webview_ids.contains(&provider.webview_id) {
                self.deliver_rendering_opportunity_to_worker(worker_id);
            } else {
                error!(
                    "Worker animation frame provider's WebView is not part of the current refresh tick: worker={worker_id:?}, provider_webview={:?}, webviews={webview_ids:?}",
                    provider.webview_id,
                );
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_no_longer_waiting_on_asynchronous_image_updates(
        &mut self,
        pipeline_ids: Vec<PipelineId>,
    ) {
        for pipeline_id in pipeline_ids.into_iter() {
            if let Some(pipeline) = self.pipelines.get(&pipeline_id) {
                let _ = pipeline.event_loop.send(
                    ScriptThreadMessage::NoLongerWaitingOnAsychronousImageUpdates(pipeline_id),
                );
            }
        }
    }

    /// Schedule a navigation(via load_url).
    /// 1: Ask the embedder for permission.
    /// 2: Store the details of the navigation, pending approval from the embedder.
    #[servo_tracing::instrument(skip_all)]
    fn schedule_navigation(
        &mut self,
        webview_id: WebViewId,
        source_id: PipelineId,
        load_data: LoadData,
        history_handling: NavigationHistoryBehavior,
        target_snapshot_params: TargetSnapshotParams,
    ) {
        match self.pending_approval_navigations.entry(source_id) {
            Entry::Occupied(_) => {
                return warn!(
                    "{}: Tried to schedule a navigation while one is already pending",
                    source_id
                );
            },
            Entry::Vacant(entry) => {
                let _ = entry.insert(PendingApprovalNavigation {
                    load_data: load_data.clone(),
                    history_behaviour: history_handling,
                    target_snapshot_params,
                });
            },
        };

        if load_data.is_initial_about_blank {
            assert_eq!(load_data.url.as_str(), "about:blank");
            // The initial about:blank is not a navigation; the embedder only
            // cares about a navigation that follows it.
            self.handle_allow_navigation_response(source_id, true);
        } else {
            // Allow the embedder to handle the url itself
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::AllowNavigationRequest(
                    webview_id,
                    source_id,
                    load_data.url,
                ),
            );
        }
    }

    /// Perform a navigation previously requested by script, if approved by the embedder.
    /// If there is already a pending page (self.pending_changes), it will not be overridden;
    /// However, if the id is not encompassed by another change, it will be.
    fn handle_allow_navigation_response(&mut self, pipeline_id: PipelineId, allowed: bool) {
        let pending = self.pending_approval_navigations.remove(&pipeline_id);

        let webview_id = match self.pipelines.get(&pipeline_id) {
            Some(pipeline) => pipeline.webview_id,
            None => return warn!("{}: Attempted to navigate after closure", pipeline_id),
        };

        match pending {
            Some(pending) => {
                if allowed {
                    self.load_url(
                        webview_id,
                        pipeline_id,
                        pending.load_data,
                        pending.history_behaviour,
                        pending.target_snapshot_params,
                    );
                } else {
                    let pipeline_is_top_level_pipeline = self
                        .browsing_contexts
                        .get(&BrowsingContextId::from(webview_id))
                        .is_some_and(|ctx| ctx.pipeline_id == pipeline_id);
                    if pipeline_is_top_level_pipeline && !self.webview_is_navigating(webview_id) {
                        self.send_webdriver_load_status(
                            webview_id,
                            WebDriverLoadStatus::NavigationStop,
                        );
                    }
                    // If the navigation is refused, and this concerns an iframe,
                    // we need to take it out of it's "delaying-load-events-mode".
                    // https://html.spec.whatwg.org/multipage/#delaying-load-events-mode
                    if !pipeline_is_top_level_pipeline {
                        self.send_message_to_pipeline(
                            pipeline_id,
                            ScriptThreadMessage::StopDelayingLoadEventsMode(pipeline_id),
                            "Attempted to navigate after closure",
                        );
                    }
                }
            },
            None => {
                warn!(
                    "{}: AllowNavigationResponse for unknown request",
                    pipeline_id
                )
            },
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn load_url(
        &mut self,
        webview_id: WebViewId,
        source_id: PipelineId,
        mut load_data: LoadData,
        history_handling: NavigationHistoryBehavior,
        target_snapshot_params: TargetSnapshotParams,
    ) -> Option<PipelineId> {
        debug!(
            "{}: Loading ({}replacing): {}",
            source_id,
            match history_handling {
                NavigationHistoryBehavior::Push => "not ",
                NavigationHistoryBehavior::Replace => "",
                NavigationHistoryBehavior::Auto => "unsure if ",
            },
            load_data.url,
        );
        // If this load targets an iframe, its framing element may exist
        // in a separate script thread than the framed document that initiated
        // the new load. The framing element must be notified about the
        // requested change so it can update its internal state.
        //
        // If replace is true, the current entry is replaced instead of a new entry being added.
        let (browsing_context_id, opener) = match self.pipelines.get(&source_id) {
            Some(pipeline) => (pipeline.browsing_context_id, pipeline.opener),
            None => {
                warn!("{}: Loaded after closure", source_id);
                return None;
            },
        };
        let (
            viewport_details,
            pipeline_id,
            parent_pipeline_id,
            is_private,
            upgrade_insecure_navigations_set,
        ) = match self.browsing_contexts.get(&browsing_context_id) {
            Some(ctx) => (
                ctx.viewport_details,
                ctx.pipeline_id,
                ctx.parent_pipeline_id,
                ctx.is_private,
                ctx.upgrade_insecure_navigations_set.clone(),
            ),
            None => {
                // This should technically never happen (since `load_url` is
                // only called on existing browsing contexts), but we prefer to
                // avoid `expect`s or `unwrap`s in `Constellation` to ward
                // against future changes that might break things.
                warn!(
                    "{}: Loaded url in closed {}",
                    source_id, browsing_context_id,
                );
                return None;
            },
        };

        load_data.inherited_upgrade_insecure_navigations_set = upgrade_insecure_navigations_set;

        #[cfg(feature = "devtools")]
        if let Some(ref chan) = self.devtools_sender {
            let state = NavigationState::Start(load_data.url.clone());
            let _ = chan.send(DevtoolsControlMsg::FromScript(
                ScriptToDevtoolsControlMsg::Navigate(browsing_context_id, state),
            ));
        }

        match parent_pipeline_id {
            Some(parent_pipeline_id) => {
                // Find the script thread for the pipeline containing the iframe
                // and issue an iframe load through there.
                let msg = ScriptThreadMessage::NavigateIframe(
                    parent_pipeline_id,
                    browsing_context_id,
                    load_data,
                    history_handling,
                    target_snapshot_params,
                );
                let result = match self.pipelines.get(&parent_pipeline_id) {
                    Some(parent_pipeline) => parent_pipeline.event_loop.send(msg),
                    None => {
                        warn!("{}: Child loaded after closure", parent_pipeline_id);
                        return None;
                    },
                };
                if let Err(e) = result {
                    self.handle_send_error(parent_pipeline_id, e);
                }

                None
            },
            None => {
                // Make sure no pending page would be overridden.
                if let Some(webview) = self.webviews.get(&webview_id)
                    && webview.pending_changes.iter().any(|pending_change| {
                        pending_change.browsing_context_id == browsing_context_id
                    })
                {
                    // id that sent load msg is being changed already; abort
                    return None;
                }

                if self.get_activity(source_id) == DocumentActivity::Inactive {
                    // Disregard this load if the navigating pipeline is not actually
                    // active. This could be caused by a delayed navigation (eg. from
                    // a timer) or a race between multiple navigations (such as an
                    // onclick handler on an anchor element).
                    return None;
                }

                // Being here means either there are no pending changes, or none of the pending
                // changes would be overridden by changing the subframe associated with source_id.

                // Create the new pipeline

                let replace = if history_handling == NavigationHistoryBehavior::Replace {
                    Some(NeedsToReload::No(pipeline_id))
                } else {
                    None
                };

                let new_pipeline_id = PipelineId::new();
                // Report the navigation before creating the pipeline.
                self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStart);
                self.new_pipeline(
                    new_pipeline_id,
                    browsing_context_id,
                    webview_id,
                    None,
                    opener,
                    viewport_details,
                    load_data,
                    is_private,
                    target_snapshot_params,
                    None,
                );

                if let Some(webview) = self.webviews.get_mut(&webview_id) {
                    webview.add_pending_change(SessionHistoryChange {
                        webview_id,
                        browsing_context_id,
                        new_pipeline_id,
                        replace,
                        // `load_url` is always invoked on an existing browsing context.
                        new_browsing_context_info: None,
                        viewport_details,
                    });
                } else {
                    warn!("Could not find WebView for URL load: ({webview_id:?})");
                }

                Some(new_pipeline_id)
            },
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_abort_load_url_msg(&mut self, webview_id: WebViewId, new_pipeline_id: PipelineId) {
        let Some(change) = self
            .webviews
            .get_mut(&webview_id)
            .and_then(|webview| webview.remove_pending_change_for_pipeline(new_pipeline_id))
        else {
            return;
        };

        self.close_pipeline(new_pipeline_id, DiscardBrowsingContext::No);

        if change.browsing_context_id == BrowsingContextId::from(webview_id)
            && !self.webview_is_navigating(webview_id)
        {
            self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStop);
        }

        if let Some(webview) = self.webviews.get_mut(&webview_id) {
            webview.send_screenshot_readiness_requests_to_pipelines(
                &self.browsing_contexts,
                &self.pipelines,
            );
        };
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_load_finished_message(
        &mut self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        aborted: bool,
        initial_about_blank: bool,
    ) {
        debug!("Load finished in {pipeline_id:?} aborted={aborted}");

        if let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) {
            pipeline.load_finished = true;
            if !aborted {
                pipeline.completely_loaded = true;
            }
        }

        // We need to make sure the pipeline that has finished loading is the current
        // pipeline and that no pending pipeline will replace the current one.
        let pipeline_is_top_level_pipeline = self
            .browsing_contexts
            .get(&BrowsingContextId::from(webview_id))
            .is_some_and(|ctx| ctx.pipeline_id == pipeline_id);
        if pipeline_is_top_level_pipeline {
            if !self.webview_is_navigating(webview_id) {
                self.send_webdriver_load_status(
                    webview_id,
                    if aborted {
                        WebDriverLoadStatus::NavigationStop
                    } else {
                        WebDriverLoadStatus::Complete
                    },
                );
            }
        } else {
            self.handle_subframe_load_finished(pipeline_id, aborted, initial_about_blank);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_navigated_to_fragment(
        &mut self,
        pipeline_id: PipelineId,
        new_url: ServoUrl,
        history_handling: NavigationHistoryBehavior,
    ) {
        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return;
        };
        if pipeline.is_closing() || !pipeline.url.is_equal_excluding_fragments(&new_url) {
            return;
        }
        let webview_id = pipeline.webview_id;
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return;
        };
        let old_url = replace(&mut pipeline.url, new_url.clone());
        let old_state = pipeline.history_state.take();
        if history_handling == NavigationHistoryBehavior::Replace {
            webview
                .session_history
                .replace_history_state(pipeline_id, None, new_url);
        } else {
            let discarded = webview
                .session_history
                .push_diff(SessionHistoryDiff::Pipeline {
                    browsing_context_id: pipeline.browsing_context_id,
                    pipeline_reloader: NeedsToReload::No(pipeline_id),
                    old_state,
                    old_url,
                    new_state: None,
                    new_url,
                });
            self.close_inactive_history_pipelines(webview_id, discarded);
        }
        self.notify_history_changed(webview_id);
    }

    /// Step 4 of <https://html.spec.whatwg.org/multipage/#traverse-the-history-by-a-delta>
    ///
    /// This change appends a session history traversal to the session history traversal queue,
    /// which is stored as [`ConstellationWebView::history_traversal_request_queue`].
    ///
    /// See also: <https://html.spec.whatwg.org/multipage/#tn-session-history-traversal-queue>
    #[servo_tracing::instrument(skip_all)]
    fn handle_traverse_session_history_msg(
        &mut self,
        traversal_request: SessionHistoryTraversalRequest,
    ) {
        let webview_id = traversal_request.webview_id;
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            self.notify_embedder_of_completed_session_history_traversal_request(&traversal_request);
            return warn!("Ignoring history traversal in non-existent WebView ({webview_id:?}).");
        };

        webview
            .session_history_traversal_request_queue
            .push_back(traversal_request);
        // Report the traversal as a navigation before applying it: it may have to wait for a
        // previous traversal to finish, and nothing else reports its start.
        self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStart);
        self.apply_queued_session_history_traversal_requests(webview_id);
    }

    /// Apply the given [`HistoryTraversalRequest`], triggering the session history navigation.
    /// Return the same [`HistoryTraversalRequest`] when it completes immediately or is out
    /// of range, otherwise return `None` when it is still pending.
    fn apply_session_history_traversal_request(
        &mut self,
        traversal_request: SessionHistoryTraversalRequest,
    ) -> Option<SessionHistoryTraversalRequest> {
        let mut browsing_context_changes = FxHashMap::<BrowsingContextId, NeedsToReload>::default();
        let mut pipeline_changes =
            FxHashMap::<PipelineId, (Option<Rc<StoredHistoryState>>, ServoUrl)>::default();
        let mut entries_to_reload = FxHashMap::default();
        let webview_id = traversal_request.webview_id;

        {
            let Some(webview) = self.webviews.get_mut(&webview_id) else {
                warn!("Ignoring history traversal in non-existent WebView ({webview_id:?}).");
                return Some(traversal_request);
            };

            match traversal_request.direction {
                TraversalDirection::Forward(forward) => {
                    let future_length = webview.session_history.future.len();
                    if future_length < forward {
                        warn!("Cannot traverse that far into the future.");
                        return Some(traversal_request);
                    }

                    for diff in webview
                        .session_history
                        .future
                        .drain(future_length - forward..)
                        .rev()
                    {
                        match diff {
                            SessionHistoryDiff::BrowsingContext {
                                browsing_context_id,
                                ref new_reloader,
                                ..
                            } => {
                                browsing_context_changes
                                    .insert(browsing_context_id, new_reloader.clone());
                            },
                            SessionHistoryDiff::Pipeline {
                                ref pipeline_reloader,
                                ref new_state,
                                ref new_url,
                                ..
                            } => match *pipeline_reloader {
                                NeedsToReload::No(pipeline_id) => {
                                    pipeline_changes
                                        .insert(pipeline_id, (new_state.clone(), new_url.clone()));
                                },
                                NeedsToReload::Yes(pipeline_id, ..) => {
                                    entries_to_reload
                                        .insert(pipeline_id, (new_url.clone(), new_state.clone()));
                                },
                            },
                        }
                        webview.session_history.past.push(diff);
                    }
                },
                TraversalDirection::Back(back) => {
                    let past_length = webview.session_history.past.len();
                    if past_length < back {
                        warn!("Cannot traverse that far into the past.");
                        return Some(traversal_request);
                    }

                    for diff in webview
                        .session_history
                        .past
                        .drain(past_length - back..)
                        .rev()
                    {
                        match diff {
                            SessionHistoryDiff::BrowsingContext {
                                browsing_context_id,
                                ref old_reloader,
                                ..
                            } => {
                                browsing_context_changes
                                    .insert(browsing_context_id, old_reloader.clone());
                            },
                            SessionHistoryDiff::Pipeline {
                                ref pipeline_reloader,
                                ref old_state,
                                ref old_url,
                                ..
                            } => match *pipeline_reloader {
                                NeedsToReload::No(pipeline_id) => {
                                    pipeline_changes
                                        .insert(pipeline_id, (old_state.clone(), old_url.clone()));
                                },
                                NeedsToReload::Yes(pipeline_id, ..) => {
                                    entries_to_reload
                                        .insert(pipeline_id, (old_url.clone(), old_state.clone()));
                                },
                            },
                        }
                        webview.session_history.future.push(diff);
                    }
                },
            }
        }

        let pipelines_awaiting_activation: FxHashSet<_> = browsing_context_changes
            .drain()
            .filter_map(|(browsing_context_id, mut pipeline_reloader)| {
                if let NeedsToReload::Yes(pipeline_id, ref mut load_data, ref mut state) =
                    pipeline_reloader
                    && let Some((url, entry_state)) = entries_to_reload.remove(&pipeline_id)
                {
                    load_data.url = url;
                    *state = entry_state;
                }
                self.activate_history_entry_in_browsing_context(
                    browsing_context_id,
                    pipeline_reloader,
                )
            })
            .collect();

        for (pipeline_id, (history_state_id, url)) in pipeline_changes.drain() {
            self.update_pipeline_history_state(pipeline_id, history_state_id, url);
        }

        self.notify_history_changed(webview_id);
        self.trim_history(webview_id);
        self.set_frame_tree_for_webview(webview_id);

        // The traversal finishes immediately when we are traversing within the same document
        // or between already live pipelines. Note that the script event loop may still be
        // completing these navigations asynchronously.
        if pipelines_awaiting_activation.is_empty() {
            return Some(traversal_request);
        }

        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return Some(traversal_request);
        };
        webview.ongoing_history_traversal_request = Some(OngoingHistoryTraversalRequest {
            traversal_request,
            pipelines_awaiting_activation,
        });
        None
    }

    /// Finish any completed ongoing history traversal request from any active
    /// [`ConstellationWebView`] and trigger (and possibly finish) any other queued history
    /// traversals on that same `WebView` until there are no remaining completed ongoing history
    /// traversal requests.
    fn finish_completed_session_history_traversal_requests(&mut self) {
        while let Some(traversal_request) = self
            .webviews
            .values_mut()
            .find_map(|webview| webview.maybe_finish_ongoing_session_history_traversal_request())
        {
            let webview_id = traversal_request.webview_id;
            self.notify_embedder_of_completed_session_history_traversal_request(&traversal_request);

            // Apply any queued traversal first, so that a traversal started here is still
            // considered below.
            self.apply_queued_session_history_traversal_requests(webview_id);

            // 1. A traversal started above (implies a pipeline is created which has load)
            // 2. A document that is still loading
            // will clear the outstanding status itself.
            // Otherwise do it manually.
            if !self.webview_is_navigating(webview_id) {
                self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStop);
            }
        }
    }

    /// Whether this webview will report the end of a navigation itself.
    /// See [`ConstellationWebView::is_navigating`].
    fn webview_is_navigating(&self, webview_id: WebViewId) -> bool {
        let Some(webview) = self.webviews.get(&webview_id) else {
            return false;
        };
        let top_level_pipeline = self
            .browsing_contexts
            .get(&BrowsingContextId::from(webview_id))
            .and_then(|context| self.pipelines.get(&context.pipeline_id));
        webview.is_navigating(top_level_pipeline)
    }

    /// Notify the embedder that the given [`HistoryTraversalRequest`] is complete, if it was
    /// triggered by the embedder.
    fn notify_embedder_of_completed_session_history_traversal_request(
        &self,
        traversal_request: &SessionHistoryTraversalRequest,
    ) {
        if traversal_request.source == HistoryTraversalSource::Embedder {
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::HistoryTraversalComplete(
                    traversal_request.webview_id,
                    traversal_request.id.clone(),
                ),
            );
        }
    }

    /// If the [`ConstellationWebView`] with the given [`WebViewId`] does not have any
    /// ongoing traversal history request, apply the next queued request, if one exists.
    fn apply_next_queued_session_history_traversal_request(
        &mut self,
        webview_id: WebViewId,
    ) -> Option<SessionHistoryTraversalRequest> {
        let webview = self.webviews.get_mut(&webview_id)?;
        if webview.ongoing_history_traversal_request.is_some() {
            return None;
        }

        let traversal_request = webview
            .session_history_traversal_request_queue
            .pop_front()?;
        self.apply_session_history_traversal_request(traversal_request)
    }

    /// If the [`ConstellationWebView`] with the given [`WebViewId`] does not have any ongoing
    /// traversal history request, apply the next queued request and potentially finish it
    /// until there is either an ongoing history request or no more queued requests.
    fn apply_queued_session_history_traversal_requests(&mut self, webview_id: WebViewId) {
        let mut completed_any = false;
        while let Some(traversal_request) =
            self.apply_next_queued_session_history_traversal_request(webview_id)
        {
            completed_any = true;
            self.notify_embedder_of_completed_session_history_traversal_request(&traversal_request);
        }

        // Everything completed here finished without loading.
        // A traversal or document still in flight reports its own.
        if completed_any && !self.webview_is_navigating(webview_id) {
            self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStop);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#activate-history-entry>
    ///
    /// Activate the history entry indicated by the given [`NeedsToReload`]. Returns the
    /// [`PipelineId`] of the pipeline if the constellation is waiting for it to reload
    /// and `None` otherwise.
    #[servo_tracing::instrument(skip_all)]
    fn activate_history_entry_in_browsing_context(
        &mut self,
        browsing_context_id: BrowsingContextId,
        new_reloader: NeedsToReload,
    ) -> Option<PipelineId> {
        let new_pipeline_id = match new_reloader {
            NeedsToReload::No(pipeline_id) => pipeline_id,
            NeedsToReload::Yes(pipeline_id, mut load_data, last_state) => {
                debug!(
                    "{}: Reloading document {}",
                    browsing_context_id, pipeline_id,
                );

                // <https://html.spec.whatwg.org/multipage/#process-a-navigate-fetch>
                // Step 7. If entry's document state's reload pending is true, then set request's reload-navigation flag.
                // Step 8. Otherwise, if entry's document state's ever populated is true, then set request's history-navigation flag.
                load_data.history_navigation = true;
                load_data.reload_navigation = false;

                let (webview_id, old_pipeline_id, parent_pipeline_id, viewport_details, is_private) =
                    match self.browsing_contexts.get(&browsing_context_id) {
                        Some(ctx) => (
                            ctx.webview_id,
                            ctx.pipeline_id,
                            ctx.parent_pipeline_id,
                            ctx.viewport_details,
                            ctx.is_private,
                        ),
                        None => {
                            warn!("No browsing context to traverse!");
                            return None;
                        },
                    };
                let opener = match self.pipelines.get(&old_pipeline_id) {
                    Some(pipeline) => pipeline.opener,
                    None => None,
                };
                let new_pipeline_id = PipelineId::new();
                if parent_pipeline_id.is_none() {
                    // Report the navigation before creating the pipeline.
                    self.send_webdriver_load_status(
                        webview_id,
                        WebDriverLoadStatus::NavigationStart,
                    );
                }
                self.new_pipeline(
                    new_pipeline_id,
                    browsing_context_id,
                    webview_id,
                    parent_pipeline_id,
                    opener,
                    viewport_details,
                    load_data.clone(),
                    is_private,
                    // TODO(jdm): We need to store the original target snapshot params
                    // with the pipeline when it's created, so we can support reloading
                    // a discarded document properly.
                    TargetSnapshotParams::default(),
                    None,
                );

                if let Some(pending) = self.pending_http.get_mut(&new_pipeline_id) {
                    pending.history_state = last_state.clone();
                } else {
                    self.pipelines.get_mut(&new_pipeline_id)?.history_state = last_state.clone();
                }
                let webview = self
                    .webviews
                    .get_mut(&webview_id)
                    .expect("WebView for history traversal should always exist at this point");
                webview.add_pending_change(SessionHistoryChange {
                    webview_id,
                    browsing_context_id,
                    new_pipeline_id,
                    replace: Some(NeedsToReload::Yes(pipeline_id, load_data, last_state)),
                    // Browsing context must exist at this point.
                    new_browsing_context_info: None,
                    viewport_details,
                });
                return Some(new_pipeline_id);
            },
        };

        let (old_pipeline_id, parent_pipeline_id, webview_id) =
            match self.browsing_contexts.get_mut(&browsing_context_id) {
                Some(browsing_context) => {
                    let old_pipeline_id = browsing_context.pipeline_id;
                    if old_pipeline_id != new_pipeline_id
                        && let Some(view) = self.webviews.get_mut(&browsing_context.webview_id)
                    {
                        view.retire_file_access(old_pipeline_id);
                    }
                    if old_pipeline_id != new_pipeline_id
                        && let Some(view) = self.webviews.get_mut(&browsing_context.webview_id)
                    {
                        view.cancel_pending_document_permission();
                        if view.focused_browsing_context_id == browsing_context_id {
                            view.revoke_document_access();
                        }
                    }
                    browsing_context.update_current_entry(new_pipeline_id);
                    (
                        old_pipeline_id,
                        browsing_context.parent_pipeline_id,
                        browsing_context.webview_id,
                    )
                },
                None => {
                    warn!("{browsing_context_id}: Closed during traversal");
                    return None;
                },
            };

        self.unload_document(old_pipeline_id, new_pipeline_id);

        if let Some(new_pipeline) = self.pipelines.get_mut(&new_pipeline_id) {
            #[cfg(feature = "devtools")]
            if let Some(ref chan) = self.devtools_sender {
                let state = NavigationState::Start(new_pipeline.url.clone());
                let _ = chan.send(DevtoolsControlMsg::FromScript(
                    ScriptToDevtoolsControlMsg::Navigate(browsing_context_id, state),
                ));
                let page_info = DevtoolsPageInfo {
                    title: new_pipeline.title.clone().unwrap_or_default(),
                    url: new_pipeline.url.clone(),
                    is_top_level_global: webview_id == browsing_context_id,
                    is_service_worker: false,
                };
                let state = NavigationState::Stop(new_pipeline.id, page_info);
                let _ = chan.send(DevtoolsControlMsg::FromScript(
                    ScriptToDevtoolsControlMsg::Navigate(browsing_context_id, state),
                ));
            }

            new_pipeline.set_has_active_document(true);

            // When navigating away from a Pipeline it is throttled, so if the WebView
            // is not hidden we must now unthrottle it.
            let webview_hidden = self
                .webviews
                .get(&webview_id)
                .is_none_or(|webview| webview.hidden());
            new_pipeline.send_throttle_messages(webview_hidden);

            self.notify_focus_state(new_pipeline_id);
        }

        self.update_activity(old_pipeline_id);
        self.update_activity(new_pipeline_id);

        if let Some(parent_pipeline_id) = parent_pipeline_id {
            let msg = ScriptThreadMessage::UpdatePipelineId(
                parent_pipeline_id,
                browsing_context_id,
                webview_id,
                new_pipeline_id,
                UpdatePipelineIdReason::Traversal,
            );
            self.send_message_to_pipeline(parent_pipeline_id, msg, "Child traversed after closure");
        }

        None
    }

    #[servo_tracing::instrument(skip_all)]
    fn update_pipeline_history_state(
        &mut self,
        pipeline_id: PipelineId,
        state: Option<Rc<StoredHistoryState>>,
        url: ServoUrl,
    ) {
        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return;
        };
        if !pipeline.url.can_rewrite_for_history(&url) {
            return;
        }
        let restored = state.as_ref().and_then(|state| {
            state.restore_for(
                &pipeline.history_owner,
                pipeline.service_worker_document.partition.as_ref(),
            )
        });
        pipeline.history_state = restored.as_ref().and(state);
        pipeline.url = url.clone();
        let msg = ScriptThreadMessage::UpdateHistoryState(pipeline_id, restored, url);
        self.send_message_to_pipeline(pipeline_id, msg, "History state updated after closure");
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_joint_session_history_length(
        &self,
        webview_id: WebViewId,
        response_sender: GenericSender<u32>,
    ) {
        let length = self
            .webviews
            .get(&webview_id)
            .map(|webview| webview.session_history.history_length())
            .unwrap_or(1);
        let _ = response_sender.send(length as u32);
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_history_state_msg(
        &mut self,
        pipeline_id: PipelineId,
        value: Box<servo_constellation_traits::SerializedHistoryState>,
        url: ServoUrl,
        behavior: NavigationHistoryBehavior,
    ) {
        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return;
        };
        if pipeline.is_closing()
            || !pipeline.url.can_rewrite_for_history(&url)
            || value.data.contains_transferables()
        {
            return;
        }
        let webview_id = pipeline.webview_id;
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return;
        };
        let state = Rc::new(StoredHistoryState {
            owner: pipeline.history_owner.clone(),
            partition: pipeline.service_worker_document.partition.clone(),
            value,
        });
        let old_state = pipeline.history_state.replace(state.clone());
        let old_url = replace(&mut pipeline.url, url.clone());
        if behavior == NavigationHistoryBehavior::Replace {
            webview
                .session_history
                .replace_history_state(pipeline_id, Some(state), url);
        } else {
            let discarded = webview
                .session_history
                .push_diff(SessionHistoryDiff::Pipeline {
                    browsing_context_id: pipeline.browsing_context_id,
                    pipeline_reloader: NeedsToReload::No(pipeline_id),
                    old_url,
                    new_url: url,
                    old_state,
                    new_state: Some(state),
                });
            self.close_inactive_history_pipelines(webview_id, discarded);
        }
        self.notify_history_changed(webview_id);
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_reload_msg(&mut self, webview_id: WebViewId) {
        let browsing_context_id = BrowsingContextId::from(webview_id);
        let pipeline_id = match self.browsing_contexts.get(&browsing_context_id) {
            Some(browsing_context) => browsing_context.pipeline_id,
            None => {
                return warn!("{}: Got reload event after closure", browsing_context_id);
            },
        };

        self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStart);
        if !self.send_message_to_pipeline(
            pipeline_id,
            ScriptThreadMessage::Reload(pipeline_id),
            "Got reload event after closure",
        ) {
            self.send_webdriver_load_status(webview_id, WebDriverLoadStatus::NavigationStop);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#window-post-message-steps>
    #[servo_tracing::instrument(skip_all)]
    fn handle_post_message_msg(
        &mut self,
        browsing_context_id: BrowsingContextId,
        source_pipeline: PipelineId,
        origin: Option<ImmutableOrigin>,
        data: StructuredSerializedData,
    ) {
        let pipeline_id = match self.browsing_contexts.get(&browsing_context_id) {
            None => {
                return warn!(
                    "{}: PostMessage to closed browsing context",
                    browsing_context_id
                );
            },
            Some(browsing_context) => browsing_context.pipeline_id,
        };
        let Some(source) = self.pipelines.get(&source_pipeline) else {
            return;
        };
        if !self
            .pipelines
            .get(&pipeline_id)
            .is_some_and(|target| Rc::ptr_eq(&source.event_loop.group, &target.event_loop.group))
        {
            return;
        }
        let Some(source_origin) = source.service_worker_document.committed_origin.clone() else {
            return;
        };
        let source_webview = source.webview_id;

        let browsing_context_for_pipeline = |pipeline_id| {
            self.pipelines
                .get(&pipeline_id)
                .and_then(|pipeline| self.browsing_contexts.get(&pipeline.browsing_context_id))
        };
        let mut maybe_browsing_context = browsing_context_for_pipeline(source_pipeline);
        if maybe_browsing_context.is_none() {
            return warn!("{source_pipeline}: PostMessage from pipeline with closed parent");
        }

        // Step 8.3: Let source be the WindowProxy object corresponding to
        // incumbentSettings's global object (a Window object).
        // Note: done here to prevent a round-trip to the constellation later,
        // and to prevent panic as part of that round-trip
        // in the case that the source would already have been closed.
        let mut source_with_ancestry = vec![];
        while let Some(browsing_context) = maybe_browsing_context {
            source_with_ancestry.push(browsing_context.id);
            maybe_browsing_context = browsing_context
                .parent_pipeline_id
                .and_then(browsing_context_for_pipeline);
        }
        let msg = ScriptThreadMessage::PostMessage {
            target: pipeline_id,
            source_webview,
            source_with_ancestry,
            target_origin: origin,
            source_origin,
            data: Box::new(data),
        };
        self.send_message_to_pipeline(pipeline_id, msg, "PostMessage to closed pipeline");
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_focus_ancestor_browsing_contexts_for_focusing_steps(
        &mut self,
        pipeline_id: PipelineId,
        focused_child_browsing_context_id: Option<BrowsingContextId>,
        sequence: FocusSequenceNumber,
    ) {
        let browsing_context_id = match self.pipelines.get_mut(&pipeline_id) {
            Some(pipeline) => {
                pipeline.focus_sequence = sequence;
                pipeline.browsing_context_id
            },
            None => return warn!("{}: Focus parent after closure", pipeline_id),
        };

        // Ignore if the pipeline isn't fully active.
        if self.get_activity(pipeline_id) != DocumentActivity::FullyActive {
            debug!(
                "Ignoring the focus request because pipeline {} is not \
                fully active",
                pipeline_id
            );
            return;
        }

        // If a container with a non-null nested browsing context is focused,
        // the nested browsing context's active document becomes the focused
        // area of the top-level browsing context instead.
        let focused_browsing_context_id =
            focused_child_browsing_context_id.unwrap_or(browsing_context_id);

        // Send focus messages to the affected pipelines, except
        // `pipeline_id`, which has already its local focus state
        // updated.
        self.focus_browsing_context(Some(pipeline_id), focused_browsing_context_id);
    }

    fn related_browsing_context(
        &self,
        source: PipelineId,
        target: BrowsingContextId,
    ) -> Option<&BrowsingContext> {
        let context = self.browsing_contexts.get(&target)?;
        let group = &self.pipelines.get(&source)?.event_loop.group;
        let target_group = self.browsing_context_group_for_webview_id(&context.webview_id)?;
        Rc::ptr_eq(group, &target_group).then_some(context)
    }

    fn handle_focus_remote_browsing_context(
        &mut self,
        target: BrowsingContextId,
        operation: RemoteFocusOperation,
    ) {
        let Some(browsing_context) = self.browsing_contexts.get(&target) else {
            return warn!("{target:?} not found for focus message");
        };
        let pipeline_id = browsing_context.pipeline_id;
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            return warn!("{pipeline_id:?} not found for focus message");
        };
        if let Err(error) = pipeline
            .event_loop
            .send(ScriptThreadMessage::FocusDocument(pipeline_id, operation))
        {
            self.handle_send_error(pipeline_id, error);
        }
    }

    /// Perform [the focusing steps][1] for the active document of
    /// `focused_browsing_context_id`.
    ///
    /// If `initiator_pipeline_id` is specified, this method avoids sending
    /// a message to `initiator_pipeline_id`, assuming its local focus state has
    /// already been updated. This is necessary for performing the focusing
    /// steps for an object that is not the document itself but something that
    /// belongs to the document.
    ///
    /// [1]: https://html.spec.whatwg.org/multipage/#focusing-steps
    #[servo_tracing::instrument(skip_all)]
    fn focus_browsing_context(
        &mut self,
        initiator_pipeline_id: Option<PipelineId>,
        focused_browsing_context_id: BrowsingContextId,
    ) {
        let webview_id = match self.browsing_contexts.get(&focused_browsing_context_id) {
            Some(browsing_context) => browsing_context.webview_id,
            None => return warn!("Browsing context {} not found", focused_browsing_context_id),
        };

        // Update the webview’s focused browsing context.
        let old_focused_browsing_context_id = match self.webviews.get_mut(&webview_id) {
            Some(browser) => browser.set_focused_context(focused_browsing_context_id),
            None => {
                return warn!(
                    "{}: Browsing context for focus msg does not exist",
                    webview_id
                );
            },
        };

        // The following part is similar to [the focus update steps][1] except
        // that only `Document`s in the given focus chains are considered. It's
        // ultimately up to the script threads to fire focus events at the
        // affected objects.
        //
        // [1]: https://html.spec.whatwg.org/multipage/#focus-update-steps
        let mut old_focus_chain_pipelines: Vec<&Pipeline> = self
            .ancestor_or_self_pipelines_of_browsing_context_iter(old_focused_browsing_context_id)
            .collect();
        let mut new_focus_chain_pipelines: Vec<&Pipeline> = self
            .ancestor_or_self_pipelines_of_browsing_context_iter(focused_browsing_context_id)
            .collect();

        debug!(
            "old_focus_chain_pipelines = {:?}",
            old_focus_chain_pipelines
                .iter()
                .map(|p| p.id.to_string())
                .collect::<Vec<_>>()
        );
        debug!(
            "new_focus_chain_pipelines = {:?}",
            new_focus_chain_pipelines
                .iter()
                .map(|p| p.id.to_string())
                .collect::<Vec<_>>()
        );

        // At least the last entries should match. Otherwise something is wrong,
        // and we don't want to proceed and crash the top-level pipeline by
        // sending an impossible `Unfocus` message to it.
        match (
            &old_focus_chain_pipelines[..],
            &new_focus_chain_pipelines[..],
        ) {
            ([.., p1], [.., p2]) if p1.id == p2.id => {},
            _ => {
                warn!("Aborting the focus operation - focus chain sanity check failed");
                return;
            },
        }

        // > If the last entry in `old chain` and the last entry in `new chain`
        // > are the same, pop the last entry from `old chain` and the last
        // > entry from `new chain` and redo this step.
        let mut first_common_pipeline_in_chain = None;
        while let ([.., p1], [.., p2]) = (
            &old_focus_chain_pipelines[..],
            &new_focus_chain_pipelines[..],
        ) {
            if p1.id != p2.id {
                break;
            }
            old_focus_chain_pipelines.pop();
            first_common_pipeline_in_chain = new_focus_chain_pipelines.pop();
        }

        let mut send_errors = Vec::new();

        // > For each entry `entry` in `old chain`, in order, run these
        // > substeps: [...]
        for &pipeline in old_focus_chain_pipelines.iter() {
            if Some(pipeline.id) != initiator_pipeline_id {
                let msg = ScriptThreadMessage::UnfocusDocumentAsPartOfFocusingSteps(
                    pipeline.id,
                    pipeline.focus_sequence,
                );
                trace!("Sending {:?} to {}", msg, pipeline.id);
                if let Err(e) = pipeline.event_loop.send(msg) {
                    send_errors.push((pipeline.id, e));
                }
            } else {
                trace!(
                    "Not notifying {} - it's the initiator of this focus operation",
                    pipeline.id
                );
            }
        }

        // > For each entry entry in `new chain`, in reverse order, run these
        // > substeps: [...]
        let mut child_browsing_context_id = None;
        for &pipeline in new_focus_chain_pipelines.iter().rev() {
            // Don't send a message to the browsing context that initiated this
            // focus operation. It already knows that it has gotten focus.
            if Some(pipeline.id) != initiator_pipeline_id
                && let Err(error) = pipeline.event_loop.send(
                    ScriptThreadMessage::FocusDocumentAsPartOfFocusingSteps(
                        pipeline.id,
                        pipeline.focus_sequence,
                        child_browsing_context_id,
                    ),
                )
            {
                send_errors.push((pipeline.id, error));
            }
            child_browsing_context_id = Some(pipeline.browsing_context_id);
        }

        if let Some(pipeline) = first_common_pipeline_in_chain
            && Some(pipeline.id) != initiator_pipeline_id
            && let Err(error) =
                pipeline
                    .event_loop
                    .send(ScriptThreadMessage::FocusDocumentAsPartOfFocusingSteps(
                        pipeline.id,
                        pipeline.focus_sequence,
                        child_browsing_context_id,
                    ))
        {
            send_errors.push((pipeline.id, error));
        }

        for (pipeline_id, error) in send_errors {
            self.handle_send_error(pipeline_id, error);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_remove_iframe_msg(
        &mut self,
        webview_id: WebViewId,
        browsing_context_id: BrowsingContextId,
    ) -> Vec<PipelineId> {
        let result = self
            .all_descendant_browsing_contexts_iter(browsing_context_id)
            .flat_map(|browsing_context| browsing_context.pipelines.iter().cloned())
            .collect();
        self.close_browsing_context(webview_id, browsing_context_id);
        result
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_create_canvas_paint_thread_msg(
        &mut self,
        size: UntypedSize2D<u64>,
        response_sender: GenericSender<Option<(GenericSender<CanvasMsg>, CanvasId)>>,
    ) {
        let (canvas_data_sender, canvas_data_receiver) = unbounded();
        let (canvas_sender, canvas_ipc_sender) = self
            .canvas
            .get_or_init(|| self.create_canvas_paint_thread());

        let response = if let Err(e) = canvas_sender.send(ConstellationCanvasMsg::Create {
            sender: canvas_data_sender,
            size,
        }) {
            warn!("Create canvas paint thread failed ({})", e);
            None
        } else {
            match canvas_data_receiver.recv() {
                Ok(Some(canvas_id)) => Some((canvas_ipc_sender.clone(), canvas_id)),
                Ok(None) => None,
                Err(e) => {
                    warn!("Create canvas paint thread id response failed ({})", e);
                    None
                },
            }
        };
        if let Err(e) = response_sender.send(response) {
            warn!("Create canvas paint thread response failed ({})", e);
        }
    }

    /// Report a navigation status to the WebDriver server for `webview_id`, if registered.
    fn send_webdriver_load_status(&mut self, webview_id: WebViewId, status: WebDriverLoadStatus) {
        match status {
            WebDriverLoadStatus::NavigationStart => {
                self.webdriver_navigating_webviews.insert(webview_id);
            },
            _ => {
                self.webdriver_navigating_webviews.remove(&webview_id);
            },
        }

        let Some(sender) = self.webdriver_load_status_senders.get(&webview_id) else {
            return;
        };
        let _ = sender.send(WebDriverLoadStatusMessage { webview_id, status });
    }

    /// Dispatch a script command to the current pipeline of the browsing context.
    fn dispatch_webdriver_script_command(
        &mut self,
        browsing_context_id: BrowsingContextId,
        mut cmd: WebDriverScriptCommand,
    ) {
        let Some(browsing_context) = self.browsing_contexts.get(&browsing_context_id) else {
            return warn!("{}: Browsing context is not ready", browsing_context_id);
        };
        let pipeline_id = browsing_context.pipeline_id;
        if let WebDriverScriptCommand::WillSendKeys(_, text, _, token, _) = &mut cmd {
            *token = self
                .webviews
                .get_mut(&browsing_context.webview_id)
                .and_then(|view| view.prepare_webdriver_files(pipeline_id, text));
        }
        let control_msg = ScriptThreadMessage::WebDriverScriptCommand(pipeline_id, cmd);
        self.send_message_to_pipeline(pipeline_id, control_msg, "ScriptCommand after closure");
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_webdriver_msg(&mut self, msg: WebDriverCommandMsg) {
        // Find the script channel for the given parent pipeline,
        // and pass the event to that script thread.
        match msg {
            WebDriverCommandMsg::Cookies(context_id, command) => {
                let Some(pipeline) = self
                    .browsing_contexts
                    .get(&context_id)
                    .and_then(|context| self.pipelines.get(&context.pipeline_id))
                    .filter(|pipeline| {
                        !pipeline.is_closing()
                            && self.get_activity(pipeline.id) == DocumentActivity::FullyActive
                    })
                else {
                    command.no_such_window();
                    return;
                };
                let Some(url) = pipeline.cookie_url() else {
                    command.cookie_averse_document();
                    return;
                };
                let network = if pipeline.event_loop.is_private() {
                    &self.private_resource_threads.browser
                } else {
                    &self.public_resource_threads.browser
                };
                let _ = network
                    .core_thread
                    .send(net_traits::CoreResourceMsg::WebDriverCookies(
                        url.clone(),
                        pipeline
                            .service_worker_document
                            .partition
                            .as_ref()
                            .and_then(|key| {
                                net_traits::CookiePartitionKey::new(
                                    &key.top_level_site,
                                    key.cross_site,
                                )
                            }),
                        command,
                    ));
            },
            WebDriverCommandMsg::IsBrowsingContextOpen(browsing_context_id, response_sender) => {
                let is_open = self.browsing_contexts.contains_key(&browsing_context_id);
                let _ = response_sender.send(is_open);
            },
            WebDriverCommandMsg::FocusBrowsingContext(browsing_context_id) => {
                self.handle_focus_remote_browsing_context(
                    browsing_context_id,
                    RemoteFocusOperation::Viewport,
                );
            },
            WebDriverCommandMsg::AddLoadStatusSender(webview_id, sender) => {
                self.webdriver_load_status_senders
                    .insert(webview_id, sender);
            },
            WebDriverCommandMsg::RemoveLoadStatusSender(webview_id) => {
                self.webdriver_load_status_senders.remove(&webview_id);
            },
            WebDriverCommandMsg::IsNavigationInProgress(webview_id, response_sender) => {
                let in_progress = self.webdriver_navigating_webviews.contains(&webview_id);
                let _ = response_sender.send(in_progress);
            },
            // TODO: This should use the ScriptThreadMessage::EvaluateJavaScript command
            WebDriverCommandMsg::ScriptCommand(browsing_context_id, cmd) => {
                self.dispatch_webdriver_script_command(browsing_context_id, cmd);
            },
            WebDriverCommandMsg::CloseWebView(..)
            | WebDriverCommandMsg::NewWindow(..)
            | WebDriverCommandMsg::SelectWebViewForInteraction(..)
            | WebDriverCommandMsg::IsWebViewOpen(..)
            | WebDriverCommandMsg::GetWindowRect(..)
            | WebDriverCommandMsg::GetViewportSize(..)
            | WebDriverCommandMsg::SetWindowRect(..)
            | WebDriverCommandMsg::MaximizeWebView(..)
            | WebDriverCommandMsg::LoadUrl(..)
            | WebDriverCommandMsg::Refresh(..)
            | WebDriverCommandMsg::InputEvent(..)
            | WebDriverCommandMsg::TakeScreenshot(..) => {
                unreachable!("This command should be send directly to the embedder.");
            },
            _ => {
                warn!("Unhandled WebDriver command: {:?}", msg);
            },
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn set_webview_hidden(&mut self, webview_id: WebViewId, hidden: bool) {
        if self
            .webviews
            .get_mut(&webview_id)
            .is_none_or(|webview| !webview.set_hidden(hidden))
        {
            return;
        }

        for pipeline in self.pipelines.values() {
            if pipeline.webview_id == webview_id {
                pipeline.send_throttle_messages(hidden);
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn notify_history_changed(&self, webview_id: WebViewId) {
        // Send a flat projection of the history to embedder.
        // The final vector is a concatenation of the URLs of the past
        // entries, the current entry and the future entries.
        // URLs of inner frames are ignored and replaced with the URL
        // of the parent.

        let session_history = match self.webviews.get(&webview_id) {
            Some(webview) => &webview.session_history,
            None => {
                return warn!(
                    "{}: Session history does not exist for browsing context",
                    webview_id
                );
            },
        };

        let browsing_context_id = BrowsingContextId::from(webview_id);
        let Some(browsing_context) = self.browsing_contexts.get(&browsing_context_id) else {
            return warn!("notify_history_changed error after top-level browsing context closed.");
        };

        let current_url = match self.pipelines.get(&browsing_context.pipeline_id) {
            Some(pipeline) => pipeline.url.clone(),
            None => {
                return warn!("{}: Refresh after closure", browsing_context.pipeline_id);
            },
        };

        let (entries, current_index) =
            session_history.top_level_urls(webview_id, current_url, |entry| match entry {
                NeedsToReload::No(id) => {
                    self.pipelines.get(id).map(|pipeline| pipeline.url.clone())
                },
                NeedsToReload::Yes(_, load, _) => Some(load.url.clone()),
            });
        self.constellation_to_embedder_proxy
            .send(ConstellationToEmbedderMsg::HistoryChanged(
                webview_id,
                entries,
                current_index,
            ));
    }

    #[servo_tracing::instrument(skip_all)]
    fn change_session_history(&mut self, change: SessionHistoryChange) {
        debug!(
            "{}: Setting to {}",
            change.browsing_context_id, change.new_pipeline_id
        );

        if change.browsing_context_id == change.webview_id
            && let Some(pipeline) = self.pipelines.get(&change.new_pipeline_id)
            && let Some(view) = self.webviews.get_mut(&change.webview_id)
            && !Rc::ptr_eq(&view.browsing_context_group, &pipeline.event_loop.group)
        {
            let previous = std::mem::replace(
                &mut view.browsing_context_group,
                pipeline.event_loop.group.clone(),
            );
            for event_loop in self.event_loops() {
                if Rc::ptr_eq(&event_loop.group, &previous) {
                    let _ = event_loop
                        .send(ScriptThreadMessage::DiscardWindowProxies(change.webview_id));
                }
            }
        }

        // If the currently focused browsing context is a child of the browsing
        // context in which the page is being loaded, then update the focused
        // browsing context to be the one where the page is being loaded.
        if self.focused_browsing_context_is_descendant_of(&change)
            && let Some(webview) = self.webviews.get_mut(&change.webview_id)
        {
            webview.set_focused_context(change.browsing_context_id);
        }

        let (old_pipeline_id, webview_id) =
            match self.browsing_contexts.get_mut(&change.browsing_context_id) {
                Some(browsing_context) => {
                    debug!("Adding pipeline to existing browsing context.");
                    let old_pipeline_id = browsing_context.pipeline_id;
                    browsing_context.pipelines.insert(change.new_pipeline_id);
                    if old_pipeline_id != change.new_pipeline_id
                        && let Some(view) = self.webviews.get_mut(&browsing_context.webview_id)
                    {
                        view.cancel_pending_document_permission();
                        if view.focused_browsing_context_id == change.browsing_context_id {
                            view.revoke_document_access();
                        }
                    }
                    browsing_context.update_current_entry(change.new_pipeline_id);
                    (Some(old_pipeline_id), Some(browsing_context.webview_id))
                },
                None => {
                    debug!("Adding pipeline to new browsing context.");
                    (None, None)
                },
            };

        if let Some(old_pipeline_id) = old_pipeline_id {
            self.unload_document(old_pipeline_id, change.new_pipeline_id);
        }

        let Some(webview) = self.webviews.get_mut(&change.webview_id) else {
            return warn!("Ignoring history change in non-existent WebView ({webview_id:?}).");
        };

        match old_pipeline_id {
            None => {
                let Some(new_context_info) = change.new_browsing_context_info else {
                    return warn!(
                        "{}: No NewBrowsingContextInfo for browsing context",
                        change.browsing_context_id,
                    );
                };
                self.new_browsing_context(
                    change.browsing_context_id,
                    change.webview_id,
                    change.new_pipeline_id,
                    new_context_info.parent_pipeline_id,
                    change.viewport_details,
                    new_context_info.is_private,
                    new_context_info.inherited_secure_context,
                    new_context_info.upgrade_insecure_navigations_set,
                );
                self.update_activity(change.new_pipeline_id);
            },
            Some(old_pipeline_id) => {
                // Deactivate the old pipeline, and activate the new one.
                let pipelines_to_close = if let Some(replace_reloader) = change.replace {
                    webview.session_history.replace_reloader(
                        replace_reloader.clone(),
                        NeedsToReload::No(change.new_pipeline_id),
                    );

                    replace_reloader.alive_pipeline_id().into_iter().collect()
                } else {
                    webview
                        .session_history
                        .push_diff(SessionHistoryDiff::BrowsingContext {
                            browsing_context_id: change.browsing_context_id,
                            new_reloader: NeedsToReload::No(change.new_pipeline_id),
                            old_reloader: NeedsToReload::No(old_pipeline_id),
                        })
                };
                self.close_inactive_history_pipelines(change.webview_id, pipelines_to_close);
            },
        }

        if let Some(webview_id) = webview_id {
            self.trim_history(webview_id);
        }

        self.notify_focus_state(change.new_pipeline_id);

        self.notify_history_changed(change.webview_id);
        self.set_frame_tree_for_webview(change.webview_id);
    }

    /// Update the focus state of the specified pipeline that recently became
    /// active (thus doesn't have a focused container element) and may have
    /// out-dated information.
    fn notify_focus_state(&mut self, pipeline_id: PipelineId) {
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            return warn!("Pipeline {pipeline_id} is closed");
        };

        let is_focused = match self.webviews.get(&pipeline.webview_id) {
            Some(webview) => webview.focused_browsing_context_id == pipeline.browsing_context_id,
            None => {
                return warn!(
                    "Pipeline {pipeline_id}'s top-level browsing context {} is closed",
                    pipeline.webview_id
                );
            },
        };

        // If the browsing context is focused, focus the document
        let msg = if is_focused {
            ScriptThreadMessage::FocusDocumentAsPartOfFocusingSteps(
                pipeline_id,
                pipeline.focus_sequence,
                None,
            )
        } else {
            ScriptThreadMessage::UnfocusDocumentAsPartOfFocusingSteps(
                pipeline_id,
                pipeline.focus_sequence,
            )
        };
        if let Err(e) = pipeline.event_loop.send(msg) {
            self.handle_send_error(pipeline_id, e);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn focused_browsing_context_is_descendant_of(&self, change: &SessionHistoryChange) -> bool {
        let focused_browsing_context_id = self
            .webviews
            .get(&change.webview_id)
            .map(|webview| webview.focused_browsing_context_id);
        focused_browsing_context_id.is_some_and(|focused_browsing_context_id| {
            focused_browsing_context_id == change.browsing_context_id
                || self
                    .fully_active_descendant_browsing_contexts_iter(change.browsing_context_id)
                    .any(|nested_ctx| nested_ctx.id == focused_browsing_context_id)
        })
    }

    fn close_inactive_history_pipelines(
        &mut self,
        webview_id: WebViewId,
        discarded: FxHashSet<PipelineId>,
    ) {
        for id in discarded {
            let Some(pipeline) = self.pipelines.get(&id) else {
                continue;
            };
            if pipeline.webview_id != webview_id
                || pipeline.is_closing()
                || self
                    .browsing_contexts
                    .get(&pipeline.browsing_context_id)
                    .is_some_and(|context| context.pipeline_id == id)
                || self.webviews.get(&webview_id).is_some_and(|view| {
                    view.pending_changes.iter().any(|change| {
                        change.new_pipeline_id == id
                            || change
                                .replace
                                .as_ref()
                                .and_then(NeedsToReload::alive_pipeline_id)
                                == Some(id)
                    })
                })
            {
                continue;
            }
            self.close_pipeline(id, DiscardBrowsingContext::No);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn trim_history(&mut self, webview_id: WebViewId) {
        let pipelines_to_evict = {
            let Some(webview) = self.webviews.get_mut(&webview_id) else {
                return warn!("Not trimming history for non-existent WebView ({webview_id:}");
            };
            let history_length = pref!(session_history_max_length) as usize;

            // The past is stored with older entries at the front.
            // We reverse the iter so that newer entries are at the front and then
            // skip _n_ entries and evict the remaining entries.
            let past_trim = webview
                .session_history
                .past
                .iter()
                .rev()
                .map(|diff| diff.alive_old_pipeline())
                .skip(history_length)
                .flatten();

            // The future is stored with oldest entries front, so we must
            // reverse the iterator like we do for the `past`.
            let future_trim = webview
                .session_history
                .future
                .iter()
                .rev()
                .map(|diff| diff.alive_new_pipeline())
                .skip(history_length)
                .flatten();

            // Traversal across a COOP boundary must reload. A cached document would
            // otherwise reactivate its old group and its already severed WindowProxies.
            let previous_groups = webview
                .session_history
                .past
                .iter()
                .filter_map(|diff| diff.alive_old_pipeline())
                .chain(
                    webview
                        .session_history
                        .future
                        .iter()
                        .filter_map(|diff| diff.alive_new_pipeline()),
                )
                .filter(|id| {
                    self.pipelines.get(id).is_some_and(|pipeline| {
                        !Rc::ptr_eq(&pipeline.event_loop.group, &webview.browsing_context_group)
                    })
                });
            let mut seen = HashSet::new();
            past_trim
                .chain(future_trim)
                .chain(previous_groups)
                .filter(|id| seen.insert(*id))
                .collect::<Vec<_>>()
        };

        let mut dead_pipelines = vec![];
        for evicted_id in pipelines_to_evict {
            let Some(load_data) = self.refresh_load_data(evicted_id) else {
                continue;
            };

            dead_pipelines.push((
                evicted_id,
                NeedsToReload::Yes(
                    evicted_id,
                    load_data,
                    self.pipelines
                        .get(&evicted_id)
                        .and_then(|p| p.history_state.clone()),
                ),
            ));
            self.close_pipeline(evicted_id, DiscardBrowsingContext::No);
        }

        if let Some(webview) = self.webviews.get_mut(&webview_id) {
            for (alive_id, dead) in dead_pipelines {
                webview
                    .session_history
                    .replace_reloader(NeedsToReload::No(alive_id), dead);
            }
        };
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_activate_document_msg(&mut self, webview_id: WebViewId, pipeline_id: PipelineId) {
        debug!("{}: Document ready to activate", pipeline_id);

        if let Some(selected) = self
            .pipelines
            .get(&pipeline_id)
            .and_then(|p| p.selection_group.as_ref())
            && !selected
                .upgrade()
                .zip(self.browsing_context_group_for_webview_id(&webview_id))
                .is_some_and(|(previous, active)| Rc::ptr_eq(&previous, &active))
        {
            self.handle_abort_load_url_msg(webview_id, pipeline_id);
            return;
        }
        // Find the pending change whose new pipeline id is pipeline_id. If it is found, remove
        // it from the pending changes, and make it the active document of its frame.
        let Some(change) = self
            .webviews
            .get_mut(&webview_id)
            .and_then(|webview| webview.remove_pending_change_for_pipeline(pipeline_id))
        else {
            return;
        };

        // Notify the parent (if there is one).
        let parent_pipeline_id = match change.new_browsing_context_info {
            // This will be a new browsing context.
            Some(ref info) => info.parent_pipeline_id,
            // This is an existing browsing context.
            None => match self.browsing_contexts.get(&change.browsing_context_id) {
                Some(ctx) => ctx.parent_pipeline_id,
                None => {
                    return warn!(
                        "{}: Activated document after closure of {}",
                        change.new_pipeline_id, change.browsing_context_id,
                    );
                },
            },
        };
        if let Some(parent_pipeline_id) = parent_pipeline_id
            && let Some(parent_pipeline) = self.pipelines.get(&parent_pipeline_id)
        {
            let msg = ScriptThreadMessage::UpdatePipelineId(
                parent_pipeline_id,
                change.browsing_context_id,
                webview_id,
                pipeline_id,
                UpdatePipelineIdReason::Navigation,
            );
            let _ = parent_pipeline.event_loop.send(msg);
        }

        self.change_session_history(change);

        if let Some(webview) = self.webviews.get_mut(&webview_id) {
            webview.send_screenshot_readiness_requests_to_pipelines(
                &self.browsing_contexts,
                &self.pipelines,
            );
        }
    }

    /// Called when the window is resized.
    #[servo_tracing::instrument(skip_all)]
    fn handle_change_viewport_details_msg(
        &mut self,
        webview_id: WebViewId,
        new_viewport_details: ViewportDetails,
        size_type: WindowSizeType,
    ) {
        debug!(
            "handle_change_viewport_details_msg: {:?}",
            new_viewport_details
        );

        let browsing_context_id = BrowsingContextId::from(webview_id);
        self.resize_browsing_context(
            webview_id,
            new_viewport_details,
            size_type,
            browsing_context_id,
        );
    }

    /// Called when the window exits from fullscreen mode
    #[servo_tracing::instrument(skip_all)]
    fn handle_exit_fullscreen_msg(&mut self, webview_id: WebViewId) {
        let browsing_context_id = BrowsingContextId::from(webview_id);
        self.switch_fullscreen_mode(browsing_context_id);
    }

    /// Get the current activity of a pipeline.
    #[servo_tracing::instrument(skip_all)]
    fn get_activity(&self, pipeline_id: PipelineId) -> DocumentActivity {
        let mut ancestor_id = pipeline_id;
        loop {
            if let Some(ancestor) = self.pipelines.get(&ancestor_id)
                && let Some(browsing_context) =
                    self.browsing_contexts.get(&ancestor.browsing_context_id)
                && browsing_context.pipeline_id == ancestor_id
            {
                if let Some(parent_pipeline_id) = browsing_context.parent_pipeline_id {
                    ancestor_id = parent_pipeline_id;
                    continue;
                } else {
                    return DocumentActivity::FullyActive;
                }
            }
            if pipeline_id == ancestor_id {
                return DocumentActivity::Inactive;
            } else {
                return DocumentActivity::Active;
            }
        }
    }

    /// Set the current activity of a pipeline.
    #[servo_tracing::instrument(skip_all)]
    fn set_activity(&self, pipeline_id: PipelineId, activity: DocumentActivity) {
        debug!("{}: Setting activity to {:?}", pipeline_id, activity);
        if let Some(pipeline) = self.pipelines.get(&pipeline_id) {
            pipeline.set_activity(activity);
            let child_activity = if activity == DocumentActivity::Inactive {
                DocumentActivity::Active
            } else {
                activity
            };
            for child_id in &pipeline.children {
                if let Some(child) = self.browsing_contexts.get(child_id) {
                    self.set_activity(child.pipeline_id, child_activity);
                }
            }
        }
    }

    /// Update the current activity of a pipeline.
    #[servo_tracing::instrument(skip_all)]
    fn update_activity(&self, pipeline_id: PipelineId) {
        self.set_activity(pipeline_id, self.get_activity(pipeline_id));
    }

    /// Handle updating the size of a browsing context.
    /// This notifies every pipeline in the context of the new size.
    #[servo_tracing::instrument(skip_all)]
    fn resize_browsing_context(
        &mut self,
        webview_id: WebViewId,
        new_viewport_details: ViewportDetails,
        size_type: WindowSizeType,
        browsing_context_id: BrowsingContextId,
    ) {
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            warn!("Resizing browsing context for unkown WebView: {webview_id:?}");
            return;
        };

        if let Some(browsing_context) = self.browsing_contexts.get_mut(&browsing_context_id) {
            browsing_context.viewport_details = new_viewport_details;
            // Send Resize (or ResizeInactive) messages to each pipeline in the frame tree.
            let pipeline_id = browsing_context.pipeline_id;
            let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
                return warn!("{}: Resized after closing", pipeline_id);
            };
            let _ = pipeline.event_loop.send(ScriptThreadMessage::Resize(
                pipeline.id,
                new_viewport_details,
                size_type,
            ));
            let pipeline_ids = browsing_context
                .pipelines
                .iter()
                .filter(|pipeline_id| **pipeline_id != pipeline.id);
            for id in pipeline_ids {
                if let Some(pipeline) = self.pipelines.get(id) {
                    let _ = pipeline
                        .event_loop
                        .send(ScriptThreadMessage::ResizeInactive(
                            pipeline.id,
                            new_viewport_details,
                        ));
                }
            }
        } else {
            webview.add_viewport_details(browsing_context_id, new_viewport_details);
        }

        // Send resize message to any pending pipelines that aren't loaded yet.
        for change in &webview.pending_changes {
            let pipeline_id = change.new_pipeline_id;
            if let Some(pending) = self.pending_http.get_mut(&pipeline_id) {
                if pending.info.browsing_context_id == browsing_context_id {
                    pending.info.viewport_details = new_viewport_details;
                }
                continue;
            }
            let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
                warn!("Pending pipeline is closed: {pipeline_id}");
                continue;
            };
            if pipeline.browsing_context_id == browsing_context_id {
                let _ = pipeline.event_loop.send(ScriptThreadMessage::Resize(
                    pipeline.id,
                    new_viewport_details,
                    size_type,
                ));
            }
        }
    }

    /// Handle theme change events from the embedder and forward them to all appropriate `ScriptThread`s.
    #[servo_tracing::instrument(skip_all)]
    fn handle_theme_change(&mut self, webview_id: WebViewId, theme: Theme) {
        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            warn!("Received theme change request for unknown WebViewId: {webview_id:?}");
            return;
        };
        if !webview.set_theme(theme) {
            return;
        }
        let state = webview.state();
        for event_loop in self.event_loops() {
            if let Err(error) =
                event_loop.send(ScriptThreadMessage::UpdateWebViewState(state.clone()))
            {
                warn!(
                    "Sending to closed event loop ({:?}): {error}",
                    event_loop.id()
                );
            }
        }
    }

    // Handle switching from fullscreen mode
    #[servo_tracing::instrument(skip_all)]
    fn switch_fullscreen_mode(&mut self, browsing_context_id: BrowsingContextId) {
        if let Some(browsing_context) = self.browsing_contexts.get(&browsing_context_id) {
            let pipeline_id = browsing_context.pipeline_id;
            let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
                return warn!("{pipeline_id}: Switched from fullscreen mode after closing",);
            };
            let _ = pipeline
                .event_loop
                .send(ScriptThreadMessage::ExitFullScreen(pipeline.id));
        }
    }

    // Close and return the browsing context with the given id (and its children), if it exists.
    #[servo_tracing::instrument(skip_all)]
    fn close_browsing_context(
        &mut self,
        webview_id: WebViewId,
        browsing_context_id: BrowsingContextId,
    ) -> Option<BrowsingContext> {
        debug!("{}: Closing", browsing_context_id);

        self.close_browsing_context_children(
            webview_id,
            browsing_context_id,
            DiscardBrowsingContext::Yes,
        );

        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            warn!("Closing BrowsingContext in unknown WebView: {webview_id:?}");
            return self.browsing_contexts.remove(&browsing_context_id);
        };

        webview.close_browsing_context(browsing_context_id);

        let Some(browsing_context) = self.browsing_contexts.remove(&browsing_context_id) else {
            warn!("fn close_browsing_context: {browsing_context_id}: Closing twice");
            return None;
        };

        if let Some(parent_pipeline_id) = browsing_context.parent_pipeline_id {
            match self.pipelines.get_mut(&parent_pipeline_id) {
                None => {
                    warn!("{parent_pipeline_id}: Child closed after parent");
                },
                Some(parent_pipeline) => {
                    parent_pipeline.remove_child(browsing_context_id);

                    // If `browsing_context_id` has focus, focus the parent browsing context
                    if webview.focused_browsing_context_id == browsing_context_id {
                        trace!(
                            "About-to-be-closed browsing context {} is currently focused, so \
                                focusing its parent {}",
                            browsing_context_id, parent_pipeline.browsing_context_id
                        );
                        webview.set_focused_context(parent_pipeline.browsing_context_id);
                    }
                },
            };
        }

        debug!("{}: Closed", browsing_context_id);
        Some(browsing_context)
    }

    // Close the children of a browsing context
    #[servo_tracing::instrument(skip_all)]
    fn close_browsing_context_children(
        &mut self,
        webview_id: WebViewId,
        browsing_context_id: BrowsingContextId,
        dbc: DiscardBrowsingContext,
    ) {
        debug!("{}: Closing browsing context children", browsing_context_id);

        // Store information about the pipelines to be closed. Then close the
        // pipelines, before removing ourself from the browsing_contexts hash map. This
        // ordering is vital - so that if close_pipeline() ends up closing
        // any child browsing contexts, they can be removed from the parent browsing context correctly.
        let mut pipelines_to_close: Vec<_> = {
            let Some(webview) = self.webviews.get(&webview_id) else {
                return warn!(
                    "Couldnot find WebView for closing browsing context id: {webview_id:?}"
                );
            };
            webview
                .pending_changes
                .iter()
                .filter(|change| change.browsing_context_id == browsing_context_id)
                .map(|change| change.new_pipeline_id)
                .collect()
        };

        if let Some(browsing_context) = self.browsing_contexts.get(&browsing_context_id) {
            pipelines_to_close.extend(&browsing_context.pipelines)
        }

        for pipeline_id in pipelines_to_close {
            self.close_pipeline(pipeline_id, dbc);
        }

        debug!("{}: Closed browsing context children", browsing_context_id);
    }

    /// Returns the [LoadData] associated with the given pipeline if it exists,
    /// containing the most recent URL associated with the given pipeline.
    fn refresh_load_data(&self, pipeline_id: PipelineId) -> Option<LoadData> {
        self.pipelines.get(&pipeline_id).map(|pipeline| {
            let mut load_data = pipeline.load_data.clone();
            load_data.url = pipeline.url.clone();
            load_data
        })
    }

    // Discard the pipeline for a given document, udpdate the joint session history.
    #[servo_tracing::instrument(skip_all)]
    fn handle_discard_document(&mut self, webview_id: WebViewId, pipeline_id: PipelineId) {
        let Some(load_data) = self.refresh_load_data(pipeline_id) else {
            return warn!("{}: Discarding closed pipeline", pipeline_id);
        };
        match self.webviews.get_mut(&webview_id) {
            Some(webview) => {
                webview.session_history.replace_reloader(
                    NeedsToReload::No(pipeline_id),
                    NeedsToReload::Yes(
                        pipeline_id,
                        load_data,
                        self.pipelines
                            .get(&pipeline_id)
                            .and_then(|p| p.history_state.clone()),
                    ),
                );
            },
            None => {
                return warn!("{pipeline_id}: Discarding after closure of {webview_id}",);
            },
        };
        self.close_pipeline(pipeline_id, DiscardBrowsingContext::No);
    }

    /// Send a message to script requesting the document associated with this pipeline runs the 'unload' algorithm.
    #[servo_tracing::instrument(skip_all)]
    fn unload_document(&mut self, pipeline_id: PipelineId, replacement_pipeline_id: PipelineId) {
        let replacement_origin = self
            .pipelines
            .get(&replacement_pipeline_id)
            .and_then(|pipeline| pipeline.service_worker_document.committed_origin.clone());
        if let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) {
            pipeline.set_has_active_document(false);
            let _ = pipeline
                .event_loop
                .send(ScriptThreadMessage::UnloadDocument(
                    pipeline_id,
                    replacement_origin,
                ));
        }
    }

    // Close all pipelines at and beneath a given browsing context
    #[servo_tracing::instrument(skip_all)]
    fn close_pipeline(&mut self, pipeline_id: PipelineId, dbc: DiscardBrowsingContext) {
        if let Some(view) = self
            .pipelines
            .get(&pipeline_id)
            .and_then(|p| self.webviews.get_mut(&p.webview_id))
        {
            view.retire_file_access(pipeline_id);
        }
        if let Some(pipeline) = self.pipelines.get(&pipeline_id)
            && let Some(view) = self.webviews.get_mut(&pipeline.webview_id)
        {
            view.cancel_pending_document_permission();
            if view.focused_browsing_context_id == pipeline.browsing_context_id
                && self
                    .browsing_contexts
                    .get(&pipeline.browsing_context_id)
                    .is_some_and(|ctx| ctx.pipeline_id == pipeline_id)
            {
                view.revoke_document_access();
            }
        }
        debug!("{}: Closing", pipeline_id);

        if let Some(pending) = self.pending_http.remove(&pipeline_id) {
            if let Some(webview) = self.webviews.get_mut(&pending.info.webview_state.id) {
                webview.remove_pending_change_for_pipeline(pipeline_id);
            }
            return;
        }

        // Sever connection to browsing context
        let Some((webview_id, browsing_context_id)) = self
            .pipelines
            .get(&pipeline_id)
            .map(|pipeline| (pipeline.webview_id, pipeline.browsing_context_id))
        else {
            return warn!("Tried closing unknown pipeline: {pipeline_id:?}");
        };

        if let Some(browsing_context) = self.browsing_contexts.get_mut(&browsing_context_id) {
            browsing_context.pipelines.remove(&pipeline_id);
        }

        // Store information about the browsing contexts to be closed. Then close the
        // browsing contexts, before removing ourself from the pipelines hash map. This
        // ordering is vital - so that if close_browsing_context() ends up closing
        // any child pipelines, they can be removed from the parent pipeline correctly.
        let browsing_contexts_to_close = {
            let mut browsing_contexts_to_close = vec![];

            if let Some(pipeline) = self.pipelines.get(&pipeline_id) {
                browsing_contexts_to_close.extend_from_slice(&pipeline.children);
            }

            browsing_contexts_to_close
        };

        // Remove any child browsing contexts
        for child_browsing_context in &browsing_contexts_to_close {
            self.close_browsing_context(webview_id, *child_browsing_context);
        }

        // Note, we don't remove the pipeline now, we wait for the message to come back from
        // the pipeline.
        let Some(pipeline) = self.pipelines.get_mut(&pipeline_id) else {
            return warn!("fn close_pipeline: {pipeline_id}: Closing twice");
        };

        self.message_ports.close_document(pipeline_id);
        self.broadcast_channels.close_document(pipeline_id);
        if let Some(owner) = pipeline.page_metadata_token.take() {
            self.constellation_to_embedder_proxy
                .send(ConstellationToEmbedderMsg::UpdateCursor(
                    webview_id,
                    owner,
                    embedder_traits::CursorUpdate::Clear,
                ));
        }
        if let Some(token) = pipeline.network_document_token.take() {
            if let Some(manager) = pipeline.controller_manager.take() {
                let _ = manager.send(ServiceWorkerMsg::ReleaseClient(token));
            }
            let network = if pipeline.event_loop.is_private() {
                &self.private_resource_threads.browser
            } else {
                &self.public_resource_threads.browser
            };
            let _ = network
                .core_thread
                .send(net_traits::CoreResourceMsg::RevokeDocumentResources(token));
        }
        pipeline.close_navigation();
        // Inform script and paint that this pipeline has exited.
        if !pipeline.send_exit_message_to_script(dbc) {
            // The pipeline is now unreachable, so we should consider it gone. We should
            // not try to send any subsequent messages to this pipeline. all() here ensures
            // that `Paint` cleans up the pipeline display immediately without waiting for
            // confirmation from the event loop.
            self.handle_pipeline_exited(pipeline_id, PipelineExitSource::all());
        }

        // Remove this pipeline from pending changes if it hasn't loaded yet.
        if let Some(webview) = self.webviews.get_mut(&webview_id) {
            webview.remove_pending_change_for_pipeline(pipeline_id);
            webview.send_screenshot_readiness_requests_to_pipelines(
                &self.browsing_contexts,
                &self.pipelines,
            );
            webview.handle_screenshot_readiness_response(
                pipeline_id,
                ScreenshotReadinessResponse::NoLongerActive,
                &self.paint_proxy,
            );
        }

        debug!("{}: Closed", pipeline_id);
    }

    // Randomly close a pipeline -if --random-pipeline-closure-probability is set
    fn maybe_close_random_pipeline(&mut self) {
        match self.random_pipeline_closure {
            Some((ref mut rng, probability)) => {
                if probability <= rng.random::<f32>() {
                    return;
                }
            },
            _ => return,
        };
        // In order to get repeatability, we sort the pipeline ids.
        let mut pipeline_ids: Vec<&PipelineId> = self.pipelines.keys().collect();
        pipeline_ids.sort_unstable();
        if let Some((ref mut rng, probability)) = self.random_pipeline_closure
            && let Some(pipeline_id) = pipeline_ids.choose(rng)
            && let Some(pipeline) = self.pipelines.get(pipeline_id)
        {
            if self
                .webviews
                .values()
                .any(|webview| webview.pipeline_is_pending(pipeline.id))
                && probability <= rng.random::<f32>()
            {
                // We tend not to close pending pipelines, as that almost always
                // results in pipelines being closed early in their lifecycle,
                // and not stressing the constellation as much.
                // https://github.com/servo/servo/issues/18852
                info!("{}: Not closing pending pipeline", pipeline_id);
            } else {
                // Note that we deliberately do not do any of the tidying up
                // associated with closing a pipeline. The constellation should cope!
                warn!("{}: Randomly closing pipeline", pipeline_id);
                pipeline.send_exit_message_to_script(DiscardBrowsingContext::No);
            }
        }
    }

    /// Convert a browsing context to a tree of active pipeline ids, for sending to `Paint`.
    #[servo_tracing::instrument(skip_all)]
    fn browsing_context_to_sendable(
        &self,
        browsing_context_id: BrowsingContextId,
    ) -> Option<SendableFrameTree> {
        self.browsing_contexts
            .get(&browsing_context_id)
            .and_then(|browsing_context| {
                self.pipelines
                    .get(&browsing_context.pipeline_id)
                    .map(|pipeline| {
                        let mut frame_tree = SendableFrameTree {
                            pipeline: pipeline.to_sendable(),
                            children: vec![],
                        };

                        for child_browsing_context_id in &pipeline.children {
                            if let Some(child) =
                                self.browsing_context_to_sendable(*child_browsing_context_id)
                            {
                                frame_tree.children.push(child);
                            }
                        }

                        frame_tree
                    })
            })
    }

    /// Send the frame tree for the given webview to `Paint`.
    #[servo_tracing::instrument(skip_all)]
    fn set_frame_tree_for_webview(&mut self, webview_id: WebViewId) {
        // Note that this function can panic, due to ipc-channel creation failure.
        // avoiding this panic would require a mechanism for dealing
        // with low-resource scenarios.
        let browsing_context_id = BrowsingContextId::from(webview_id);
        let Some(frame_tree) = self.browsing_context_to_sendable(browsing_context_id) else {
            return;
        };

        let new_pipeline_id = frame_tree.pipeline.id;

        debug!("{}: Sending frame tree", browsing_context_id);
        self.paint_proxy
            .send(PaintMessage::SetFrameTreeForWebView(webview_id, frame_tree));

        let Some(webview) = self.webviews.get_mut(&webview_id) else {
            return;
        };
        if webview.active_top_level_pipeline_id == Some(new_pipeline_id) {
            return;
        }

        let old_pipeline_id = webview.active_top_level_pipeline_id;
        let old_epoch = webview.active_top_level_pipeline_epoch;
        let new_epoch = old_epoch.next();

        let accessibility_active = webview.accessibility_active;

        webview.revoke_document_access();
        webview.active_top_level_pipeline_id = Some(new_pipeline_id);
        webview.active_top_level_pipeline_epoch = new_epoch;
        if let Some(pipeline) = self.pipelines.get(&new_pipeline_id) {
            self.constellation_to_embedder_proxy.send(
                ConstellationToEmbedderMsg::PageTitleChanged(webview_id, pipeline.title.clone()),
            );
            self.constellation_to_embedder_proxy
                .send(ConstellationToEmbedderMsg::FaviconChanged(
                    webview_id,
                    pipeline.favicon.clone(),
                ));
        }

        // Deactivate accessibility in the now-inactive top-level document in the WebView.
        // This ensures that the document stops sending tree updates, since they will be
        // discarded in libservo anyway, and also ensures that when accessibility is
        // reactivated, the document sends the whole accessibility tree from scratch.
        if let Some(old_pipeline_id) = old_pipeline_id {
            self.send_message_to_pipeline(
                old_pipeline_id,
                ScriptThreadMessage::SetAccessibilityActive(old_pipeline_id, false, old_epoch),
                "Set accessibility active after closure",
            );
        }

        // Forward activation to layout for the active top-level document in the WebView.
        // There are two sites like this; this is the navigation (or bfcache traversal) site.
        self.send_message_to_pipeline(
            new_pipeline_id,
            ScriptThreadMessage::SetAccessibilityActive(
                new_pipeline_id,
                accessibility_active,
                new_epoch,
            ),
            "Set accessibility active after closure",
        );
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_media_session_action_msg(&mut self, action: MediaSessionActionType) {
        if let Some(media_session_pipeline_id) = self.active_media_session {
            self.send_message_to_pipeline(
                media_session_pipeline_id,
                ScriptThreadMessage::MediaSessionAction(media_session_pipeline_id, action),
                "Got media session action request after closure",
            );
        } else {
            error!("Got a media session action but no active media session is registered");
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_set_scroll_states(&self, pipeline_id: PipelineId, scroll_states: ScrollStateUpdate) {
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            warn!("Discarding scroll offset update for unknown pipeline");
            return;
        };
        if let Err(error) = pipeline
            .event_loop
            .send(ScriptThreadMessage::SetScrollStates(
                pipeline_id,
                scroll_states,
            ))
        {
            warn!("Could not send scroll offsets to pipeline: {pipeline_id:?}: {error:?}");
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn handle_paint_metric(&mut self, pipeline_id: PipelineId, event: PaintMetricEvent) {
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            warn!("Discarding paint metric event for unknown pipeline");
            return;
        };
        if let Err(error) = pipeline
            .event_loop
            .send(ScriptThreadMessage::PaintMetric(pipeline_id, event))
        {
            warn!("Could not send paint metric event to pipeline: {pipeline_id:?}: {error:?}");
        }
    }

    fn create_canvas_paint_thread(
        &self,
    ) -> (Sender<ConstellationCanvasMsg>, GenericSender<CanvasMsg>) {
        CanvasPaintThread::start(
            self.paint_proxy.cross_process_paint_api.clone(),
            self.mem_profiler_chan.clone(),
        )
    }

    fn handle_embedder_control_response(
        &mut self,
        id: EmbedderControlId,
        response: EmbedderControlResponse,
    ) {
        let pipeline_id = id.pipeline_id;
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            warn!("Not sending embedder control response for unknown pipeline {pipeline_id:?}");
            return;
        };

        if let EmbedderControlResponse::ContextMenu(Some(action)) = &response {
            use embedder_traits::{ClipboardAction, ContextMenuAction};
            let gesture = match action {
                ContextMenuAction::Copy
                | ContextMenuAction::CopyLink
                | ContextMenuAction::CopyImageLink => Some(ClipboardAction::Copy),
                ContextMenuAction::Cut => Some(ClipboardAction::Cut),
                ContextMenuAction::Paste => Some(ClipboardAction::Paste),
                _ => None,
            };
            if let Some(gesture) = gesture
                && id.webview_id == pipeline.webview_id
                && let Some(view) = self.webviews.get_mut(&pipeline.webview_id)
                && view.focused_browsing_context_id == pipeline.browsing_context_id
                && self
                    .browsing_contexts
                    .get(&pipeline.browsing_context_id)
                    .is_some_and(|ctx| ctx.pipeline_id == pipeline_id)
            {
                view.authorize_clipboard_gesture(pipeline_id, gesture);
            }
        }
        if let Err(error) = pipeline
            .event_loop
            .send(ScriptThreadMessage::EmbedderControlResponse(id, response))
        {
            warn!(
                "Could not send embedder control response to pipeline {pipeline_id:?}: {error:?}"
            );
        }
    }

    fn handle_update_pinch_zoom_infos(
        &self,
        pipeline_id: PipelineId,
        pinch_zoom_infos: PinchZoomInfos,
    ) {
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            warn!("Discarding pinch zoom update for unknown pipeline");
            return;
        };
        if let Err(error) = pipeline
            .event_loop
            .send(ScriptThreadMessage::UpdatePinchZoomInfos(
                pipeline_id,
                pinch_zoom_infos,
            ))
        {
            warn!("Could not send pinch zoom update to pipeline: {pipeline_id:?}: {error:?}");
        }
    }

    #[cfg(feature = "devtools")]
    pub(crate) fn script_to_devtools_callback(
        &self,
    ) -> Option<GenericCallback<ScriptToDevtoolsControlMsg>> {
        self.script_to_devtools_callback
            .get_or_init(|| {
                self.devtools_sender.as_ref().and_then(|devtools_sender| {
                    let devtools_sender = devtools_sender.clone();
                    let callback = GenericCallback::new(move |message| match message {
                        Err(error) => {
                            error!("Cast to ScriptToDevtoolsControlMsg failed ({error}).")
                        },
                        Ok(message) => {
                            if let Err(error) =
                                devtools_sender.send(DevtoolsControlMsg::FromScript(message))
                            {
                                warn!("Sending to devtools failed ({error:?})")
                            }
                        },
                    });
                    match callback {
                        Ok(callback) => Some(callback),
                        Err(error) => {
                            error!("Could not create Devtools communication channel: {error}");
                            None
                        },
                    }
                })
            })
            .clone()
    }

    fn handle_set_network_online_state(&mut self, online: bool) {
        let previously_online = std::mem::replace(&mut self.online, online);
        if previously_online == online {
            return;
        }

        for (_, manager) in self.shared_worker_managers.values() {
            if let Err(error) = manager
                .sender
                .send(SharedWorkerManagerMessage::SetNetworkOnlineState(online))
            {
                warn!("Failed to update SharedWorker network state: {error}");
            }
        }

        for event_loop in self.event_loops() {
            if let Err(error) = event_loop.send(ScriptThreadMessage::SetNetworkOnlineState(online))
            {
                error!("Could not send network online state to event loop: {error}");
            }
        }

        for service_worker_manager in self.sw_managers.values() {
            if let Err(error) = service_worker_manager
                .sender
                .send(ServiceWorkerMsg::SetNetworkOnlineState(online))
            {
                error!("Could not send network online state to service worker: {error}");
            }
        }
    }
}
