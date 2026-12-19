/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::cmp::max;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use accesskit::ActionRequest;
use crossbeam_channel::{Receiver, Sender, unbounded};
pub use embedder_traits::*;
use env_logger::Builder as EnvLoggerBuilder;
use fonts::{SystemFontService, SystemFontServiceProxy};
#[cfg(feature = "multiprocess")]
use ipc_channel::ipc::{self, IpcSender};
use layout::LayoutFactoryImpl;
#[cfg(feature = "multiprocess")]
use layout_api::ScriptThreadFactory;
use log::{Log, Metadata, Record, debug, warn};
use media::{GlApi, NativeDisplay, WindowGLContext};
use net::embedder::NetToEmbedderMsg;
#[cfg(feature = "multiprocess")]
use net::image_cache::ImageCacheFactoryImpl;
use net::protocols::ProtocolRegistry;
use net::resource_thread::new_browser_resource_threads;
use net_traits::BrowserResourceThreads;
#[cfg(feature = "multiprocess")]
use net_traits::FetchThread;
use paint::{InitialPaintState, Paint};
pub use paint_api::rendering_context::RenderingContext;
use paint_api::{CrossProcessPaintApi, PaintMessage, PaintProxy};
use profile::{mem as profile_mem, time as profile_time};
use profile_traits::mem::MemoryReportResult;
#[cfg(feature = "multiprocess")]
use profile_traits::mem::{ProfilerMsg, Reporter};
use profile_traits::{mem, time};
use rustc_hash::FxHashMap;
use script::JSEngineSetup;
#[cfg(feature = "multiprocess")]
use script::ServiceWorkerManager;
#[cfg(feature = "multiprocess")]
use servo_background_hang_monitor::HangMonitorRegister;
#[cfg(feature = "bluetooth")]
use servo_base::generic_channel::GenericSender;
use servo_base::generic_channel::{GenericCallback, RoutedReceiver, SendError};
pub use servo_base::id::WebViewId;
use servo_base::id::{EMBEDDER_PIPELINE_NAMESPACE_ID, PipelineId, PipelineNamespace};
#[cfg(feature = "bluetooth")]
use servo_bluetooth::BluetoothThreadFactory;
#[cfg(feature = "bluetooth")]
use servo_bluetooth_traits::BluetoothRequest;
use servo_config::opts::{DiagnosticsLoggingOption, Opts};
use servo_config::prefs::{PrefValue, Preferences};
use servo_config::{opts, pref, prefs};
#[cfg(feature = "multiprocess")]
use servo_constellation::UnprivilegedContent;
use servo_constellation::{
    Constellation, ConstellationToEmbedderMsg, FromEmbedderLogger, InitialConstellationState,
};
#[cfg(feature = "multiprocess")]
use servo_constellation::{FromScriptLogger, NewScriptEventLoopProcessInfo};
use servo_constellation_traits::EmbedderToConstellationMessage;
#[cfg(feature = "multiprocess")]
use servo_constellation_traits::ScriptToConstellationSender;
use servo_geometry::{
    DeviceIndependentIntRect, convert_rect_to_css_pixel, convert_size_to_css_pixel,
};
use servo_media::ServoMedia;
use servo_media::player::context::GlContext;
use servo_wakelock::DefaultWakeLockDelegate;
use storage::{DataDirectory, new_storage_threads};
use storage_traits::StorageThreads;
#[cfg(feature = "multiprocess")]
use style::global_style_data::StyleThreadPool;
#[cfg(feature = "webxr")]
use webxr::WebXrRegistry;

#[cfg(feature = "gamepad")]
use crate::gamepad_delegate::{GamepadHapticEffectRequest, GamepadHapticEffectRequestType};
use crate::geolocation_delegate::{PositionRequest, PositionWatch};
use crate::javascript_evaluator::JavaScriptEvaluator;
use crate::network_manager::NetworkManager;
use crate::proxies::ConstellationProxy;
use crate::responders::ServoErrorChannel;
use crate::servo_delegate::{DefaultServoDelegate, ServoDelegate, ServoError};
use crate::site_data_manager::{CookieOperationResponse, SiteDataManager};
use crate::webview::{MINIMUM_WEBVIEW_SIZE, WebView, WebViewInner};
use crate::webview_delegate::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, EmbedderControl,
    FilePicker, NavigationRequest, PermissionRequest, ProtocolHandlerRegistration, WebResourceLoad,
};

#[cfg(all(
    feature = "media-gstreamer",
    not(any(target_os = "android", target_env = "ohos"))
))]
mod media_platform {
    use servo_media_gstreamer::GStreamerBackend;

    use super::ServoMedia;

    #[cfg(any(windows, target_os = "macos"))]
    pub fn init() {
        ServoMedia::init_with_backend(|| {
            use servo_media::BackendInit;

            let mut plugin_dir = std::env::current_exe().unwrap();
            plugin_dir.pop();

            if cfg!(target_os = "macos") {
                plugin_dir.push("lib");
            }

            let plugin_list = crate::gstreamer_plugins::gstreamer_plugins();
            match GStreamerBackend::init_with_plugins(plugin_dir, &plugin_list) {
                Ok(backend) => return backend,
                Err(error) => {
                    log::warn!(
                        "Error initializing GStreamer: {error:?}. \
                        Trying fallback initialization."
                    );
                },
            }

            GStreamerBackend::init()
        });
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn init() {
        ServoMedia::init::<GStreamerBackend>();
    }
}

#[cfg(not(all(
    feature = "media-gstreamer",
    not(any(target_os = "android", target_env = "ohos"))
)))]
mod media_platform {
    use super::ServoMedia;
    pub fn init() {
        ServoMedia::init::<servo_media_dummy::DummyBackend>();
    }
}

#[allow(clippy::enum_variant_names)]
enum Message {
    FromNet(NetToEmbedderMsg),
    FromConstellation(ConstellationToEmbedderMsg),
    FromUnknown(EmbedderMsg),
}

/// Holds a prebuilt `crossbeam_channel::Select` over the crossbeam
/// receivers so our [`spin_event_loop`] loop doesn't rebuild it on every
/// iteration.
///
/// [`spin_event_loop`]: ServoInner::spin_event_loop
struct EmbedderMessageSelector<'a> {
    select: crossbeam_channel::Select<'a>,
    receivers: (
        &'a Receiver<EmbedderMsg>,
        &'a Receiver<NetToEmbedderMsg>,
        &'a Receiver<ConstellationToEmbedderMsg>,
    ),
}

impl<'a> EmbedderMessageSelector<'a> {
    fn new(
        embedder_receiver: &'a Receiver<EmbedderMsg>,
        net_embedder_receiver: &'a Receiver<NetToEmbedderMsg>,
        constellation_embedder_receiver: &'a Receiver<ConstellationToEmbedderMsg>,
    ) -> Self {
        let mut select = crossbeam_channel::Select::new();
        // The order of `.recv()` calls **must** match the order of fields in `receivers`.
        // In `try_recv()` we assume the `select` index matches the order of receivers in the tuple.
        let embedder_index = select.recv(embedder_receiver);
        debug_assert_eq!(embedder_index, 0);
        let net_embedder_index = select.recv(net_embedder_receiver);
        debug_assert_eq!(net_embedder_index, 1);
        let constellation_embedder_index = select.recv(constellation_embedder_receiver);
        debug_assert_eq!(constellation_embedder_index, 2);
        Self {
            select,
            receivers: (
                embedder_receiver,
                net_embedder_receiver,
                constellation_embedder_receiver,
            ),
        }
    }

    #[servo_tracing::instrument(
        level = "debug",
        name = "EmbedderMessageSelector::try_recv_one_message",
        skip_all
    )]
    fn try_recv_one_message(&mut self) -> Option<Message> {
        let operation = self.select.try_select().ok()?;
        let index = operation.index();
        if index == 0 {
            let message = operation.recv(self.receivers.0).ok()?;
            Some(Message::FromUnknown(message))
        } else if index == 1 {
            let message = operation.recv(self.receivers.1).ok()?;
            Some(Message::FromNet(message))
        } else if index == 2 {
            let message = operation.recv(self.receivers.2).ok()?;
            Some(Message::FromConstellation(message))
        } else {
            log::error!("No select operation registered for {index:?}");
            None
        }
    }
}

pub struct PendingHandledInputEvent {
    pub event_id: InputEventId,
    pub webview_id: WebViewId,
}

