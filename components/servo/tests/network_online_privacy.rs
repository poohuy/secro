/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use servo::{JSValue, WebView, WebViewBuilder};
use servo_config::prefs;

use crate::common::{ServoTest, WebViewDelegateImpl, evaluate_javascript};

fn wait_for_title(servo: &ServoTest, view: &WebView, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| view.page_title().as_deref() != Some(expected) && Instant::now() < deadline);
    assert_eq!(view.page_title().as_deref(), Some(expected));
}

fn install_listeners(servo: &ServoTest, view: &WebView) {
    evaluate_javascript(
        servo,
        view.clone(),
        "
        window.__onlineEvents = [];
        addEventListener('online', () => __onlineEvents.push('online'));
        addEventListener('offline', () => __onlineEvents.push('offline'));
        void 0;
        ",
    )
    .unwrap();
}

fn install_probe(servo: &ServoTest, view: &WebView, prefix: &str) {
    evaluate_javascript(
        servo,
        view.clone(),
        format!(
            "
            window.__onlineEvents.length = 0;
            document.title = 'pending';
            setTimeout(() => document.title = '{prefix}' + __onlineEvents.join(','), 500);
            void 0;
            "
        ),
    )
    .unwrap();
}

fn online_value(servo: &ServoTest, view: &WebView) -> bool {
    match evaluate_javascript(servo, view.clone(), "navigator.onLine") {
        Ok(JSValue::Boolean(value)) => value,
        other => panic!("expected boolean navigator.onLine, got {other:?}"),
    }
}

#[test]
fn network_online_state_is_hidden_by_default_and_respects_opt_in_pref() {
    let servo = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate)
        .url("about:blank".parse().unwrap())
        .build();
    install_listeners(&servo, &view);
    install_probe(&servo, &view, "hidden:");

    let manager = servo.servo().network_manager();
    manager.set_online_state(false);
    manager.set_online_state(true);
    wait_for_title(&servo, &view, "hidden:");
    assert!(online_value(&servo, &view));
    assert_eq!(
        evaluate_javascript(&servo, view.clone(), "window.__onlineEvents.length"),
        Ok(JSValue::Number(0.0))
    );

    let mut preferences = prefs::get().clone();
    preferences.dom_network_online_state_enabled = true;
    prefs::set(preferences);

    install_probe(&servo, &view, "enabled:");
    manager.set_online_state(false);
    wait_for_title(&servo, &view, "enabled:offline");
    assert!(!online_value(&servo, &view));

    install_probe(&servo, &view, "enabled-again:");
    manager.set_online_state(true);
    wait_for_title(&servo, &view, "enabled-again:online");
    assert!(online_value(&servo, &view));
}
