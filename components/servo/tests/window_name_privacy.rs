/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{JSValue, LoadStatus, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};

use crate::common::{ServoTest, evaluate_javascript};

struct WindowNamePage;

impl WebViewDelegate for WindowNamePage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let html = match (url.host_str(), url.path()) {
            (Some("a.test"), "/") => "<!doctype html><title>A</title>",
            (Some("b.test"), "/") => "<!doctype html><title>B</title>",
            (Some("b.test"), "/same-origin") => "<!doctype html><title>B2</title>",
            _ => {
                let mut response = WebResourceResponse::new(url);
                response.status_code = http::StatusCode::NOT_FOUND;
                load.intercept(response).finish();
                return;
            },
        };
        let mut response = WebResourceResponse::new(url);
        response.headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/html"),
        );
        let mut stream = load.intercept(response);
        stream.send_body_data(html.as_bytes().to_vec());
        stream.finish();
    }
}

fn wait_for_url(servo: &ServoTest, view: &WebView, url: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| {
        (view.url().as_ref().map(url::Url::as_str) != Some(url)
            || view.load_status() != LoadStatus::Complete)
            && Instant::now() < deadline
    });
    assert_eq!(view.url().as_ref().map(url::Url::as_str), Some(url));
    assert_eq!(view.load_status(), LoadStatus::Complete);
}

fn string_eval(servo: &ServoTest, view: &WebView, script: &str) -> String {
    match evaluate_javascript(servo, view.clone(), script) {
        Ok(JSValue::String(value)) => value.into(),
        other => panic!("expected a string from `{script}`, got {other:?}"),
    }
}

#[test]
fn cross_origin_navigation_clears_window_name() {
    let servo = ServoTest::new();
    let delegate = Rc::new(WindowNamePage);
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate)
        .url("https://a.test/".parse().unwrap())
        .build();
    wait_for_url(&servo, &view, "https://a.test/");

    assert_eq!(
        string_eval(
            &servo,
            &view,
            "window.name = 'cross-origin-secret'; window.name"
        ),
        "cross-origin-secret"
    );

    view.load("https://b.test/".parse().unwrap());
    wait_for_url(&servo, &view, "https://b.test/");
    assert_eq!(string_eval(&servo, &view, "window.name"), "");

    assert_eq!(
        string_eval(
            &servo,
            &view,
            "window.name = 'same-origin-secret'; window.name"
        ),
        "same-origin-secret"
    );
    view.load("https://b.test/same-origin".parse().unwrap());
    wait_for_url(&servo, &view, "https://b.test/same-origin");
    assert_eq!(
        string_eval(&servo, &view, "window.name"),
        "same-origin-secret"
    );

    view.load("https://a.test/".parse().unwrap());
    wait_for_url(&servo, &view, "https://a.test/");
    assert_eq!(string_eval(&servo, &view, "window.name"), "");
}