struct ServoInner {
    delegate: RefCell<Rc<dyn ServoDelegate>>,
    paint: Rc<RefCell<Paint>>,
    constellation_proxy: ConstellationProxy,
    embedder_receiver: Receiver<EmbedderMsg>,
    net_embedder_receiver: Receiver<NetToEmbedderMsg>,
    constellation_embedder_receiver: Receiver<ConstellationToEmbedderMsg>,
    network_manager: Rc<RefCell<NetworkManager>>,
    site_data_manager: SiteDataManager,
    /// The [`DataDirectory`] that tracks the target of persistent storage. This serves to keep
    /// temporary directories alive in the case that storage is not meant to persist.
    _storage_directory: DataDirectory,
    /// The [`DataDirectory`] that tracks the target caches. This serves to keep temporary
    /// directories alive in the case that caches are not meant to persist.
    _cache_directory: DataDirectory,
    /// The [`DataDirectory`] that refers to a temporary directory to use for private data, when
    /// it is *impossible* to avoid writing that data to disk.
    _private_storage_directory: DataDirectory,
    /// A struct that tracks ongoing JavaScript evaluations and is responsible for
    /// calling the callback when the evaluation is complete.
    javascript_evaluator: Rc<RefCell<JavaScriptEvaluator>>,
    /// Tracks whether we are in the process of shutting down, or have shut down.
    /// This is shared with `WebView`s and the `ServoRenderer`.
    shutdown_state: Rc<Cell<ShutdownState>>,
    /// Number of webviews whose accessibility viewport geometry changed since the
    /// last root-node re-send. Used to skip the per-spin scan when nothing changed.
    accessibility_viewport_changes_pending: Rc<Cell<usize>>,
    /// A map  [`WebView`]s that are managed by this [`Servo`] instance. These are stored
    /// as `Weak` references so that the embedding application can control their lifetime.
    /// When accessed, `Servo` will be reponsible for cleaning up the invalid `Weak`
    /// references.
    webviews: RefCell<FxHashMap<WebViewId, Weak<RefCell<WebViewInner>>>>,
    servo_errors: ServoErrorChannel,
    /// For single-process Servo instances, this field controls the initialization
    /// and deinitialization of the JS Engine. Multiprocess Servo instances have their
    /// own instance that exists in the content process instead.
    _js_engine_setup: Option<JSEngineSetup>,
    /// [`InputEventId`]s that have been handled, but for which the embedder has
    /// not been notified yet.
    pending_handled_input_events: RefCell<Vec<PendingHandledInputEvent>>,
    /// Scratch buffer reused across event-loop spins for paint messages.
    paint_messages: RefCell<Vec<PaintMessage>>,
    /// An [`EventLoopWaker`] used to wake up the main embedder event loop.
    event_loop_waker: Box<dyn EventLoopWaker>,
    /// Geolocation watches that have been handed to a GeolocationDelegate grouped by the pipeline
    /// that asked for them.
    geolocation_watches: RefCell<FxHashMap<PipelineId, Vec<GeolocationWatchId>>>,
}

enum EmbedderMessageTarget {
    WebView(WebView),
    ClosedWebView,
    Engine,
}

impl ServoInner {
    fn get_webview_handle(&self, id: WebViewId) -> Option<WebView> {
        self.webviews
            .borrow()
            .get(&id)
            .and_then(WebView::from_weak_handle)
    }

    fn message_target(&self, id: Option<WebViewId>) -> EmbedderMessageTarget {
        match id {
            None => EmbedderMessageTarget::Engine,
            Some(id) => match self.get_webview_handle(id) {
                Some(view) => EmbedderMessageTarget::WebView(view),
                None => EmbedderMessageTarget::ClosedWebView,
            },
        }
    }

    /// Forget a geolocation watch, returning whether we were still tracking it.
    fn untrack_geolocation_watch(&self, watch_id: &GeolocationWatchId) -> bool {
        let mut watches = self.geolocation_watches.borrow_mut();
        let Some(pipeline_watches) = watches.get_mut(&watch_id.pipeline_id) else {
            return false;
        };
        let Some(index) = pipeline_watches.iter().position(|id| id == watch_id) else {
            return false;
        };
        pipeline_watches.swap_remove(index);
        if pipeline_watches.is_empty() {
            watches.remove(&watch_id.pipeline_id);
        }
        true
    }

    /// Tell the GeolocationDelegate to stop a watch, if we still believe it to be running.
    fn stop_geolocation_watch(&self, watch_id: &GeolocationWatchId) {
        if !self.untrack_geolocation_watch(watch_id) {
            return;
        }
        if let Some(webview) = self.get_webview_handle(watch_id.webview_id) {
            webview
                .geolocation_delegate()
                .stop_watch(webview.clone(), watch_id);
        }
    }

    #[servo_tracing::instrument(level = "debug", skip_all)]
    fn spin_event_loop(&self) -> bool {
        if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
            return false;
        }
        if self.shutdown_state.get() == ShutdownState::ShuttingDown {
            return self.spin_shutdown();
        }

        {
            let paint = self.paint.borrow();
            // Take the scratch buffer out of the RefCell so that re-entrant spins
            // from delegate callbacks cannot hit an active borrow.
            let mut messages = self.paint_messages.take();
            messages.clear();
            while let Ok(message) = paint.receiver().try_recv() {
                match message {
                    Ok(message) => messages.push(message),
                    Err(error) => {
                        warn!("Router deserialization error: {error}. Ignoring this PaintMessage.")
                    },
                }
            }
            paint.handle_messages_drain(&mut messages);
            *self.paint_messages.borrow_mut() = messages;
        }

