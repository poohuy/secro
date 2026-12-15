/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use embedder_traits::user_contents::UserContentManagerId;
use embedder_traits::{InputEvent, MouseLeftViewportEvent, Theme, ViewportDetails};
use euclid::Size2D;
use log::{debug, warn};
use paint_api::{PaintMessage, PaintProxy};
use rustc_hash::{FxHashMap, FxHashSet};
use script_traits::{ConstellationInputEvent, ScriptThreadMessage, WebViewState};
use servo_base::Epoch;
use servo_base::id::{BrowsingContextId, PipelineId, WebViewId};
use servo_constellation_traits::{ScreenshotReadinessResponse, SessionHistoryTraversalRequest};

use crate::browsingcontext::{BrowsingContext, FullyActiveBrowsingContextsIterator};
use crate::constellation::BrowsingContextGroup;
use crate::pipeline::Pipeline;
use crate::screenshot_readiness_request::{ScreenshotReadinessRequest, ScreenshotRequestState};
use crate::session_history::{JointSessionHistory, SessionHistoryChange};

struct PendingFilePicker {
    id: embedder_traits::EmbedderControlId,
    token: embedder_traits::FileSelectionToken,
    request: Option<embedder_traits::FilePickerRequest>,
    active: Arc<AtomicBool>,
}

struct WebDriverFiles {
    token: embedder_traits::FileSelectionToken,
    pipeline: PipelineId,
    paths: Vec<std::path::PathBuf>,
    issued: Instant,
}

/// At most one native dialog can authorize an operation for this WebView.
struct PendingClipboard {
    token: Arc<()>,
    pipeline: PipelineId,
    origin: String,
    request: embedder_traits::ClipboardTextRequest,
}

/// The `Constellation`'s view of a `WebView` in the embedding layer. This tracks all of the
/// `Constellation` state for this `WebView`.
pub(crate) struct ConstellationWebView {
    /// The [`WebViewId`] of this [`ConstellationWebView`].
    webview_id: WebViewId,

    /// Whether this WebView belongs to the private browsing profile.
    pub is_private: bool,

    /// The [`PipelineId`] of the currently active pipeline at the top level of this WebView.
    pub active_top_level_pipeline_id: Option<PipelineId>,

    /// A counter for changes to [`Self::active_top_level_pipeline_id`].
    pub active_top_level_pipeline_epoch: Epoch,

    /// When a navigation is performed, we do not immediately update
    /// the session history, instead we ask the event loop to begin loading
    /// the new document, and do not update the browsing context until the
    /// document is active. Between starting the load and it activating,
    /// we store a `SessionHistoryChange` object for the navigation in progress.
    pub pending_changes: Vec<SessionHistoryChange>,

    /// The [`BrowsingContextGroup`] associated with this [`ConstellationWebView`]. Every
    /// `WebView` has a single [`BrowsingContextGroup`], but that group may be shared amongst
    /// multiple `WebView`s in the case of `window.open()`.
    pub(crate) browsing_context_group: Rc<RefCell<BrowsingContextGroup>>,

    /// The currently focused browsing context in this webview for key events.
    /// The focused pipeline is the current entry of the focused browsing
    /// context.
    pub focused_browsing_context_id: BrowsingContextId,

    /// The [`BrowsingContextId`] of the currently hovered browsing context, to use for
    /// knowing which frame is currently receiving cursor events.
    pub hovered_browsing_context_id: Option<BrowsingContextId>,

    /// The joint session history for this webview.
    pub session_history: JointSessionHistory,

    /// <https://html.spec.whatwg.org/multipage/#tn-session-history-traversal-queue>
    ///
    /// A queue of traversals that should be applied sequentially. The next item from
    /// the queue is applied once [`Self::ongoing_history_traversal_request`] has finished.
    pub session_history_traversal_request_queue: VecDeque<SessionHistoryTraversalRequest>,

    /// The currently running session history traversal. This will be completed once all
    /// `Pipeline`s in a traversal become active or their load fails for some other reason.
    pub ongoing_history_traversal_request: Option<OngoingHistoryTraversalRequest>,

    /// Pending viewport changes for browsing contexts that are not
    /// yet known to the constellation.
    pending_viewport_details: HashMap<BrowsingContextId, ViewportDetails>,

    /// The [`UserContentManagerId`] for all pipelines in this `WebView`. This is `Some`
    /// if the embedder has set a `UserContentManager` using the WebViewBuilder API and
    /// it is `None` otherwise.
    pub user_content_manager_id: Option<UserContentManagerId>,

    /// The [`Theme`] that this [`ConstellationWebView`] uses. This is communicated to all
    /// `ScriptThread`s so that they know how to render the contents of a particular `WebView.
    theme: Theme,

    /// Whether or not this entire [`ConstellationWebView`] is hidden. `WebView`s that
    /// are hidden will be throttled.
    hidden: bool,

