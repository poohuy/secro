/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

pub extern crate servo_media_audio as audio;
pub extern crate servo_media_player as player;
pub extern crate servo_media_streams as streams;
pub extern crate servo_media_traits as traits;
pub extern crate servo_media_webrtc as webrtc;

use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use audio::context::{AudioContext, AudioContextOptions};
use audio::sink::AudioSinkError;
use player::audio::AudioRenderer;
use player::context::PlayerGLContext;
use player::video::VideoFrameRenderer;
use player::{Player, PlayerEvent, StreamType};
use servo_base::generic_channel::GenericCallback;
use streams::capture::MediaTrackConstraintSet;
use streams::device_monitor::MediaDeviceMonitor;
use streams::registry::MediaStreamId;
use streams::{MediaOutput, MediaSocket, MediaStreamType};
pub use traits::*;
use webrtc::{WebRtcController, WebRtcSignaller};

mod fallback_backend;
use fallback_backend::FallbackBackend;

pub struct ServoMedia(Box<dyn Backend>);

static INSTANCE: OnceLock<Arc<ServoMedia>> = OnceLock::new();

pub trait BackendInit {
    fn init() -> Box<dyn Backend>;
}

pub trait BackendDeInit {
    fn deinit(&self) {}
}

pub trait Backend: Send + Sync {
    fn create_player(
        &self,
        id: &ClientContextId,
        stream_type: StreamType,
        sender: GenericCallback<PlayerEvent>,
        video_renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        audio_renderer: Option<Arc<Mutex<dyn AudioRenderer>>>,
        gl_context: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>>;
    fn create_audiostream(&self) -> MediaStreamId;
    fn create_videostream(&self) -> MediaStreamId;
    fn create_stream_output(&self) -> Box<dyn MediaOutput>;
    fn create_stream_and_socket(
        &self,
        ty: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId);
    fn create_audioinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId>;
    fn create_videoinput_stream(&self, set: MediaTrackConstraintSet) -> Option<MediaStreamId>;
    fn create_audio_context(
        &self,
        id: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError>;
    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController;
    fn can_play_type(&self, media_type: &str) -> SupportsMediaType;
    fn set_capture_mocking(&self, _mock: bool) {}
    /// Allow muting/unmuting the media instances associated with the given client context identifier.
    /// Backend implementations are responsible for keeping a match between client contexts
    /// and the media instances created for these contexts.
    /// The client context identifier is currently an abstraction of Servo's PipelineId.
    fn mute(&self, _id: &ClientContextId, _val: bool) {}
    /// Allow suspending the activity of all media instances associated with the given client
    /// context identifier.
    /// Note that suspending does not involve releasing any resources, so media playback can
    /// be restarted.
    /// Backend implementations are responsible for keeping a match between client contexts
    /// and the media instances created for these contexts.
    /// The client context identifier is currently an abstraction of Servo's PipelineId.
    fn suspend(&self, _id: &ClientContextId) {}
    /// Allow resuming the activity of all the media instances associated with the given client
    /// context identifier.
    /// Backend implementations are responsible for keeping a match between client contexts
    /// and the media instances created for these contexts.
    /// The client context identifier is currently an abstraction of Servo's PipelineId.
    fn resume(&self, _id: &ClientContextId) {}

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SupportsMediaType {
    Maybe,
    No,
    Probably,
}

impl ServoMedia {
    pub fn init<B: BackendInit>() {
        Self::init_with_backend(|| B::init());
    }

    pub fn init_with_backend<F>(backend_factory: F)
    where
        F: FnOnce() -> Box<dyn Backend> + Send + 'static,
    {
        if INSTANCE.get().is_some() {
            log::warn!("ServoMedia is already initialized; ignoring duplicate initialization");
            return;
        }

        let spawn_result = thread::Builder::new()
            .name("ServoMediaInit".to_owned())
            .spawn(move || {
                let _panic_hook_guard =
                    servo_base::panic_hook::PanicHookSuppressionGuard::new();
                let initialized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let backend =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(backend_factory))
                            .unwrap_or_else(|_| {
                                log::error!(
                                    "Media backend initialization panicked; using fail-closed fallback backend"
                                );
                                Box::new(FallbackBackend)
                            });
                    INSTANCE.get_or_init(|| Arc::new(ServoMedia(backend)));
                }));
                if initialized.is_err() {
                    log::error!(
                        "Media backend initialization failed after panic; using fail-closed fallback backend"
                    );
                    INSTANCE.get_or_init(|| Arc::new(ServoMedia(Box::new(FallbackBackend))));
                }
            });
        if let Err(error) = spawn_result {
            log::error!(
                "Failed to start media backend initialization thread: {error}; using fail-closed fallback backend"
            );
            INSTANCE.get_or_init(|| Arc::new(ServoMedia(Box::new(FallbackBackend))));
        }
    }

    pub fn get() -> Arc<ServoMedia> {
        INSTANCE.wait().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panicking_backend_initialization_falls_back_without_hanging() {
        ServoMedia::init_with_backend(|| -> Box<dyn Backend> {
            panic!("test media backend panic");
        });
        let media = ServoMedia::get();
        assert_eq!(media.can_play_type("video/mp4"), SupportsMediaType::No);
    }
}

impl Deref for ServoMedia {
    type Target = dyn Backend + 'static;
    fn deref(&self) -> &(dyn Backend + 'static) {
        &*self.0
    }
}
