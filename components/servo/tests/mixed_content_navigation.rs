/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};

use crate::common::ServoTest;

const PARENT_HTML: &str = r#"<!doctype html>
<body>
<script>
window.__started = new Set();
addEventListener('message', event => {
    const data = event.data;
    if (!data || typeof data !== 'object') return;
    if (data.type === 'started') {
        window.__started.add(data.id);
        if (window.__started.size === 2) document.title = 'started:script,form';
    } else if (data.type === 'loaded') {
        document.title = 'loaded:' + data.id;
    }
});
</script>
<iframe src="https://mixed.test/frame?id=script"></iframe>
<iframe src="https://mixed.test/frame?id=form"></iframe>
</body>
"#;

const FRAME_HTML: &str = r#"<!doctype html>
<body>
<script>
const id = new URL(location.href).searchParams.get('id');
parent.postMessage({type: 'started', id}, '*');
if (id === 'script') {
    location.href = 'http://mixed.test/frame2?id=script';
} else {
    const form = document.createElement('form');
    form.method = 'GET';
    form.action = 'http://mixed.test/frame2?id=form';
    document.body.appendChild(form);
    form.submit();
}
</script>
</body>
"#;

const FRAME2_HTML: &str = r#"<!doctype html>
<body>
<script>
const id = new URL(location.href).searchParams.get('id');
parent.postMessage({type: 'loaded', id}, '*');
</script>
</body>
"#;

#[derive(Default)]
struct MixedContentState {
    title: RefCell<Option<String>>,
    http_requests: Cell<usize>,
}

struct MixedContentPage {
    state: Rc<MixedContentState>,
}

impl MixedContentPage {
    fn respond(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        if url.scheme() == "http" {
            self.state
                .http_requests
                .set(self.state.http_requests.get() + 1);
        }
        let body = match (url.host_str(), url.path()) {
            (Some("secure.test"), "/") => PARENT_HTML,
            (Some("mixed.test"), "/frame") => FRAME_HTML,
            (Some("mixed.test"), "/frame2") => FRAME2_HTML,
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
        response.headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        let mut stream = load.intercept(response);
        stream.send_body_data(body.as_bytes().to_vec());
        stream.finish();
    }
}

impl WebViewDelegate for MixedContentPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if let Some(title) =
            title.filter(|title| title.starts_with("started:") || title.starts_with("loaded:"))
        {
            self.state.title.replace(Some(title));
        }
    }
}

#[test]
fn nested_http_navigation_is_blocked_as_mixed_content() {
    let servo = ServoTest::new();
    let state = Rc::new(MixedContentState::default());
    let page = Rc::new(MixedContentPage {
        state: state.clone(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url("https://secure.test/".parse().unwrap())
        .build();
    let started = "started:script,form";
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| state.title.borrow().as_deref() != Some(started) && Instant::now() < deadline);
    assert_eq!(state.title.borrow().as_deref(), Some(started));
    // Give rejected nested navigations time to incorrectly complete if the
    // mixed-content checks regressed.
    let settle = Instant::now() + Duration::from_millis(1500);
    servo.spin(|| Instant::now() < settle);
    assert_eq!(state.title.borrow().as_deref(), Some(started));
    assert_eq!(
        state.http_requests.get(),
        0,
        "nested HTTP navigations must be rejected before reaching the network loader"
    );
    drop(view);
}