    /// Whether or not this [`ConstellationWebView`] has system focus. This is
    /// a distinct piece of state from [`Self::focused_browsing_context_id`] which
    /// tracks the frame with focus regardless of system focus state.
    has_system_focus: bool,
    pending_clipboard: Option<PendingClipboard>,
    clipboard_gesture: Option<(PipelineId, embedder_traits::ClipboardAction, Instant)>,
    clipboard_epoch: Arc<AtomicBool>,
    pub(crate) local_network: crate::local_network::LocalNetworkPermissions,
    pending_document_permission: Option<Arc<AtomicBool>>,
    webdriver_files: Option<WebDriverFiles>,
    file_picker: Option<PendingFilePicker>,

    /// Whether accessibility is active for this webview.
    ///
    /// Set by [`crate::Constellation::set_accessibility_active()`], and forwarded to the
    /// webview’s *active* pipelines (of those that represent documents) at any given moment
    /// via [`ScriptThreadMessage::SetAccessibilityActive`] in `set_accessibility_active()`
    /// and [`crate::Constellation::set_frame_tree_for_webview()`].
    pub accessibility_active: bool,

    /// Pending screenshot readiness requests. These are collected until the screenshot is
    /// ready to take place, at which point the Constellation informs the renderer that it
    /// can start the process of taking the screenshot.
    screenshot_readiness_requests: Vec<ScreenshotReadinessRequest>,
}

impl ConstellationWebView {
    pub(crate) fn new(
        webview_id: WebViewId,
        browsing_context_group: Rc<RefCell<BrowsingContextGroup>>,
        focused_browsing_context_id: BrowsingContextId,
        user_content_manager_id: Option<UserContentManagerId>,
    ) -> Self {
        Self {
            webview_id,
            is_private: false,
            user_content_manager_id,
            active_top_level_pipeline_id: None,
            active_top_level_pipeline_epoch: Epoch::default(),
            pending_changes: Default::default(),
            browsing_context_group,
            focused_browsing_context_id,
            hovered_browsing_context_id: None,
            session_history: JointSessionHistory::new(),
            session_history_traversal_request_queue: Default::default(),
            ongoing_history_traversal_request: None,
            pending_viewport_details: Default::default(),
            theme: Theme::Light,
            hidden: false,
            has_system_focus: true,
            pending_clipboard: None,
            clipboard_gesture: None,
            clipboard_epoch: Arc::new(AtomicBool::new(true)),
            local_network: Default::default(),
            webdriver_files: None,
            pending_document_permission: None,
            file_picker: None,
            accessibility_active: false,
            screenshot_readiness_requests: Default::default(),
        }
    }

    pub(crate) fn begin_file_picker(
        &mut self,
        id: embedder_traits::EmbedderControlId,
        request: embedder_traits::FilePickerRequest,
    ) -> embedder_traits::FileSelectionToken {
        self.cancel_file_picker();
        let token = embedder_traits::FileSelectionToken::new_v4();
        self.file_picker = Some(PendingFilePicker {
            id,
            token,
            request: Some(request),
            active: Arc::new(AtomicBool::new(true)),
        });
        token
    }

    pub(crate) fn confirm_file_picker(
        &mut self,
        id: embedder_traits::EmbedderControlId,
        token: embedder_traits::FileSelectionToken,
    ) -> Option<(embedder_traits::FilePickerRequest, Arc<AtomicBool>)> {
        let picker = self.file_picker.as_mut()?;
        if id != picker.id || token != picker.token {
            return None;
        }
        Some((picker.request.take()?, picker.active.clone()))
    }

    fn cancel_file_picker(&mut self) {
        if let Some(picker) = self.file_picker.take() {
            picker.active.store(false, Ordering::Release);
        }
    }

    pub(crate) fn retire_file_access(&mut self, pipeline: PipelineId) {
        if self
            .webdriver_files
            .as_ref()
            .is_some_and(|grant| grant.pipeline == pipeline)
        {
            self.webdriver_files = None;
        }
        if self
            .file_picker
            .as_ref()
            .is_some_and(|picker| picker.id.pipeline_id == pipeline)
        {
            self.cancel_file_picker();
        }
    }

    pub(crate) fn prepare_webdriver_files(
        &mut self,
        pipeline: PipelineId,
        text: &str,
    ) -> Option<embedder_traits::FileSelectionToken> {
        self.webdriver_files = None;
        let paths: Vec<_> = text
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
        if paths.is_empty() || !paths.iter().all(|path| path.is_absolute()) {
            return None;
        }
        let token = embedder_traits::FileSelectionToken::new_v4();
        self.webdriver_files = Some(WebDriverFiles {
            token,
            pipeline,
            paths,
            issued: Instant::now(),
        });
        Some(token)
    }

    pub(crate) fn claim_webdriver_files(
        &mut self,
        pipeline: PipelineId,
        token: embedder_traits::FileSelectionToken,
    ) -> Option<Vec<std::path::PathBuf>> {
        let grant = self.webdriver_files.as_ref()?;
        if grant.pipeline != pipeline || grant.token != token {
            return None;
        }
        let grant = self.webdriver_files.take()?;
        (grant.issued.elapsed() < Duration::from_secs(30)).then_some(grant.paths)
    }

