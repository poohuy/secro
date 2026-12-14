/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{JSValue, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};
use servo_config::prefs;

use crate::common::{ServoTest, evaluate_javascript};

const PAGE_HTML: &str = "<!doctype html><title>ready</title>";
const WORKER_SCRIPT: &str = r#"
let events = [];
const snapshot = () => JSON.stringify({ online: navigator.onLine, events });
addEventListener('online', () => { events.push('online'); postMessage(snapshot()); });
addEventListener('offline', () => { events.push('offline'); postMessage(snapshot()); });
onmessage = () => postMessage(snapshot());
"#;

struct OnlinePage;

impl WebViewDelegate for OnlinePage {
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

fn spin_for(servo: &ServoTest, duration: Duration) {
    let deadline = Instant::now() + duration;
    servo.spin(|| Instant::now() < deadline);
}

fn install_listeners_and_worker(servo: &ServoTest, view: &WebView) {
    evaluate_javascript(
        servo,
        view.clone(),
        "
        window.__onlineEvents = [];
        window.__workerMessages = [];
        addEventListener('online', () => {
            __onlineEvents.push('online');
            document.title = 'event:' + __onlineEvents.join(',');
        });
        addEventListener('offline', () => {
            __onlineEvents.push('offline');
            document.title = 'event:' + __onlineEvents.join(',');
        });
        window.__worker = new Worker('/worker.js');
        window.__worker.onmessage = event => {
            window.__workerMessages.push(event.data);
        };
        void 0;
        ",
    )
    .unwrap();
}

fn online_value(servo: &ServoTest, view: &WebView) -> bool {
    match evaluate_javascript(servo, view.clone(), "navigator.onLine") {
        Ok(JSValue::Boolean(value)) => value,
        other => panic!("expected boolean navigator.onLine, got {other:?}"),
    }
}

fn wait_for_online_value(servo: &ServoTest, view: &WebView, expected: bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| online_value(servo, view) != expected && Instant::now() < deadline);
    assert_eq!(online_value(servo, view), expected);
}

fn event_count(servo: &ServoTest, view: &WebView) -> f64 {
    match evaluate_javascript(servo, view.clone(), "window.__onlineEvents.length") {
        Ok(JSValue::Number(value)) => value,
        other => panic!("expected numeric event count, got {other:?}"),
    }
}

fn worker_message_count(servo: &ServoTest, view: &WebView) -> usize {
    match evaluate_javascript(servo, view.clone(), "window.__workerMessages.length") {
        Ok(JSValue::Number(value)) => value as usize,
        other => panic!("expected numeric worker message count, got {other:?}"),
    }
}

fn latest_worker_snapshot(servo: &ServoTest, view: &WebView) -> serde_json::Value {
    let before = worker_message_count(servo, view);
    assert_eq!(
        evaluate_javascript(
            servo,
            view.clone(),
            "window.__worker.postMessage('ping'); true"
        ),
        Ok(JSValue::Boolean(true))
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| worker_message_count(servo, view) <= before && Instant::now() < deadline);
    assert!(
        worker_message_count(servo, view) > before,
        "worker did not respond to ping"
    );
    let raw: String = match evaluate_javascript(
        servo,
        view.clone(),
        "window.__workerMessages[window.__workerMessages.length - 1]",
    ) {
        Ok(JSValue::String(value)) => value.into(),
        other => panic!("expected worker snapshot string, got {other:?}"),
    };
    serde_json::from_str(&raw).expect("worker snapshot must be valid JSON")
}

fn wait_for_worker_snapshot(servo: &ServoTest, view: &WebView, condition: &str) {
    let script = format!(
        "(() => {{ for (const raw of window.__workerMessages) {{ \
            const snapshot = JSON.parse(raw); \
            if ({condition}) return true; \
        }} return false; }})()"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let satisfied = Cell::new(false);
    servo.spin(|| {
        satisfied.set(matches!(
            evaluate_javascript(servo, view.clone(), &script),
            Ok(JSValue::Boolean(true))
        ));
        !satisfied.get() && Instant::now() < deadline
    });
    assert!(
        satisfied.get(),
        "no worker snapshot matched `{condition}`"
    );
}

#[test]
fn network_online_state_is_hidden_by_default_and_respects_opt_in_pref() {
    let servo = ServoTest::new();
    let delegate = Rc::new(OnlinePage);
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate)
        .url("https://privacy.test/".parse().unwrap())
        .build();
    wait_for_title(&servo, &view, "ready");
    install_listeners_and_worker(&servo, &view);

    let initial = latest_worker_snapshot(&servo, &view);
    assert_eq!(initial["online"], true);
    assert_eq!(initial["events"].as_array().unwrap().len(), 0);

    let manager = servo.servo().network_manager();
    manager.set_online_state(false);
    // Let the script thread process the state change while the pref is still off.
    spin_for(&servo, Duration::from_millis(500));

    assert!(online_value(&servo, &view));
    assert_eq!(event_count(&servo, &view), 0.0);
    assert_eq!(view.page_title().as_deref(), Some("ready"));
    let hidden_worker = latest_worker_snapshot(&servo, &view);
    assert_eq!(hidden_worker["online"], true);
    assert_eq!(hidden_worker["events"].as_array().unwrap().len(), 0);

    let mut preferences = prefs::get().clone();
    preferences.dom_network_online_state_enabled = true;
    prefs::set(preferences);

    wait_for_online_value(&servo, &view, false);
    assert_eq!(event_count(&servo, &view), 0.0);
    assert_eq!(view.page_title().as_deref(), Some("ready"));
    let updated_worker = latest_worker_snapshot(&servo, &view);
    assert_eq!(
        updated_worker["online"], false,
        "worker internal state must update even while network state is hidden"
    );
    assert_eq!(updated_worker["events"].as_array().unwrap().len(), 0);

    manager.set_online_state(true);
    wait_for_title(&servo, &view, "event:online");
    assert!(online_value(&servo, &view));
    wait_for_worker_snapshot(
        &servo,
        &view,
        "snapshot.online === true && snapshot.events.length === 1 && snapshot.events[0] === 'online'",
    );

    manager.set_online_state(false);
    wait_for_title(&servo, &view, "event:online,offline");
    assert!(!online_value(&servo, &view));
    wait_for_worker_snapshot(
        &servo,
        &view,
        "snapshot.online === false && snapshot.events.length === 2 && snapshot.events[0] === 'online' && snapshot.events[1] === 'offline'",
    );
}