        let mut selector = EmbedderMessageSelector::new(
            &self.embedder_receiver,
            &self.net_embedder_receiver,
            &self.constellation_embedder_receiver,
        );
        // Only handle incoming embedder messages if `Paint` hasn't already started shutting down.
        while let Some(message) = selector.try_recv_one_message() {
            match message {
                Message::FromUnknown(message) => self.handle_embedder_message(message),
                Message::FromNet(message) => self.handle_net_embedder_message(message),
                Message::FromConstellation(message) => {
                    self.handle_constellation_embedder_message(message)
                },
            }
            if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
                break;
            }
        }
        let pending_handled_input_events =
            std::mem::take(&mut *self.pending_handled_input_events.borrow_mut());
        for PendingHandledInputEvent {
            event_id,
            webview_id,
        } in pending_handled_input_events
        {
            self.paint.borrow_mut().notify_input_event_handled(
                webview_id,
                event_id,
                InputEventResult::DispatchFailed,
            );
            if let Some(webview) = self.get_webview_handle(webview_id) {
                webview.delegate().notify_input_event_handled(
                    webview,
                    event_id,
                    InputEventResult::DispatchFailed,
                );
            }
        }

        if self.constellation_proxy.disconnected() {
            self.delegate
                .borrow()
                .notify_error(ServoError::LostConnectionWithBackend);
        }

        self.paint.borrow_mut().perform_updates();
        self.flush_completed_screenshot_callbacks();
        self.resend_accessibility_root_nodes_for_viewport_changes();
        self.send_new_frame_ready_messages();
        self.handle_delegate_errors();
        self.clean_up_destroyed_webview_handles();

        if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
            return false;
        }

        true
    }

    /// Record that a webview's accessibility viewport geometry changed so the next
    /// spin re-sends its root accessibility node.
    pub(crate) fn note_accessibility_viewport_changed(&self) {
        let pending = &self.accessibility_viewport_changes_pending;
        pending.set(pending.get().saturating_add(1));
    }

    /// Resend the root accessibility node for any [`WebView`] whose viewport geometry changed
    /// post-last-spin (see [`WebView::note_accessibility_viewport_changed()`]). This runs
    /// after `perform_updates` so the paint `RefCell` is no longer borrowed, and our
    /// embedder-facing methods calling into the [`WebViewDelegate`] avoid re-entrant
    /// borrows within the embedder!
    fn resend_accessibility_root_nodes_for_viewport_changes(&self) {
        if self.accessibility_viewport_changes_pending.get() == 0 {
            return;
        }
        // Clear before collecting: a change noted re-entrantly from a delegate
        // callback below re-arms the next spin.
        self.accessibility_viewport_changes_pending.set(0);
        // Collect handles first so the `webviews` borrow is released before we call into the
        // WebViewDelegate, which the embedder may re-enter.
        let webviews: Vec<WebView> = self
            .webviews
            .borrow()
            .values()
            .filter_map(WebView::from_weak_handle)
            .collect();
        for webview in webviews {
            if webview.take_accessibility_viewport_changed() {
                webview.send_accessibility_root_node();
            }
        }
    }

    fn send_new_frame_ready_messages(&self) {
        let webviews_needing_repaint = self.paint.borrow().webviews_needing_repaint();

        for webview in webviews_needing_repaint
            .iter()
            .filter_map(|webview_id| self.get_webview_handle(*webview_id))
        {
            webview.delegate().notify_new_frame_ready(webview);
        }
    }

    fn handle_delegate_errors(&self) {
        while let Some(error) = self.servo_errors.try_recv() {
            self.delegate.borrow().notify_error(error);
        }
    }

    fn clean_up_destroyed_webview_handles(&self) {
        // Remove any webview handles that have been destroyed and would not be upgradable.
        // Note that `retain` is O(capacity) because it visits empty buckets, so it may be worth
        // calling `shrink_to_fit` at some point to deal with cases where a long-running Servo
        // instance goes from many open webviews to only a few.
        self.webviews
            .borrow_mut()
            .retain(|_webview_id, webview| webview.strong_count() > 0);
    }

    /// Drain embedder channels during shutdown without invoking any embedder
    /// callbacks. Pending callback state must already be cancelled because
    /// handle-owned user data may have been freed before the last internal
    /// `Servo` handle is dropped.
    fn spin_shutdown(&self) -> bool {
        // Paint still needs to answer synchronous shutdown messages (such as
        // font/image key generation) to let the constellation finish, but its
        // shutdown message handler never invokes embedder callbacks. Pending
        // screenshot callbacks were already cancelled before entering shutdown.
        {
            let paint = self.paint.borrow();
            let mut messages = self.paint_messages.take();
            messages.clear();
            while let Ok(message) = paint.receiver().try_recv() {
                match message {
                    Ok(message) => messages.push(message),
                    Err(error) => {
                        warn!("Router deserialization error: {error}. Ignoring this PaintMessage.")
                    },
                }
            }
            paint.handle_messages_drain(&mut messages);
            *self.paint_messages.borrow_mut() = messages;
        }
        self.paint.borrow().perform_updates();
        let completed_screenshots = self.paint.borrow().take_completed_screenshot_callbacks();
        drop(completed_screenshots);

        // Drop queued embedder and network messages without invoking embedder
        // callbacks; only the constellation shutdown completion is needed.
        while self.embedder_receiver.try_recv().is_ok() {}
        while self.net_embedder_receiver.try_recv().is_ok() {}
        while let Ok(message) = self.constellation_embedder_receiver.try_recv() {
            if matches!(message, ConstellationToEmbedderMsg::ShutdownComplete) {
                self.finish_shutting_down();
                return false;
            }
        }

        if self.constellation_proxy.disconnected() {
            warn!(
                "Constellation disconnected during shutdown; completing shutdown without callbacks"
            );
            self.finish_shutting_down();
            return false;
        }

        true
    }

    fn finish_shutting_down(&self) {
        debug!("Servo received message that Constellation shutdown is complete");
        self.shutdown_state.set(ShutdownState::FinishedShuttingDown);
        self.paint.borrow_mut().finish_shutting_down();
    }

    /// Invoke screenshot callbacks that were completed by a render without
    /// holding the `Paint`/`Painter` borrow. Callbacks may re-enter the engine
    /// or drop the last `WebView` handle. Because an earlier callback may
    /// destroy another `WebView`, liveness is re-checked immediately before
    /// each invocation; callbacks for destroyed WebViews are dropped without
    /// being called.
    fn flush_completed_screenshot_callbacks(&self) {
        let callbacks = self
            .paint
            .borrow_mut()
            .take_completed_screenshot_callbacks();
        for (webview_id, callback) in callbacks {
            if self.get_webview_handle(webview_id).is_none() {
                continue;
            }
            callback();
        }
    }

    /// Cancel all pending asynchronous embedder callbacks without invoking them.
    fn cancel_pending_async_callbacks(&self) {
        self.site_data_manager.cancel_pending_callbacks();
        let pending_evaluations = self.javascript_evaluator.borrow_mut().take_pending();
        drop(pending_evaluations);
        let pending_screenshots = self.paint.borrow_mut().take_pending_screenshot_callbacks();
        drop(pending_screenshots);
    }

    fn handle_net_embedder_message(&self, message: NetToEmbedderMsg) {
        match message {
            NetToEmbedderMsg::LocalNetworkAccess(access, reply) => {
                self.constellation_proxy
                    .send(EmbedderToConstellationMessage::CheckLocalNetwork(
                        access, reply,
                    ));
            },
            NetToEmbedderMsg::SelectFiles(id, token, origin, reply) => {
                self.constellation_proxy
                    .send(EmbedderToConstellationMessage::ConfirmFilePicker(
                        id, origin, token, reply,
                    ));
            },
            NetToEmbedderMsg::WebResourceRequested(
                webview_id,
                web_resource_request,
                response_sender,
            ) => {
                let load = WebResourceLoad::new(
                    web_resource_request,
                    response_sender,
                    self.servo_errors.sender(),
                );
                match self.message_target(webview_id) {
                    EmbedderMessageTarget::WebView(view) => {
                        view.delegate().load_web_resource(view, load)
                    },
                    EmbedderMessageTarget::Engine => self.delegate.borrow().load_web_resource(load),
                    EmbedderMessageTarget::ClosedWebView => {
                        // No delegate remains to decide this pending request. Its receiver may
                        // already have gone away during cancellation.
                        let _ = load.responder.send(WebResourceResponseMsg::CancelLoad);
                    },
                }
            },
            NetToEmbedderMsg::RequestAuthentication(
                webview_id,
                url,
                for_proxy,
                response_sender,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let authentication_request = AuthenticationRequest::new(
                        url.into_url(),
                        for_proxy,
                        response_sender,
                        self.servo_errors.sender(),
                    );
                    webview
                        .delegate()
                        .request_authentication(webview, authentication_request);
                }
            },
            NetToEmbedderMsg::EmbedderCookieOperationResponseWithCookies(operation_id, cookies) => {
                self.site_data_manager.handle_cookie_response(
                    operation_id,
                    CookieOperationResponse::Cookies(cookies),
                );
            },
            NetToEmbedderMsg::EmbedderCookieOperationResponse(operation_id) => {
                self.site_data_manager
                    .handle_cookie_response(operation_id, CookieOperationResponse::Done(Ok(())));
            },
            NetToEmbedderMsg::EmbedderCookiesCleared(operation_id, result) => {
                self.site_data_manager
                    .handle_cookie_response(operation_id, CookieOperationResponse::Done(result));
            },
            NetToEmbedderMsg::CookieOperationFailed(id, error) => {
                self.site_data_manager
                    .handle_cookie_response(id, CookieOperationResponse::Failed(error));
            },
        }
    }

    fn handle_embedder_message(&self, message: EmbedderMsg) {
        match message {
            EmbedderMsg::Status(webview_id, status_text) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_status_text(status_text);
                }
            },
            EmbedderMsg::MoveTo(webview_id, position) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().request_move_to(webview, position);
                }
            },
            EmbedderMsg::ResizeTo(webview_id, size) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .request_resize_to(webview, size.max(MINIMUM_WEBVIEW_SIZE));
                }
            },
            EmbedderMsg::ShowSimpleDialog(webview_id, simple_dialog) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().show_embedder_control(
                        webview,
                        EmbedderControl::SimpleDialog(simple_dialog.into()),
                    );
                }
            },
            EmbedderMsg::AllowProtocolHandlerRequest(
                webview_id,
                registration_update,
                response_sender,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let ProtocolHandlerUpdateRegistration {
                        scheme,
                        url,
                        register_or_unregister,
                    } = registration_update;
                    let protocol_handler_registration = ProtocolHandlerRegistration {
                        scheme,
                        url: url.into_url(),
                        register_or_unregister,
                    };
                    let allow_deny_request = AllowOrDenyRequest::new(
                        response_sender,
                        AllowOrDeny::Deny,
                        self.servo_errors.sender(),
                    );
                    webview.delegate().request_protocol_handler(
                        webview,
                        protocol_handler_registration,
                        allow_deny_request,
                    );
                }
            },
            EmbedderMsg::AllowUnload(webview_id, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = AllowOrDenyRequest::new(
                        response_sender,
                        AllowOrDeny::Allow,
                        self.servo_errors.sender(),
                    );
                    webview.delegate().request_unload(webview, request);
                }
            },
            EmbedderMsg::InputEventsHandled(webview_id, event_outcomes) => {
                let webview = self.get_webview_handle(webview_id);
                for InputEventOutcome {
                    id: input_event_id,
                    result,
                } in event_outcomes
                {
                    self.paint.borrow_mut().notify_input_event_handled(
                        webview_id,
                        input_event_id,
                        result,
                    );
                    if let Some(ref webview) = webview {
                        webview.delegate().notify_input_event_handled(
                            webview.clone(),
                            input_event_id,
                            result,
                        );
                    }
                }
            },
            EmbedderMsg::NotifyLoadStatusChanged(webview_id, load_status) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_load_status(load_status);
                }
            },
            EmbedderMsg::NotifyFullscreenStateChanged(webview_id, fullscreen) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_fullscreen_state_changed(webview, fullscreen);
                }
            },
            EmbedderMsg::GetSelectedBluetoothDevice(webview_id, items, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().show_bluetooth_device_dialog(
                        webview,
                        BluetoothDeviceSelectionRequest::new(items, response_sender),
                    );
                }
            },
            // Permission prompts must travel through the document-bound
            // constellation flow so the embedder receives a verified origin,
            // a focus-bound request and cancellation on focus loss. Legacy
            // messages carry no such attribution and are denied fail-closed.
            EmbedderMsg::PromptPermission(_, _, response_sender) => {
                let _ = response_sender.send(AllowOrDeny::Deny);
            },
            EmbedderMsg::RequestPermission(_, _, callback) => {
                let _ = callback.send(AllowOrDeny::Deny);
            },
            EmbedderMsg::RequestGeolocationPosition(webview_id, options, result_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.geolocation_delegate().request_position(
                        webview.clone(),
                        PositionRequest::new(result_sender, options),
                    );
                }
            },
            EmbedderMsg::StartGeolocationWatch(watch_id, options, result_sender) => {
                if let Some(webview) = self.get_webview_handle(watch_id.webview_id) {
                    self.geolocation_watches
                        .borrow_mut()
                        .entry(watch_id.pipeline_id)
                        .or_default()
                        .push(watch_id.clone());
                    webview.geolocation_delegate().start_watch(
                        webview.clone(),
                        PositionWatch::new(watch_id, result_sender, options),
                    );
                }
            },
            EmbedderMsg::StopGeolocationWatch(watch_id) => {
                self.stop_geolocation_watch(&watch_id);
            },
            EmbedderMsg::OnDevtoolsStarted(port, token) => match port {
                Ok(port) => self
                    .delegate
                    .borrow()
                    .notify_devtools_server_started(port, token),
                Err(()) => self
                    .delegate
                    .borrow()
                    .notify_error(ServoError::DevtoolsFailedToStart),
            },
            EmbedderMsg::RequestDevtoolsConnection(id, peer, response_sender) => {
                self.delegate.borrow().show_devtools_connection_prompt(
                    id,
                    peer,
                    AllowOrDenyRequest::new(
                        response_sender,
                        AllowOrDeny::Deny,
                        self.servo_errors.sender(),
                    ),
                );
            },
            EmbedderMsg::DismissDevtoolsConnection(id) => {
                self.delegate
                    .borrow()
                    .dismiss_devtools_connection_prompt(id);
            },
            #[cfg(feature = "gamepad")]
            EmbedderMsg::PlayGamepadHapticEffect(
                webview_id,
                gamepad_index,
                gamepad_haptic_effect_type,
                callback,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = GamepadHapticEffectRequest::new(
                        gamepad_index,
                        GamepadHapticEffectRequestType::Play(gamepad_haptic_effect_type),
                        Box::new(move |success| {
                            callback
                                .send(success)
                                .expect("Could not send message via callback")
                        }),
                    );
                    webview
                        .gamepad_delegate()
                        .handle_haptic_effect_request(request);
                }
            },
            #[cfg(feature = "gamepad")]
            EmbedderMsg::StopGamepadHapticEffect(webview_id, gamepad_index, callback) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = GamepadHapticEffectRequest::new(
                        gamepad_index,
                        GamepadHapticEffectRequestType::Stop,
                        Box::new(move |success| {
                            callback
                                .send(success)
                                .expect("Could not send message via callback")
                        }),
                    );
                    webview
                        .gamepad_delegate()
                        .handle_haptic_effect_request(request);
                }
            },
            EmbedderMsg::ShowNotification(webview_id, notification) => {
                match self.message_target(webview_id) {
                    EmbedderMessageTarget::WebView(webview) => {
                        webview.delegate().show_notification(webview, notification)
                    },
                    EmbedderMessageTarget::Engine => {
                        self.delegate.borrow().show_notification(notification)
                    },
                    EmbedderMessageTarget::ClosedWebView => {},
                }
            },
            EmbedderMsg::ShowConsoleApiMessage(webview_id, level, message) => {
                match self.message_target(webview_id) {
                    EmbedderMessageTarget::WebView(webview) => webview
                        .delegate()
                        .show_console_message(webview, level, message),
                    EmbedderMessageTarget::Engine => {
                        self.delegate.borrow().show_console_message(level, message)
                    },
                    EmbedderMessageTarget::ClosedWebView => {},
                }
            },
            EmbedderMsg::ShowEmbedderControl(control_id, rect, embedder_control_request) => {
                if let Some(webview) = self.get_webview_handle(control_id.webview_id) {
                    let device_rect = self
                        .paint
                        .borrow()
                        .map_pipeline_rect_to_device_rect(control_id.webview_id, rect)
                        .unwrap_or_default();
                    webview.show_embedder_control(
                        control_id,
                        device_rect.to_i32(),
                        embedder_control_request,
                    );
                }
            },
            EmbedderMsg::HideEmbedderControl(control_id) => {
                if let Some(webview) = self.get_webview_handle(control_id.webview_id) {
                    webview
                        .delegate()
                        .hide_embedder_control(webview, control_id);
                }
            },
            EmbedderMsg::GetWindowRect(webview_id, response_sender) => {
                let window_rect = || {
                    let Some(webview) = self.get_webview_handle(webview_id) else {
                        return DeviceIndependentIntRect::default();
                    };
                    let hidpi_scale_factor = webview.hidpi_scale_factor();
                    let Some(screen_geometry) = webview.delegate().screen_geometry(webview) else {
                        return DeviceIndependentIntRect::default();
                    };

                    convert_rect_to_css_pixel(screen_geometry.window_rect, hidpi_scale_factor)
                };

                if let Err(error) = response_sender.send(window_rect()) {
                    warn!("Failed to respond to GetWindowRect: {error}");
                }
            },
            EmbedderMsg::GetScreenMetrics(webview_id, response_sender) => {
                let screen_metrics = || {
                    let Some(webview) = self.get_webview_handle(webview_id) else {
                        return ScreenMetrics::default();
                    };
                    let hidpi_scale_factor = webview.hidpi_scale_factor();
                    let Some(screen_geometry) = webview.delegate().screen_geometry(webview) else {
                        return ScreenMetrics::default();
                    };

                    ScreenMetrics {
                        screen_size: convert_size_to_css_pixel(
                            screen_geometry.size,
                            hidpi_scale_factor,
                        ),
                        available_size: convert_size_to_css_pixel(
                            screen_geometry.available_size,
                            hidpi_scale_factor,
                        ),
                    }
                };
                if let Err(error) = response_sender.send(screen_metrics()) {
                    warn!("Failed to respond to GetScreenMetrics: {error}");
                }
            },
            EmbedderMsg::AccessibilityTreeUpdate(webview_id, tree_update, epoch) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.process_accessibility_tree_update(tree_update, epoch);
                }
            },
        }
    }

    fn handle_constellation_embedder_message(&self, message: ConstellationToEmbedderMsg) {
        match message {
            ConstellationToEmbedderMsg::PromptDocumentPermission(
                id,
                origin,
                feature,
                pending,
                reply,
            ) => {
                if let Some(webview) = self
                    .get_webview_handle(id)
                    .filter(|v| v.track_document_permission(&pending))
                {
                    let allow_deny_request = AllowOrDenyRequest::foreground_permission(
                        pending,
                        reply,
                        self.servo_errors.sender(),
                    );
                    webview.delegate().request_permission(
                        webview,
                        PermissionRequest {
                            local_network_target: None,
                            requested_feature: feature,
                            requesting_origin: Some(origin),
                            allow_deny_request,
                        },
                    );
                } else {
                    pending.store(false, std::sync::atomic::Ordering::Release);
                }
            },
            ConstellationToEmbedderMsg::PromptLocalNetwork(
                id,
                token,
                origin,
                target,
                proxy_dns,
            ) => {
                let request = PermissionRequest {
                    requested_feature: embedder_traits::PermissionFeature::LocalNetwork,
                    requesting_origin: Some(origin),
                    local_network_target: Some((target, proxy_dns)),
                    allow_deny_request: AllowOrDenyRequest::local_network(
                        id,
                        token,
                        self.constellation_proxy.clone(),
                        self.servo_errors.sender(),
                    ),
                };
                if let Some(webview) = self.get_webview_handle(id) {
                    webview.delegate().request_permission(webview, request);
                }
            },
            ConstellationToEmbedderMsg::PromptClipboard(id, token, origin, requested_feature) => {
                let request = PermissionRequest {
                    local_network_target: None,
                    requested_feature,
                    requesting_origin: Some(origin),
                    allow_deny_request: AllowOrDenyRequest::clipboard(
                        id,
                        token,
                        self.constellation_proxy.clone(),
                        self.servo_errors.sender(),
                    ),
                };
                if let Some(webview) = self.get_webview_handle(id).filter(|view| view.focused()) {
                    webview.delegate().request_permission(webview, request);
                }
            },
            ConstellationToEmbedderMsg::EditClipboard(id, epoch, edit) => {
                let Some(view) = self
                    .get_webview_handle(id)
                    .filter(|v| v.focused() && epoch.load(std::sync::atomic::Ordering::Acquire))
                else {
                    return edit.deny();
                };
                match edit {
                    embedder_traits::ClipboardEdit::Read(callback) => {
                        view.clipboard_delegate().get_text(
                            view,
                            crate::clipboard_delegate::StringRequest::editing(callback, epoch),
                        )
                    },
                    embedder_traits::ClipboardEdit::Write(text) => {
                        view.clipboard_delegate().set_text(view, text)
                    },
                    embedder_traits::ClipboardEdit::Clear => view.clipboard_delegate().clear(view),
                }
            },
            ConstellationToEmbedderMsg::AccessClipboardText(id, epoch, request) => {
                let Some(webview) = self.get_webview_handle(id).filter(|view| {
                    view.focused() && epoch.load(std::sync::atomic::Ordering::Acquire)
                }) else {
                    return request.deny();
                };
                match request {
                    embedder_traits::ClipboardTextRequest::Read(callback) => {
                        webview.clipboard_delegate().read_text(
                            webview,
                            crate::clipboard_delegate::StringRequest::asynchronous(callback, epoch),
                        );
                    },
                    embedder_traits::ClipboardTextRequest::Write(text, callback) => {
                        let result = webview
                            .clipboard_delegate()
                            .write_text(webview, text)
                            .map_err(|_| embedder_traits::ClipboardAccessError::Unavailable);
                        let _ = callback.send(result);
                    },
                }
            },
            ConstellationToEmbedderMsg::ShowFilePicker(id, request, active, reply) => {
                let Some(view) = self
                    .get_webview_handle(id.webview_id)
                    .filter(|_| active.load(std::sync::atomic::Ordering::Acquire))
                else {
                    let _ = reply.send(None);
                    return;
                };
                match request.selection_source {
                    embedder_traits::FileSelectionSource::Native => {
                        view.delegate().show_embedder_control(
                            view,
                            EmbedderControl::FilePicker(FilePicker {
                                id,
                                file_picker_request: request,
                                active,
                                response_sender: Some(reply),
                            }),
                        );
                    },
                    _ => {
                        let _ = reply.send(Some(embedder_traits::ApprovedFileSelection {
                            paths: request.current_paths,
                            active,
                        }));
                    },
                }
            },
            ConstellationToEmbedderMsg::ShutdownComplete => self.finish_shutting_down(),
            ConstellationToEmbedderMsg::AllowNavigationRequest(
                webview_id,
                pipeline_id,
                servo_url,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = NavigationRequest {
                        url: servo_url.into_url(),
                        pipeline_id,
                        constellation_proxy: self.constellation_proxy.clone(),
                        response_sent: false,
                    };
                    webview.delegate().request_navigation(webview, request);
                }
            },
            ConstellationToEmbedderMsg::AllowOpeningWebView(webview_id, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.request_create_new(response_sender);
                }
            },
            ConstellationToEmbedderMsg::WebViewClosed(webview_id) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().notify_closed(webview);
                }
            },
            ConstellationToEmbedderMsg::FinishJavaScriptEvaluation(evaluation_id, result) => {
                let callback = self
                    .javascript_evaluator
                    .borrow_mut()
                    .take_finished(evaluation_id);
                if let Some(callback) = callback {
                    callback(result);
                }
            },
            ConstellationToEmbedderMsg::InputEventsHandled(webview_id, event_outcomes) => {
                let webview = self.get_webview_handle(webview_id);
                for InputEventOutcome {
                    id: input_event_id,
                    result,
                } in event_outcomes
                {
                    self.paint.borrow_mut().notify_input_event_handled(
                        webview_id,
                        input_event_id,
                        result,
                    );
                    if let Some(ref webview) = webview {
                        webview.delegate().notify_input_event_handled(
                            webview.clone(),
                            input_event_id,
                            result,
                        );
                    }
                }
            },
            ConstellationToEmbedderMsg::HistoryTraversalComplete(webview_id, traversal_id) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_traversal_complete(webview.clone(), traversal_id);
                }
            },
            ConstellationToEmbedderMsg::PageTitleChanged(webview_id, title) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_page_title(title);
                }
            },
            ConstellationToEmbedderMsg::UpdateCursor(webview_id, owner, update) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.update_cursor(owner, update);
                }
            },
            ConstellationToEmbedderMsg::FaviconChanged(webview_id, image) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_favicon(image);
                }
            },
            ConstellationToEmbedderMsg::HistoryChanged(
                webview_id,
                new_back_forward_list,
                current_list_index,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_history(new_back_forward_list, current_list_index);
                }
            },
            ConstellationToEmbedderMsg::Panic(webview_id, reason, backtrace) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_crashed(webview, reason, backtrace);
                }
            },
            ConstellationToEmbedderMsg::PipelineExited(pipeline_id) => {
                let orphaned = self
                    .geolocation_watches
                    .borrow()
                    .get(&pipeline_id)
                    .cloned()
                    .unwrap_or_default();
                for watch_id in orphaned {
                    self.stop_geolocation_watch(&watch_id);
                }
            },
            ConstellationToEmbedderMsg::MediaSessionEvent(webview_id, media_session_event) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_media_session_event(webview, media_session_event);
                }
            },
        }
    }
}