    pub(crate) fn reserve_document_permission(&mut self) -> Option<Arc<AtomicBool>> {
        if self
            .pending_document_permission
            .as_ref()
            .is_some_and(|pending| pending.load(Ordering::Acquire))
        {
            return None;
        }
        let pending = Arc::new(AtomicBool::new(true));
        self.pending_document_permission = Some(pending.clone());
        Some(pending)
    }

    pub(crate) fn clipboard_epoch(&self) -> Arc<AtomicBool> {
        self.clipboard_epoch.clone()
    }

    pub(crate) fn authorize_clipboard_gesture(
        &mut self,
        pipeline: PipelineId,
        action: embedder_traits::ClipboardAction,
    ) {
        if self.has_system_focus && !self.hidden {
            self.clipboard_gesture = Some((pipeline, action, Instant::now()));
        }
    }

    pub(crate) fn claim_clipboard_gesture(
        &mut self,
        pipeline: PipelineId,
        edit: &embedder_traits::ClipboardEdit,
        now: Instant,
    ) -> bool {
        use embedder_traits::{ClipboardAction, ClipboardEdit};
        let Some((owner, action, issued)) = self.clipboard_gesture else {
            return false;
        };
        if owner != pipeline || !self.has_system_focus || self.hidden {
            return false;
        }
        if now.saturating_duration_since(issued) >= Duration::from_secs(5) {
            self.clipboard_gesture = None;
            return false;
        }
        if matches!(
            (action, edit),
            (ClipboardAction::Paste, ClipboardEdit::Read(_)) |
                (
                    ClipboardAction::Copy | ClipboardAction::Cut,
                    ClipboardEdit::Write(_) | ClipboardEdit::Clear
                )
        ) {
            self.clipboard_gesture = None;
            return true;
        }
        false
    }

    pub(crate) fn accepts_foreground_request(&self, pipeline: PipelineId) -> bool {
        !self.hidden &&
            self.has_system_focus &&
            self.active_top_level_pipeline_id == Some(pipeline) &&
            self.focused_browsing_context_id == BrowsingContextId::from(self.webview_id)
    }

    pub(crate) fn reserve_clipboard(
        &mut self,
        pipeline: PipelineId,
        origin: String,
        request: embedder_traits::ClipboardTextRequest,
    ) -> Option<Arc<()>> {
        if !self.accepts_foreground_request(pipeline) || self.pending_clipboard.is_some() {
            request.deny();
            return None;
        }
        let token = Arc::new(());
        self.pending_clipboard = Some(PendingClipboard {
            token: token.clone(),
            pipeline,
            origin,
            request,
        });
        Some(token)
    }

    pub(crate) fn take_clipboard(
        &mut self,
        token: &Arc<()>,
    ) -> Option<(PipelineId, String, embedder_traits::ClipboardTextRequest)> {
        if !Arc::ptr_eq(&self.pending_clipboard.as_ref()?.token, token) {
            return None;
        }
        let pending = self.pending_clipboard.take()?;
        Some((pending.pipeline, pending.origin, pending.request))
    }

    pub(crate) fn revoke_document_access(&mut self) {
        self.webdriver_files = None;
        self.cancel_file_picker();
        self.cancel_foreground_operations();
    }

    pub(crate) fn cancel_pending_document_permission(&mut self) {
        if let Some(pending) = self.pending_document_permission.take() {
            pending.store(false, Ordering::Release);
        }
    }

    pub(crate) fn cancel_foreground_operations(&mut self) {
        self.local_network = Default::default();
        if let Some(pending) = self.pending_document_permission.take() {
            pending.store(false, Ordering::Release);
        }
        self.clipboard_gesture = None;
        if Arc::strong_count(&self.clipboard_epoch) > 1 {
            self.clipboard_epoch.store(false, Ordering::Release);
            self.clipboard_epoch = Arc::new(AtomicBool::new(true));
        }
        if let Some(pending) = self.pending_clipboard.take() {
            pending.request.deny();
        }
    }

    pub(crate) fn set_focused_context(&mut self, id: BrowsingContextId) -> BrowsingContextId {
        let old = std::mem::replace(&mut self.focused_browsing_context_id, id);
        if old != id {
            self.cancel_foreground_operations();
        }
        old
    }

    pub(crate) fn browsing_context_group(&self) -> Rc<RefCell<BrowsingContextGroup>> {
        self.browsing_context_group.clone()
    }

    /// Set the [`Theme`] on this [`ConstellationWebView`] returning true if the theme changed.
    pub(crate) fn set_theme(&mut self, new_theme: Theme) -> bool {
        let old_theme = std::mem::replace(&mut self.theme, new_theme);
        old_theme != self.theme
    }

    /// Get the [`Theme`] of this [`ConstellationWebView`].
    pub(crate) fn theme(&self) -> Theme {
        self.theme
    }

    /// Whether or not the [`ConstellationWebView`] is hidden.
    pub(crate) fn hidden(&self) -> bool {
        self.hidden
    }

    pub(crate) fn can_prompt_user(&self) -> bool {
        !self.hidden && self.has_system_focus
    }

    /// Create a [`WebViewState`] for this [`ConstellationWebView`] to pass during pipeline
    /// creation.
    pub(crate) fn state(&self) -> WebViewState {
        WebViewState {
            id: self.webview_id,
            theme: Cell::new(self.theme),
            has_system_focus: Cell::new(self.has_system_focus),
        }
    }

