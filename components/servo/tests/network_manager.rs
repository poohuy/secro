/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::rc::Rc;
use std::time::{Duration, Instant};

use servo::{CacheEntry, JSValue, LoadStatus, Opts, Preferences, WebView, WebViewBuilder};

use crate::common::{LOOPBACK_TIMEOUT, ServoTest, WebViewDelegateImpl, evaluate_javascript};

// Emulate a public HTTP origin entirely on loopback. Real local-network responses
// are deliberately no-store, even when a local server advertises a positive max-age.
fn cache_fixture(profile: &std::path::Path) -> (ServoTest, url::Url, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(LOOPBACK_TIMEOUT)).unwrap();
        for (start, response) in [
            (
                "CONNECT 192.0.2.1:80 ",
                "HTTP/1.1 200 Connection Established\r\n\r\n",
            ),
            (
                "GET / ",
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: max-age=3600\r\nContent-Length: 5\r\nConnection: close\r\n\r\nHello",
            ),
        ] {
            let mut headers = BufReader::new(&socket).lines();
            assert!(headers.next().unwrap().unwrap().starts_with(start));
            while !headers.next().unwrap().unwrap().is_empty() {}
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    let servo = ServoTest::new_with_builder(|b| {
        b.opts(Opts {
            storage_directory: Some(profile.into()),
            ..crate::common::test_opts()
        })
        .preferences(Preferences {
            network_http_proxy_uri: proxy,
            network_https_proxy_uri: String::new(),
            network_connection_timeout: LOOPBACK_TIMEOUT.as_secs(),
            ..Default::default()
        })
    });
    (servo, "http://192.0.2.1/".parse().unwrap(), server)
}

fn wait_for_test_page(servo: &ServoTest, view: &WebView, url: &url::Url) {
    let until = Instant::now() + LOOPBACK_TIMEOUT + Duration::from_secs(5);
    servo.spin(|| {
        (view.url().as_ref() != Some(url) || view.load_status() != LoadStatus::Complete) &&
            Instant::now() < until
    });
    assert_eq!(view.url().as_ref(), Some(url));
    assert_eq!(view.load_status(), LoadStatus::Complete);
    assert_eq!(
        evaluate_javascript(servo, view.clone(), "document.body.textContent.trim()"),
        Ok(JSValue::String("Hello".into()))
    );
}

