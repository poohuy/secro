/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use canvas_context::WebGpuExternalImageMap;
pub use canvas_context::{ContextData, WebGpuExternalImages};
use log::warn;
use servo_base::generic_channel::{self, GenericReceiver};
use webgpu_traits::{WebGPU, WebGPUMsg};
use wgpu_thread::WGPU;

mod poll_thread;
mod wgpu_thread;

use paint_api::{CrossProcessPaintApi, WebRenderExternalImageIdManager};
use servo_config::pref;

pub mod canvas_context;

pub fn start_webgpu_thread(
    paint_api: CrossProcessPaintApi,
    webrender_external_image_id_manager: WebRenderExternalImageIdManager,
    wgpu_image_map: WebGpuExternalImageMap,
) -> Option<(WebGPU, GenericReceiver<WebGPUMsg>)> {
    if !pref!(dom_webgpu_enabled) {
        return None;
    }
    let (sender, receiver) = match generic_channel::channel() {
        Some(sender_and_receiver) => sender_and_receiver,
        None => {
            warn!("Failed to create sender and receiver for WGPU thread",);
            return None;
        },
    };
    let sender_clone = sender.clone();

    let (script_sender, script_recv) = match generic_channel::channel() {
        Some(sender_and_receiver) => sender_and_receiver,
        None => {
            warn!("Failed to create receiver and sender for WGPU thread",);
            return None;
        },
    };

    if let Err(e) = std::thread::Builder::new()
        .name("WGPU".to_owned())
        .spawn(move || {
            WGPU::new(
                receiver,
                sender_clone,
                script_sender,
                paint_api,
                webrender_external_image_id_manager,
                wgpu_image_map,
            )
            .run();
        })
    {
        warn!("Failed to spawn WGPU thread ({})", e);
        return None;
    }
    Some((WebGPU(sender), script_recv))
}

#[test]
fn adapter_identity_is_filtered_before_the_script_reply() {
    use webgpu_traits::WebGPUAdapterInfo;
    use wgpu_types::{AdapterInfo, Backend, DeviceType};

    let mut native = AdapterInfo::new(DeviceType::Cpu, Backend::Vulkan);
    native.name = "sample adapter".into();
    native.vendor = 17;
    native.device = 23;
    native.subgroup_min_size = 8;
    native.subgroup_max_size = 32;
    let defaults = servo_config::prefs::Preferences::default();
    let private =
        WebGPUAdapterInfo::for_script(native.clone(), defaults.gpu_renderer_diagnostics_enabled);
    assert!(private.name.is_empty());
    assert_eq!((private.vendor, private.device), (0, 0));
    assert!(private.is_fallback_adapter);
    assert_eq!(
        (private.subgroup_min_size, private.subgroup_max_size),
        (8, 32)
    );
    let diagnostics = WebGPUAdapterInfo::for_script(native, true);
    assert_eq!(diagnostics.name, "sample adapter");
    assert_eq!((diagnostics.vendor, diagnostics.device), (17, 23));
}

#[test]
fn shutting_down_one_backend_preserves_other_event_loops() {
    use std::time::Duration;

    use servo_base::generic_channel::{ReceiveError, TryReceiveError};
    use servo_config::prefs;

    let previous = prefs::get().clone();
    let mut enabled = previous.clone();
    enabled.dom_webgpu_enabled = true;
    prefs::set(enabled);
    let start = || {
        start_webgpu_thread(
            CrossProcessPaintApi::dummy(),
            Default::default(),
            Default::default(),
        )
    };
    let first = start();
    let second = start();
    prefs::set(previous);
    let (first, first_events) = first.expect("first backend");
    let (second, second_events) = second.expect("second backend");

    let (exit, unused_reply) = generic_channel::oneshot().unwrap();
    drop(unused_reply);
    first.exit(exit).unwrap();
    assert!(matches!(
        first_events.try_recv_timeout(Duration::from_secs(15)),
        Ok(WebGPUMsg::Exit)
    ));
    assert!(matches!(
        first_events.try_recv_timeout(Duration::from_secs(15)),
        Err(TryReceiveError::ReceiveError(ReceiveError::Disconnected))
    ));
    assert!(matches!(
        second_events.try_recv(),
        Err(TryReceiveError::Empty)
    ));

    let (exit, reply) = generic_channel::oneshot().unwrap();
    second.exit(exit).unwrap();
    assert!(matches!(
        second_events.try_recv_timeout(Duration::from_secs(15)),
        Ok(WebGPUMsg::Exit)
    ));
    assert!(matches!(
        second_events.try_recv_timeout(Duration::from_secs(15)),
        Err(TryReceiveError::ReceiveError(ReceiveError::Disconnected))
    ));
    reply.recv().unwrap();
}
