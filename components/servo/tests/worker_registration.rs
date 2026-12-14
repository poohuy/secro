/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::{Cell, RefCell};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use http::{HeaderValue, StatusCode, header};
use http_body_util::BodyExt;
use net::test_util::{make_body, make_server_with_listener};
use servo::{
    PermissionRequest, Preferences, ServoDelegate, WebResourceLoad, WebView, WebViewBuilder,
    WebViewDelegate,
};

use crate::common::ServoTest;

struct LoopbackPage {
    origin: String,
    result: RefCell<Option<String>>,
}
impl WebViewDelegate for LoopbackPage {
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        if request.requesting_origin() == Some(self.origin.as_str())
            && request.local_network_message().as_deref()
                == Some(&format!(
                    "Allow {} to connect to {} on your local network for this visit?",
                    self.origin, self.origin
                ))
        {
            request.allow();
        } else {
            request.deny();
        }
    }
    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if let Some(title) = title.filter(|t| t.starts_with("SW ")) {
            self.result.replace(Some(title));
        }
    }
}
fn registration_servo() -> ServoTest {
    ServoTest::new_with_builder(|builder| {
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
    })
}

#[test]
fn service_worker_retries_same_scope_after_invalid_mime() {
    let servo = registration_servo();
    let attempts = Arc::new(AtomicUsize::new(0));
    let requests = attempts.clone();
    let (server, url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |req, res| {
            let (mime, body) = match req.uri().path() {
                "/page" => (
                    "text/html",
                    include_str!("fixtures/worker_registration.html"),
                ),
                "/lifecycle.js" => (
                    "application/javascript",
                    include_str!("fixtures/service_worker_lifecycle.js"),
                ),
                "/sw.js" => {
                    let count = requests.fetch_add(1, Ordering::SeqCst);
                    (
                        if count == 0 {
                            "text/plain"
                        } else {
                            "application/javascript"
                        },
                        "self.addEventListener('install', () => {});",
                    )
                },
                _ => {
                    *res.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            *res.body_mut() = make_body(body.as_bytes().to_vec());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let fixture = Rc::new(LoopbackPage {
        origin: url.origin().ascii_serialization(),
        result: Default::default(),
    });
    let _view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(url.join("/page").unwrap())
        .delegate(fixture.clone())
        .build();
    let deadline = Instant::now() + Duration::from_secs(65);
    servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
    server.close();
    assert_eq!(fixture.result.take().as_deref(), Some("SW PASS"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[derive(Default)]
struct WorkerVersionPage {
    revision: Cell<usize>,
    result: RefCell<Option<String>>,
}

impl WorkerVersionPage {
    // Background workers have no document's local-network grant. Serve the same
    // reserved HTTPS origin to both the document and its independently owned worker.
    fn respond(&self, load: WebResourceLoad) {
        let request = load.request();
        let url = request.url.clone().into_url();
        if url.origin().ascii_serialization() != "https://worker-version.test" {
            return;
        }
        let mut response = WebResourceResponse::new(url.clone());
        let (mime, body) = match url.path() {
            "/page" => (
                "text/html",
                include_str!("fixtures/worker_registration.html"),
            ),
            "/version.js" => (
                "application/javascript",
                include_str!("fixtures/service_worker_version.js"),
            ),
            "/switch-dependency" if request.method == http::Method::POST => {
                self.revision.set(self.revision.get() + 1);
                ("text/plain", "updated")
            },
            "/version-dependency.js" => match self.revision.get() {
                0 => ("application/javascript", "self.dependency = 'original';"),
                1 => ("application/javascript", "self.dependency = 'changed';"),
                _ => ("text/plain", "invalid imported script"),
            },
            _ => {
                response.status_code = StatusCode::NOT_FOUND;
                load.intercept(response).finish();
                return;
            },
        };
        response
            .headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        response
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        let mut stream = load.intercept(response);
        stream.send_body_data(body.as_bytes().to_vec());
        stream.finish();
    }
}

impl ServoDelegate for WorkerVersionPage {
    fn load_web_resource(&self, load: WebResourceLoad) {
        self.respond(load);
    }
}

impl WebViewDelegate for WorkerVersionPage {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        self.respond(load);
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if let Some(title) = title.filter(|title| title.starts_with("SW ")) {
            self.result.replace(Some(title));
        }
    }
}

#[test]
fn service_worker_version_replacement_preserves_the_active_script_on_failure() {
    let servo = registration_servo();
    let fixture = Rc::new(WorkerVersionPage::default());
    servo.servo().set_delegate(fixture.clone());
    let _view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url("https://worker-version.test/page?versions".parse().unwrap())
        .delegate(fixture.clone())
        .build();
    let deadline = Instant::now() + Duration::from_secs(65);
    servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
    assert_eq!(fixture.result.take().as_deref(), Some("SW PASS"));
    assert_eq!(fixture.revision.get(), 2);
}

struct ModuleAccessPage {
    page: LoopbackPage,
    destination: String,
    allow: bool,
    prompted: std::cell::Cell<bool>,
}

impl WebViewDelegate for ModuleAccessPage {
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        let expected = format!(
            "Allow {} to connect to {} on your local network for this visit?",
            self.page.origin, self.destination
        );
        if request.requesting_origin() == Some(self.page.origin.as_str())
            && request.local_network_message().as_deref() == Some(expected.as_str())
        {
            self.prompted.set(true);
            if self.allow {
                request.allow();
                return;
            }
        }
        request.deny();
    }

    fn notify_page_title_changed(&self, view: WebView, title: Option<String>) {
        self.page.notify_page_title_changed(view, title);
    }
}

#[test]
fn cross_origin_beacons_preflight_only_non_safelisted_content_types() {
    let servo = ServoTest::new();
    let page_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let page_origin = format!("http://{}", page_listener.local_addr().unwrap());
    let target_origin = format!("http://{}", target_listener.local_addr().unwrap());
    let (page_server, _) = make_server_with_listener(page_listener, |_, res| {
        res.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        *res.body_mut() = make_body(b"<!doctype html><title>SW ready</title>".to_vec());
    });

    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = observed.clone();
    let allowed_origin = HeaderValue::from_str(&page_origin).unwrap();
    let (target_server, _) = make_server_with_listener(target_listener, move |req, res| {
        captured.lock().unwrap().push((
            req.uri().path().to_owned(),
            req.method().clone(),
            req.headers().clone(),
        ));
        res.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allowed_origin.clone());
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type"),
        );
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST"),
        );
        *res.status_mut() = StatusCode::NO_CONTENT;
    });
    let fixture = Rc::new(ModuleAccessPage {
        page: LoopbackPage {
            origin: page_origin.clone(),
            result: Default::default(),
        },
        destination: target_origin.clone(),
        allow: true,
        prompted: Default::default(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(fixture.clone())
        .url(page_origin.parse().unwrap())
        .build();
    let deadline = Instant::now() + Duration::from_secs(30);
    servo.spin(|| fixture.page.result.borrow().is_none() && Instant::now() < deadline);
    assert_eq!(fixture.page.result.take().as_deref(), Some("SW ready"));
    for (path, mime, expected_methods) in [
        ("text", "text/plain", &[http::Method::POST][..]),
        (
            "json",
            "application/json",
            &[http::Method::OPTIONS, http::Method::POST][..],
        ),
    ] {
        let script = format!(
            "navigator.sendBeacon('{target_origin}/{path}', new Blob(['message'], {{type: '{mime}'}}))"
        );
        assert_eq!(
            common::evaluate_javascript(&servo, view.clone(), &script),
            Ok(servo::JSValue::Boolean(true))
        );
        let path = format!("/{path}");
        let deadline = Instant::now() + Duration::from_secs(30);
        servo.spin(|| {
            !observed
                .lock()
                .unwrap()
                .iter()
                .any(|(url, method, _)| *url == path && method == http::Method::POST)
                && Instant::now() < deadline
        });
        let requests = observed.lock().unwrap();
        let methods: Vec<_> = requests
            .iter()
            .filter(|(url, _, _)| *url == path)
            .map(|(_, method, _)| method.clone())
            .collect();
        assert_eq!(methods, expected_methods, "requests to {path}");
        for (_, method, headers) in requests.iter().filter(|(url, _, _)| *url == path) {
            assert_eq!(headers[header::ORIGIN], page_origin.as_str());
            if method == http::Method::OPTIONS {
                assert_eq!(headers[header::ACCESS_CONTROL_REQUEST_METHOD], "POST");
                assert_eq!(
                    headers[header::ACCESS_CONTROL_REQUEST_HEADERS],
                    "content-type"
                );
            } else {
                assert_eq!(headers[header::CONTENT_TYPE], mime);
            }
        }
    }
    assert!(fixture.prompted.get());
    target_server.close();
    page_server.close();
}

#[test]
fn local_web_font_uses_the_owning_documents_permission() {
    const PAGE: &[u8] = br#"<!doctype html><script>
        const url = new URL(location.href).searchParams.get("font");
        const face = new FontFace("Fixture", "url('" + url + "')");
        document.fonts.add(face);
        face.load().then(
            result => document.title = result.status === "loaded" ? "SW LOADED" : "SW EMPTY",
            () => document.title = "SW DENIED");
        </script>"#;
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_fontface_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let received = Arc::new(AtomicUsize::new(0));
    let hits = received.clone();
    let (server, url) =
        make_server_with_listener(TcpListener::bind("127.0.0.1:0").unwrap(), |req, res| {
            if req.uri().path() != "/page" {
                *res.status_mut() = StatusCode::NOT_FOUND;
                return;
            }
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            *res.body_mut() = make_body(PAGE.to_vec());
        });
    let (font_server, font_url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |req, res| {
            if req.uri().path() != "/font.ttf" {
                *res.status_mut() = StatusCode::NOT_FOUND;
                return;
            }
            hits.fetch_add(1, Ordering::SeqCst);
            res.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("font/ttf"));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            *res.body_mut() =
                make_body(include_bytes!("../../../tests/wpt/tests/fonts/Ahem.ttf").to_vec());
        },
    );
    let mut page = url.url().into_url().join("/page").unwrap();
    page.set_host(Some("127.0.0.1")).unwrap();
    let mut font = font_url.url().into_url().join("/font.ttf").unwrap();
    font.set_host(Some("127.0.0.1")).unwrap();
    page.query_pairs_mut().append_pair("font", font.as_str());
    for allow in [false, true] {
        let fixture = Rc::new(ModuleAccessPage {
            page: LoopbackPage {
                origin: page.origin().ascii_serialization(),
                result: Default::default(),
            },
            destination: font.origin().ascii_serialization(),
            allow,
            prompted: Default::default(),
        });
        let _view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(page.clone())
            .delegate(fixture.clone())
            .build();
        let deadline = Instant::now() + Duration::from_secs(30);
        servo.spin(|| fixture.page.result.borrow().is_none() && Instant::now() < deadline);
        assert_eq!(
            fixture.page.result.take().as_deref(),
            Some(if allow { "SW LOADED" } else { "SW DENIED" })
        );
        assert!(
            fixture.prompted.get(),
            "font did not request permission, allow={allow}"
        );
        assert_eq!(received.load(Ordering::SeqCst), usize::from(allow));
    }
    font_server.close();
    server.close();
}

#[test]
fn module_imports_respect_worker_context_and_worklet_network_permission() {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_serviceworker_enabled: true,
            dom_worklet_enabled: true,
            dom_worklet_testing_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let counts: Arc<[AtomicUsize; 5]> = Arc::new(Default::default());
    let start_server = || {
        let received = counts.clone();
        make_server_with_listener(
            TcpListener::bind("127.0.0.1:0").expect("bind module fixture"),
            move |req, res| {
                let (mime, body) = match req.uri().path() {
                    "/page" => (
                        "text/html",
                        include_str!("fixtures/worker_module_imports.html"),
                    ),
                    "/worklet.js" => {
                        received[0].fetch_add(1, Ordering::SeqCst);
                        (
                            "application/javascript",
                            r#"import {marker} from "./dependency.js";
                        registerKeyValue("static", marker);
                        import("./blocked.js").then(
                            () => registerKeyValue("dynamic", "loaded"),
                            e => registerKeyValue("dynamic", e instanceof TypeError ? "TypeError" : e.name));"#,
                        )
                    },
                    "/dependency.js" => {
                        received[1].fetch_add(1, Ordering::SeqCst);
                        (
                            "application/javascript",
                            "export const marker = 'static import';",
                        )
                    },
                    "/blocked.js" => {
                        received[2].fetch_add(1, Ordering::SeqCst);
                        ("application/javascript", "export default 1;")
                    },
                    "/window.js" => {
                        received[3].fetch_add(1, Ordering::SeqCst);
                        ("application/javascript", "export default 42;")
                    },
                    "/denied.js" => {
                        received[4].fetch_add(1, Ordering::SeqCst);
                        ("application/javascript", "export default true;")
                    },
                    "/service.js" => (
                        "application/javascript",
                        r#"onmessage = e => {
                    e.waitUntil(import("./blocked.js").then(
                        () => e.ports[0].postMessage("loaded"),
                        error => e.ports[0].postMessage(error instanceof TypeError ? "TypeError" : error.name)));
                };"#,
                    ),
                    _ => {
                        *res.status_mut() = StatusCode::NOT_FOUND;
                        return;
                    },
                };
                res.headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
                res.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_ORIGIN,
                    HeaderValue::from_static("*"),
                );
                *res.body_mut() = make_body(body.as_bytes().to_vec());
            },
        )
    };
    let (server, url) = start_server();
    let (module_server, module_url) = start_server();
    let mut url = url.url().into_url();
    let mut module_url = module_url.url().into_url();
    url.set_host(Some("127.0.0.1")).expect("set page host");
    module_url
        .set_host(Some("127.0.0.1"))
        .expect("set module host");
    let origin = url.origin().ascii_serialization();
    let destination = module_url.origin().ascii_serialization();
    for allow in [false, true] {
        let fixture = Rc::new(ModuleAccessPage {
            page: LoopbackPage {
                origin: origin.clone(),
                result: Default::default(),
            },
            destination: destination.clone(),
            allow,
            prompted: Default::default(),
        });
        let mut page_url = url.join("/page").expect("local page URL");
        page_url
            .query_pairs_mut()
            .append_pair("modules", &destination);
        if !allow {
            page_url.query_pairs_mut().append_pair("deny", "1");
        }
        let _view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(page_url)
            .delegate(fixture.clone())
            .build();
        let deadline = Instant::now() + Duration::from_secs(30);
        servo.spin(|| fixture.page.result.borrow().is_none() && Instant::now() < deadline);
        assert_eq!(
            fixture.page.result.take().as_deref(),
            Some("SW PASS"),
            "allow={allow}"
        );
        assert!(
            fixture.prompted.get(),
            "missing permission prompt, allow={allow}"
        );
    }
    server.close();
    module_server.close();
    let [worklet, dependency, blocked, window, denied] =
        counts.each_ref().map(|n| n.load(Ordering::SeqCst));
    assert!(worklet > 0 && dependency > 0);
    assert_eq!((blocked, window, denied), (0, 1, 0));
}

// These three reserved origins are served directly by the loopback fixture.
// A genuine loopback resource is always no-store, irrespective of its headers.
#[test]
fn worklet_module_cache_follows_the_top_level_site_across_webviews() {
    use std::io::{BufRead, BufReader, ErrorKind, Write};
    use std::net::TcpStream;
    use std::sync::atomic::AtomicBool;

    fn serve_client(mut socket: TcpStream, module_requests: &AtomicUsize) -> std::io::Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        socket.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut reader = BufReader::new(socket.try_clone()?);
        let mut first = String::new();
        match reader.read_line(&mut first) {
            Ok(0) => return Ok(()),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Ok(());
            },
            result => {
                result?;
            },
        }
        let target = first
            .split_whitespace()
            .nth(1)
            .expect("CONNECT destination");
        assert!(
            first.starts_with("CONNECT ")
                && matches!(target, "192.0.2.1:80" | "192.0.2.2:80" | "192.0.2.3:80")
        );
        let mut lines = reader.lines();
        loop {
            match lines.next().transpose()? {
                Some(line) if line.is_empty() => break,
                Some(_) => continue,
                None => return Ok(()),
            }
        }
        socket.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
        let Some(request) = lines.next().transpose()? else {
            return Ok(());
        };
        let mut origin = None;
        loop {
            let Some(line) = lines.next().transpose()? else {
                return Ok(());
            };
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("origin")
            {
                origin = Some(value.trim().to_owned());
            }
        }
        let (body, mime, cache) = if target == "192.0.2.1:80" {
            assert!(request.starts_with("GET /cached.js "));
            let body = if origin.as_deref() == Some("http://192.0.2.2") {
                "registerKeyValue('site','A');"
            } else {
                assert_eq!(origin.as_deref(), Some("http://192.0.2.3"));
                "registerKeyValue('site','B');"
            };
            module_requests.fetch_add(1, Ordering::SeqCst);
            (body, "application/javascript", "public, max-age=3600")
        } else {
            (
                r#"<!doctype html><script>
                    (async () => {
                        const worklet = new TestWorklet();
                        await worklet.addModule('http://192.0.2.1/cached.js', {credentials:'omit'});
                        document.title = 'SW ' + worklet.lookup('site');
                    })().catch(e => document.title = 'SW FAIL ' + e);
                </script>"#,
                "text/html",
                "no-store",
            )
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nCache-Control: {cache}\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes())
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind module proxy");
    let address = listener.local_addr().expect("proxy address");
    let visits = Arc::new(AtomicUsize::new(0));
    let module_requests = visits.clone();
    let closing = Arc::new(AtomicBool::new(false));
    let stopping = closing.clone();
    let server = std::thread::spawn(move || {
        std::thread::scope(|workers| {
            for incoming in listener.incoming() {
                let socket = incoming.expect("accept local client");
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                let module_requests = &module_requests;
                workers.spawn(move || {
                    if let Err(error) = serve_client(socket, module_requests) {
                        // Closing a WebView can cancel an outstanding request. The page
                        // titles and per-navigation fetch counts below verify delivery.
                        assert!(
                            matches!(
                                error.kind(),
                                ErrorKind::ConnectionReset
                                    | ErrorKind::ConnectionAborted
                                    | ErrorKind::BrokenPipe
                            ),
                            "serve local proxy request: {error}"
                        );
                    }
                });
            }
        })
    });
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_worklet_enabled: true,
            dom_worklet_testing_enabled: true,
            network_http_proxy_uri: format!("http://{address}"),
            network_http_no_proxy: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let mut observations = Vec::new();
    for (url, title, cold) in [
        ("http://192.0.2.2/", "SW A", true),
        ("http://192.0.2.2/", "SW A", false),
        ("http://192.0.2.3/", "SW B", true),
        ("http://192.0.2.2/", "SW A", false),
    ] {
        let fixture = Rc::new(LoopbackPage {
            origin: String::new(),
            result: Default::default(),
        });
        let before = visits.load(Ordering::SeqCst);
        let _view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(url.parse().expect("test URL"))
            .delegate(fixture.clone())
            .build();
        let deadline = Instant::now() + Duration::from_secs(25);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        let actual = fixture.result.take();
        let fetched = visits.load(Ordering::SeqCst) > before;
        let matched = actual.as_deref() == Some(title) && fetched == cold;
        observations.push((url, title, actual, cold, fetched));
        if !matched {
            break;
        }
    }
    drop(servo);
    closing.store(true, Ordering::Release);
    drop(TcpStream::connect(address).expect("wake module proxy"));
    server.join().expect("module proxy finished");
    for (url, title, actual, cold, fetched) in observations {
        assert_eq!(actual.as_deref(), Some(title), "url={url}, cold={cold}");
        assert_eq!(fetched, cold, "url={url}");
    }
}

#[test]
fn workers_receive_events_after_creator_closes() {
    let servo = ServoTest::new_with_builder(|b| {
        b.preferences(Preferences {
            dom_sharedworker_enabled: true,
            dom_serviceworker_enabled: true,
            dom_serviceworker_timeout_seconds: 3,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let scripts = Arc::new(AtomicUsize::new(0));
    let served = scripts.clone();
    let (server, url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |req, res| {
            let (mime, body) = match req.uri().path() {
                "/lifetime" => (
                    "text/html",
                    include_str!("fixtures/lifetime_worker_client.html"),
                ),
                "/shared.js" => (
                    "application/javascript",
                    r#"let count = 0;
                       const id = crypto.randomUUID();
                       onconnect = event => {
                           const port = event.ports[0];
                           port.onmessage = () => port.postMessage(id + ":" + (++count));
                       };"#,
                ),
                "/service.js" => {
                    served.fetch_add(1, Ordering::SeqCst);
                    (
                        "application/javascript",
                        r#"let count = 0;
                           const id = crypto.randomUUID();
                           onmessage = event => {
                               const result = id + ":" + (++count);
                               if (event.data === "hold") {
                                   event.waitUntil(new Promise(resolve => setTimeout(() => {
                                       event.ports[0].postMessage(result);
                                       resolve();
                                   }, 7000)));
                               } else {
                                   event.source.postMessage(result);
                               }
                           };"#,
                    )
                },
                _ => {
                    *res.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            *res.body_mut() = make_body(body.as_bytes().to_vec());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let fixture = Rc::new(LoopbackPage {
        origin: url.origin().ascii_serialization(),
        result: Default::default(),
    });
    let create = |path| {
        WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(url.join(path).unwrap())
            .delegate(fixture.clone())
            .build()
    };
    let result = |view: &WebView| {
        let deadline = Instant::now() + Duration::from_secs(30);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        if fixture.result.borrow().is_none() {
            eprintln!(
                "Timed out in {:?}",
                common::evaluate_javascript(
                    &servo,
                    view.clone(),
                    "JSON.stringify([location.href, self.stage, document.title])"
                )
            );
        }
        let value = fixture
            .result
            .take()
            .expect("workers did not acknowledge the event");
        assert!(!value.starts_with("SW FAIL"), "{value}");
        let (shared, service) = value.trim_start_matches("SW ").split_once('/').unwrap();
        (shared.to_owned(), service.to_owned())
    };
    let creator = create("/lifetime?creator");
    let (sh, sw) = result(&creator);
    let (sh, _) = sh.rsplit_once(':').unwrap();
    assert!(sw.ends_with(":1"));
    let other = create("/lifetime?second");
    let (second_shared, _) = result(&other);
    assert_eq!(second_shared, format!("{sh}:2"));
    drop(creator);
    // A round trip through the remaining view orders the new request after CloseWebView.
    common::evaluate_javascript(&servo, other.clone(), "probe(false, 'hold'); true").unwrap();
    let (third_shared, held) = result(&other);
    assert_eq!(third_shared, format!("{sh}:3"));
    let held_id = held.rsplit_once(':').unwrap().0;
    drop(other);
    let idle = Instant::now() + Duration::from_secs(7);
    servo.spin(|| Instant::now() < idle);
    let reopened = create("/lifetime?reopened");
    let (_, resumed) = result(&reopened);
    let (restarted_id, counter) = resumed.rsplit_once(':').unwrap();
    assert_ne!(
        restarted_id, held_id,
        "idle worker must use a fresh JS realm"
    );
    assert_eq!(counter, "1");
    assert_eq!(
        scripts.load(Ordering::SeqCst),
        1,
        "waking the same registration must reuse its installed script"
    );
    drop(reopened);
    server.close();
}

#[test]
fn fetch_navigation_cancels_the_document_and_finishes_keepalive() {
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    use http_body_util::BodyExt;
    use hyper::body::{Body, Bytes, Frame};
    use tokio::sync::oneshot;
    struct DelayedBody {
        release: oneshot::Receiver<()>,
        completions: Arc<AtomicUsize>,
        finished: bool,
        heartbeat: Pin<Box<tokio::time::Sleep>>,
    }
    impl Body for DelayedBody {
        type Data = Bytes;
        type Error = hyper::Error;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            if self.finished {
                return Poll::Ready(None);
            }
            match Pin::new(&mut self.release).poll(cx) {
                Poll::Pending => {
                    if self.heartbeat.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    self.heartbeat
                        .as_mut()
                        .reset(tokio::time::Instant::now() + Duration::from_millis(100));
                    Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b".")))))
                },
                Poll::Ready(result) => {
                    self.finished = true;
                    if result.is_err() {
                        return Poll::Ready(None);
                    }
                    self.completions.fetch_add(1, Ordering::SeqCst);
                    Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"done")))))
                },
            }
        }
    }

    let servo = ServoTest::new();
    let complete = Arc::new(AtomicUsize::new(0));
    let gates = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let handles = gates.clone();
    let sent = complete.clone();
    let (server, url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |req, res| {
            let path = req.uri().path();
            if matches!(path, "/normal" | "/keep") {
                let (tx, rx) = oneshot::channel();
                assert!(
                    handles
                        .lock()
                        .unwrap()
                        .insert(path.to_owned(), tx)
                        .is_none()
                );
                *res.body_mut() = DelayedBody {
                    release: rx,
                    completions: sent.clone(),
                    finished: false,
                    heartbeat: Box::pin(tokio::time::sleep(Duration::ZERO)),
                }
                .boxed();
                return;
            }
            let html = match path {
                "/start" => {
                    r#"<!doctype html><script>for(const [path,keepalive] of [["normal",false],["keep",true]]) { fetch("/"+path,{keepalive}).then(r=>r.text()).then(s=>localStorage.setItem(path,s)).catch(()=>{}); }</script>"#
                },
                "/replacement" => "<!doctype html><title>SW replacement</title>",
                _ => {
                    *res.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
            *res.body_mut() = make_body(html.as_bytes().to_vec());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let fixture = Rc::new(LoopbackPage {
        origin: url.origin().ascii_serialization(),
        result: Default::default(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(url.join("/start").unwrap())
        .delegate(fixture.clone())
        .build();
    let until = Instant::now() + Duration::from_secs(20);
    servo.spin(|| gates.lock().unwrap().len() < 2 && Instant::now() < until);
    let mut pending = std::mem::take(&mut *gates.lock().unwrap());
    assert_eq!(
        pending.len(),
        2,
        "server must have received both requests before navigation"
    );
    let normal = pending.remove("/normal").unwrap();
    let keep = pending.remove("/keep").unwrap();
    view.load(url.join("/replacement").unwrap());
    let until = Instant::now() + Duration::from_secs(20);
    servo.spin(|| {
        (fixture.result.borrow().is_none() || !normal.is_closed()) && Instant::now() < until
    });
    assert_eq!(fixture.result.take().as_deref(), Some("SW replacement"));
    assert!(
        normal.is_closed(),
        "ordinary request remained active after navigation"
    );
    assert!(keep.send(()).is_ok(), "keepalive was cancelled");
    let until = Instant::now() + Duration::from_secs(10);
    servo.spin(|| complete.load(Ordering::SeqCst) == 0 && Instant::now() < until);
    assert_eq!(complete.load(Ordering::SeqCst), 1);
    assert_eq!(
        common::evaluate_javascript(
            &servo,
            view,
            "localStorage.getItem('normal')===null && localStorage.getItem('keep')===null"
        ),
        Ok(servo::JSValue::Boolean(true))
    );
    server.close();
}

#[test]
fn document_preload_serves_only_one_consumer() {
    let profile = tempfile::tempdir().unwrap();
    let servo = ServoTest::new_with_builder(|builder| {
        builder.opts(servo::Opts {
            storage_directory: Some(profile.path().to_owned()),
            ..crate::common::test_opts()
        })
    });
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let (server, url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |req, res| {
            let (mime, body) = match req.uri().path() {
                "/" => (
                    "text/html",
                    include_str!("fixtures/document_preload.html").to_owned(),
                ),
                "/asset" => (
                    "text/plain",
                    (count.fetch_add(1, Ordering::SeqCst) + 1).to_string(),
                ),
                _ => {
                    *res.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            *res.body_mut() = make_body(body.into_bytes());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let fixture = Rc::new(LoopbackPage {
        origin: url.origin().ascii_serialization(),
        result: Default::default(),
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(url)
        .delegate(fixture.clone())
        .build();
    let deadline = Instant::now() + Duration::from_secs(60);
    servo.spin(|| {
        fixture.result.borrow().is_none()
            && view.page_title().as_deref() != Some("Error loading page")
            && Instant::now() < deadline
    });
    if view.page_title().as_deref() == Some("Error loading page") {
        panic!(
            "fixture navigation failed: {:?}",
            common::evaluate_javascript(&servo, view.clone(), "document.body.textContent")
        );
    }
    assert_eq!(
        fixture.result.take().as_deref(),
        Some("SW 1,2"),
        "page {:?}, load {:?}, HTTP requests to /asset: {}",
        view.page_title(),
        view.load_status(),
        hits.load(Ordering::SeqCst)
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.close();
}

/// Observe optional interception and persistent registration independently of HTTP caching.
#[test]
fn service_worker_capabilities_across_process_restart() {
    use std::process::Command;
    const PROFILE: &str = "SECRO_WORKER_RESTART_PROFILE";
    if let Some(directory) = std::env::var_os(PROFILE) {
        let origin = std::env::var("SECRO_WORKER_RESTART_ORIGIN").unwrap();
        let path = std::env::var("SECRO_WORKER_RESTART_PATH").unwrap();
        let directory = std::path::PathBuf::from(directory);
        let servo = ServoTest::new_with_builder(|b| {
            b.opts(servo::Opts {
                storage_directory: Some(directory.clone()),
                ..crate::common::test_opts()
            })
            .preferences(Preferences {
                dom_serviceworker_enabled: true,
                dom_cookiestore_enabled: true,
                dom_serviceworker_timeout_seconds: 1,
                network_http_proxy_uri: String::new(),
                network_https_proxy_uri: String::new(),
                ..Default::default()
            })
        });
        let fixture = Rc::new(LoopbackPage {
            origin: origin.clone(),
            result: Default::default(),
        });
        let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(format!("{origin}/{path}").parse().unwrap())
            .delegate(fixture.clone())
            .build();
        let deadline = Instant::now() + Duration::from_secs(60);
        servo.spin(|| fixture.result.borrow().is_none() && Instant::now() < deadline);
        let result = fixture.result.take().unwrap_or_else(|| {
            panic!(
                "no observation from service worker client at {path}, last title {:?}",
                view.page_title()
            )
        });
        let report = result.strip_prefix("SW ").unwrap();
        let _: serde_json::Value = serde_json::from_str(report).expect(&result);
        std::fs::write(directory.join(format!("{path}.json")), report).unwrap();
        return;
    }
    let network_hits = Arc::new(AtomicUsize::new(0));
    let served = network_hits.clone();
    let (server, url) = make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        move |req, res| {
            let (mime, body) = match req.uri().path() {
                "/install" | "/client" => (
                    "text/html",
                    include_str!("fixtures/service_worker_restart.html"),
                ),
                "/worker.js" => (
                    "application/javascript",
                    r##"
                    const boot = crypto.randomUUID();
                    const dependency = "data:text/javascript," + encodeURIComponent("self.importRuns = (self.importRuns ?? 0) + 1");
                    importScripts(dependency, dependency);
                    function checkInstalledImports() {
                        const before = self.importRuns;
                        importScripts(dependency);
                        let lateError;
                        try {
                            importScripts("data:text/javascript,self.lateImportRan=true");
                        } catch (error) { lateError = error.name; }
                        return before >= 2 && self.importRuns === before + 1 &&
                            lateError === "NetworkError" && !self.lateImportRan;
                    }
                    const events = [];
                    let firstEvent;
                    self.oncookiechange = event => {
                        firstEvent ??= "cookiechange";
                        events.push({changed: event.changed.map(c => c.name),
                            value: event.changed[0]?.value, deleted: event.deleted.map(c => c.name)});
                        if (event.changed.some(c => c.name === "marker")) {
                            const updates = new BroadcastChannel("subscription-updates");
                            updates.postMessage(boot);
                            updates.close();
                        }
                    };
                    self.onmessage = async e => {
                        firstEvent ??= "message";
                        if (e.data === "events") {
                            e.ports[0].postMessage({boot, firstEvent, events, origin: self.origin, imports: checkInstalledImports()});
                            return;
                        }
                        try {
                            const results = [(await cookieStore.get("stage_fixture"))?.value];
                            for (const operation of ["get", "getAll"]) {
                                for (const url of ["http://[", "/different-path", self.location.href + "#fragment"]) {
                                    try {
                                        await cookieStore[operation]({name: "test", url});
                                        results.push("ok");
                                    } catch (error) { results.push(error.name); }
                                }
                            }
                            const subscriptions = await self.registration.cookies.getSubscriptions();
                            e.ports[0].postMessage({
                                results, boot, origin: self.origin, imports: checkInstalledImports(),
                                names: subscriptions.map(s => s.name), url: subscriptions[0]?.url,
                                fetchEvent: typeof FetchEvent === "function" && typeof FetchEvent.prototype.respondWith === "function"
                            });
                        } catch (error) { e.ports[0].postMessage({error: String(error)}); }
                    };
                    self.addEventListener("fetch", e => {
                        const path = new URL(e.request.url).pathname;
                        if (path === "/controlled-nav" && e.request.mode === "navigate")
                            e.respondWith(new Response("<title>controlled navigation</title>", {headers: {"Content-Type": "text/html"}}));
                        if (path === "/probe") e.respondWith(new Response("worker"));
                        if (path === "/echo") e.respondWith(e.request.text().then(body => new Response(
                            e.request.method + ":" + e.request.headers.get("x-probe") + ":" + body
                        )));
                        if (path === "/reject") e.respondWith(Promise.reject(Error("fixture")));
                        if (path === "/prevent") e.preventDefault();
                    });"##,
                ),
                "/cookie-check" => {
                    let present = req
                        .headers()
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.split("; ").any(|c| c == "stage_fixture=window"));
                    ("text/plain", if present { "present" } else { "missing" })
                },
                "/pass-post" if req.method() == "POST" => {
                    *res.body_mut() = req.into_body().boxed();
                    return;
                },
                "/controlled-nav" | "/probe" | "/echo" | "/reject" | "/prevent" => {
                    served.fetch_add(1, Ordering::SeqCst);
                    ("text/plain", "network")
                },
                _ => {
                    *res.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
            };
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            *res.body_mut() = make_body(body.as_bytes().to_vec());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let profile = tempfile::tempdir().unwrap();
    for path in ["install", "client"] {
        let before = network_hits.load(Ordering::SeqCst);
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "service_worker_capabilities_across_process_restart"
                ])
                .env(PROFILE, profile.path())
                .env(
                    "SECRO_WORKER_RESTART_ORIGIN",
                    url.origin().ascii_serialization()
                )
                .env("SECRO_WORKER_RESTART_PATH", path)
                .status()
                .unwrap()
                .success()
        );
        let report: serde_json::Value = serde_json::from_slice(
            &std::fs::read(profile.path().join(format!("{path}.json"))).unwrap(),
        )
        .unwrap();
        eprintln!("worker restart {path}: {report}");
        assert_eq!(
            report["profile"], "present",
            "both launches must use the same disk profile"
        );
        assert_eq!(
            report["registered"], true,
            "missing registration after {path}"
        );
        assert_eq!(
            report["controlled"], true,
            "missing controller after {path}"
        );
        let expected = serde_json::json!([
            "TypeError",
            "TypeError",
            "ok",
            "TypeError",
            "TypeError",
            "ok"
        ]);
        assert_eq!(report["windowQueries"], expected);
        if report["registered"] == true {
            let worker_queries = report["workerQueries"].as_array().unwrap();
            assert_eq!(worker_queries[0], "window");
            assert_eq!(
                &worker_queries[1..],
                expected.as_array().unwrap().as_slice()
            );
        }
        assert_eq!(report["fetchEvent"], true, "FetchEvent after {path}");
        assert_eq!(
            report["response"], "worker",
            "controller response after {path}"
        );
        assert_eq!(
            network_hits.load(Ordering::SeqCst),
            before,
            "intercepted request reached the server after {path}"
        );
    }
    server.close();
}
