/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fail-closed media backend used when the configured backend panics while
//! initializing. It reports no supported media types and performs no decoding.

use std::any::Any;
use std::ops::Range;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use malloc_size_of_derive::MallocSizeOf;
use servo_base::generic_channel::GenericCallback;

use crate::audio::block::Chunk;
use crate::audio::context::AudioContextOptions;
use crate::audio::decoder::{AudioDecoder, AudioDecoderCallbacks, AudioDecoderOptions};
use crate::audio::render_thread::AudioRenderThreadMsg;
use crate::audio::sink::{AudioSink, AudioSinkError};
use crate::audio::{AudioBackend, AudioStreamReader};
use crate::player::context::PlayerGLContext;
use crate::player::{Player, PlayerError, PlayerEvent, StreamType, audio, video};
use crate::streams::capture::MediaTrackConstraintSet;
use crate::streams::device_monitor::{MediaDeviceInfo, MediaDeviceMonitor};
use crate::streams::registry::{MediaStreamId, register_stream, unregister_stream};
use crate::streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};
use crate::traits::{ClientContextId, MediaInstance, MediaInstanceError};
use crate::webrtc::{
    BundlePolicy, DataChannelId, DataChannelInit, DataChannelMessage, IceCandidate,
    SessionDescription, WebRtcBackend, WebRtcController, WebRtcControllerBackend,
    WebRtcDataChannelResult, WebRtcResult, WebRtcSignaller, thread,
};
use crate::{Backend, SupportsMediaType};

pub(crate) struct FallbackBackend;

impl Backend for FallbackBackend {
    fn create_audiostream(&self) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(FallbackMediaStream {
            id: MediaStreamId::new(),
        })))
    }

    fn create_videostream(&self) -> MediaStreamId {
        register_stream(Arc::new(Mutex::new(FallbackMediaStream {
            id: MediaStreamId::new(),
        })))
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        Box::new(FallbackMediaOutput)
    }

    fn create_audioinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        None
    }

    fn create_stream_and_socket(
        &self,
        _: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let id = register_stream(Arc::new(Mutex::new(FallbackMediaStream {
            id: MediaStreamId::new(),
        })));
        (Box::new(FallbackSocket), id)
    }

    fn create_videoinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        None
    }

    fn create_player(
        &self,
        _id: &ClientContextId,
        _: StreamType,
        _: GenericCallback<PlayerEvent>,
        _: Option<Arc<Mutex<dyn video::VideoFrameRenderer>>>,
        _: Option<Arc<Mutex<dyn audio::AudioRenderer>>>,
        _: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        Arc::new(Mutex::new(FallbackPlayer))
    }

    fn create_audio_context(
        &self,
        _id: &ClientContextId,
        _options: AudioContextOptions,
    ) -> Result<Arc<Mutex<crate::audio::context::AudioContext>>, AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        WebRtcController::new::<Self>(signaller)
    }

    fn can_play_type(&self, _media_type: &str) -> SupportsMediaType {
        SupportsMediaType::No
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        Box::new(FallbackMediaDeviceMonitor)
    }
}

impl AudioBackend for FallbackBackend {
    type Sink = FallbackAudioSink;

    fn make_decoder() -> Box<dyn AudioDecoder> {
        Box::new(FallbackAudioDecoder)
    }

    fn make_sink() -> Result<Self::Sink, AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }

    fn make_streamreader(
        _id: MediaStreamId,
        _sample_rate: f32,
    ) -> Result<Box<dyn AudioStreamReader + Send>, AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct FallbackPlayer;

