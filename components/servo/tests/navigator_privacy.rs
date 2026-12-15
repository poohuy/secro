/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{JSValue, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};
use servo_config::prefs::Preferences;

use crate::common::{ServoTest, evaluate_javascript};

const PAGE_HTML: &str = "<!doctype html><title>ready</title>";
const WORKER_SCRIPT: &str = r#"
onmessage = () => {
  const options = Intl.DateTimeFormat().resolvedOptions();
  const date = new Date("2024-01-01T00:00:00Z");
  postMessage(JSON.stringify({
    language: navigator.language,
    languages: Array.from(navigator.languages),
    locale: options.locale,
    numberLocale: Intl.NumberFormat().resolvedOptions().locale,
    timeZone: options.timeZone,
    timezoneOffset: date.getTimezoneOffset(),
    hours: date.getHours(),
    hardwareConcurrency: navigator.hardwareConcurrency,
  }));
};
"#;

const SNAPSHOT_SCRIPT: &str = r#"
(() => {
  const options = Intl.DateTimeFormat().resolvedOptions();
  const date = new Date("2024-01-01T00:00:00Z");
  return JSON.stringify({
    language: navigator.language,
    languages: Array.from(navigator.languages),
    locale: options.locale,
    numberLocale: Intl.NumberFormat().resolvedOptions().locale,
    timeZone: options.timeZone,
    timezoneOffset: date.getTimezoneOffset(),
    hours: date.getHours(),
    hardwareConcurrency: navigator.hardwareConcurrency,
  });
})()
"#;

struct PrivacyPage;

impl WebViewDelegate for PrivacyPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let (mime, body) = match url.path() {
            "/" => ("text/html", PAGE_HTML),
            "/worker.js" => ("application/javascript", WORKER_SCRIPT),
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
            http::HeaderValue::from_static(mime),
        );
        let mut stream = load.intercept(response);
        stream.send_body_data(body.as_bytes().to_vec());
        stream.finish();
    }
}

fn wait_for_title(servo: &ServoTest, view: &WebView, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| view.page_title().as_deref() != Some(expected) && Instant::now() < deadline);
    assert_eq!(view.page_title().as_deref(), Some(expected));
}

fn string_eval(servo: &ServoTest, view: &WebView, script: &str) -> String {
    match evaluate_javascript(servo, view.clone(), script) {
        Ok(JSValue::String(value)) => value.into(),
        other => panic!("expected a string from `{script}`, got {other:?}"),
    }
}

fn number_eval(servo: &ServoTest, view: &WebView, script: &str) -> f64 {
    match evaluate_javascript(servo, view.clone(), script) {
        Ok(JSValue::Number(value)) => value,
        other => panic!("expected a number from `{script}`, got {other:?}"),
    }
}

#[test]
fn locale_timezone_and_hardware_concurrency_are_normalized_across_realms() {
    let preferences = Preferences {
        intl_locale_override: "en-GB".into(),
        intl_timezone_override: "UTC".into(),
        dom_hardware_concurrency_override: 2,
        ..Default::default()
    };
    let servo = ServoTest::new_with_builder(|builder| builder.preferences(preferences));
    let delegate = Rc::new(PrivacyPage);
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate)
        .url("https://privacy.test/".parse().unwrap())
        .build();
    wait_for_title(&servo, &view, "ready");

    let window_snapshot: serde_json::Value =
        serde_json::from_str(&string_eval(&servo, &view, SNAPSHOT_SCRIPT))
            .expect("window snapshot must be valid JSON");
    assert_eq!(window_snapshot["language"], "en-GB");
    assert_eq!(window_snapshot["languages"], serde_json::json!(["en-GB"]));
    assert_eq!(window_snapshot["locale"], "en-GB");
    assert_eq!(window_snapshot["numberLocale"], "en-GB");
    assert_eq!(window_snapshot["timeZone"], "UTC");
    assert_eq!(window_snapshot["timezoneOffset"], 0);
    assert_eq!(window_snapshot["hours"], 0);
    assert_eq!(window_snapshot["hardwareConcurrency"], 2);

    evaluate_javascript(
        &servo,
        view.clone(),
        "
        window.__workerMessages = [];
        window.__worker = new Worker('/worker.js');
        window.__worker.onmessage = event => window.__workerMessages.push(event.data);
        true;
        ",
    )
    .unwrap();

    let before = number_eval(&servo, &view, "window.__workerMessages.length");
    assert_eq!(
        evaluate_javascript(
            &servo,
            view.clone(),
            "window.__worker.postMessage('ping'); true"
        ),
        Ok(JSValue::Boolean(true))
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| {
        number_eval(&servo, &view, "window.__workerMessages.length") <= before
            && Instant::now() < deadline
    });
    assert!(
        number_eval(&servo, &view, "window.__workerMessages.length") > before,
        "worker did not respond to ping"
    );

    let raw_worker_snapshot = string_eval(
        &servo,
        &view,
        "window.__workerMessages[window.__workerMessages.length - 1]",
    );
    let worker_snapshot: serde_json::Value =
        serde_json::from_str(&raw_worker_snapshot).expect("worker snapshot must be valid JSON");
    assert_eq!(worker_snapshot["language"], "en-GB");
    assert_eq!(worker_snapshot["languages"], serde_json::json!(["en-GB"]));
    assert_eq!(worker_snapshot["locale"], "en-GB");
    assert_eq!(worker_snapshot["numberLocale"], "en-GB");
    assert_eq!(worker_snapshot["timeZone"], "UTC");
    assert_eq!(worker_snapshot["timezoneOffset"], 0);
    assert_eq!(worker_snapshot["hours"], 0);
    assert_eq!(worker_snapshot["hardwareConcurrency"], 2);
}
