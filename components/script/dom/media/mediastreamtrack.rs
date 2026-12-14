/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use script_bindings::reflector::reflect_dom_object;
use servo_media::streams::MediaStreamType;
use servo_media::streams::registry::MediaStreamId;

use crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::MediaStreamTrackMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
pub(crate) struct MediaStreamTrack {
    eventtarget: EventTarget,
    #[no_trace]
    #[ignore_malloc_size_of = "Shared backend capture source"]
    capture: std::cell::RefCell<Option<servo_media::streams::CaptureTrack>>,
    stopped: std::cell::Cell<bool>,
    track_id: [u8; 16],
    #[no_trace]
    id: MediaStreamId,
    #[no_trace]
    ty: MediaStreamType,
}

impl MediaStreamTrack {
    pub(crate) fn new_inherited(id: MediaStreamId, ty: MediaStreamType) -> MediaStreamTrack {
        MediaStreamTrack {
            eventtarget: EventTarget::new_inherited(),
            id,
            capture: Default::default(),
            stopped: Default::default(),
            track_id: *uuid::Uuid::new_v4().as_bytes(),
            ty,
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        id: MediaStreamId,
        ty: MediaStreamType,
    ) -> DomRoot<MediaStreamTrack> {
        reflect_dom_object(
            cx,
            Box::new(MediaStreamTrack::new_inherited(id, ty)),
            global,
        )
    }

    pub(crate) fn for_capture(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        source: std::sync::Arc<servo_media::streams::CaptureSource>,
        ty: MediaStreamType,
    ) -> DomRoot<MediaStreamTrack> {
        let track = Self::new(cx, global, source.id(), ty);
        track
            .capture
            .replace(Some(servo_media::streams::CaptureTrack::new(source)));
        track
    }

    pub(crate) fn ended(&self) -> bool {
        self.stopped.get() ||
            self.capture
                .borrow()
                .as_ref()
                .is_some_and(servo_media::streams::CaptureTrack::ended)
    }

    pub(crate) fn id(&self) -> MediaStreamId {
        self.id
    }

    pub(crate) fn ty(&self) -> MediaStreamType {
        self.ty
    }
}

impl MediaStreamTrackMethods<crate::DomTypeHolder> for MediaStreamTrack {
    fn Stop(&self) {
        self.stopped.set(true);
        if let Some(capture) = self.capture.borrow().as_ref() {
            capture.stop();
        }
    }

    fn ReadyState(
        &self,
    ) -> crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::MediaStreamTrackState
    {
        use crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::MediaStreamTrackState;
        if self.ended() {
            MediaStreamTrackState::Ended
        } else {
            MediaStreamTrackState::Live
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-kind>
    fn Kind(&self) -> DOMString {
        match self.ty {
            MediaStreamType::Video => DOMString::from_static("video"),
            MediaStreamType::Audio => DOMString::from_static("audio"),
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-id>
    fn Id(&self) -> DOMString {
        uuid::Uuid::from_bytes(self.track_id).to_string().into()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-clone>
    fn Clone(&self, cx: &mut js::context::JSContext) -> DomRoot<MediaStreamTrack> {
        let track = MediaStreamTrack::new(cx, &self.global(), self.id, self.ty);
        track.capture.replace(self.capture.borrow().clone());
        track.stopped.set(self.stopped.get());
        track
    }
}
