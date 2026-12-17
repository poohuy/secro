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
    PermissionRequest, Preferences, ServoDelegate, WebResourceLoad, WebView, WebViewBuilder,
    WebViewDelegate,
};

use crate::common::ServoTest;

struct ServiceWorkerDelegate {
    allowed_requests: Cell<usize>,
    blocked_requests: Cell<usize>,
}

impl ServiceWorkerDelegate {
    fn respond(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let path = url.path().to_owned();
        if path == "/allowed/probe" {
            self.allowed_requests.set(self.allowed_requests.get() + 1);
        }
        if path == "/blocked/probe" {
            self.blocked_requests.set(self.blocked_requests.get() + 1);
        }
        let (mime, body, csp): (&str, &str, Option<&'static str>) = match path.as_str() {
            "/page" => (
                "text/html",
                r#"<!doctype html>
<title>wait</title>
<script>
async function active(registration) {
    const deadline = performance.now() + 10000;
    let last = 'missing';
    while (performance.now() < deadline) {
        const current = await navigator.serviceWorker.getRegistration(registration.scope);
        last = current ?
            [current.installing?.state, current.waiting?.state, current.active?.state].join('/') :
            'missing';
        if (current?.active?.state === 'activated') return 'active';
        if (current && (current.installing?.state === 'redundant' ||
            current.waiting?.state === 'redundant')) return last;
        await new Promise(resolve => setTimeout(resolve, 20));
    }
    return last;
}
(async () => {
    const registration = await navigator.serviceWorker.register('/service-sw.js', {scope: '/service/'});
    document.title = 'service-worker:' + await active(registration);
})().catch(error => document.title = 'service-worker:error:' + error);
</script>"#,
                None,
            ),
            "/service-sw.js" => (
                "application/javascript",
                r#"self.oninstall = event => {
  event.waitUntil(Promise.all([
    fetch('https://wtest.test/allowed/probe').then(
      () => {},
      error => Promise.reject(new Error('allowed fetch failed: ' + error.name))
    ),
    fetch('https://blocked.test/blocked/probe').then(
      () => Promise.reject(new Error('cross-origin worker fetch bypassed CSP')),
      error => {
        if (error.name !== 'TypeError') throw error;
      }
    )
  ]));
};"#,
                Some("connect-src 'self'"),
            ),
            "/allowed/probe" | "/blocked/probe" => ("text/plain", "ok", None),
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

impl ServoDelegate for ServiceWorkerDelegate {
    fn load_web_resource(&self, load: WebResourceLoad) {
        self.respond(load);
    }
}

impl WebViewDelegate for ServiceWorkerDelegate {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        request.deny();
    }
}

#[test]
fn service_worker_response_csp_is_enforced() {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_serviceworker_enabled: true,
            dom_serviceworker_lifecycle_timeout_seconds: 5,
            dom_indexeddb_enabled: false,
            dom_cookiestore_enabled: true,
            dom_storage_manager_api_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let delegate = Rc::new(ServiceWorkerDelegate {
        allowed_requests: Cell::new(0),
        blocked_requests: Cell::new(0),
    });
    servo.servo().set_delegate(delegate.clone());
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate.clone())
        .url("https://wtest.test/page".parse().unwrap())
        .build();
    let deadline = Instant::now() + Duration::from_secs(25);
    servo.spin(|| {
        view.page_title()
            .as_deref()
            .is_none_or(|title| !title.starts_with("service-worker:"))
            && Instant::now() < deadline
    });
    assert_eq!(
        view.page_title().as_deref(),
        Some("service-worker:active"),
        "service worker response CSP was not enforced"
    );
    assert_eq!(delegate.allowed_requests.get(), 1);
    assert_eq!(delegate.blocked_requests.get(), 0);
}
