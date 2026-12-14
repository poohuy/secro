/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;
#[path = "common/fixture_view.rs"]
mod fixture_view;

use std::cell::{Cell, RefCell};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use http::{HeaderValue, StatusCode, header};
use net::test_util::{make_body, make_server_with_listener};
use servo::{PermissionRequest, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate};

use crate::common::{LOOPBACK_TIMEOUT, ServoTest};

// Run the checked-in WPT sources with a reporter for an embedded WebView.
const HISTORY_PAGE: &str = r#"<!doctype html><body>
<script src="/resources/testharness.js"></script>
<script src="/resources/testharnessreport.js"></script>
<script src="/history.js"></script>"#;
const REPORTER: &str = r#"
add_completion_callback((tests, harness) => {
    const expected = Number(document.documentElement.dataset.expected || 1);
    const ok = harness.status === 0 && tests.length === expected && tests.every(t => t.status === 0);
    document.title = ok ? "WPT PASS" : "WPT FAIL " + JSON.stringify(
        [harness.message, tests.map(t => [t.name, t.status, t.message])]);
});
"#;

fn fixture_load_failed(view: &WebView) -> bool {
    view.load_status() == servo::LoadStatus::Complete
        && view.page_title().as_deref() == Some("Error loading page")
}

fn fixture_error(servo: &ServoTest, view: &WebView) -> Option<servo::JSValue> {
    if !fixture_load_failed(view) {
        return None;
    }
    let result = Rc::new(RefCell::new(None));
    let captured = result.clone();
    view.evaluate_javascript(
        "document.body.textContent.trim().slice(0, 400)",
        move |value| {
            *captured.borrow_mut() = Some(value);
        },
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    servo.spin(|| result.borrow().is_none() && Instant::now() < deadline);
    result.take().and_then(Result::ok)
}

struct FixtureDelegate {
    origin: String,
    grants: Cell<usize>,
    result: RefCell<Option<String>>,
}

impl WebViewDelegate for FixtureDelegate {
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        let origin = &self.origin;
        let prompt =
            format!("Allow {origin} to connect to {origin} on your local network for this visit?");
        if request.requesting_origin() == Some(origin.as_str())
            && request.local_network_message().as_deref() == Some(prompt.as_str())
        {
            self.grants.set(self.grants.get() + 1);
            request.allow();
        } else {
            request.deny();
        }
    }

    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        if url.as_str() == "https://storage.test/ready" {
            let mut response = WebResourceResponse::new(url);
            response
                .headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            let mut stream = load.intercept(response);
            stream.send_body_data(b"<!doctype html><title>WPT READY</title>".to_vec());
            stream.finish();
            return;
        }
        if url.scheme() == "https"
            && matches!(
                url.path(),
                "/client-storage" | "/script-cookies" | "/partitioned-cookies"
            )
            && matches!(
                url.host_str(),
                Some("first.test" | "second.test" | "storage.test")
            )
        {
            let page: &[u8] = if url.path() == "/partitioned-cookies" {
                include_bytes!("fixtures/partitioned_cookies.html")
            } else if url.path() == "/script-cookies" {
                include_bytes!("fixtures/script_cookie_context.html")
            } else {
                include_bytes!("fixtures/client_storage_partition.html")
            };
            let mut response = WebResourceResponse::new(url);
            response
                .headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            let mut stream = load.intercept(response);
            stream.send_body_data(page.to_vec());
            stream.finish();
            return;
        }
        if url.scheme() == "https" && matches!(url.host_str(), Some("top.example" | "frame.test")) {
            let is_fixture = url.path() == "/storage";
            let mut response = WebResourceResponse::new(url);
            if !is_fixture {
                response.status_code = StatusCode::NOT_FOUND;
                load.intercept(response).finish();
                return;
            }
            response
                .headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            let mut stream = load.intercept(response);
            stream.send_body_data(include_bytes!("fixtures/storage_partition.html").to_vec());
            stream.finish();
        }
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if let Some(title) = title.filter(|t| t.starts_with("WPT ")) {
            *self.result.borrow_mut() = Some(title);
        }
    }

    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        *self.result.borrow_mut() = Some(reason);
    }
}

