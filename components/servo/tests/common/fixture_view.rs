/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;
use std::time::{Duration, Instant};

use servo::{LoadStatus, PermissionRequest, WebView, WebViewBuilder, WebViewDelegate};

use super::common::ServoTest;

pub(super) fn open_view(servo: &ServoTest, delegate: Rc<dyn WebViewDelegate>) -> WebView {
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate)
        .build();
    view.show();
    view.set_focused(true);
    wait_for_document(servo, &view, &url::Url::parse("about:blank").unwrap());
    view
}

pub(super) fn wait_for_document(servo: &ServoTest, view: &WebView, url: &url::Url) {
    let deadline = Instant::now() + super::common::LOOPBACK_TIMEOUT + Duration::from_secs(5);
    servo.spin(|| {
        (view.url().as_ref() != Some(url) || view.load_status() != LoadStatus::Complete) &&
            Instant::now() < deadline
    });
    assert_eq!(view.url().as_ref(), Some(url));
    assert_eq!(view.load_status(), LoadStatus::Complete, "{url}");
}

struct LoopbackDelegate {
    origin: String,
}

impl WebViewDelegate for LoopbackDelegate {
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        let origin = &self.origin;
        let prompt =
            format!("Allow {origin} to connect to {origin} on your local network for this visit?");
        if request.requesting_origin() == Some(origin.as_str()) &&
            request.local_network_message().as_deref() == Some(prompt.as_str())
        {
            request.allow();
        } else {
            request.deny();
        }
    }
}

#[allow(dead_code)] // Some integration binaries supply a delegate for several fixture origins.
pub(super) fn open_loopback_view(servo: &ServoTest, url: &url::Url) -> WebView {
    open_view(
        servo,
        Rc::new(LoopbackDelegate {
            origin: url.origin().ascii_serialization(),
        }),
    )
}