impl Drop for ServoInner {
    fn drop(&mut self) {
        self.cancel_pending_async_callbacks();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::Exit);
        self.shutdown_state.set(ShutdownState::ShuttingDown);
        while self.spin_event_loop() {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

#[cfg(feature = "devtools")]
type DevtoolsMessage = devtools_traits::DevtoolsControlMsg;

#[cfg(not(feature = "devtools"))]
type DevtoolsMessage = ();

/// An in-process handle to a `Servo` instance. Cloning the handle does not create a new instance
/// of `Servo`.
///
/// A `Servo` instance does everything necessary to render the web, primarily orchestrating the
/// interaction between JavaScript, CSS layout, rendering, and the client window.
///
/// Clients create an event loop to pump messages between the embedding
/// application and various browser components.
#[derive(Clone)]
pub struct Servo(Rc<ServoInner>);

static DEFAULT_PANIC_HOOK_INSTALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Installs a process-wide panic hook that forwards panic messages to the
/// logging pipeline so embedders (including C API embedders that cannot set a
/// Rust panic hook) receive `WebViewDelegate::notify_crashed` events when
/// logging is initialized (`Servo::setup_logging` or `servo_setup_logging`).
/// For non-suppressed panics the previous hook is preserved and still invoked.
/// Panics explicitly suppressed for contained decoder/media failures or caught
/// C API panics are neither reported as content crashes nor forwarded to the
/// previous hook.
fn install_default_panic_hook() {
    if DEFAULT_PANIC_HOOK_INSTALLED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if servo_base::panic_hook::should_panic_hook_suppress_termination() {
            return;
        }
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic payload");
        let location = info
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "unknown location".to_owned());
        log::error!("Panic at {location}: {message}");
        previous_hook(info);
    }));
}