#[test]
fn same_origin_frames_restore_history_and_deliver_storage_events() {
    let servo = ServoTest::new_with_builder(|b| {
        b.preferences(servo::Preferences {
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            network_connection_timeout: LOOPBACK_TIMEOUT.as_secs(),
            ..Default::default()
        })
    });
    let received = Arc::new(Mutex::new(Vec::new()));
    let requests = received.clone();
    let (server, url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |request, response| {
            requests
                .lock()
                .unwrap()
                .push(request.uri().path().to_owned());
            let (kind, body) = match request.uri().path() {
                "/history.html" => ("text/html", HISTORY_PAGE),
                "/fragment-history.html" => (
                    "text/html",
                    include_str!(
                        "../../../tests/wpt/tests/html/browsers/history/the-history-interface/history-state-after-fragment-navigation.html"
                    ),
                ),
                "/replace-history.html" => (
                    "text/html",
                    include_str!(
                        "../../../tests/wpt/tests/html/browsers/history/the-history-interface/replacestate-replaces-current-entry.html"
                    ),
                ),
                "/fetch/api/headers/no-cors.html" => (
                    "text/html",
                    r#"<!doctype html><html data-expected="27">
                <script src="/resources/testharness.js"></script>
                <script src="/resources/testharnessreport.js"></script>
                <script src="headers-no-cors.any.js"></script>"#,
                ),
                "/fetch/api/headers/headers-no-cors.any.js" => (
                    "text/javascript",
                    include_str!(
                        "../../../tests/wpt/tests/fetch/api/headers/headers-no-cors.any.js"
                    ),
                ),
                "/fetch/api/cors/resources/not-cors-safelisted.json" => (
                    "application/json",
                    include_str!(
                        "../../../tests/wpt/tests/fetch/api/cors/resources/not-cors-safelisted.json"
                    ),
                ),
                "/opener.html" => (
                    "text/html",
                    include_str!(
                        "../../../tests/wpt/tests/html/browsers/the-window-object/window-open-noopener-existing-iframe.html"
                    ),
                ),
                "/history.js" => (
                    "text/javascript",
                    include_str!(
                        "../../../tests/wpt/tests/html/browsers/history/the-history-interface/history-state-after-fragment.window.js"
                    ),
                ),
                "/common/blank.html" => (
                    "text/html",
                    include_str!("../../../tests/wpt/tests/common/blank.html"),
                ),
                "/webstorage/event_local_key.html" => (
                    "text/html",
                    include_str!("../../../tests/wpt/tests/webstorage/event_local_key.html"),
                ),
                "/webstorage/resources/local_set_item_clear_iframe.html" => (
                    "text/html",
                    include_str!(
                        "../../../tests/wpt/tests/webstorage/resources/local_set_item_clear_iframe.html"
                    ),
                ),
                "/resources/testharness.js" => (
                    "text/javascript",
                    include_str!("../../../tests/wpt/tests/resources/testharness.js"),
                ),
                "/resources/testharnessreport.js" => ("text/javascript", REPORTER),
                _ => {
                    *response.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
            *response.body_mut() = make_body(body.as_bytes().to_vec());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let delegate = Rc::new(FixtureDelegate {
        origin: url.origin().ascii_serialization(),
        grants: Cell::new(0),
        result: RefCell::new(None),
    });
    let webview = fixture_view::open_view(&servo, delegate.clone());
    webview.load(url.join("/history.html").unwrap());
    let await_pass = |path: &str| {
        let deadline = Instant::now() + LOOPBACK_TIMEOUT + Duration::from_secs(5);
        servo.spin(|| {
            delegate.result.borrow().is_none()
                && !fixture_load_failed(&webview)
                && Instant::now() < deadline
        });
        assert_eq!(
            delegate.result.take().as_deref(),
            Some("WPT PASS"),
            "{path}, url {:?}, load {:?}, title {:?}, grants {}, fixture requests {:?}, error {:?}",
            webview.url(),
            webview.load_status(),
            webview.page_title(),
            delegate.grants.get(),
            received.lock().unwrap().clone(),
            fixture_error(&servo, &webview)
        );
    };
    await_pass("/history.html");
    for path in ["/fragment-history.html", "/replace-history.html"] {
        webview.load(url.join(path).unwrap());
        await_pass(path);
    }
    let storage = "/webstorage/event_local_key.html";
    webview.load(url.join(storage).unwrap());
    await_pass(storage);
    assert!(
        delegate.grants.get() >= 2,
        "expected one grant for each top-level document"
    );
    webview.load(url.join("/opener.html").unwrap());
    await_pass("/opener.html");
    let headers = "/fetch/api/headers/no-cors.html";
    webview.load(url.join(headers).unwrap());
    await_pass(headers);
    server.close();
    webview.load("https://top.example/storage?role=top".parse().unwrap());
    await_pass("cross-site ancestor partition");
}

#[test]
fn script_cookies_observe_cross_site_ancestors_including_a_b_a() {
    let servo = ServoTest::new_with_builder(|b| {
        b.preferences(servo::Preferences {
            dom_cookiestore_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let fixture = Rc::new(FixtureDelegate {
        origin: String::new(),
        grants: Cell::new(0),
        result: Default::default(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(fixture.clone())
        .url("https://storage.test/script-cookies?seed".parse().unwrap())
        .build();
    for (host, step) in [
        ("storage.test", "seed"),
        ("first.test", "frame"),
        ("storage.test", "nested"),
        ("storage.test", "verify"),
        ("storage.test", "inherited"),
    ] {
        if step != "seed" {
            view.load(
                format!("https://{host}/script-cookies?{step}")
                    .parse()
                    .unwrap(),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        assert_eq!(fixture.result.take().as_deref(), Some("WPT PASS"), "{step}");
    }
}

#[test]
fn partitioned_dom_cookies_follow_the_top_level_site_and_cross_site_ancestors() {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(servo::Preferences {
            dom_cookiestore_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let fixture = Rc::new(FixtureDelegate {
        origin: String::new(),
        grants: Cell::new(0),
        result: Default::default(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(
            "https://storage.test/partitioned-cookies?seed"
                .parse()
                .unwrap(),
        )
        .delegate(fixture.clone())
        .build();
    for (host, step) in [
        ("storage.test", "seed"),
        ("first.test", "one"),
        ("second.test", "two"),
        ("storage.test", "bounce"),
        ("first.test", "delete"),
        ("second.test", "verify-two"),
        ("storage.test", "verify"),
    ] {
        if step != "seed" {
            view.load(
                format!("https://{host}/partitioned-cookies?{step}")
                    .parse()
                    .unwrap(),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        assert_eq!(fixture.result.take().as_deref(), Some("WPT PASS"), "{step}");
    }
}

#[test]
fn http_cookies_observe_navigation_and_the_committed_ancestor_chain() {
    check_navigation_cookies(false);
}

#[test]
fn tls_navigation_keeps_first_party_and_nested_http_only_cookies_separate() {
    check_navigation_cookies(true);
}

fn check_navigation_cookies(tls: bool) {
    use std::collections::BTreeMap;
    use std::sync::mpsc;

    struct LocalSites {
        origins: [String; 2],
        result: RefCell<Option<String>>,
        prompts: RefCell<Vec<String>>,
    }
    impl WebViewDelegate for LocalSites {
        fn request_permission(&self, _: WebView, request: PermissionRequest) {
            let prompt = request.local_network_message();
            self.prompts.borrow_mut().extend(prompt.iter().cloned());
            if let Some(origin) = request.requesting_origin()
                && self.origins.iter().any(|site| site == origin)
                && let Some(destination) = prompt
                    .as_deref()
                    .and_then(|text| text.strip_prefix(&format!("Allow {origin} to connect to ")))
                    .and_then(|text| text.strip_suffix(" on your local network for this visit?"))
                && self
                    .origins
                    .iter()
                    .any(|site| site == destination.split(" (").next().unwrap_or(""))
            {
                request.allow();
            } else {
                request.deny();
            }
        }
        fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
            if let Some(title) = title.filter(|title| title.starts_with("WPT ")) {
                *self.result.borrow_mut() = Some(title);
            }
        }

        fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
            *self.result.borrow_mut() = Some(reason);
        }
    }

    let servo = ServoTest::new_with_builder(|b| {
        b.opts(servo::Opts {
            ignore_certificate_errors: tls, // This listener uses the in-tree test certificate.
            ..crate::common::test_opts()
        })
        .preferences(servo::Preferences {
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            network_connection_timeout: LOOPBACK_TIMEOUT.as_secs(),
            ..Default::default()
        })
    });
    let (observed, records) = mpsc::channel();
    let (beacon, beacon_received) = mpsc::channel();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let serve = if tls {
        net::test_util::make_ssl_server_with_listener
    } else {
        net::test_util::make_server_with_listener
    };
    let (server, base) = serve(
        listener,
        move |request: http::Request<_>, response: &mut http::Response<_>| {
            let path = request.uri().path();
            let cookie = request
                .headers()
                .get(header::COOKIE)
                .map_or("", |value| value.to_str().unwrap());
            observed.send((path.to_owned(), cookie.to_owned())).unwrap();
            if path == "/beacon" {
                beacon
                    .send((request.method().clone(), cookie.to_owned()))
                    .unwrap();
            }
            if path == "/root" {
                for header in [
                    "strict=initial; Path=/; SameSite=Strict; HttpOnly",
                    "lax=initial; Path=/; SameSite=Lax; HttpOnly",
                ] {
                    response
                        .headers_mut()
                        .append(header::SET_COOKIE, header.parse().unwrap());
                }
            } else if matches!(path, "/embedded" | "/inside") {
                response.headers_mut().insert(
                    header::SET_COOKIE,
                    "strict=changed; Path=/; SameSite=Strict; HttpOnly"
                        .parse()
                        .unwrap(),
                );
            }
            if tls && matches!(path, "/root" | "/embedded") {
                let value = if path == "/root" { "top" } else { "nested" };
                response.headers_mut().append(
                    header::SET_COOKIE,
                    format!("scope={value}; Path=/; Secure; HttpOnly; SameSite=None; Partitioned")
                        .parse()
                        .unwrap(),
                );
            }
            if matches!(
                path,
                "/root" | "/middle" | "/embedded" | "/jump" | "/arrived"
            ) {
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
                *response.body_mut() =
                    make_body(include_bytes!("fixtures/http_cookie_context.html").to_vec());
            }
        },
    );
    let port = base.port().unwrap();
    let scheme = if tls { "https" } else { "http" };
    let a = format!("{scheme}://127.0.0.1:{port}");
    let b = format!("{scheme}://localhost:{port}");
    let sites = Rc::new(LocalSites {
        origins: [a.clone(), b.clone()],
        result: Default::default(),
        prompts: Default::default(),
    });
    let view = fixture_view::open_view(&servo, sites.clone());
    view.load(format!("{a}/root").parse().unwrap());
    let await_pass = || {
        let deadline = Instant::now() + LOOPBACK_TIMEOUT + Duration::from_secs(5);
        servo.spin(|| {
            sites.result.borrow().is_none()
                && !fixture_load_failed(&view)
                && Instant::now() < deadline
        });
        assert_eq!(
            sites.result.take().as_deref(),
            Some("WPT PASS"),
            "url {:?}, load {:?}, title {:?}, HTTP observations {:?}, permissions {:?}, error {:?}",
            view.url(),
            view.load_status(),
            view.page_title(),
            records.try_iter().collect::<Vec<_>>(),
            sites.prompts.borrow().clone(),
            fixture_error(&servo, &view)
        );
    };
    await_pass();
    view.load(format!("{b}/jump").parse().unwrap());
    await_pass();
    for _ in 0..2 {
        view.reload();
        await_pass();
    }
    let _ = common::evaluate_javascript(
        &servo,
        view.clone(),
        "setTimeout(() => location.reload(), 0)",
    );
    await_pass();
    let observations: Vec<_> = records.try_iter().collect();
    let full = if tls {
        "strict=initial; lax=initial; scope=top"
    } else {
        "strict=initial; lax=initial"
    };
    let lax = if tls {
        "lax=initial; scope=top"
    } else {
        "lax=initial"
    };
    assert_eq!(
        beacon_received
            .recv_timeout(Duration::from_secs(3))
            .unwrap(),
        (http::Method::POST, full.to_owned())
    );
    let arrivals: Vec<_> = observations
        .iter()
        .filter(|(path, _)| path == "/arrived")
        .map(|(_, cookies)| cookies.as_str())
        .collect();
    assert_eq!(arrivals, [lax, lax, lax, full]);
    let records: BTreeMap<_, _> = observations.into_iter().collect();
    for path in ["/first", "/blank", "/last"] {
        assert_eq!(records[path], full, "{path}");
    }
    for path in ["/middle", "/embedded"] {
        assert_eq!(records[path], "", "{path}");
    }
    assert_eq!(records["/inside"], if tls { "scope=nested" } else { "" });
    server.close();
}

#[test]
fn partitioned_client_storage_survives_restart_and_isolates_private_views() {
    use std::process::Command;
    const PROFILE: &str = "SECRO_PARTITION_TEST_DIRECTORY";
    let Some(directory) = std::env::var_os(PROFILE) else {
        let profile = tempfile::tempdir().unwrap();
        for phase in ["write", "restore"] {
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "partitioned_client_storage_survives_restart_and_isolates_private_views"
                    ])
                    .env(PROFILE, profile.path())
                    .env("SECRO_PARTITION_PHASE", phase)
                    .status()
                    .unwrap()
                    .success(),
                "{phase}"
            );
        }
        return;
    };
    let servo = ServoTest::new_with_builder(|b| {
        b.opts(servo::Opts {
            storage_directory: Some(directory.into()),
            ..crate::common::test_opts()
        })
        .preferences(servo::Preferences {
            dom_indexeddb_enabled: true,
            dom_serviceworker_enabled: true,
            dom_storage_manager_api_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let fixture = Rc::new(FixtureDelegate {
        origin: String::new(),
        grants: Cell::new(0),
        result: Default::default(),
    });
    let create = |private| {
        let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .delegate(fixture.clone())
            .private(private)
            .url("https://storage.test/ready".parse().unwrap())
            .build();
        let deadline = Instant::now() + Duration::from_secs(25);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        assert_eq!(fixture.result.take().as_deref(), Some("WPT READY"));
        view
    };
    let public = create(false);
    let private = create(true);
    let visit = |view: &WebView, host: &str, action: &str, old: &str, value: &str| {
        view.show();
        view.set_focused(true);
        view.load(
            format!("https://{host}/client-storage?action={action}&old={old}&value={value}")
                .parse()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(25);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        if fixture.result.borrow().is_none() {
            eprintln!(
                "Timed out: {:?}",
                common::evaluate_javascript(
                    &servo,
                    view.clone(),
                    "JSON.stringify([location.href,document.readyState,document.title,window.stage])"
                )
            );
        }
        assert_eq!(
            fixture.result.take().as_deref(),
            Some("WPT PASS"),
            "{host} {action} {old}"
        );
    };
    if std::env::var("SECRO_PARTITION_PHASE").unwrap() == "write" {
        visit(&public, "storage.test", "write", "", "direct");
        visit(&public, "first.test", "write", "", "first");
        visit(&public, "second.test", "write", "", "second");
        visit(&private, "first.test", "write", "", "private");
        visit(&private, "second.test", "read", "", "");
        visit(&public, "first.test", "read", "first", "");
    } else {
        visit(&private, "first.test", "read", "", "");
        visit(&public, "second.test", "delete", "second", "");
        visit(&public, "second.test", "read", "", "");
        visit(&public, "first.test", "read", "first", "");
        visit(&public, "storage.test", "read", "direct", "");
    }
}
