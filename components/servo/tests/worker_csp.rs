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

struct WorkerDelegate {
    probe_requests: Cell<usize>,
    probe_referrer: Cell<Option<bool>>,
}

impl WorkerDelegate {
    fn respond(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let path = url.path().to_owned();
        if path == "/probe" {
            self.probe_requests.set(self.probe_requests.get() + 1);
            let request = load.request();
            self.probe_referrer.set(Some(
                request.referrer_url.is_some() || request.headers.contains_key(header::REFERER),
            ));
        }
        let (mime, body, csp, referrer_policy): (&str, &str, Option<&'static str>, Option<&'static str>) =
            match path.as_str() {
            "/page" => (
                "text/html",
                r#"<!doctype html>
<title>wait</title>
<script>
const results = {};
function report() {
    if (results.blocked && results.allowed)
        document.title = 'worker:' + results.blocked + ',' + results.allowed;
}
for (const [name, script] of [['blocked', '/worker.js'], ['allowed', '/worker-allowed.js']]) {
    const worker = new Worker(script);
    worker.onmessage = event => { results[name] = event.data; report(); };
    worker.onerror = event => { results[name] = 'error:' + event.message; report(); };
}
</script>"#,
                None,
                None,
            ),
            "/worker.js" => (
                "application/javascript",
                r#"fetch('/probe').then(
  response => postMessage('allowed:' + response.status),
  error => postMessage('blocked:' + error.name)
);"#,
                Some("connect-src 'none'"),
                None,
            ),
            "/worker-allowed.js" => (
                "application/javascript",
                r#"fetch('/probe').then(
  response => postMessage('allowed:' + response.status),
  error => postMessage('blocked:' + error.name)
);"#,
                Some("connect-src 'self'"),
                Some("no-referrer"),
            ),
            "/probe" => ("text/plain", "ok", None, None),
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
        if let Some(referrer_policy) = referrer_policy {
            response.headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static(referrer_policy),
            );
        }
        let mut stream = load.intercept(response);
        stream.send_body_data(body.as_bytes().to_vec());
        stream.finish();
    }
}

impl WebViewDelegate for WorkerDelegate {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        request.deny();
    }
}

#[test]
fn dedicated_worker_response_csp_is_enforced() {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let delegate = Rc::new(WorkerDelegate {
        probe_requests: Cell::new(0),
        probe_referrer: Cell::new(None),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate.clone())
        .url("https://wtest.test/page".parse().unwrap())
        .build();
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| {
        view.page_title()
            .as_deref()
            .is_none_or(|title| !title.starts_with("worker:"))
            && Instant::now() < deadline
    });
    assert_eq!(
        view.page_title().as_deref(),
        Some("worker:blocked:TypeError,allowed:200"),
        "worker response CSP was not enforced"
    );
    assert_eq!(delegate.probe_requests.get(), 1);
    assert_eq!(delegate.probe_referrer.get(), Some(false));
}