    /// Set whether or not this [`ConstellationWebView`] is hidden, returning true if the
    /// value changed.
    pub(crate) fn set_hidden(&mut self, hidden: bool) -> bool {
        if hidden {
            self.revoke_document_access();
        }
        let old_hidden = std::mem::replace(&mut self.hidden, hidden);
        old_hidden != self.hidden
    }

    /// Set whether or not this [`ConstellationWebView`] has system focus, returning true
    /// if the value changed.
    pub(crate) fn set_has_system_focus(&mut self, has_system_focus: bool) -> bool {
        if !has_system_focus {
            self.cancel_foreground_operations();
        }
        let old_has_system_focus = std::mem::replace(&mut self.has_system_focus, has_system_focus);
        old_has_system_focus != self.has_system_focus
    }

    fn target_pipeline_id_for_input_event(
        &self,
        event: &ConstellationInputEvent,
        browsing_contexts: &FxHashMap<BrowsingContextId, BrowsingContext>,
    ) -> Option<PipelineId> {
        if let Some(hit_test_result) = &event.hit_test_result {
            return Some(hit_test_result.pipeline_id);
        }

        // If there's no hit test, send the event to either the hovered or focused browsing context,
        // depending on the event type.
        let browsing_context_id = if matches!(event.event.event, InputEvent::MouseLeftViewport(_)) {
            self.hovered_browsing_context_id
                .unwrap_or(self.focused_browsing_context_id)
        } else {
            self.focused_browsing_context_id
        };

        Some(browsing_contexts.get(&browsing_context_id)?.pipeline_id)
    }

    /// Forward the [`InputEvent`] to this [`ConstellationWebView`]. Returns false if
    /// the event could not be forwarded or true otherwise.
    pub(crate) fn forward_input_event(
        &mut self,
        event: ConstellationInputEvent,
        pipelines: &FxHashMap<PipelineId, Pipeline>,
        browsing_contexts: &FxHashMap<BrowsingContextId, BrowsingContext>,
    ) -> bool {
        let Some(pipeline_id) = self.target_pipeline_id_for_input_event(&event, browsing_contexts)
        else {
            warn!("Unknown pipeline for input event. Ignoring.");
            return false;
        };
        let Some(pipeline) = pipelines.get(&pipeline_id) else {
            warn!("Unknown pipeline id {pipeline_id:?} for input event. Ignoring.");
            return false;
        };

        let mut update_hovered_browsing_context =
            |newly_hovered_browsing_context_id, focus_moving_to_another_iframe: bool| {
                let old_hovered_context_id = std::mem::replace(
                    &mut self.hovered_browsing_context_id,
                    newly_hovered_browsing_context_id,
                );
                if old_hovered_context_id == newly_hovered_browsing_context_id {
                    return;
                }
                let Some(old_hovered_context_id) = old_hovered_context_id else {
                    return;
                };
                let Some(pipeline) = browsing_contexts
                    .get(&old_hovered_context_id)
                    .and_then(|browsing_context| pipelines.get(&browsing_context.pipeline_id))
                else {
                    return;
                };

                let mut synthetic_mouse_leave_event = event.clone();
                synthetic_mouse_leave_event.event.event =
                    InputEvent::MouseLeftViewport(MouseLeftViewportEvent {
                        focus_moving_to_another_iframe,
                    });

                let _ = pipeline
                    .event_loop
                    .send(ScriptThreadMessage::SendInputEvent(
                        self.webview_id,
                        pipeline.id,
                        synthetic_mouse_leave_event,
                    ));
            };

        if let InputEvent::MouseLeftViewport(_) = &event.event.event {
            update_hovered_browsing_context(None, false);
            return true;
        }

        if let InputEvent::MouseMove(_) = &event.event.event {
            update_hovered_browsing_context(Some(pipeline.browsing_context_id), true);
        }

        let gesture = match &event.event.event {
            InputEvent::EditingAction(action) => Some(*action),
            InputEvent::Keyboard(key) => {
                embedder_traits::ClipboardAction::from_keyboard(&key.event)
            },
            _ => None,
        };
        if let Some(action) = gesture &&
            self.focused_browsing_context_id == pipeline.browsing_context_id
        {
            self.authorize_clipboard_gesture(pipeline.id, action);
        }
        let result = pipeline
            .event_loop
            .send(ScriptThreadMessage::SendInputEvent(
                self.webview_id,
                pipeline.id,
                event,
            ));
        if result.is_err() && gesture.is_some() {
            self.clipboard_gesture = None;
        }
        result.is_ok()
    }

    pub(crate) fn close_browsing_context(&mut self, browsing_context_id: BrowsingContextId) {
        self.take_pending_viewport_details(&browsing_context_id);
        self.session_history
            .remove_entries_for_browsing_context(browsing_context_id);
    }

