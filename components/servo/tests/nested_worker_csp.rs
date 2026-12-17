/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use http::{HeaderValue, StatusCode, header};
use servo::{
    PermissionRequest, Preferences, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate,
};

use crate::common::ServoTest;

struct NestedWorkerDelegate {
    probe_requests: Cell<usize>,
}

impl NestedWorkerDelegate {
    fn respond(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let path = url.path().to_owned();
        if path == "/probe" {
            self.probe_requests.set(self.probe_requests.get() + 1);
        }
        let (mime, body, csp): (&str, &str, Option<&'static str>) = match path.as_str() {
            "/page" => (
                "text/html",
                r#"<!doctype html>
<title>wait</title>
<script>
const results = {};
function report() {
    if (results.blocked && results.allowed && results.shared && results.sharedblocked)
        document.title = 'nested:' + results.blocked + ',' + results.allowed + ',' + results.shared + ',' + results.sharedblocked;
}
for (const [name, script] of [['blocked', '/parent-blocked.js'], ['allowed', '/parent-allowed.js']]) {
    const worker = new Worker(script);
    worker.onmessage = event => { results[name] = event.data; report(); };
    worker.onerror = () => { results[name] = 'error'; report(); };
}
for (const [name, script] of [['shared', '/shared-parent.js'], ['sharedblocked', '/shared-parent-blocked.js']]) {
    const worker = new SharedWorker(script);
    worker.onerror = () => { results[name] = 'error'; report(); };
    worker.port.onmessage = event => { results[name] = event.data; report(); };
    worker.port.start();
}
</script>"#,
                None,
            ),
            "/parent-blocked.js" | "/parent-allowed.js" => (
                "application/javascript",
                r#"const child = new Worker('/child.js');
child.onmessage = event => postMessage(event.data);
child.onerror = () => postMessage('child-error');"#,
                if path == "/parent-blocked.js" {
                    Some("connect-src 'none'")
                } else {
                    Some("connect-src 'self'")
                },
            ),
            "/shared-parent.js" => (
                "application/javascript",
                r#"onconnect = event => {
    const port = event.ports[0];
    const child = new Worker('/child.js');
    child.onmessage = event => port.postMessage(event.data);
    child.onerror = () => port.postMessage('child-error');
};"#,
                Some("connect-src 'self'"),
            ),
            "/shared-parent-blocked.js" => (
                "application/javascript",
                r#"onconnect = event => {
    const port = event.ports[0];
    const child = new Worker('/child-blocked.js');
    child.onmessage = event => port.postMessage(event.data);
    child.onerror = () => port.postMessage('child-error');
};"#,
                Some("connect-src 'self'"),
            ),
            "/child.js" | "/child-blocked.js" => (
                "application/javascript",
                r#"fetch('/probe').then(
    response => postMessage('allowed:' + response.status),
    error => postMessage('blocked:' + error.name)
);"#,
                if path == "/child-blocked.js" {
                    Some("connect-src 'none'")
                } else {
                    Some("connect-src 'self'")
                },
            ),
            "/probe" => ("text/plain", "ok", None),
            _ => {
                let mut response = WebResourceResponse::new(url);
                response.status_code = StatusCode::NOT_FOUND;
                load.intercept(response).finish();
                return;
            },
        };
        let mut response = WebResourceResponse::new(url);
        response.status_code = StatusCode::OK;
        response
            .headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        response
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(csp) = csp {
            response.headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(csp),
            );
        }
        let mut stream = load.intercept(response);
        stream.send_body_data(body.as_bytes().to_vec());
        stream.finish();
    }
}

impl WebViewDelegate for NestedWorkerDelegate {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        request.deny();
    }
}

#[test]
fn nested_dedicated_worker_inherits_creator_worker_csp() {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_sharedworker_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let delegate = Rc::new(NestedWorkerDelegate {
        probe_requests: Cell::new(0),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate.clone())
        .url("https://wtest.test/page".parse().unwrap())
        .build();
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| {
        view.page_title()
            .as_deref()
            .is_none_or(|title| !title.starts_with("nested:"))
            && Instant::now() < deadline
    });
    assert_eq!(
        view.page_title().as_deref(),
        Some("nested:blocked:TypeError,allowed:200,allowed:200,blocked:TypeError"),
        "nested worker response CSP was not enforced"
    );
    assert_eq!(delegate.probe_requests.get(), 2);
}
