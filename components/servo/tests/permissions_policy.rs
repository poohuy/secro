/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{
    JSValue, LoadStatus, Opts, PermissionRequest, Preferences, WebResourceLoad, WebView,
    WebViewBuilder, WebViewDelegate,
};

use crate::common::{ServoTest, evaluate_javascript};

const PARENT_HTML: &str = r#"<!doctype html>
<script>
const expected = [
    'top-geo', 'top-persist', 'top-camera', 'top-fullscreen', 'persist', 'worker',
    'denied-geo', 'denied-fullscreen', 'allowed-geo', 'allowed-fullscreen'
];
window.__results = {};
function finish() {
    if (expected.every(key => key in window.__results)) {
        document.title = 'done:' + expected.map(key => window.__results[key]).join(',');
    }
}
function record(key, value) {
    window.__results[key] = String(value);
    finish();
}
function query(name, key) {
    navigator.permissions.query({name}).then(
        status => record(key, status.state),
        error => record(key, 'error:' + error.name));
}
addEventListener('message', event => {
    const data = event.data;
    if (data && typeof data === 'object' && 'id' in data) {
        record(data.id + '-geo', data.state);
        record(data.id + '-fullscreen', data.fullscreen);
    }
});
query('geolocation', 'top-geo');
query('persistent-storage', 'top-persist');
query('camera', 'top-camera');
record('top-fullscreen', document.fullscreenEnabled);
navigator.storage.persist().then(
    value => record('persist', value),
    error => record('persist', 'error:' + error.name));
const worker = new Worker('/worker.js');
worker.onmessage = event => record('worker', event.data);
</script>
<iframe src="https://denied.test/frame?id=denied"></iframe>
<iframe src="https://allowed.test/frame?id=allowed" allow="geolocation" allowfullscreen></iframe>
"#;

const FRAME_HTML: &str = r#"<!doctype html>
<script>
const id = new URL(location.href).searchParams.get('id');
navigator.permissions.query({name: 'geolocation'}).then(
    status => parent.postMessage({id, state: status.state, fullscreen: document.fullscreenEnabled}, '*'),
    error => parent.postMessage({id, state: 'error:' + error.name, fullscreen: document.fullscreenEnabled}, '*'));
</script>
"#;

const WORKER_SCRIPT: &str = r#"
Promise.all([
    navigator.permissions.query({name: 'geolocation'}).then(
        status => 'geo:' + status.state,
        error => 'geo:error:' + error.name),
    navigator.permissions.query({name: 'persistent-storage'}).then(
        status => 'persist:' + status.state,
        error => 'persist:error:' + error.name)
]).then(results => postMessage(results.join('|')));
"#;

struct PolicyPage {
    permission_prompts: Cell<usize>,
}

impl PolicyPage {
    fn respond(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let host = url.host_str().unwrap_or_default();
        let (mime, body, policy) = match (host, url.path()) {
            ("parent.test", "/") => (
                "text/html",
                PARENT_HTML,
                Some(
                    "geolocation=(self \"https://allowed.test\"), persistent-storage=(), fullscreen=()",
                ),
            ),
            ("parent.test", "/worker.js") => ("application/javascript", WORKER_SCRIPT, None),
            ("denied.test", "/frame") | ("allowed.test", "/frame") => {
                ("text/html", FRAME_HTML, None)
            },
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
        response.headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        if let Some(policy) = policy {
            response.headers.insert(
                http::HeaderName::from_static("permissions-policy"),
                http::HeaderValue::from_static(policy),
            );
        }
        let mut stream = load.intercept(response);
        stream.send_body_data(body.as_bytes().to_vec());
        stream.finish();
    }
}

impl WebViewDelegate for PolicyPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        self.permission_prompts
            .set(self.permission_prompts.get() + 1);
        request.deny();
    }
}

#[test]
fn permissions_policy_applies_to_documents_workers_iframes_and_storage() {
    let profile = tempfile::tempdir().unwrap();
    let servo = ServoTest::new_with_builder(|builder| {
        builder
            .opts(Opts {
                storage_directory: Some(profile.path().to_owned()),
                ..crate::common::test_opts()
            })
            .preferences(Preferences {
                dom_permissions_enabled: true,
                dom_storage_manager_api_enabled: true,
                network_http_proxy_uri: String::new(),
                network_https_proxy_uri: String::new(),
                ..Default::default()
            })
    });
    let page = Rc::new(PolicyPage {
        permission_prompts: Cell::new(0),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url("https://parent.test/".parse().unwrap())
        .build();

    let expected =
        "done:prompt,denied,prompt,false,false,geo:prompt|persist:denied,denied,false,prompt,false";
    let deadline = Instant::now() + Duration::from_secs(30);
    servo.spin(|| view.page_title().as_deref() != Some(expected) && Instant::now() < deadline);
    assert_eq!(
        view.page_title().as_deref(),
        Some(expected),
        "permission prompts: {}",
        page.permission_prompts.get()
    );
    assert_eq!(
        page.permission_prompts.get(),
        0,
        "policy-denied persistent-storage must not prompt"
    );

    // A top-level document without an explicit policy keeps the default fullscreen
    // delegation even when it is a data: URL with an opaque origin.
    let data_view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url("data:text/html,<title>data</title>".parse().unwrap())
        .build();
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| data_view.load_status() != LoadStatus::Complete && Instant::now() < deadline);
    assert_eq!(
        evaluate_javascript(&servo, data_view.clone(), "document.fullscreenEnabled"),
        Ok(JSValue::Boolean(true))
    );
}