impl Player for FallbackPlayer {
    fn play(&self) -> Result<(), PlayerError> {
        Ok(())
    }
    fn pause(&self) -> Result<(), PlayerError> {
        Ok(())
    }
    fn paused(&self) -> bool {
        true
    }
    fn can_resume(&self) -> bool {
        false
    }
    fn stop(&self) -> Result<(), PlayerError> {
        Ok(())
    }
    fn seek(&self, _: f64) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_mute(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn muted(&self) -> bool {
        false
    }
    fn set_volume(&self, _: f64) -> Result<(), PlayerError> {
        Ok(())
    }
    fn volume(&self) -> f64 {
        0.0
    }
    fn set_input_size(&self, _: u64) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_seekable(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_download_buffering_enabled(&self, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_playback_rate(&self, _: f64) -> Result<(), PlayerError> {
        Ok(())
    }
    fn playback_rate(&self) -> f64 {
        1.0
    }
    fn push_data(&self, _: Vec<u8>) -> Result<(), PlayerError> {
        Ok(())
    }
    fn end_of_stream(&self) -> Result<(), PlayerError> {
        Ok(())
    }
    fn buffered(&self) -> Vec<Range<f64>> {
        vec![]
    }
    fn seekable(&self) -> Vec<Range<f64>> {
        vec![]
    }
    fn set_stream(&self, _: &MediaStreamId, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn render_use_gl(&self) -> bool {
        false
    }
    fn set_audio_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
    fn set_video_track(&self, _: i32, _: bool) -> Result<(), PlayerError> {
        Ok(())
    }
}

impl MediaInstance for FallbackPlayer {
    fn get_id(&self) -> usize {
        0
    }
    fn mute(&self, _val: bool) -> Result<(), MediaInstanceError> {
        Ok(())
    }
    fn suspend(&self) -> Result<(), MediaInstanceError> {
        Ok(())
    }
    fn resume(&self) -> Result<(), MediaInstanceError> {
        Ok(())
    }
}

pub(crate) struct FallbackAudioDecoder;

impl AudioDecoder for FallbackAudioDecoder {
    fn decode(&self, _: Vec<u8>, _: AudioDecoderCallbacks, _: Option<AudioDecoderOptions>) {}
}

#[derive(MallocSizeOf)]
pub(crate) struct FallbackSocket;

impl MediaSocket for FallbackSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(crate) struct FallbackMediaStream {
    id: MediaStreamId,
}

impl MediaStream for FallbackMediaStream {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }
    fn set_id(&mut self, _: MediaStreamId) {}
    fn ty(&self) -> MediaStreamType {
        MediaStreamType::Audio
    }
}

impl Drop for FallbackMediaStream {
    fn drop(&mut self) {
        unregister_stream(&self.id);
    }
}

pub(crate) struct FallbackAudioSink;

impl AudioSink for FallbackAudioSink {
    fn init(&self, _: f32, _: Sender<AudioRenderThreadMsg>) -> Result<(), AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }
    fn init_stream(&self, _: u8, _: f32, _: Box<dyn MediaSocket>) -> Result<(), AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }
    fn play(&self) -> Result<(), AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }
    fn stop(&self) -> Result<(), AudioSinkError> {
        Ok(())
    }
    fn has_enough_data(&self) -> bool {
        false
    }
    fn push_data(&self, _: Chunk) -> Result<(), AudioSinkError> {
        Err(AudioSinkError::Backend(
            "Media backend is unavailable after a failed initialization".to_owned(),
        ))
    }
    fn set_eos_callback(&self, _: Box<dyn Fn(Box<dyn AsRef<[f32]>>) + Send + Sync + 'static>) {}
}

pub(crate) struct FallbackMediaOutput;

impl MediaOutput for FallbackMediaOutput {
    fn add_stream(&mut self, _stream: &MediaStreamId) {}
}

pub(crate) struct FallbackWebRtcController;

impl WebRtcControllerBackend for FallbackWebRtcController {
    fn configure(&mut self, _: &str, _: BundlePolicy) -> WebRtcResult {
        Ok(())
    }
    fn set_remote_description(
        &mut self,
        _: SessionDescription,
        _: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn set_local_description(
        &mut self,
        _: SessionDescription,
        _: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn add_ice_candidate(&mut self, _: IceCandidate) -> WebRtcResult {
        Ok(())
    }
    fn create_offer(
        &mut self,
        _: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn create_answer(
        &mut self,
        _: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        Ok(())
    }
    fn add_stream(&mut self, _: &MediaStreamId) -> WebRtcResult {
        Ok(())
    }
    fn create_data_channel(&mut self, _: &DataChannelInit) -> WebRtcDataChannelResult {
        Ok(0)
    }
    fn close_data_channel(&mut self, _: &DataChannelId) -> WebRtcResult {
        Ok(())
    }
    fn send_data_channel_message(
        &mut self,
        _: &DataChannelId,
        _: &DataChannelMessage,
    ) -> WebRtcResult {
        Ok(())
    }
    fn internal_event(&mut self, _: thread::InternalEvent) -> WebRtcResult {
        Ok(())
    }
    fn quit(&mut self) {}
}

impl WebRtcBackend for FallbackBackend {
    type Controller = FallbackWebRtcController;
    fn construct_webrtc_controller(
        _: Box<dyn WebRtcSignaller>,
        _: WebRtcController,
    ) -> Self::Controller {
        FallbackWebRtcController
    }
}

struct FallbackMediaDeviceMonitor;

impl MediaDeviceMonitor for FallbackMediaDeviceMonitor {
    fn enumerate_devices(&self) -> Option<Vec<MediaDeviceInfo>> {
        Some(vec![])
    }
}