#[test]
fn certificate_warning_requires_trusted_input_and_stays_profile_scoped() -> Result<(), &'static str>
{
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use net::test_util::{make_body, make_ssl_server_with_listener};
    use servo::{MouseButton, PermissionRequest, WebViewDelegate};
    use webrender_api::units::DevicePoint;

    struct CertificatePage {
        origin: String,
        prompts: Cell<u32>,
    }
    impl WebViewDelegate for CertificatePage {
        fn notify_new_frame_ready(&self, view: WebView) {
            view.paint();
        }

        fn request_permission(&self, _: WebView, request: PermissionRequest) {
            let expected = format!(
                "Allow {} to connect to {} on your local network for this visit?",
                self.origin, self.origin
            );
            if request.requesting_origin() == Some(self.origin.as_str()) &&
                request.local_network_message().as_deref() == Some(expected.as_str())
            {
                self.prompts.set(self.prompts.get() + 1);
                request.allow();
            } else {
                request.deny();
            }
        }
    }
    let profile = tempfile::tempdir().expect("certificate test profile");
    let servo = ServoTest::new_with_builder(|b| {
        b.opts(Opts {
            storage_directory: Some(profile.path().to_owned()),
            ..crate::common::test_opts()
        })
        .preferences(Preferences {
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            network_connection_timeout: LOOPBACK_TIMEOUT.as_secs(),
            ..Default::default()
        })
    });
    let requests = Arc::new(AtomicUsize::new(0));
    let served = requests.clone();
    let entries = Arc::new(AtomicUsize::new(0));
    let redirects = entries.clone();
    let (server, base) = make_ssl_server_with_listener(
        TcpListener::bind("127.0.0.1:0").expect("bind local TLS server"),
        move |request, response| {
            if request.uri().path() == "/entry" {
                redirects.fetch_add(1, Ordering::SeqCst);
                *response.status_mut() = http::StatusCode::FOUND;
                response.headers_mut().insert(
                    http::header::LOCATION,
                    http::HeaderValue::from_static("/accepted"),
                );
                return;
            }
            if request.uri().path() != "/accepted" {
                *response.status_mut() = http::StatusCode::NOT_FOUND;
                return;
            }
            served.fetch_add(1, Ordering::SeqCst);
            response.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/html"),
            );
            response.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("no-store"),
            );
            *response.body_mut() =
                make_body(b"<!doctype html><title>Local TLS page</title>".to_vec());
        },
    );
    let mut url = base.url().into_url();
    url.set_scheme("https").expect("HTTPS fixture URL");
    url.set_host(Some("127.0.0.1"))
        .expect("loopback fixture host");
    url.set_path("/entry");
    let delegate = Rc::new(CertificatePage {
        origin: url.origin().ascii_serialization(),
        prompts: Cell::new(0),
    });
    let open = |private| {
        WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .delegate(delegate.clone())
            .private(private)
            .url(url.clone())
            .build()
    };
    let wait_title = |view: &WebView, title: &str, stage: &str| {
        let deadline = Instant::now() + LOOPBACK_TIMEOUT + Duration::from_secs(5);
        servo.spin(|| {
            view.page_title().as_deref() != Some(title) &&
                !(view.page_title().as_deref() == Some("Error loading page") &&
                    matches!(
                        view.load_status(),
                        LoadStatus::Complete | LoadStatus::Stopped
                    )) &&
                Instant::now() < deadline
        });
        let actual = view.page_title();
        if actual.as_deref() != Some(title) {
            assert!(
                matches!(
                    view.load_status(),
                    servo::LoadStatus::Complete | servo::LoadStatus::Stopped
                ),
                "{stage}: expected {title}, last title {actual:?}, status {:?}",
                view.load_status()
            );
            let detail = evaluate_javascript(
                &servo,
                view.clone(),
                "document.body.innerText.slice(0, 200)",
            );
            assert_eq!(
                actual.as_deref(),
                Some(title),
                "{stage}: expected {title}, {detail:?}"
            );
        }
    };
    let view = open(false);
    wait_title(&view, "Certificate error", "first navigation");
    assert_eq!(
        evaluate_javascript(
            &servo,
            view.clone(),
            "(() => { const button = document.getElementById('allow'); button.click(); return !button.disabled; })()"
        ),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_eq!(entries.load(Ordering::SeqCst), 0);
    assert_eq!(delegate.prompts.get(), 0);

    let frame = Rc::new(std::cell::Cell::new(None));
    let rendered = frame.clone();
    view.take_screenshot(None, move |result| rendered.set(Some(result.is_ok())));
    let deadline = Instant::now() + Duration::from_secs(15);
    servo.spin(|| frame.get().is_none() && Instant::now() < deadline);
    assert_eq!(frame.get(), Some(true), "certificate page failed to paint");
    let position = evaluate_javascript(
        &servo,
        view.clone(),
        "(() => { const rect = document.getElementById('allow').getBoundingClientRect(); return [rect.x + rect.width/2, rect.y + rect.height/2]; })()",
    );
    let Ok(JSValue::Array(point)) = position else {
        return Err("certificate button missing");
    };
    let [JSValue::Number(x), JSValue::Number(y)] = point.as_slice() else {
        return Err("invalid certificate button coordinates");
    };
    common::click_at_point(
        &view,
        DevicePoint::new(*x as f32, *y as f32),
        MouseButton::Primary,
    );
    wait_title(&view, "Local TLS page", "confirmed navigation");
    assert_eq!(entries.load(Ordering::SeqCst), 1);
    assert_eq!(
        delegate.prompts.get(),
        1,
        "separate permission for the local redirect"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let private = open(true);
    wait_title(&private, "Certificate error", "private navigation");
    assert_eq!(entries.load(Ordering::SeqCst), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    server.close();
    Ok(())
}

#[test]
fn test_cache_entries() {
    let profile = tempfile::tempdir().unwrap();
    let (servo, url, server) = cache_fixture(profile.path());
    assert!(servo.servo().network_manager().cache_entries().is_empty());
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(url.clone())
        .build();
    wait_for_test_page(&servo, &view, &url);
    server.join().unwrap();
    assert_eq!(
        servo.servo().network_manager().cache_entries(),
        [CacheEntry::new(url.to_string())]
    );
}

#[test]
fn test_clear_cache() {
    let profile = tempfile::tempdir().unwrap();
    let (servo, url, server) = cache_fixture(profile.path());
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(url.clone())
        .build();
    wait_for_test_page(&servo, &view, &url);
    server.join().unwrap();
    let manager = servo.servo().network_manager();
    assert_eq!(manager.cache_entries(), [CacheEntry::new(url.to_string())]);
    manager.clear_cache().unwrap();
    assert!(manager.cache_entries().is_empty());
}

#[test]
fn webdriver_cookies_use_the_active_document_and_keep_http_only_values_out_of_script() {
    use cookie::Cookie;
    use embedder_traits::{WebDriverCommandMsg, WebDriverCookieCommand, WebDriverErrorStatus};
    use servo_base::generic_channel;
    let profile = tempfile::tempdir().unwrap();
    let servo = ServoTest::new_with_builder(|builder| {
        builder
            .opts(Opts {
                storage_directory: Some(profile.path().to_owned()),
                ..crate::common::test_opts()
            })
            .preferences(Preferences {
                network_http_proxy_uri: String::new(),
                network_https_proxy_uri: String::new(),
                ..Default::default()
            })
    });
    let (server, url) = net::test_util::make_server_with_listener(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        |_, response| {
            response.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/html"),
            );
            for value in ["x".repeat(4095), "y".repeat(4096)] {
                response.headers_mut().append(
                    http::header::SET_COOKIE,
                    http::HeaderValue::from_str(&format!("a={value}; Path=/")).unwrap(),
                );
            }
            *response.body_mut() = net::test_util::make_body(b"<body>Hello</body>".to_vec());
        },
    );
    let mut url = url.url().into_url();
    url.set_host(Some("127.0.0.1")).unwrap();
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(url.clone())
        .build();
    wait_for_test_page(&servo, &view, &url);
    let private_view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .private(true)
        .url(url.clone())
        .build();
    wait_for_test_page(&servo, &private_view, &url);
    server.close();

    for loaded_view in [&view, &private_view] {
        assert_eq!(
            evaluate_javascript(
                &servo,
                loaded_view.clone(),
                r#"(() => {
                const accepted = "a=" + "x".repeat(4095);
                const fromHeaders = document.cookie === accepted;
                document.cookie = "a=" + "z".repeat(4096) + "; Path=/";
                const previousSurvived = document.cookie === accepted;
                document.cookie = "a=; Max-Age=0; Path=/";
                return fromHeaders && previousSurvived && document.cookie === "";
            })()"#
            ),
            Ok(JSValue::Boolean(true)),
        );
    }

    let context = view.id().into();
    let dispatch = |command| {
        servo
            .servo()
            .execute_webdriver_command(WebDriverCommandMsg::Cookies(context, command))
    };
    let set = |cookie| {
        let (reply, result) = generic_channel::channel().unwrap();
        dispatch(WebDriverCookieCommand::Add(cookie, reply));
        result
            .try_recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("WebDriver cookie command did not reply"))
    };
    let get = || {
        let (reply, result) = generic_channel::channel().unwrap();
        dispatch(WebDriverCookieCommand::Get(Some("session".into()), reply));
        result
            .try_recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("WebDriver cookie command did not reply"))
            .unwrap()
    };

    set(Cookie::build(("session", "fixture"))
        .http_only(true)
        .build())
    .unwrap();
    assert!(matches!(
        set(Cookie::new("session", "y".repeat(4090))),
        Err(WebDriverErrorStatus::UnableToSetCookie)
    ));
    assert_eq!(get()[0].value(), "fixture");
    let (reply, result) = generic_channel::channel().unwrap();
    servo
        .servo()
        .execute_webdriver_command(WebDriverCommandMsg::Cookies(
            private_view.id().into(),
            WebDriverCookieCommand::Get(None, reply),
        ));
    assert!(
        result
            .try_recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("private WebDriver cookie command did not reply"))
            .unwrap()
            .is_empty()
    );
    let document_cookies = || evaluate_javascript(&servo, view.clone(), "document.cookie").unwrap();
    assert_eq!(document_cookies(), JSValue::String(String::new()));
    evaluate_javascript(&servo, view.clone(), "document.cookie = 'visible=one'").unwrap();
    assert_eq!(document_cookies(), JSValue::String("visible=one".into()));
    assert!(matches!(
        set(Cookie::build(("x", "one"))
            .domain("unrelated.example")
            .build()),
        Err(WebDriverErrorStatus::InvalidCookieDomain)
    ));
    assert!(matches!(
        set(Cookie::build(("x", "one")).secure(true).build()),
        Err(WebDriverErrorStatus::UnableToSetCookie)
    ));

    let (reply, result) = generic_channel::channel().unwrap();
    dispatch(WebDriverCookieCommand::Delete(
        Some("session".into()),
        reply,
    ));
    result
        .try_recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| panic!("WebDriver cookie command did not reply"))
        .unwrap();
    assert!(get().is_empty());
    assert_eq!(document_cookies(), JSValue::String("visible=one".into()));
    let (reply, result) = generic_channel::channel().unwrap();
    dispatch(WebDriverCookieCommand::Delete(None, reply));
    result
        .try_recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| panic!("WebDriver cookie command did not reply"))
        .unwrap();
    assert_eq!(document_cookies(), JSValue::String(String::new()));
}