    /// If there is an ongoing history traversal request that is waiting on documents to
    /// reload, check to see if none of its pipelines are awaiting activation. If that's the
    /// case unset the ongoing request and return it.
    pub(crate) fn maybe_finish_ongoing_session_history_traversal_request(
        &mut self,
    ) -> Option<SessionHistoryTraversalRequest> {
        let ongoing_history_traversal_request = self.ongoing_history_traversal_request.as_mut()?;

        let pipelines_with_pending_changes = self
            .pending_changes
            .iter()
            .map(|change| change.new_pipeline_id)
            .collect::<FxHashSet<_>>();
        ongoing_history_traversal_request
            .pipelines_awaiting_activation
            .retain(|pipeline_id| pipelines_with_pending_changes.contains(pipeline_id));

        if !ongoing_history_traversal_request
            .pipelines_awaiting_activation
            .is_empty()
        {
            return None;
        }
        Some(
            self.ongoing_history_traversal_request
                .take()
                .expect("Guaranteed above")
                .traversal_request,
        )
    }

    pub(crate) fn has_pending_change(&self) -> bool {
        !self.pending_changes.is_empty()
    }

    /// Whether a navigation is in flight in this [`ConstellationWebView`] that will
    /// report its own end: a queued or ongoing history traversal,
    /// or a `top_level_pipeline` has not finished loading,
    /// or a top-level pending change.
    pub(crate) fn is_navigating(&self, top_level_pipeline: Option<&Pipeline>) -> bool {
        let top_level_browsing_context_id = BrowsingContextId::from(self.webview_id);
        !self.session_history_traversal_request_queue.is_empty() ||
            self.ongoing_history_traversal_request.is_some() ||
            top_level_pipeline.is_some_and(|pipeline| !pipeline.load_finished) ||
            self.pending_changes
                .iter()
                .any(|change| change.browsing_context_id == top_level_browsing_context_id)
    }

    pub(crate) fn pipeline_is_pending(&self, pipeline_id: PipelineId) -> bool {
        self.pending_changes
            .iter()
            .any(|pending_change| pending_change.new_pipeline_id == pipeline_id)
    }

    pub(crate) fn add_pending_change(&mut self, change: SessionHistoryChange) {
        debug!(
            "adding pending session history change with {}",
            if change.replace.is_some() {
                "replacement"
            } else {
                "no replacement"
            },
        );
        self.pending_changes.push(change);
    }

    pub(crate) fn remove_pending_change_for_pipeline(
        &mut self,
        pipeline_id: PipelineId,
    ) -> Option<SessionHistoryChange> {
        let pending_index = self
            .pending_changes
            .iter()
            .rposition(|change| change.new_pipeline_id == pipeline_id)?;
        Some(self.pending_changes.swap_remove(pending_index))
    }

    pub(crate) fn remove_pending_changes_for_browsing_context_id(
        &mut self,
        browsing_context_id: BrowsingContextId,
    ) -> Vec<SessionHistoryChange> {
        self.pending_changes
            .extract_if(.., |change| {
                change.browsing_context_id == browsing_context_id
            })
            .collect()
    }

    #[servo_tracing::instrument(skip_all)]
    pub(crate) fn handle_screenshot_readiness_request(
        &mut self,
        browsing_contexts: &FxHashMap<BrowsingContextId, BrowsingContext>,
        pipelines: &FxHashMap<PipelineId, Pipeline>,
    ) {
        self.screenshot_readiness_requests
            .push(ScreenshotReadinessRequest {
                pipeline_states: Default::default(),
                state: Default::default(),
            });
        self.send_screenshot_readiness_requests_to_pipelines(browsing_contexts, pipelines);
    }

    pub(crate) fn send_screenshot_readiness_requests_to_pipelines(
        &mut self,
        browsing_contexts: &FxHashMap<BrowsingContextId, BrowsingContext>,
        pipelines: &FxHashMap<PipelineId, Pipeline>,
    ) {
        // If there are pending loads, wait for those to complete.
        if self.has_pending_change() {
            return;
        }

        for screenshot_request in self.screenshot_readiness_requests.iter_mut() {
            // Ignore this request if it is not pending.
            if screenshot_request.state != ScreenshotRequestState::Pending {
                continue;
            }

            screenshot_request.pipeline_states = FullyActiveBrowsingContextsIterator::new(
                self.webview_id.into(),
                browsing_contexts,
                pipelines,
            )
            .filter_map(|browsing_context| {
                let pipeline_id = browsing_context.pipeline_id;
                let Some(pipeline) = pipelines.get(&pipeline_id) else {
                    // This can happen while Servo is shutting down, so just ignore it for now.
                    return None;
                };
                // If the rectangle for this BrowsingContext is zero, it will never be
                // painted. In this case, don't query screenshot readiness as it won't
                // contribute to the final output image.
                if browsing_context.viewport_details.size == Size2D::zero() {
                    return None;
                }
                let _ = pipeline
                    .event_loop
                    .send(ScriptThreadMessage::RequestScreenshotReadiness(
                        pipeline.webview_id,
                        pipeline_id,
                    ));
                Some((pipeline_id, None))
            })
            .collect();
            screenshot_request.state = ScreenshotRequestState::WaitingOnScript;
        }
    }

