/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{
    CreateNewWebViewRequest, JSValue, Opts, PermissionRequest, Preferences, RenderingContext,
    WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate,
};

use crate::common::{ServoTest, evaluate_javascript};

const PARENT_HTML: &str = r#"<!doctype html>
<script>
window.__results = {};
function record(key, value) {
    window.__results[key] = String(value);
    const expected = ['blocked', 'iframe', 'popup'];
    if (expected.every(key => key in window.__results)) {
        document.title = 'done:' + expected.map(key => window.__results[key]).join(',');
    }
}
addEventListener('message', event => {
    const data = event.data;
    if (data && typeof data === 'object' && 'id' in data) record(data.id, data.value);
});
window.open('https://denied.test/popup', 'popup');
</script>
<iframe src="https://denied.test/frame?id=first"></iframe>
"#;

const FIRST_FRAME_HTML: &str = r#"<!doctype html>
<script>
const blocked = window.open('https://denied.test/never', '_blank');
parent.postMessage({id: 'blocked', value: String(blocked)}, '*');
location.href = '/frame2?id=second';
</script>
"#;

const SECOND_FRAME_HTML: &str = r#"<!doctype html>
<script>
const report = state => parent.postMessage({id: 'iframe', value: state + ',' + document.fullscreenEnabled}, '*');
navigator.permissions.query({name: 'geolocation'}).then(
    status => report(status.state),
    error => report('error:' + error.name));
</script>
"#;

const POPUP_HTML: &str = r#"<!doctype html>
<script>
const report = state => {
    if (window.opener) {
        window.opener.postMessage({id: 'popup', value: 'popup:' + state + ',' + document.fullscreenEnabled}, '*');
    }
};
navigator.permissions.query({name: 'geolocation'}).then(
    status => report(status.state),
    error => report('error:' + error.name));
</script>
"#;

#[derive(Default)]
struct NavigationPolicyState {
    title: RefCell<Option<String>>,
    children: RefCell<Vec<WebView>>,
    permission_prompts: Cell<usize>,
}

struct NavigationPolicyPage {
    context: Rc<dyn RenderingContext>,
    state: Rc<NavigationPolicyState>,
}

impl NavigationPolicyPage {
    fn respond(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let host = url.host_str().unwrap_or_default();
        let frame_id = url
            .query_pairs()
            .find(|(key, _)| key == "id")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default();
        let (body, policy) = match (host, url.path(), frame_id.as_str()) {
            ("parent.test", "/", _) => (PARENT_HTML, Some("geolocation=(), fullscreen=()")),
            ("denied.test", "/frame", "first") => (FIRST_FRAME_HTML, None),
            ("denied.test", "/frame2", _) => (SECOND_FRAME_HTML, None),
            ("denied.test", "/popup", _) => (POPUP_HTML, None),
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

impl WebViewDelegate for NavigationPolicyPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        self.state
            .permission_prompts
            .set(self.state.permission_prompts.get() + 1);
        request.deny();
    }

    fn request_create_new(&self, parent: WebView, request: CreateNewWebViewRequest) {
        let child = request
            .builder(self.context.clone())
            .delegate(parent.delegate())
            .build();
        self.state.children.borrow_mut().push(child);
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if let Some(title) = title.filter(|title| title.starts_with("done:")) {
            self.state.title.replace(Some(title));
        }
    }
}

#[test]
fn permissions_policy_inherited_by_nested_navigation_and_popup() {
    let profile = tempfile::tempdir().unwrap();
    let servo = ServoTest::new_with_builder(|builder| {
        builder
            .opts(Opts {
                storage_directory: Some(profile.path().to_owned()),
                ..crate::common::test_opts()
            })
            .preferences(Preferences {
                dom_permissions_enabled: true,
                network_http_proxy_uri: String::new(),
                network_https_proxy_uri: String::new(),
                ..Default::default()
            })
    });
    let state = Rc::new(NavigationPolicyState::default());
    let page = Rc::new(NavigationPolicyPage {
        context: servo.rendering_context.clone(),
        state: state.clone(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url("https://parent.test/".parse().unwrap())
        .build();
    let expected = "done:null,denied,false,popup:denied,false";
    let deadline = Instant::now() + Duration::from_secs(30);
    servo.spin(|| state.title.borrow().is_none() && Instant::now() < deadline);
    assert_eq!(
        state.title.borrow().as_deref(),
        Some(expected),
        "permission prompts: {}",
        state.permission_prompts.get()
    );
    assert_eq!(state.permission_prompts.get(), 0);
    assert_eq!(
        evaluate_javascript(&servo, view.clone(), "document.fullscreenEnabled"),
        Ok(JSValue::Boolean(false))
    );
    drop(view);
    state.children.borrow_mut().clear();
}