fn validate_options(opts: &Opts) -> Result<(), String> {
    if let Some(probability) = opts.random_pipeline_closure_probability
        && (!probability.is_finite() || !(0.0..=1.0).contains(&probability))
    {
        return Err(format!(
            "random_pipeline_closure_probability must be finite and between 0.0 and 1.0 (got {probability})"
        ));
    }
    if opts.sandbox && !opts.multiprocess {
        return Err(
            "sandbox=true requires multiprocess=true; refusing to start without OS isolation \
             (set sandbox=false only when an external isolation boundary is provided)"
                .into(),
        );
    }
    #[cfg(not(feature = "multiprocess"))]
    if opts.multiprocess {
        return Err(
            "multiprocess=true requires the `multiprocess` Cargo feature; disable `multiprocess` \
             and `sandbox` explicitly to run in single-process mode"
                .into(),
        );
    }
    #[cfg(target_os = "ios")]
    if opts.multiprocess {
        return Err(
            "multiprocess=true is unavailable on iOS; disable `multiprocess` and `sandbox` \
             explicitly to run in single-process mode"
                .into(),
        );
    }
    #[cfg(feature = "multiprocess")]
    if opts.sandbox && !servo_sandbox::is_supported() {
        let reason = servo_sandbox::unsupported_reason()
            .unwrap_or("content process sandbox is unavailable on this platform or kernel");
        return Err(format!(
            "sandbox=true is unavailable: {reason}; set sandbox=false only when an external \
             isolation boundary is provided"
        ));
    }
    Ok(())
}

/// Emits a configuration warning through the logger when warnings are enabled,
/// or directly to stderr when logging has not been set up yet (warnings are
/// emitted during `ServoBuilder::build`, before embedders typically call
/// `Servo::setup_logging`). Security-relevant warnings intentionally fall back
/// to stderr even if an installed logger filters warnings out.
fn warn_visible(message: &str) {
    if log::log_enabled!(log::Level::Warn) {
        log::warn!("{message}");
    } else {
        eprintln!("Secro: warning: {message}");
    }
}

impl Servo {
    #[servo_tracing::instrument(name = "Servo::new", skip(builder))]
    fn new(builder: ServoBuilder) -> Self {
        Self::try_new(builder).unwrap_or_else(|error| panic!("Failed to build Servo: {error}"))
    }