#[test]
fn blank_start_and_connectivity_changes_make_no_http_proxy_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let profile = tempfile::tempdir().unwrap();
    let servo = ServoTest::new_with_builder(|builder| {
        builder
            .opts(Opts {
                storage_directory: Some(profile.path().into()),
                ..crate::common::test_opts()
            })
            .preferences(Preferences {
                network_http_proxy_uri: proxy.clone(),
                network_https_proxy_uri: proxy,
                network_connection_timeout: LOOPBACK_TIMEOUT.as_secs(),
                dom_network_online_state_enabled: true,
                ..Default::default()
            })
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url("about:blank".parse().unwrap())
        .build();
    evaluate_javascript(
        &servo,
        view.clone(),
        "
        const transitions = [];
        addEventListener('offline', () => transitions.push('offline'));
        addEventListener('online', () => {
            transitions.push('online');
            setTimeout(() => document.title = transitions.join(','), 250);
        });
        void 0;
    ",
    )
    .unwrap();
    let manager = servo.servo().network_manager();
    manager.set_online_state(false);
    manager.set_online_state(true);
    let deadline = Instant::now() + Duration::from_secs(15);
    servo.spin(|| {
        view.page_title().as_deref() != Some("offline,online") && Instant::now() < deadline
    });
    assert_eq!(view.page_title().as_deref(), Some("offline,online"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    // A deliberate navigation must reach this same listener, establishing that
    // the monitor was connected to the browser's HTTP stack throughout the test.
    let started = Instant::now();
    view.load("http://192.0.2.1/check".parse().unwrap());
    let connection = std::cell::RefCell::new(None);
    let deadline = started + LOOPBACK_TIMEOUT;
    servo.spin(|| match listener.accept() {
        Ok((stream, _)) => {
            connection.replace(Some(stream));
            false
        },
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Instant::now() < deadline,
        Err(e) => panic!("test proxy accept failed: {e}"),
    });
    let mut stream = connection
        .into_inner()
        .expect("explicit navigation reached the proxy");
    let accepted = started.elapsed();
    stream.set_nonblocking(false).unwrap();
    let request = std::thread::spawn(move || {
        stream.set_read_timeout(Some(LOOPBACK_TIMEOUT)).unwrap();
        let mut line = String::new();
        BufReader::new(&stream)
            .read_line(&mut line)
            .unwrap_or_else(|error| {
                panic!(
                    "test proxy accepted after {accepted:?}, read failed after {:?}: {error}",
                    started.elapsed()
                )
            });
        eprintln!(
            "test proxy accepted after {accepted:?}, received {} bytes after {:?}",
            line.len(),
            started.elapsed()
        );
        stream
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        line
    });
    servo.spin(|| !request.is_finished());
    let first_line = request.join().unwrap();
    assert!(first_line.starts_with("CONNECT 192.0.2.1:80 "));
}

#[test]
fn test_set_network_online() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_network_online_state_enabled: true,
            ..Default::default()
        })
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "addEventListener('online', () => console.log('online'))",
    )
    .unwrap();
    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "addEventListener('offline', () => console.log('offline'))",
    )
    .unwrap();

    let network_manager = servo_test.servo().network_manager();
    network_manager.set_online_state(false);
    network_manager.set_online_state(true);

    servo_test.spin({
        let delegate = delegate.clone();
        move || delegate.console_messages.borrow().len() < 2
    });
    assert_eq!(
        delegate
            .console_messages
            .borrow()
            .iter()
            .map(|p| p.1.clone())
            .collect::<Vec<_>>(),
        vec!["offline".to_string(), "online".to_string(),]
    );
}