    #[servo_tracing::instrument(skip_all)]
    pub(crate) fn handle_screenshot_readiness_response(
        &mut self,
        updated_pipeline_id: PipelineId,
        response: ScreenshotReadinessResponse,
        paint_proxy: &PaintProxy,
    ) {
        if self.screenshot_readiness_requests.is_empty() {
            return;
        }

        self.screenshot_readiness_requests
            .retain_mut(|screenshot_request| {
                if screenshot_request.state != ScreenshotRequestState::WaitingOnScript {
                    return true;
                }

                let mut has_pending_pipeline = false;
                screenshot_request
                    .pipeline_states
                    .retain(|pipeline_id, state| {
                        if *pipeline_id != updated_pipeline_id {
                            has_pending_pipeline |= state.is_none();
                            return true;
                        }
                        match response {
                            ScreenshotReadinessResponse::Ready(epoch) => {
                                *state = Some(epoch);
                                true
                            },
                            ScreenshotReadinessResponse::NoLongerActive => false,
                        }
                    });

                if has_pending_pipeline {
                    return true;
                }

                let pipelines_and_epochs = screenshot_request
                    .pipeline_states
                    .iter()
                    .map(|(pipeline_id, epoch)| {
                        (
                            *pipeline_id,
                            epoch.expect("Should have an epoch when pipeline is ready."),
                        )
                    })
                    .collect();
                paint_proxy.send(PaintMessage::ScreenshotReadinessReponse(
                    self.webview_id,
                    pipelines_and_epochs,
                ));

                false
            });
    }

    pub(crate) fn add_viewport_details(
        &mut self,
        browsing_context_id: BrowsingContextId,
        viewport_details: ViewportDetails,
    ) {
        self.pending_viewport_details
            .insert(browsing_context_id, viewport_details);
    }

    pub(crate) fn take_pending_viewport_details(
        &mut self,
        browsing_context_id: &BrowsingContextId,
    ) -> Option<ViewportDetails> {
        self.pending_viewport_details.remove(browsing_context_id)
    }
}

/// A [`HistoryTraversalRequest`] that is in progress because it is waiting
/// for documents that need reloading.
pub(crate) struct OngoingHistoryTraversalRequest {
    /// The [`HistoryTraversalRequest`] that spawned this series of navigations.
    pub traversal_request: SessionHistoryTraversalRequest,
    /// The ids of all the `Pipeline`s that needed reloading for this traversal.
    /// Multiple pipelines can be traversed if the top-level document contained
    /// `<iframe>`s / browsing contexts. The traversal is only done when all of
    /// the pipelines are ready or have failed to load.
    pub pipelines_awaiting_activation: FxHashSet<PipelineId>,
}

#[cfg(test)]
mod document_access_tests {
    use embedder_traits::{ClipboardAccessError, ClipboardTextRequest};
    use servo_base::generic_channel::{GenericCallback, GenericReceiver};
    use servo_base::id::{Index, TEST_PIPELINE_ID, TEST_WEBVIEW_ID};

    use super::*;

    fn view() -> ConstellationWebView {
        let mut view = ConstellationWebView::new(
            TEST_WEBVIEW_ID,
            Default::default(),
            TEST_WEBVIEW_ID.into(),
            None,
        );
        view.active_top_level_pipeline_id = Some(TEST_PIPELINE_ID);
        view
    }

    fn read() -> (
        ClipboardTextRequest,
        GenericReceiver<Result<String, ClipboardAccessError>>,
    ) {
        let (callback, receiver) = GenericCallback::new_blocking().expect("create test callback");
        (ClipboardTextRequest::Read(callback), receiver)
    }

    #[test]
    fn capture_prompts_are_single_and_revoke_on_focus_change() {
        let mut view = view();
        let first = view
            .reserve_document_permission()
            .expect("reserve document permission");
        assert!(view.reserve_document_permission().is_none());
        view.set_has_system_focus(false);
        assert!(!first.load(Ordering::Acquire));
        view.set_has_system_focus(true);
        let next = view
            .reserve_document_permission()
            .expect("reserve document permission");
        assert!(next.swap(false, Ordering::AcqRel));
        let third = view
            .reserve_document_permission()
            .expect("reserve document permission");
        view.revoke_document_access();
        assert!(!third.load(Ordering::Acquire));
    }

