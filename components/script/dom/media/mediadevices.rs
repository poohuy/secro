/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Weak};

use dom_struct::dom_struct;
use embedder_traits::{AllowOrDeny, CaptureInputs};
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::GenericCallback;
use servo_media::ServoMedia;
use servo_media::streams::capture::{Constrain, ConstrainRange, MediaTrackConstraintSet};
use servo_media::streams::device_monitor::MediaDeviceKind;
use servo_media::streams::{CaptureSource, MediaStreamType};
use sha2::{Digest, Sha256};

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::MediaDevicesBinding::{
    MediaDevicesMethods, MediaStreamConstraints,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::{
    BooleanOrMediaTrackConstraints, ClampedUnsignedLongOrConstrainULongRange as ConstrainULong,
    DoubleOrConstrainDoubleRange as ConstrainDouble,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::Document;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::mediadeviceinfo::MediaDeviceInfo;
use crate::dom::media::mediastream::MediaStream;
use crate::dom::media::mediastreamtrack::MediaStreamTrack;
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct MediaDevices {
    eventtarget: EventTarget,
    document: Dom<Document>,
    #[no_trace]
    #[ignore_malloc_size_of = "Weak references to media backend leases"]
    sources: std::cell::RefCell<Vec<(MediaStreamType, Weak<CaptureSource>)>>,
    id_salt: [u8; 16],
}

impl MediaDevices {
    pub(crate) fn new_inherited(document: &Document) -> MediaDevices {
        MediaDevices {
            eventtarget: EventTarget::new_inherited(),
            document: Dom::from_ref(document),
            sources: Default::default(),
            id_salt: *uuid::Uuid::new_v4().as_bytes(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<MediaDevices> {
        reflect_dom_object(
            cx,
            Box::new(MediaDevices::new_inherited(&global.as_window().Document())),
            global,
        )
    }
}

impl MediaDevices {
    fn current_document(&self) -> bool {
        let global = self.global();
        let window = global.as_window();
        global.is_secure_context() &&
            global.origin().is_tuple() &&
            window.is_top_level() &&
            self.document == &*window.Document() &&
            self.document.is_fully_active() &&
            self.document.HasFocus()
    }

    pub(crate) fn stop_capture(&self) {
        for (_, source) in self.sources.take() {
            if let Some(source) = source.upgrade() {
                source.stop();
            }
        }
    }

    fn finish_capture(
        &self,
        cx: &mut JSContext,
        p: &RootedPromise,
        audio: Option<MediaTrackConstraintSet>,
        video: Option<MediaTrackConstraintSet>,
        decision: AllowOrDeny,
    ) {
        if !matches!(decision, AllowOrDeny::Allow) || !self.current_document() {
            p.reject_error(cx, Error::NotAllowed(None));
            return;
        }
        let media = ServoMedia::get();
        let mut opened = Vec::new();
        for (ty, set) in [
            (MediaStreamType::Audio, audio),
            (MediaStreamType::Video, video),
        ] {
            let Some(set) = set else { continue };
            let id = match ty {
                MediaStreamType::Audio => media.create_audioinput_stream(set),
                MediaStreamType::Video => media.create_videoinput_stream(set),
            };
            let Some(id) = id else {
                p.reject_error(cx, Error::NotFound(None));
                return;
            };
            opened.push((ty, Arc::new(CaptureSource::new(id))));
        }
        let global = self.global();
        let stream = MediaStream::new(cx, &global);
        self.sources
            .borrow_mut()
            .retain(|(_, source)| source.strong_count() > 0);
        for (ty, source) in opened {
            self.sources
                .borrow_mut()
                .push((ty, Arc::downgrade(&source)));
            let track = MediaStreamTrack::for_capture(cx, &global, source, ty);
            stream.add_track(&track);
        }
        p.resolve_native(cx, &stream);
    }
}

fn scoped_device_id(salt: &[u8; 16], kind: MediaDeviceKind, backend: &str) -> String {
    let kind = match kind {
        MediaDeviceKind::AudioInput => 0,
        MediaDeviceKind::VideoInput => 1,
        MediaDeviceKind::AudioOutput => 2,
    };
    let digest = Sha256::new()
        .chain_update(salt)
        .chain_update([kind])
        .chain_update((backend.len() as u64).to_be_bytes())
        .chain_update(backend.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Uuid::from_bytes(bytes).to_string()
}

impl MediaDevicesMethods<crate::DomTypeHolder> for MediaDevices {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-getusermedia>
    fn GetUserMedia(
        &self,
        cx: &mut CurrentRealm,
        constraints: &MediaStreamConstraints,
    ) -> RootedPromise {
        let p = Promise::new_in_realm(cx);
        let audio = convert_constraints(&constraints.audio);
        let video = convert_constraints(&constraints.video);
        let Some(inputs) = CaptureInputs::from_requested(audio.is_some(), video.is_some()) else {
            p.reject_error(cx, Error::Type(c"Request at least one input".to_owned()));
            return p;
        };
        if !self.current_document() {
            p.reject_error(cx, Error::NotAllowed(None));
            return p;
        }
        let global = self.global();
        let tasks = global
            .task_manager()
            .media_element_task_source()
            .to_sendable();
        let owner = Trusted::new(self);
        let promise = TrustedPromise::from(&p);
        if let Ok(reply) = GenericCallback::new_once(move |result| {
            tasks.queue(task!(media_capture_permission: move |cx| {
                let p=promise.root(cx);
                owner.root().finish_capture(cx,&p,audio,video,result.unwrap_or(AllowOrDeny::Deny));
            }));
        }) {
            let _ = global.script_to_constellation_chan().send(
                servo_constellation_traits::ScriptToConstellationMessage::RequestMediaCapture(
                    inputs, reply,
                ),
            );
        }
        p
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-enumeratedevices>
    fn EnumerateDevices(&self, cx: &mut JSContext) -> RootedPromise {
        // Step 1.
        let mut realm = CurrentRealm::assert(cx);
        let p = Promise::new_in_realm(&mut realm);

        if !self.current_document() {
            p.reject_error(cx, Error::NotAllowed(None));
            return p;
        }
        let mut permitted = Vec::new();
        for (ty, source) in self.sources.borrow().iter() {
            if source.upgrade().is_some_and(|source| source.is_active()) {
                permitted.push(*ty);
            }
        }
        let mut result = Vec::new();
        if !permitted.is_empty() &&
            let Some(devices) = ServoMedia::get().get_device_monitor().enumerate_devices()
        {
            for device in devices {
                let kind = match device.kind {
                    MediaDeviceKind::AudioInput => MediaStreamType::Audio,
                    MediaDeviceKind::VideoInput => MediaStreamType::Video,
                    MediaDeviceKind::AudioOutput => continue,
                };
                if permitted.contains(&kind) {
                    let id = scoped_device_id(&self.id_salt, device.kind, &device.device_id);
                    result.push(MediaDeviceInfo::new(
                        cx,
                        &self.global(),
                        &id,
                        device.kind.convert(),
                        &device.label,
                        "",
                    ));
                }
            }
        }
        p.resolve_native(cx, &result);
        p
    }
}

fn convert_constraints(js: &BooleanOrMediaTrackConstraints) -> Option<MediaTrackConstraintSet> {
    match js {
        BooleanOrMediaTrackConstraints::Boolean(false) => None,
        BooleanOrMediaTrackConstraints::Boolean(true) => Some(Default::default()),
        BooleanOrMediaTrackConstraints::MediaTrackConstraints(c) => Some(MediaTrackConstraintSet {
            height: c.parent.height.as_ref().and_then(convert_culong),
            width: c.parent.width.as_ref().and_then(convert_culong),
            aspect: c.parent.aspectRatio.as_ref().and_then(convert_cdouble),
            frame_rate: c.parent.frameRate.as_ref().and_then(convert_cdouble),
            sample_rate: c.parent.sampleRate.as_ref().and_then(convert_culong),
        }),
    }
}

fn convert_culong(js: &ConstrainULong) -> Option<Constrain<u32>> {
    match js {
        ConstrainULong::ClampedUnsignedLong(val) => Some(Constrain::Value(*val)),
        ConstrainULong::ConstrainULongRange(range) => {
            if range.parent.min.is_some() || range.parent.max.is_some() {
                Some(Constrain::Range(ConstrainRange {
                    min: range.parent.min,
                    max: range.parent.max,
                    ideal: range.ideal,
                }))
            } else {
                range.exact.map(Constrain::Value)
            }
        },
    }
}

fn convert_cdouble(js: &ConstrainDouble) -> Option<Constrain<f64>> {
    match js {
        ConstrainDouble::Double(val) => Some(Constrain::Value(**val)),
        ConstrainDouble::ConstrainDoubleRange(range) => {
            if range.parent.min.is_some() || range.parent.max.is_some() {
                Some(Constrain::Range(ConstrainRange {
                    min: range.parent.min.map(|x| *x),
                    max: range.parent.max.map(|x| *x),
                    ideal: range.ideal.map(|x| *x),
                }))
            } else {
                range.exact.map(|exact| Constrain::Value(*exact))
            }
        },
    }
}

#[test]
fn device_id_changes_with_document_and_input_kind() {
    let id = scoped_device_id(&[1; 16], MediaDeviceKind::AudioInput, "sample");
    assert_eq!(
        id,
        scoped_device_id(&[1; 16], MediaDeviceKind::AudioInput, "sample")
    );
    assert_ne!(
        id,
        scoped_device_id(&[2; 16], MediaDeviceKind::AudioInput, "sample")
    );
    assert_ne!(
        id,
        scoped_device_id(&[1; 16], MediaDeviceKind::VideoInput, "sample")
    );
    assert!(!id.contains("sample"));
}