    fn try_new(builder: ServoBuilder) -> Result<Self, String> {
        // Global configuration options, parsed from the command line.
        let opts = builder.opts.map(|opts| *opts).unwrap_or_default();
        validate_options(&opts)?;
        if opts::try_initialize_options(opts).is_err() {
            return Err(
                "Servo options were already initialized; only one Servo instance can be built \
                 per process"
                    .into(),
            );
        }
        let opts = opts::get();
        install_default_panic_hook();

        if opts.multiprocess && !opts.sandbox {
            warn_visible(
                "multiprocess content processes are running without OS sandboxing (sandbox=false)",
            );
        } else if !opts.multiprocess {
            warn_visible(
                "single-process mode is running without OS content-process isolation; \
                 enable multiprocess and sandbox for untrusted content",
            );
        }
        if opts.sandbox && !servo_sandbox::filesystem_isolation_supported() {
            warn_visible(
                "content-process sandbox does not isolate the filesystem on this platform; \
                 relying on the OS application sandbox",
            );
        }

        // Set the preferences globally.
        // TODO: It would be better to make these private to a particular Servo instance.
        let preferences = builder.preferences.map(|opts| *opts);
        servo_config::prefs::set(preferences.unwrap_or_default());

        use std::sync::atomic::Ordering;

        style::context::DEFAULT_DISABLE_STYLE_SHARING_CACHE.store(
            !pref!(layout_style_sharing_cache_enabled),
            Ordering::Relaxed,
        );
        style::context::DEFAULT_DUMP_STYLE_STATISTICS.store(
            opts.debug
                .is_enabled(DiagnosticsLoggingOption::StyleStatistics),
            Ordering::Relaxed,
        );

        if !opts.multiprocess {
            media_platform::init();
        }

        // Reserving a namespace to create WebViewId.
        PipelineNamespace::install(EMBEDDER_PIPELINE_NAMESPACE_ID);

        // Get both endpoints of a special channel for communication between
        // the client window and `Paint`. This channel is unique because
        // messages to client may need to pump a platform-specific event loop
        // to deliver the message.
        let event_loop_waker = builder.event_loop_waker;
        let (paint_proxy, paint_receiver) = create_paint_channel(event_loop_waker.clone());
        let (constellation_proxy, embedder_to_constellation_receiver) = ConstellationProxy::new();
        let (embedder_proxy, embedder_receiver) = create_embedder_channel(event_loop_waker.clone());
        let (net_embedder_proxy, net_embedder_receiver) =
            create_generic_embedder_channel::<NetToEmbedderMsg>(event_loop_waker.clone());
        let (constellation_embedder_proxy, constellation_embedder_receiver) =
            create_generic_embedder_channel::<ConstellationToEmbedderMsg>(event_loop_waker.clone());
        let (time_profiler_chan, content_time_profiler) =
            profile_time::Profiler::create_with_reporter(
                &opts.time_profiling,
                opts.time_profiler_trace_path.clone(),
            );
        let mem_profiler_chan = profile_mem::Profiler::create();

        #[cfg(feature = "devtools")]
        let devtools_sender: Option<Sender<DevtoolsMessage>> = pref!(devtools_server_enabled)
            .then(|| devtools::start_server(embedder_proxy.clone(), mem_profiler_chan.clone()));
        #[cfg(not(feature = "devtools"))]
        let devtools_sender: Option<Sender<DevtoolsMessage>> = None;

        // Important that this call is done in a single-threaded fashion, we
        // can't defer it after `create_constellation` has started.
        let js_engine_setup = if !opts.multiprocess {
            Some(script::init())
        } else {
            None
        };

        // Create the constellation, which maintains the engine pipelines, including script and
        // layout, as well as the navigation context.
        let mut protocols = ProtocolRegistry::with_internal_protocols();
        protocols.merge(builder.protocol_registry);

        // The `Paint` coordinates with the client window to create the final
        // rendered page and display it somewhere.
        let shutdown_state = Rc::new(Cell::new(ShutdownState::NotShuttingDown));
        let paint = Paint::new(InitialPaintState {
            paint_proxy: paint_proxy.clone(),
            receiver: paint_receiver,
            embedder_to_constellation_sender: constellation_proxy.sender(),
            time_profiler_chan: time_profiler_chan.clone(),
            mem_profiler_chan: mem_profiler_chan.clone(),
            shutdown_state: shutdown_state.clone(),
            event_loop_waker: event_loop_waker.clone(),
        });

        let protocols = Arc::new(protocols);
        let storage_directory = match &opts.storage_directory {
            Some(storage_directory) => DataDirectory::from_path(storage_directory.clone()),
            None => DataDirectory::temporary_with_fallback(opts.cache_directory.as_deref()),
        };
        let cache_directory = match &opts.cache_directory {
            Some(cache_directory) => DataDirectory::from_path(cache_directory.clone()),
            None => DataDirectory::temporary_with_fallback(None),
        };
        let private_storage_directory =
            DataDirectory::private_session(opts.cache_directory.as_deref())
                .expect("could not create isolated private storage");

        let (public_resource_threads, private_resource_threads, async_runtime) =
            new_browser_resource_threads(
                devtools_sender.clone(),
                time_profiler_chan.clone(),
                mem_profiler_chan.clone(),
                net_embedder_proxy.clone(),
                storage_directory.path(),
                cache_directory.path(),
                opts.certificate_path.clone(),
                opts.ignore_certificate_errors,
                protocols.clone(),
            );

        let (private_storage_threads, public_storage_threads) = new_storage_threads(
            mem_profiler_chan.clone(),
            &storage_directory,
            &private_storage_directory,
        );

        create_constellation(
            embedder_to_constellation_receiver,
            &paint.borrow(),
            embedder_proxy,
            constellation_embedder_proxy,
            paint_proxy,
            content_time_profiler,
            mem_profiler_chan,
            #[cfg(feature = "devtools")]
            devtools_sender,
            protocols,
            public_resource_threads.clone(),
            private_resource_threads.clone(),
            async_runtime,
            public_storage_threads.clone(),
            private_storage_threads.clone(),
            Box::new(storage::service_worker::RegistrationStore::new(
                &storage_directory,
            )),
        );

        net::connector::prewarm_tls();

        #[cfg(feature = "multiprocess")]
        if opts::get().multiprocess {
            prefs::add_observer(Box::new(constellation_proxy.clone()));
        }

        Ok(Servo(Rc::new(ServoInner {
            delegate: RefCell::new(Rc::new(DefaultServoDelegate)),
            paint,
            network_manager: Rc::new(RefCell::new(NetworkManager::new(
                &public_resource_threads,
                private_resource_threads.browser.clone(),
                constellation_proxy.clone(),
            ))),
            site_data_manager: SiteDataManager::new(
                public_resource_threads.browser,
                private_resource_threads.browser,
                public_storage_threads,
                private_storage_threads,
                constellation_proxy.clone(),
                net_embedder_proxy,
                net::async_runtime::runtime_handle().clone(),
            ),
            _storage_directory: storage_directory,
            _cache_directory: cache_directory,
            _private_storage_directory: private_storage_directory,
            javascript_evaluator: Rc::new(RefCell::new(JavaScriptEvaluator::new(
                constellation_proxy.clone(),
            ))),
            constellation_proxy,
            embedder_receiver,
            net_embedder_receiver,
            constellation_embedder_receiver,
            shutdown_state,
            accessibility_viewport_changes_pending: Rc::new(Cell::new(0)),
            webviews: Default::default(),
            servo_errors: ServoErrorChannel::default(),
            _js_engine_setup: js_engine_setup,
            pending_handled_input_events: Default::default(),
            paint_messages: Default::default(),
            event_loop_waker,
            geolocation_watches: Default::default(),
        })))
    }

    pub(crate) fn note_accessibility_viewport_changed(&self) {
        self.0.note_accessibility_viewport_changed();
    }

    pub fn delegate(&self) -> Rc<dyn ServoDelegate> {
        self.0.delegate.borrow().clone()
    }

    pub fn set_delegate(&self, delegate: Rc<dyn ServoDelegate>) {
        *self.0.delegate.borrow_mut() = delegate;
    }

    /// **EXPERIMENTAL:** Intialize GL accelerated media playback. This currently only works on a limited number
    /// of platforms. This should be run *before* creating [`Servo`] and its first [`WebView`].
    pub fn initialize_gl_accelerated_media(display: NativeDisplay, api: GlApi, context: GlContext) {
        WindowGLContext::initialize(display, api, context)
    }

    /// Spin the Servo event loop, which:
    ///
    ///   - Performs updates in `Paint`, such as queued pinch zoom events
    ///   - Runs delegate methods on all `WebView`s and `Servo` itself
    ///   - Maybe update the rendered `Paint` output, but *without* swapping buffers.
    pub fn spin_event_loop(&self) {
        self.0.spin_event_loop();
    }

    /// Test helper reporting whether a screenshot request for `webview_id` has
    /// reached the final wait-for-frame phase.
    #[doc(hidden)]
    pub fn screenshot_request_is_waiting_on_frame(&self, webview_id: WebViewId) -> bool {
        self.0
            .paint
            .borrow()
            .screenshot_request_is_waiting_on_frame(webview_id)
    }

    /// Cancel pending asynchronous embedder callbacks without invoking them.
    ///
    /// The C API calls this from `servo_free` so callbacks registered with
    /// raw callback pointers and `user_data` are not dispatched after the
    /// embedder has freed the `Servo` handle.
    pub fn cancel_pending_async_callbacks(&self) {
        self.0.cancel_pending_async_callbacks();
    }

    pub fn setup_logging(&self) {
        let constellation_chan = self.0.constellation_proxy.sender();
        let env = env_logger::Env::default();
        let env_logger = EnvLoggerBuilder::from_env(env).build();
        let con_logger = FromEmbedderLogger::new(constellation_chan);

        let filter = max(env_logger.filter(), con_logger.filter());
        let logger = BothLogger(env_logger, con_logger);

        // `servo_setup_logging` can be called more than once or after another
        // logger was installed; do not panic across the C ABI in that case.
        if log::set_boxed_logger(Box::new(logger)).is_err() {
            return;
        }
        log::set_max_level(filter);
    }

    pub fn create_memory_report(&self, snd: GenericCallback<MemoryReportResult>) {
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::CreateMemoryReport(snd));
    }

    pub fn execute_webdriver_command(&self, command: WebDriverCommandMsg) {
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::WebDriverCommand(command));
    }

    pub fn set_preference(&self, name: &str, value: PrefValue) {
        let mut preferences = prefs::get().clone();
        preferences.set_value(name, value);
        prefs::set(preferences);
    }

    pub fn network_manager<'a>(&'a self) -> Ref<'a, NetworkManager> {
        self.0.network_manager.borrow()
    }

    pub fn site_data_manager(&self) -> &SiteDataManager {
        &self.0.site_data_manager
    }

    /// When an [`ActionRequest`] is received from AccessKit, forward it to the appropriate document
    /// to fulfill the action in the request.
    ///
    /// For example, if an AccessKit adapter sends a request for an [`accesskit::Action::Click`]
    /// with a particular [`accesskit::TreeId`] and [`accesskit::NodeId`], determine which document
    /// contains the tree matching the [`accesskit::TreeId`] and forward the [`ActionRequest`]
    /// there, so that it can find the appropriate node to take the click action on.
    pub fn forward_accessibility_action(&self, action_request: ActionRequest) {
        self.0.constellation_proxy.send(
            EmbedderToConstellationMessage::ForwardAccessibilityAction(action_request),
        );
    }

    pub(crate) fn paint<'a>(&'a self) -> Ref<'a, Paint> {
        self.0.paint.borrow()
    }

    pub(crate) fn paint_mut<'a>(&'a self) -> RefMut<'a, Paint> {
        self.0.paint.borrow_mut()
    }

    pub(crate) fn flush_completed_screenshot_callbacks(&self) {
        self.0.flush_completed_screenshot_callbacks();
    }

    pub(crate) fn event_loop_waker(&self) -> &dyn EventLoopWaker {
        &*self.0.event_loop_waker
    }

    pub(crate) fn webviews_mut<'a>(
        &'a self,
    ) -> RefMut<'a, FxHashMap<WebViewId, Weak<RefCell<WebViewInner>>>> {
        self.0.webviews.borrow_mut()
    }

    pub(crate) fn constellation_proxy(&self) -> &ConstellationProxy {
        &self.0.constellation_proxy
    }

    pub(crate) fn javascript_evaluator_mut<'a>(&'a self) -> RefMut<'a, JavaScriptEvaluator> {
        self.0.javascript_evaluator.borrow_mut()
    }

    pub(crate) fn add_pending_handled_input_event(&self, residue_event: PendingHandledInputEvent) {
        self.0
            .pending_handled_input_events
            .borrow_mut()
            .push(residue_event);
    }

    #[cfg(feature = "webxr")]
    /// Registers a [`WebXrRegistry`]
    pub fn register_webxr_registry(&self, registry: Box<dyn WebXrRegistry>) {
        self.0.paint.borrow().register_webxr_registry(registry);
    }
}