    #[test]
    fn network_consent_is_shared_only_for_the_same_document_and_destination() {
        let mut view = view();
        let key = crate::local_network::SitePermission {
            peers: vec!["127.0.0.1:8000".parse().expect("valid loopback address")],
            pipeline: TEST_PIPELINE_ID,
            source: servo_url::ServoUrl::parse("https://shop.example")
                .expect("valid test URL")
                .origin(),
            destination: servo_url::ServoUrl::parse("http://127.0.0.1:8000")
                .expect("valid test URL")
                .origin(),
            proxy_dns: false,
        };
        let (tx, mut first) = tokio::sync::oneshot::channel();
        let token = view
            .local_network
            .request(key.clone(), tx)
            .expect("new address requires a permission decision");
        let (tx, mut second) = tokio::sync::oneshot::channel();
        assert!(view.local_network.request(key.clone(), tx).is_none());
        view.local_network.resolve(&token, true);
        assert!(
            first.try_recv().expect("receive queued decision") &&
                second.try_recv().expect("receive queued decision")
        );
        let (tx, mut cached) = tokio::sync::oneshot::channel();
        assert!(view.local_network.request(key.clone(), tx).is_none());
        assert!(cached.try_recv().expect("receive queued decision"));
        let changed_address = crate::local_network::SitePermission {
            peers: vec!["127.0.0.2:8000".parse().expect("valid loopback address")],
            ..key.clone()
        };
        let (tx, mut changed) = tokio::sync::oneshot::channel();
        let next = view
            .local_network
            .request(changed_address, tx)
            .expect("new address requires a permission decision");
        view.local_network.resolve(&next, false);
        assert!(!changed.try_recv().expect("receive queued decision"));
        let different = crate::local_network::SitePermission {
            peers: vec!["127.0.0.1:8001".parse().expect("valid loopback address")],
            destination: servo_url::ServoUrl::parse("http://127.0.0.1:8001")
                .expect("valid test URL")
                .origin(),
            ..key.clone()
        };
        let (tx, mut denied) = tokio::sync::oneshot::channel();
        let other = view
            .local_network
            .request(different, tx)
            .expect("new address requires a permission decision");
        view.local_network.resolve(&other, false);
        assert!(!denied.try_recv().expect("receive queued decision"));
        view.revoke_document_access();
        let (tx, mut stale) = tokio::sync::oneshot::channel();
        let pending = view
            .local_network
            .request(key.clone(), tx)
            .expect("new address requires a permission decision");
        view.set_has_system_focus(false);
        view.local_network.resolve(&pending, true);
        assert!(stale.try_recv().is_err());
        view.set_has_system_focus(true);
        let (tx, _new_receiver) = tokio::sync::oneshot::channel();
        assert!(view.local_network.request(key, tx).is_some());
    }

    #[test]
    fn file_picker_grant_belongs_to_the_live_control() {
        use embedder_traits::{
            EmbedderControlId, FilePickerRequest, FileSelectionSource, FileSelectionToken,
        };
        let mut view = view();
        let id = EmbedderControlId {
            webview_id: TEST_WEBVIEW_ID,
            pipeline_id: TEST_PIPELINE_ID,
            index: Epoch(7),
        };
        let request = || FilePickerRequest {
            origin: servo_url::ServoUrl::parse("https://files.example")
                .expect("valid test URL")
                .origin(),
            current_paths: vec![],
            filter_patterns: vec![],
            allow_select_multiple: false,
            selection_source: FileSelectionSource::Native,
            select_directory: false,
        };
        let token = view.begin_file_picker(id, request());
        assert!(
            view.confirm_file_picker(
                EmbedderControlId {
                    index: Epoch(8),
                    ..id
                },
                token
            )
            .is_none()
        );
        assert!(
            view.confirm_file_picker(id, FileSelectionToken::new_v4())
                .is_none()
        );
        view.set_has_system_focus(false);
        let (_, active) = view
            .confirm_file_picker(id, token)
            .expect("current file picker token");
        assert!(active.load(Ordering::Acquire));
        assert!(view.confirm_file_picker(id, token).is_none());
        let next = view.begin_file_picker(id, request());
        assert!(!active.load(Ordering::Acquire));
        view.retire_file_access(TEST_PIPELINE_ID);
        assert!(view.confirm_file_picker(id, next).is_none());
        let next = view.begin_file_picker(id, request());
        let (_, active) = view
            .confirm_file_picker(id, next)
            .expect("current file picker token");
        view.set_hidden(true);
        assert!(!active.load(Ordering::Acquire));
    }

    #[test]
    fn webdriver_file_grant_is_single_use_and_document_bound() {
        use embedder_traits::FileSelectionToken;
        let mut view = view();
        let mut other = TEST_PIPELINE_ID;
        other.index = Index::new(213).expect("nonzero test index");
        let path = std::env::temp_dir().join("sample.txt");
        let text = path.to_str().expect("UTF-8 fixture path");
        let token = view
            .prepare_webdriver_files(TEST_PIPELINE_ID, text)
            .expect("issue file grant for the fixture");
        assert!(view.claim_webdriver_files(other, token).is_none());
        assert!(
            view.claim_webdriver_files(TEST_PIPELINE_ID, FileSelectionToken::new_v4())
                .is_none()
        );
        assert_eq!(
            view.claim_webdriver_files(TEST_PIPELINE_ID, token),
            Some(vec![path.clone()])
        );
        assert!(
            view.claim_webdriver_files(TEST_PIPELINE_ID, token)
                .is_none()
        );
        let token = view
            .prepare_webdriver_files(TEST_PIPELINE_ID, text)
            .expect("issue file grant for the fixture");
        assert!(
            view.prepare_webdriver_files(TEST_PIPELINE_ID, "ordinary text")
                .is_none()
        );
        assert!(
            view.claim_webdriver_files(TEST_PIPELINE_ID, token)
                .is_none()
        );
        let token = view
            .prepare_webdriver_files(TEST_PIPELINE_ID, text)
            .expect("issue file grant for the fixture");
        view.webdriver_files
            .as_mut()
            .expect("pending file grant")
            .issued -= Duration::from_secs(31);
        assert!(
            view.claim_webdriver_files(TEST_PIPELINE_ID, token)
                .is_none()
        );
        let token = view
            .prepare_webdriver_files(TEST_PIPELINE_ID, text)
            .expect("issue file grant for the fixture");
        view.revoke_document_access();
        assert!(
            view.claim_webdriver_files(TEST_PIPELINE_ID, token)
                .is_none()
        );
    }

