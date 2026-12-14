/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::rc::Rc;

use servo::{JSValue, Preferences, WebViewBuilder};

use crate::common::{ServoTest, WebViewDelegateImpl, evaluate_javascript};

#[test]
fn webrtc_peer_connection_requires_explicit_network_policy() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_webrtc_enabled: true,
            dom_webrtc_network_enabled: false,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let view = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .build();
    view.show();
    view.set_focused(true);
    let result = evaluate_javascript(
        &servo_test,
        view,
        "(() => { try { new RTCPeerConnection(); return 'created'; } catch (e) { return e.name; } })()",
    )
    .unwrap();
    assert_eq!(result, JSValue::String("NotSupportedError".into()));
}
