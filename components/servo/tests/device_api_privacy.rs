/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg(all(feature = "gamepad", feature = "webxr"))]

mod common;

use std::rc::Rc;

use embedder_traits::WebResourceResponse;
use servo::{JSValue, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};
use servo_config::prefs;

use crate::common::{ServoTest, evaluate_javascript};

struct SecurePage;

impl WebViewDelegate for SecurePage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let mut response = WebResourceResponse::new(url);
        response.headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/html"),
        );
        let mut stream = load.intercept(response);
        stream.send_body_data(b"<!doctype html><title>ready</title>".to_vec());
        stream.finish();
    }
}

fn string_eval(servo: &ServoTest, view: &WebView, script: &str) -> String {
    match evaluate_javascript(servo, view.clone(), script) {
        Ok(JSValue::String(value)) => value.into(),
        other => panic!("expected a string from `{script}`, got {other:?}"),
    }
}

fn open_secure_page(servo: &ServoTest, page: &Rc<SecurePage>) -> WebView {
    WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url("https://privacy.test/".parse().unwrap())
        .build()
}

#[test]
fn device_apis_are_disabled_by_default_and_require_opt_in_pref() {
    let servo = ServoTest::new();
    let page = Rc::new(SecurePage);
    let view = open_secure_page(&servo, &page);

    for script in [
        "typeof navigator.getGamepads",
        "typeof Gamepad",
        "typeof navigator.xr",
        "typeof XRSystem",
    ] {
        assert_eq!(string_eval(&servo, &view, script), "undefined", "{script}");
    }

    let mut preferences = prefs::get().clone();
    preferences.dom_gamepad_enabled = true;
    preferences.dom_webxr_enabled = true;
    prefs::set(preferences);

    let view = open_secure_page(&servo, &page);
    assert_eq!(
        string_eval(&servo, &view, "typeof navigator.getGamepads"),
        "function"
    );
    assert_eq!(string_eval(&servo, &view, "typeof Gamepad"), "function");
    assert_eq!(string_eval(&servo, &view, "typeof navigator.xr"), "object");
    assert_eq!(string_eval(&servo, &view, "typeof XRSystem"), "function");
}
