/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use malloc_size_of_derive::MallocSizeOf;
use uuid::Uuid;

use super::MediaStream;

type RegisteredMediaStream = Arc<Mutex<dyn MediaStream>>;

static MEDIA_STREAMS_REGISTRY: LazyLock<Mutex<HashMap<MediaStreamId, RegisteredMediaStream>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy, Hash, Eq, PartialEq, MallocSizeOf)]
pub struct MediaStreamId(Uuid);
impl MediaStreamId {
    pub fn new() -> MediaStreamId {
        Self(Uuid::new_v4())
    }

    pub fn id(self) -> Uuid {
        self.0
    }
}

impl Default for MediaStreamId {
    fn default() -> Self {
        Self::new()
    }
}

pub fn register_stream(stream: Arc<Mutex<dyn MediaStream>>) -> MediaStreamId {
    let id = MediaStreamId::new();
    stream.lock().unwrap().set_id(id);
    MEDIA_STREAMS_REGISTRY.lock().unwrap().insert(id, stream);
    id
}

pub fn unregister_stream(stream: &MediaStreamId) {
    // Backends can unregister from Drop. Release the registry lock first.
    let removed = MEDIA_STREAMS_REGISTRY.lock().unwrap().remove(stream);
    drop(removed);
}

pub fn get_stream(stream: &MediaStreamId) -> Option<Arc<Mutex<dyn MediaStream>>> {
    MEDIA_STREAMS_REGISTRY.lock().unwrap().get(stream).cloned()
}

/// Shared by clones of a local capture track. A document can revoke the source
/// while another media consumer still holds a reference to its backend stream.
pub struct CaptureSource {
    id: MediaStreamId,
    active: std::sync::atomic::AtomicBool,
    live_tracks: std::sync::atomic::AtomicUsize,
}

impl CaptureSource {
    pub fn new(id: MediaStreamId) -> Self {
        Self {
            id,
            live_tracks: std::sync::atomic::AtomicUsize::new(0),
            active: std::sync::atomic::AtomicBool::new(true),
        }
    }

    pub fn id(&self) -> MediaStreamId {
        self.id
    }

    pub fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn stop(&self) {
        if !self.active.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let stream = get_stream(&self.id);
        if let Some(stream) = stream {
            stream.lock().unwrap().stop_capture();
        }
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        self.stop();
        unregister_stream(&self.id);
    }
}

/// One independently stoppable track on a shared camera or microphone.
pub struct CaptureTrack {
    source: Arc<CaptureSource>,
    ended: std::cell::Cell<bool>,
}

impl CaptureTrack {
    pub fn new(source: Arc<CaptureSource>) -> Self {
        let ended = !source.is_active();
        if !ended {
            source
                .live_tracks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Self {
            source,
            ended: std::cell::Cell::new(ended),
        }
    }

    pub fn ended(&self) -> bool {
        self.ended.get() || !self.source.is_active()
    }

    pub fn stop(&self) {
        if !self.ended.replace(true) &&
            self.source
                .live_tracks
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel) ==
                1
        {
            self.source.stop();
        }
    }
}

impl Clone for CaptureTrack {
    fn clone(&self) -> Self {
        if self.ended() {
            Self {
                source: self.source.clone(),
                ended: std::cell::Cell::new(true),
            }
        } else {
            Self::new(self.source.clone())
        }
    }
}

impl Drop for CaptureTrack {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
fn capture_stops_on_last_live_track_or_document_revocation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Input(Arc<AtomicUsize>);
    impl MediaStream for Input {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn set_id(&mut self, _: MediaStreamId) {}
        fn ty(&self) -> super::MediaStreamType {
            super::MediaStreamType::Audio
        }
        fn stop_capture(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    for revoke in [false, true] {
        let stops = Arc::new(AtomicUsize::new(0));
        let id = register_stream(Arc::new(Mutex::new(Input(stops.clone()))));
        let source = Arc::new(CaptureSource::new(id));
        let first = CaptureTrack::new(source.clone());
        let second = first.clone();
        first.stop();
        assert!(first.ended());
        assert!(!second.ended());
        assert!(first.clone().ended());
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        if revoke {
            source.stop();
            assert!(second.ended());
        } else {
            second.stop();
        }
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert!(get_stream(&id).is_some());
        drop((first, second, source));
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert!(get_stream(&id).is_none());
    }
}
