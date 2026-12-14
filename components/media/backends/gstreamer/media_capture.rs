/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use gstreamer;
use gstreamer::caps::NoFeature;
use gstreamer::prelude::*;
use servo_media_streams::MediaStreamType;
use servo_media_streams::capture::*;
use servo_media_streams::registry::MediaStreamId;

use crate::media_stream::GStreamerMediaStream;

trait AddToCaps {
    type Bound;
    fn add_to_caps(
        &self,
        name: &str,
        min: Self::Bound,
        max: Self::Bound,
        builder: gstreamer::caps::Builder<NoFeature>,
    ) -> Option<gstreamer::caps::Builder<NoFeature>>;
}

impl AddToCaps for Constrain<u32> {
    type Bound = u32;
    fn add_to_caps(
        &self,
        name: &str,
        min: u32,
        max: u32,
        builder: gstreamer::caps::Builder<NoFeature>,
    ) -> Option<gstreamer::caps::Builder<NoFeature>> {
        match self {
            Constrain::Value(v) => Some(builder.field(name, i32::try_from(*v).ok()?)),
            Constrain::Range(r) => {
                let min = i32::try_from(r.min.unwrap_or(min)).ok()?;
                let max = i32::try_from(r.max.unwrap_or(max)).unwrap_or(i32::MAX);
                if min > max {
                    return None;
                }
                if min == max {
                    return Some(builder.field(name, min));
                }
                let range = gstreamer::IntRange::<i32>::new(min, max);

                // TODO: Include the ideal caps value in the caps, needs a refactor
                //       of the AddToCaps trait
                Some(builder.field(name, range))
            },
        }
    }
}

impl AddToCaps for Constrain<f64> {
    type Bound = i32;
    fn add_to_caps<'a>(
        &self,
        name: &str,
        min: i32,
        max: i32,
        builder: gstreamer::caps::Builder<NoFeature>,
    ) -> Option<gstreamer::caps::Builder<NoFeature>> {
        match self {
            Constrain::Value(v) => {
                if !v.is_finite() || *v < 0.0 {
                    return None;
                }
                Some(builder.field(name, gstreamer::Fraction::approximate_f64(*v)?))
            },
            Constrain::Range(r) => {
                let min = r.min.unwrap_or(f64::from(min));
                let max = r.max.unwrap_or(f64::from(max));
                if !min.is_finite() || !max.is_finite() || min < 0.0 || min > max {
                    return None;
                }
                let min = gstreamer::Fraction::approximate_f64(min)?;
                let max = gstreamer::Fraction::approximate_f64(max)?;
                if min == max {
                    return Some(builder.field(name, min));
                }
                let range = gstreamer::FractionRange::new(min, max);
                // TODO: Include the ideal caps value in the caps, needs a refactor
                //       of the AddToCaps trait
                Some(builder.field(name, range))
            },
        }
    }
}

// TODO(Manishearth): Should support a set of constraints
fn into_caps(set: MediaTrackConstraintSet, format: &str) -> Option<gstreamer::Caps> {
    let mut builder = gstreamer::Caps::builder(format);
    if let Some(w) = set.width {
        builder = w.add_to_caps("width", 0, 1000000, builder)?;
    }
    if let Some(h) = set.height {
        builder = h.add_to_caps("height", 0, 1000000, builder)?;
    }
    if let Some(aspect) = set.aspect {
        builder = aspect.add_to_caps("pixel-aspect-ratio", 0, 1000000, builder)?;
    }
    if let Some(fr) = set.frame_rate {
        builder = fr.add_to_caps("framerate", 0, 1000000, builder)?;
    }
    if let Some(sr) = set.sample_rate {
        builder = sr.add_to_caps("rate", 0, 1000000, builder)?;
    }
    Some(builder.build())
}

struct GstMediaDevices {
    monitor: gstreamer::DeviceMonitor,
}

impl GstMediaDevices {
    pub fn new() -> Self {
        Self {
            monitor: gstreamer::DeviceMonitor::new(),
        }
    }

    pub fn get_track(
        &self,
        video: bool,
        constraints: MediaTrackConstraintSet,
    ) -> Option<GstMediaTrack> {
        let (format, filter) = if video {
            ("video/x-raw", "Video/Source")
        } else {
            ("audio/x-raw", "Audio/Source")
        };
        let caps = into_caps(constraints, format)?;
        let filter_id = self.monitor.add_filter(Some(filter), Some(&caps))?;
        let devices = self.monitor.devices();
        let _ = self.monitor.remove_filter(filter_id);
        match devices.front() {
            Some(d) => {
                let element = d.create_element(None).ok()?;
                Some(GstMediaTrack { element })
            },
            _ => None,
        }
    }
}

pub struct GstMediaTrack {
    element: gstreamer::Element,
}

fn create_input_stream(
    stream_type: MediaStreamType,
    constraint_set: MediaTrackConstraintSet,
) -> Option<MediaStreamId> {
    let devices = GstMediaDevices::new();
    devices
        .get_track(stream_type == MediaStreamType::Video, constraint_set)
        .map(|track| {
            let f = match stream_type {
                MediaStreamType::Audio => GStreamerMediaStream::create_audio_from,
                MediaStreamType::Video => GStreamerMediaStream::create_video_from,
            };
            f(track.element)
        })
}

pub fn create_audioinput_stream(constraint_set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    create_input_stream(MediaStreamType::Audio, constraint_set)
}

pub fn create_videoinput_stream(constraint_set: MediaTrackConstraintSet) -> Option<MediaStreamId> {
    create_input_stream(MediaStreamType::Video, constraint_set)
}

#[test]
fn constraints_preserve_fields_and_reject_inverted_ranges() {
    gstreamer::init().unwrap();
    let exact = MediaTrackConstraintSet {
        height: Some(Constrain::Range(ConstrainRange {
            min: Some(720),
            max: Some(720),
            ideal: None,
        })),
        frame_rate: Some(Constrain::Value(30.0)),
        ..Default::default()
    };
    let caps = into_caps(exact, "video/x-raw").unwrap();
    let structure = caps.structure(0).unwrap();
    assert_eq!(structure.get::<i32>("height").unwrap(), 720);
    assert_eq!(
        structure.get::<gstreamer::Fraction>("framerate").unwrap(),
        gstreamer::Fraction::new(30, 1)
    );
    let invalid = MediaTrackConstraintSet {
        width: Some(Constrain::Range(ConstrainRange {
            min: Some(1000),
            max: Some(500),
            ideal: None,
        })),
        ..Default::default()
    };
    assert!(into_caps(invalid, "video/x-raw").is_none());
    for (min, max) in [(20.0, 15.0), (f64::NAN, 30.0)] {
        let invalid = MediaTrackConstraintSet {
            frame_rate: Some(Constrain::Range(ConstrainRange {
                min: Some(min),
                max: Some(max),
                ideal: None,
            })),
            ..Default::default()
        };
        assert!(into_caps(invalid, "video/x-raw").is_none());
    }
}
