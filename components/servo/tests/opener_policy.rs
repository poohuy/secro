/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::RefCell;
use std::net::TcpListener;
use std::rc::Rc;
use std::time::{Duration, Instant};

use http::{HeaderValue, StatusCode, header};
use net::test_util::{make_body, make_server_with_listener};
use servo::{
    CreateNewWebViewRequest, JSValue, PermissionRequest, RenderingContext, WebView, WebViewBuilder,
    WebViewDelegate,
};

use crate::common::{ServoTest, evaluate_javascript};

struct PopupFixture {
    context: Rc<dyn RenderingContext>,
    origins: [String; 2],
    child: RefCell<Option<WebView>>,
    title: RefCell<Option<String>>,
}

impl WebViewDelegate for PopupFixture {
    fn request_create_new(&self, parent: WebView, request: CreateNewWebViewRequest) {
        let child = request
            .builder(self.context.clone())
            .delegate(parent.delegate())
            .build();
        self.child.replace(Some(child));
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        let allowed = request.requesting_origin().is_some_and(|origin| {
            self.origins.iter().any(|allowed_origin| origin == allowed_origin) &&
            self.origins.iter().any(|destination| request.local_network_message().as_deref() ==
                Some(&format!("Allow {origin} to connect to {destination} on your local network for this visit?")))
        });
        if allowed {
            request.allow();
        } else {
            request.deny();
        }
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if let Some(title) = title.filter(|s| s.starts_with("CHILD")) {
            self.title.replace(Some(title));
        }
    }
}

#[test]
fn auxiliary_window_opener_and_cross_origin_policy() {
    let servo = ServoTest::new();
    let (parent_server, parent_url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        |request, response| {
            if request.uri().path() == "/hop" {
                *response.status_mut() = StatusCode::FOUND;
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_static("/child"));
                response.headers_mut().insert(
                    "cross-origin-opener-policy",
                    HeaderValue::from_static("same-origin"),
                );
                return;
            }
            if matches!(request.uri().path(), "/strict-parent" | "/strict-child") {
                response.headers_mut().insert(
                    "cross-origin-opener-policy",
                    HeaderValue::from_static("same-origin"),
                );
            }
            let html = match request.uri().path() {
                "/strict-parent" => "<!doctype html><title>CHILD strict parent</title>",
                "/strict-child" => {
                    "<!doctype html><script>document.title=opener?.document.title==='CHILD strict parent'?'CHILD strict connected':'CHILD detached'</script>"
                },
                "/parent" => "<!doctype html><title>PARENT</title>",
                "/child" => {
                    "<!doctype html><script>document.title=opener && opener.document.title==='PARENT' ? 'CHILD connected':'CHILD detached'</script>"
                },
                _ => {
                    *response.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            *response.body_mut() = make_body(html.as_bytes().to_vec());
        },
    );
    let (isolated_server, isolated_url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        |request, response| {
            let report_only = request.uri().path() == "/report";
            if !report_only && request.uri().path() != "/isolated" {
                *response.status_mut() = StatusCode::NOT_FOUND;
                return;
            }
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            response.headers_mut().insert(
                if report_only {
                    "cross-origin-opener-policy-report-only"
                } else {
                    "cross-origin-opener-policy"
                },
                HeaderValue::from_static("same-origin"),
            );
            *response.body_mut()=make_body(b"<!doctype html><script>document.title=opener===null?'CHILD isolated':'CHILD still connected'</script>".to_vec());
        },
    );
    let mut parent_url = parent_url.url().into_url();
    let mut isolated_url = isolated_url.url().into_url();
    parent_url.set_host(Some("127.0.0.1")).unwrap();
    isolated_url.set_host(Some("127.0.0.1")).unwrap();
    let fixture = Rc::new(PopupFixture {
        context: servo.rendering_context.clone(),
        origins: [
            parent_url.origin().ascii_serialization(),
            isolated_url.origin().ascii_serialization(),
        ],
        child: Default::default(),
        title: Default::default(),
    });
    let parent = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(fixture.clone())
        .url(parent_url.join("/parent").unwrap())
        .build();
    let wait_title = || {
        let deadline = Instant::now() + Duration::from_secs(20);
        servo.spin(|| fixture.title.borrow().is_none() && Instant::now() < deadline);
        fixture.title.take()
    };
    let opened = evaluate_javascript(
        &servo,
        parent.clone(),
        "window.childRef = window.open('/child','child'); !!window.childRef",
    );
    assert_eq!(opened, Ok(JSValue::Boolean(true)));
    assert_eq!(wait_title().as_deref(), Some("CHILD connected"));
    let child = fixture.child.borrow().clone().unwrap();
    child.load(isolated_url.join("/report").unwrap());
    assert_eq!(wait_title().as_deref(), Some("CHILD still connected"));
    assert_eq!(
        evaluate_javascript(&servo, parent.clone(), "childRef.closed"),
        Ok(JSValue::Boolean(false))
    );
    child.load(isolated_url.join("/isolated").unwrap());
    let title = wait_title();
    let closed = evaluate_javascript(&servo, parent.clone(), "childRef.closed");
    child.go_back(1);
    assert_eq!(wait_title().as_deref(), Some("CHILD isolated"));
    child.load(parent_url.join("/child").unwrap());
    assert_eq!(wait_title().as_deref(), Some("CHILD detached"));
    assert_eq!(
        evaluate_javascript(&servo, parent.clone(), "childRef.closed"),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(
        evaluate_javascript(
            &servo,
            parent.clone(),
            "window.redirected = window.open('/child', 'redirected'); !!redirected"
        ),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(wait_title().as_deref(), Some("CHILD connected"));
    let redirected = fixture.child.borrow().clone().unwrap();
    redirected.load(parent_url.join("/hop").unwrap());
    assert_eq!(wait_title().as_deref(), Some("CHILD detached"));
    assert_eq!(
        evaluate_javascript(&servo, parent.clone(), "redirected.closed"),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(
        evaluate_javascript(
            &servo,
            parent.clone(),
            "!!window.open('/child', 'observer')"
        ),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(wait_title().as_deref(), Some("CHILD connected"));
    let observer = fixture.child.borrow().clone().unwrap();
    assert_eq!(
        evaluate_javascript(&servo, observer.clone(), "!!(window.savedOpener = opener)"),
        Ok(JSValue::Boolean(true))
    );
    parent.load(parent_url.join("/strict-parent").unwrap());
    assert_eq!(wait_title().as_deref(), Some("CHILD strict parent"));
    assert_eq!(
        evaluate_javascript(&servo, observer, "opener === null && savedOpener.closed"),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(
        evaluate_javascript(
            &servo,
            parent.clone(),
            "!!window.open('/strict-child', 'compatible')"
        ),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(wait_title().as_deref(), Some("CHILD strict connected"));
    fixture.child.take();
    parent_server.close();
    isolated_server.close();
    assert_eq!(
        (title, closed),
        (Some("CHILD isolated".into()), Ok(JSValue::Boolean(true)))
    );
}