fn create_embedder_channel(
    event_loop_waker: Box<dyn EventLoopWaker>,
) -> (EmbedderProxy, Receiver<EmbedderMsg>) {
    let (sender, receiver) = unbounded();
    (
        EmbedderProxy {
            sender,
            event_loop_waker,
        },
        receiver,
    )
}

fn create_generic_embedder_channel<T>(
    event_loop_waker: Box<dyn EventLoopWaker>,
) -> (GenericEmbedderProxy<T>, Receiver<T>) {
    let (sender, receiver) = unbounded();
    (
        GenericEmbedderProxy {
            sender,
            event_loop_waker,
        },
        receiver,
    )
}

fn create_paint_channel(
    event_loop_waker: Box<dyn EventLoopWaker>,
) -> (PaintProxy, RoutedReceiver<PaintMessage>) {
    let (sender, receiver) = unbounded();
    let sender_clone = sender.clone();
    let event_loop_waker_clone = event_loop_waker.clone();
    // This callback is equivalent to `PaintProxy::send`
    let result_callback = move |msg: Result<PaintMessage, SendError>| {
        if let Err(err) = sender_clone.send(msg) {
            warn!("Failed to send response ({:?}).", err);
        }
        event_loop_waker_clone.wake();
    };

    let generic_callback =
        GenericCallback::new(result_callback).expect("Failed to create callback");
    let cross_process_paint_api = CrossProcessPaintApi::new(generic_callback);
    let paint_proxy = PaintProxy {
        sender,
        cross_process_paint_api,
        event_loop_waker,
    };

    (paint_proxy, receiver)
}

#[expect(clippy::too_many_arguments)]
fn create_constellation(
    embedder_to_constellation_receiver: Receiver<EmbedderToConstellationMessage>,
    paint: &Paint,
    embedder_proxy: EmbedderProxy,
    constellation_to_embedder_proxy: GenericEmbedderProxy<ConstellationToEmbedderMsg>,
    paint_proxy: PaintProxy,
    time_profiler_chan: time::ProfilerChan,
    mem_profiler_chan: mem::ProfilerChan,
    #[cfg(feature = "devtools")] devtools_sender: Option<
        Sender<devtools_traits::DevtoolsControlMsg>,
    >,
    protocols: Arc<ProtocolRegistry>,
    public_resource_threads: BrowserResourceThreads,
    private_resource_threads: BrowserResourceThreads,
    async_runtime: Box<dyn net_traits::AsyncRuntime>,
    public_storage_threads: StorageThreads,
    private_storage_threads: StorageThreads,
    worker_store: Box<dyn storage_traits::service_worker::WorkerRegistrationStore>,
) {
    // Global configuration options, parsed from the command line.
    let opts = opts::get();

    #[cfg(feature = "bluetooth")]
    let bluetooth_thread: GenericSender<BluetoothRequest> =
        BluetoothThreadFactory::new(embedder_proxy.clone());

    let privileged_urls = protocols.privileged_urls();
    let unprivileged_document_urls = protocols.unprivileged_document_urls();
    let registered_schemes = protocols.registered_schemes();

    let system_font_service = SystemFontServiceProxy::new(&SystemFontService::spawn(
        paint_proxy.cross_process_paint_api.clone(),
        mem_profiler_chan.clone(),
    ));

    let initial_state = InitialConstellationState {
        paint_proxy,
        embedder_proxy,
        constellation_to_embedder_proxy,
        #[cfg(feature = "devtools")]
        devtools_sender,
        #[cfg(feature = "bluetooth")]
        bluetooth_thread,
        system_font_service,
        public_resource_threads,
        private_resource_threads,
        public_storage_threads,
        private_storage_threads,
        worker_store,
        time_profiler_chan,
        mem_profiler_chan,
        #[cfg(feature = "webxr")]
        webxr_registry: Some(paint.webxr_main_thread_registry()),
        #[cfg(not(feature = "webxr"))]
        webxr_registry: None,
        #[cfg(feature = "webgl")]
        webgl_threads: Some(paint.webgl_threads()),
        webrender_external_image_id_manager: paint.webrender_external_image_id_manager(),
        #[cfg(feature = "webgpu")]
        wgpu_image_map: paint.webgpu_image_map(),
        async_runtime,
        privileged_urls,
        unprivileged_document_urls,
        registered_schemes,
        wake_lock_provider: Box::new(DefaultWakeLockDelegate),
    };

    let layout_factory = Arc::new(LayoutFactoryImpl());

    Constellation::<script::ScriptThread, script::ServiceWorkerManager>::start(
        embedder_to_constellation_receiver,
        initial_state,
        layout_factory,
        opts.random_pipeline_closure_probability,
        opts.random_pipeline_closure_seed,
        opts.hard_fail,
    );
}

// A logger that logs to two downstream loggers.
// This should probably be in the log crate.
struct BothLogger<Log1, Log2>(Log1, Log2);

impl<Log1, Log2> Log for BothLogger<Log1, Log2>
where
    Log1: Log,
    Log2: Log,
{
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.0.enabled(metadata) || self.1.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        self.0.log(record);
        self.1.log(record);
    }

    fn flush(&self) {
        self.0.flush();
        self.1.flush();
    }
}

#[cfg(feature = "multiprocess")]
fn set_logger(script_to_constellation_sender: ScriptToConstellationSender) {
    let con_logger = FromScriptLogger::new(script_to_constellation_sender);
    let env = env_logger::Env::default();
    let env_logger = EnvLoggerBuilder::from_env(env).build();

    let filter = max(env_logger.filter(), con_logger.filter());
    let logger = BothLogger(env_logger, con_logger);

    log::set_boxed_logger(Box::new(logger)).expect("Failed to set logger.");
    log::set_max_level(filter);
}

/// Content process entry point.
#[cfg(feature = "multiprocess")]
pub fn run_content_process(token: String) {
    // Close inherited descriptors before connecting bootstrap IPC or applying
    // the sandbox. Doing this after exec avoids interfering with the error
    // pipe used by `std::process::Command::spawn` to report exec failures.
    #[cfg(unix)]
    if let Err(error) = servo_sandbox::close_inherited_fds() {
        eprintln!("Failed to close inherited file descriptors in content process: {error}");
        std::process::exit(1);
    }
    let (unprivileged_content_sender, unprivileged_content_receiver) =
        ipc::channel::<UnprivilegedContent>().unwrap();
    let connection_bootstrap: IpcSender<IpcSender<UnprivilegedContent>> =
        IpcSender::connect(token).unwrap();
    connection_bootstrap
        .send(unprivileged_content_sender)
        .unwrap();

    let unprivileged_content = unprivileged_content_receiver.recv().unwrap();
    opts::initialize_options(unprivileged_content.opts());
    prefs::set(unprivileged_content.prefs().clone());
    install_default_panic_hook();

    // Enter the sandbox if necessary.
    if opts::get().sandbox {
        create_sandbox();
    }

    let _js_engine_setup = script::init();

    match unprivileged_content {
        UnprivilegedContent::ScriptEventLoop(new_event_loop_info) => {
            media_platform::init();

            set_logger(
                new_event_loop_info
                    .initial_script_state
                    .script_to_constellation_sender
                    .clone(),
            );

            register_system_memory_reporter_for_event_loop(&new_event_loop_info);

            let (background_hang_monitor_register, background_hang_monitor_join_handle) =
                HangMonitorRegister::init(
                    new_event_loop_info.bhm_to_constellation_sender.clone(),
                    new_event_loop_info.constellation_to_bhm_receiver,
                    opts::get().background_hang_monitor,
                );

            let layout_factory = Arc::new(LayoutFactoryImpl());
            let script_join_handle = script::ScriptThread::create(
                new_event_loop_info.initial_script_state,
                layout_factory,
                Arc::new(ImageCacheFactoryImpl::new(
                    new_event_loop_info.broken_image_icon_data,
                )),
                background_hang_monitor_register,
            );

            script_join_handle
                .join()
                .expect("Failed to join on the script thread.");
            background_hang_monitor_join_handle
                .join()
                .expect("Failed to join on the BHM background thread.");

            StyleThreadPool::shutdown();

            // Shut down the `FetchThread` if it had been started in the course of execution.
            FetchThread::exit();
        },
        UnprivilegedContent::ServiceWorker(content) => {
            content.start::<ServiceWorkerManager>();
        },
        UnprivilegedContent::SharedWorker(content) => {
            media_platform::init();
            content
                .start::<script::ScriptThread>(Arc::new(ImageCacheFactoryImpl::new(
                    resources::read_bytes(resources::Resource::BrokenImageIcon),
                )))
                .join()
                .expect("Failed to join on the shared worker manager thread.");
            FetchThread::exit();
        },
        UnprivilegedContent::DedicatedWorker(content) => {
            media_platform::init();
            script::run_dedicated_worker_process(
                content.init,
                Arc::new(ImageCacheFactoryImpl::new(
                    resources::read_bytes(resources::Resource::BrokenImageIcon),
                )),
            );
            FetchThread::exit();
        },
    }
}