    #[test]
    fn clipboard_approval_identifies_exactly_one_request() -> Result<(), &'static str> {
        let mut view = view();
        let (request, response) = read();
        let origin = "https://clipboard.example".to_owned();
        let token = view
            .reserve_clipboard(TEST_PIPELINE_ID, origin.clone(), request)
            .expect("reserve clipboard request");
        let (duplicate, denied) = read();
        assert!(
            view.reserve_clipboard(TEST_PIPELINE_ID, origin.clone(), duplicate)
                .is_none()
        );
        assert!(matches!(
            denied.try_recv(),
            Ok(Err(ClipboardAccessError::NotAllowed))
        ));
        assert!(view.take_clipboard(&Arc::new(())).is_none());
        let (pipeline, requesting_origin, request) = view
            .take_clipboard(&token)
            .expect("take the approved clipboard request");
        assert_eq!((pipeline, &requesting_origin), (TEST_PIPELINE_ID, &origin));
        let ClipboardTextRequest::Read(callback) = request else {
            return Err("expected read");
        };
        callback
            .send(Ok("sample".into()))
            .expect("deliver clipboard reply");
        assert!(matches!(response.try_recv(), Ok(Ok(text)) if text == "sample"));
        assert!(view.take_clipboard(&token).is_none());
        Ok(())
    }

    #[test]
    fn clipboard_edit_requires_matching_unexpired_gesture() {
        use embedder_traits::{ClipboardAction, ClipboardEdit};
        let mut view = view();
        let write = ClipboardEdit::Write("sample".into());
        let mut other = TEST_PIPELINE_ID;
        other.index = Index::new(203).expect("nonzero test index");
        let now = Instant::now;
        assert!(!view.claim_clipboard_gesture(TEST_PIPELINE_ID, &write, now()));
        view.authorize_clipboard_gesture(TEST_PIPELINE_ID, ClipboardAction::Copy);
        assert!(!view.claim_clipboard_gesture(other, &write, now()));
        let (reply, _receiver) = GenericCallback::new_blocking().expect("create test callback");
        let read = ClipboardEdit::Read(reply);
        assert!(!view.claim_clipboard_gesture(TEST_PIPELINE_ID, &read, now()));
        assert!(view.claim_clipboard_gesture(TEST_PIPELINE_ID, &write, now()));
        assert!(!view.claim_clipboard_gesture(TEST_PIPELINE_ID, &write, now()));
        view.authorize_clipboard_gesture(TEST_PIPELINE_ID, ClipboardAction::Paste);
        assert!(!view.claim_clipboard_gesture(
            TEST_PIPELINE_ID,
            &read,
            now() + Duration::from_secs(5)
        ));
        view.authorize_clipboard_gesture(TEST_PIPELINE_ID, ClipboardAction::Paste);
        let dispatched = view.clipboard_epoch();
        view.set_has_system_focus(false);
        view.set_has_system_focus(true);
        assert!(!dispatched.load(Ordering::Acquire));
        assert!(!view.claim_clipboard_gesture(TEST_PIPELINE_ID, &read, now()));
        view.authorize_clipboard_gesture(TEST_PIPELINE_ID, ClipboardAction::Paste);
        assert!(view.claim_clipboard_gesture(TEST_PIPELINE_ID, &read, now()));
    }

    #[test]
    fn clipboard_focus_and_visibility_changes_revoke_pending_requests() {
        let origin = "https://clipboard.example".to_owned();
        for action in 0..3 {
            let mut view = view();
            let (request, denied) = read();
            let token = view
                .reserve_clipboard(TEST_PIPELINE_ID, origin.clone(), request)
                .expect("reserve clipboard request");
            match action {
                0 => {
                    view.set_has_system_focus(false);
                },
                1 => {
                    view.set_hidden(true);
                },
                _ => {
                    let mut child = BrowsingContextId::from(TEST_WEBVIEW_ID);
                    child.index = Index::new(302).expect("nonzero test index");
                    view.set_focused_context(child);
                },
            }
            assert!(!view.accepts_foreground_request(TEST_PIPELINE_ID));
            assert!(matches!(
                denied.try_recv(),
                Ok(Err(ClipboardAccessError::NotAllowed))
            ));
            view.set_has_system_focus(true);
            view.set_hidden(false);
            view.set_focused_context(TEST_WEBVIEW_ID.into());
            let (replacement, _) = read();
            let replacement_token = view
                .reserve_clipboard(TEST_PIPELINE_ID, origin.clone(), replacement)
                .expect("reserve clipboard request");
            assert!(view.take_clipboard(&token).is_none());
            assert!(view.take_clipboard(&replacement_token).is_some());
        }
    }
}