#[cfg(feature = "multiprocess")]
fn create_sandbox() {
    let profile = servo_constellation::content_process_sandbox_profile();
    if let Err(error) = servo_sandbox::activate_in_child(&profile) {
        // Continuing without the sandbox would silently weaken the security
        // boundary, so activation failures are fatal (fail closed).
        eprintln!("Failed to activate content process sandbox: {error}");
        std::process::exit(1);
    }
}

struct DefaultEventLoopWaker;

impl EventLoopWaker for DefaultEventLoopWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(DefaultEventLoopWaker)
    }

    fn wake(&self) {}
}

/// Builder for [`Servo`].
pub struct ServoBuilder {
    opts: Option<Box<Opts>>,
    preferences: Option<Box<Preferences>>,
    event_loop_waker: Box<dyn EventLoopWaker>,
    protocol_registry: ProtocolRegistry,
}

impl Default for ServoBuilder {
    fn default() -> Self {
        Self {
            opts: Default::default(),
            preferences: Default::default(),
            event_loop_waker: Box::new(DefaultEventLoopWaker),
            protocol_registry: Default::default(),
        }
    }
}

impl ServoBuilder {
    /// Consumes the builder and creates a new `Servo` instance.
    ///
    /// Panics if `Opts` fail validation or the requested sandbox is unavailable on this
    /// platform/kernel. Use [`ServoBuilder::try_build`] to handle configuration errors.
    pub fn build(self) -> Servo {
        Servo::new(self)
    }

    /// Consumes the builder and attempts to create a new `Servo` instance.
    ///
    /// Returns an error when the configuration violates security invariants (for example
    /// `sandbox=true` with `multiprocess=false`), when the configured sandbox is unavailable
    /// on this platform or kernel, or when options were already initialized by another
    /// `Servo` instance in this process.
    pub fn try_build(self) -> Result<Servo, String> {
        Servo::try_new(self)
    }

    pub fn opts(mut self, opts: Opts) -> Self {
        self.opts = Some(Box::new(opts));
        self
    }

    pub fn preferences(mut self, preferences: Preferences) -> Self {
        self.preferences = Some(Box::new(preferences));
        self
    }

    pub fn event_loop_waker(mut self, event_loop_waker: Box<dyn EventLoopWaker>) -> Self {
        self.event_loop_waker = event_loop_waker;
        self
    }

    pub fn protocol_registry(mut self, protocol_registry: ProtocolRegistry) -> Self {
        self.protocol_registry = protocol_registry;
        self
    }
}

#[cfg(feature = "multiprocess")]
fn register_system_memory_reporter_for_event_loop(
    new_event_loop_info: &NewScriptEventLoopProcessInfo,
) {
    // Register the system memory reporter, which will run on its own thread. It never needs to
    // be unregistered, because as long as the memory profiler is running the system memory
    // reporter can make measurements.
    let callback = GenericCallback::new(|message| {
        if let Ok(request) = message {
            profile::system_reporter::collect_reports(request);
        }
    })
    .expect("Could not create memory reporter callback");
    new_event_loop_info
        .initial_script_state
        .memory_profiler_sender
        .send(ProfilerMsg::RegisterReporter(
            format!("system-content-{}", std::process::id()),
            Reporter(callback),
        ));
}

#[cfg(test)]
mod option_validation_tests {
    use super::*;

    #[test]
    fn invalid_random_pipeline_closure_probability_is_rejected() {
        for probability in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            let mut opts = Opts::default();
            opts.random_pipeline_closure_probability = Some(probability);
            let error = validate_options(&opts).unwrap_err();
            assert!(
                error.contains("random_pipeline_closure_probability"),
                "{error}"
            );
        }
        for probability in [0.0, 0.5, 1.0] {
            let mut opts = Opts::default();
            opts.random_pipeline_closure_probability = Some(probability);
            assert!(validate_options(&opts).is_ok());
        }
    }

    #[test]
    fn sandbox_without_multiprocess_is_rejected() {
        let mut opts = Opts::default();
        opts.multiprocess = false;
        opts.sandbox = true;
        let error = validate_options(&opts).unwrap_err();
        assert!(error.contains("requires multiprocess"), "{error}");
    }

    #[test]
    fn explicit_single_process_without_sandbox_is_allowed() {
        let mut opts = Opts::default();
        opts.multiprocess = false;
        opts.sandbox = false;
        assert!(validate_options(&opts).is_ok());
    }

    #[test]
    fn try_build_rejects_sandbox_without_multiprocess() {
        let mut opts = Opts::default();
        opts.multiprocess = false;
        opts.sandbox = true;
        let error = ServoBuilder::default()
            .opts(opts)
            .try_build()
            .err()
            .expect("configuration must be rejected");
        assert!(error.contains("requires multiprocess"), "{error}");
    }

    #[test]
    #[should_panic(expected = "requires multiprocess")]
    fn build_panics_for_sandbox_without_multiprocess() {
        let mut opts = Opts::default();
        opts.multiprocess = false;
        opts.sandbox = true;
        let _ = ServoBuilder::default().opts(opts).build();
    }
}

#[cfg(test)]
mod message_routing_tests {
    use paint_api::rendering_context::{RenderingContext, SoftwareRenderingContext};
    use servo_url::ServoUrl;

    use super::*;
    use crate::{WebViewBuilder, WebViewDelegate};

    #[derive(Default)]
    struct Recorder(RefCell<Vec<&'static str>>);

    impl ServoDelegate for Recorder {
        fn show_notification(&self, _: Notification) {
            self.0.borrow_mut().push("notification");
        }
        fn show_console_message(&self, _: ConsoleLogLevel, _: String) {
            self.0.borrow_mut().push("console");
        }
        fn load_web_resource(&self, _: WebResourceLoad) {
            self.0.borrow_mut().push("resource");
        }
    }

    impl WebViewDelegate for Recorder {
        fn show_notification(&self, _: WebView, _: Notification) {
            self.0.borrow_mut().push("notification");
        }
        fn show_console_message(&self, _: WebView, _: ConsoleLogLevel, _: String) {
            self.0.borrow_mut().push("console");
        }
        fn load_web_resource(&self, _: WebView, _: WebResourceLoad) {
            self.0.borrow_mut().push("resource");
        }
    }

    fn deliver_messages(servo: &Servo, owner: Option<WebViewId>) -> WebResourceResponseMsg {
        let notification = Notification {
            title: "Local fixture".into(),
            body: "Body".into(),
            tag: String::new(),
            language: String::new(),
            require_interaction: false,
            silent: None,
            icon_url: None,
            icon_resource: None,
            badge_url: None,
            badge_resource: None,
            image_url: None,
            image_resource: None,
            actions: vec![],
        };
        servo
            .0
            .handle_embedder_message(EmbedderMsg::ShowNotification(owner, notification));
        servo
            .0
            .handle_embedder_message(EmbedderMsg::ShowConsoleApiMessage(
                owner,
                ConsoleLogLevel::Info,
                "local fixture".into(),
            ));
        let (send, mut receive) = net::embedder::ResourceResponseSender::channel();
        let resource = WebResourceRequest {
            method: http::Method::GET,
            headers: Default::default(),
            url: ServoUrl::parse("https://example.test/resource").unwrap(),
            destination: content_security_policy::Destination::Document,
            referrer_url: None,
            is_for_main_frame: false,
            is_redirect: false,
        };
        servo
            .0
            .handle_net_embedder_message(NetToEmbedderMsg::WebResourceRequested(
                owner, resource, send,
            ));
        let reply = receive.try_recv().unwrap();
        assert!(matches!(
            receive.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
        reply
    }

    #[test]
    fn notifications_console_and_pending_loads_stay_with_their_owning_view() {
        let mut opts = Opts::default();
        // The libtest harness cannot act as a multiprocess content-process child.
        opts.multiprocess = false;
        opts.sandbox = false;
        let servo = ServoBuilder::default().opts(opts).build();
        let engine = Rc::new(Recorder::default());
        servo.set_delegate(engine.clone());
        let context =
            Rc::new(SoftwareRenderingContext::new(dpi::PhysicalSize::new(100, 100)).unwrap());
        context.make_current().unwrap();
        let page = Rc::new(Recorder::default());
        let view = WebViewBuilder::new(&servo, context)
            .delegate(page.clone())
            .build();
        let id = view.id();
        let expected = ["notification", "console", "resource"];
        assert!(matches!(
            deliver_messages(&servo, Some(id)),
            WebResourceResponseMsg::DoNotIntercept
        ));
        assert_eq!(page.0.take(), expected);
        assert!(engine.0.borrow().is_empty());

        drop(view);
        assert!(matches!(
            deliver_messages(&servo, Some(id)),
            WebResourceResponseMsg::CancelLoad
        ));
        assert!(page.0.borrow().is_empty());
        assert!(engine.0.borrow().is_empty());

        assert!(matches!(
            deliver_messages(&servo, None),
            WebResourceResponseMsg::DoNotIntercept
        ));
        assert_eq!(engine.0.take(), expected);
        assert!(page.0.borrow().is_empty());
    }
}
