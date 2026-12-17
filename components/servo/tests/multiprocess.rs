/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Unit tests exercising Servo API functionality with multiprocess mode enabled.
//!
//! Servo options are process-global and only one Servo instance can be built
//! per process, so the custom `main` harness below runs each scenario in its
//! own child process (see `.config/nextest.toml`). Assertions may panic only
//! on test failure.

mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use common::{ServoTest, WebViewDelegateImpl, evaluate_javascript};
use embedder_traits::WebResourceResponse;
use http::{HeaderValue, StatusCode, header};
use servo::{
    JSValue, WebResourceLoad, WebView, WebViewBuilder, WebViewDelegate, run_content_process,
};
use servo_config::{opts, prefs};

fn test_multiprocess_preference_observer() {
    let profile = tempfile::tempdir().unwrap();
    let servo_test = ServoTest::new_with_builder(|builder| {
        builder
            .preferences(servo::Preferences {
                dom_cookiestore_enabled: true,
                ..Default::default()
            })
            .opts(opts::Opts {
                multiprocess: true,
                // Production default: exercise the OS sandbox on supported
                // platforms (macOS Seatbelt, Linux 6.7+/Landlock ABI v4+).
                // Unsupported platforms/kernels fail closed as required, so
                // this test runs only where a supported backend exists (CI
                // Linux runners use a Landlock-enabled kernel).
                sandbox: true,
                storage_directory: Some(profile.path().into()),
                ..Default::default()
            })
    });

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.ServoTestUtils");
    assert_eq!(result, Ok(JSValue::Undefined));

    let mut prefs = prefs::get().clone();
    prefs.dom_servo_helpers_enabled = true;
    prefs::set(prefs);

    delegate.load_status_changed.set(false);
    webview.reload();
    servo_test.spin(move || !delegate.load_status_changed.get());

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.ServoTestUtils");
    assert!(matches!(result, Ok(JSValue::Object(..))));

    struct Site;
    impl WebViewDelegate for Site {
        fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
            let url = load.request().url.clone().into_url();
            let (mime, body) = match url.path() {
                "/owner" => ("text/plain", url.host_str().unwrap()),
                "/" => (
                    "text/html",
                    r#"<!doctype html><script>
                    (async () => {
                        document.title = "opening cookie store";
                        if (await cookieStore.get("profile_fixture")) throw Error("unexpected existing cookie");
                        await cookieStore.set("profile_fixture", location.hostname);
                        if (document.cookie !== "profile_fixture=" + location.hostname) throw Error("document cookie mismatch");
                        const cookie = await cookieStore.get("profile_fixture");
                        if (cookie?.value !== location.hostname) throw Error("Cookie Store value mismatch");
                        document.cookie = "invalid=one; SameSite=None";
                        document.cookie = "insecure=two; Partitioned";
                        document.cookie = "partition=two; Partitioned; Secure";
                        if (await cookieStore.get("invalid") || await cookieStore.get("insecure"))
                            throw Error("cookie without required Secure attribute was stored");
                        if ((await cookieStore.get("partition"))?.value !== "two")
                            throw Error("partitioned cookie missing in its top-level site");
                        const owner = await (await fetch("/owner")).text();
                        document.title = owner;
                    })().catch(error => document.title = "error: " + error);
                </script>"#,
                ),
                _ => return,
            };
            let body = body.as_bytes().to_vec();
            let mut response = WebResourceResponse::new(url);
            response
                .headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            let mut stream = load.intercept(response);
            stream.send_body_data(body);
            stream.finish();
        }
    }
    let site = Rc::new(Site);
    for host in ["first.test", "second.test"] {
        let loaded = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
            .url(format!("https://{host}/").parse().unwrap())
            .delegate(site.clone())
            .build();
        let until = Instant::now() + Duration::from_secs(60);
        servo_test.spin(|| {
            let title = loaded.page_title();
            title.as_deref() != Some(host)
                && !title.is_some_and(|s| s.starts_with("error: "))
                && Instant::now() < until
        });
        assert_eq!(loaded.page_title().as_deref(), Some(host));
    }

    // Exercise process-isolated dedicated workers in a fresh process because
    // Servo options are process-global.
    let status = std::process::Command::new(
        std::env::current_exe().expect("current test executable"),
    )
    .arg("--run-dedicated-worker-isolation")
    .status()
    .expect("start dedicated worker isolation test");
    assert!(status.success(), "dedicated worker isolation test failed");
}

fn dedicated_worker_process_isolation() {
    let profile = tempfile::tempdir().expect("profile tempdir");
    let servo_test = ServoTest::new_with_builder(|builder| {
        builder
            .preferences(servo::Preferences {
                network_http_proxy_uri: String::new(),
                network_https_proxy_uri: String::new(),
                ..Default::default()
            })
            .opts(opts::Opts {
                multiprocess: true,
                sandbox: true,
                storage_directory: Some(profile.path().into()),
                ..Default::default()
            })
    });

    struct WorkerProcessDelegate;
    impl WebViewDelegate for WorkerProcessDelegate {
        fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
            let url = load.request().url.clone().into_url();
            let (mime, body, csp): (&str, &str, Option<&'static str>) = match url.path() {
                "/page" => (
                    "text/html",
                    r#"<!doctype html>
<title>wait</title>
<script>
const results = {};
function report() {
    if (results.allowed && results.blocked && results.port && results.nested && results.module)
        document.title = 'worker:' + results.allowed + '|' + results.blocked + '|' + results.port + '|' + results.nested + '|' + results.module;
}
function fail(name) {
    return event => { document.title = 'worker-error:' + (event.message || name); };
}
const allowed = new Worker('/worker.js');
allowed.onmessage = event => { results.allowed = event.data; report(); };
allowed.onerror = fail('allowed');
const blocked = new Worker('/blocked.js');
blocked.onmessage = event => { results.blocked = event.data; report(); };
blocked.onerror = fail('blocked');
const channel = new MessageChannel();
channel.port1.onmessage = event => { results.port = event.data; report(); };
const portWorker = new Worker('/port.js');
portWorker.onerror = fail('port');
portWorker.postMessage('ping', [channel.port2]);
const nested = new Worker('/nested-parent.js');
nested.onmessage = event => { results.nested = event.data; report(); };
nested.onerror = fail('nested');
const moduleWorker = new Worker('/module.js', {type: 'module'});
moduleWorker.onmessage = event => { results.module = event.data; report(); };
moduleWorker.onerror = fail('module');
</script>"#,
                    None,
                ),
                "/worker.js" => (
                    "application/javascript",
                    r#"importScripts('/imported.js');
fetch('/probe').then(
    response => postMessage('ok:' + importedValue + ':' + response.status),
    error => postMessage('blocked:' + error.name)
);"#,
                    Some("connect-src 'self'"),
                ),
                "/blocked.js" => (
                    "application/javascript",
                    r#"fetch('/probe').then(
    response => postMessage('allowed:' + response.status),
    error => postMessage('blocked:' + error.name)
);"#,
                    Some("connect-src 'none'"),
                ),
                "/port.js" => (
                    "application/javascript",
                    r#"onmessage = event => event.ports[0].postMessage('pong:' + event.data);"#,
                    None,
                ),
                "/nested-parent.js" => (
                    "application/javascript",
                    r#"const child = new Worker('/nested-child.js');
child.onmessage = event => postMessage('nested:' + event.data);
child.onerror = () => postMessage('nested:child-error');"#,
                    Some("connect-src 'self'"),
                ),
                "/nested-child.js" => (
                    "application/javascript",
                    r#"fetch('/probe').then(
    response => postMessage('allowed:' + response.status),
    error => postMessage('blocked:' + error.name)
);"#,
                    Some("connect-src 'none'"),
                ),
                "/module.js" => (
                    "application/javascript",
                    r#"import { value } from '/module-dep.js';
fetch('/probe').then(
    response => postMessage('ok:' + value + ':' + response.status),
    error => postMessage('blocked:' + error.name)
);"#,
                    Some("connect-src 'self'"),
                ),
                "/module-dep.js" => ("application/javascript", "export const value = 7;", None),
                "/imported.js" => ("application/javascript", "var importedValue = 42;", None),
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

    let delegate = Rc::new(WorkerProcessDelegate);
    let view = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .url("https://wtest.test/page".parse().unwrap())
        .build();
    let deadline = Instant::now() + Duration::from_secs(60);
    servo_test.spin(|| {
        let title = view.page_title();
        !title.as_deref().is_some_and(|title| title.starts_with("worker:")) &&
            !title
                .as_deref()
                .is_some_and(|title| title.starts_with("worker-error:")) &&
            Instant::now() < deadline
    });
    assert_eq!(
        view.page_title().as_deref(),
        Some("worker:ok:42:200|blocked:TypeError|pong:ping|nested:blocked:TypeError|ok:7:200")
    );
}

#[cfg(target_os = "macos")]
const PRIVATE_MARKER: &str = "private-seatbelt-marker";

#[cfg(target_os = "macos")]
fn check_content_process(token: String) {
    use std::io::{ErrorKind, Read};

    let marker = std::env::current_dir()
        .expect("test working directory")
        .join(PRIVATE_MARKER);
    assert_eq!(
        std::fs::read(&marker).expect("baseline marker access"),
        b"private"
    );
    let pid = std::process::id();
    println!("seatbelt-started {pid}");

    run_content_process(token);

    assert_eq!(
        std::fs::read(marker)
            .expect_err("private marker readable in content process")
            .kind(),
        ErrorKind::PermissionDenied
    );
    std::fs::File::open("/dev/urandom")
        .expect("allowed random device")
        .read_exact(&mut [0])
        .expect("read allowed random device");
    println!("seatbelt-checked {pid}");
}

// The regular content launcher clears its environment and inherits its working
// directory. The harness owns the marker directory and collects the results
// from every renderer on their existing standard output.
#[cfg(target_os = "macos")]
fn test_seatbelt_webview() {
    use std::collections::BTreeSet;
    use std::io::Write;

    let directory = tempfile::tempdir().expect("create private marker directory");
    std::fs::write(directory.path().join(PRIVATE_MARKER), b"private").expect("create marker");
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .arg("--run-seatbelt-webview")
        .current_dir(directory.path())
        .output()
        .expect("start test WebView");
    std::io::stderr()
        .write_all(&output.stderr)
        .expect("forward WebView diagnostics");
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "WebView exited with {}\n{transcript}",
        output.status
    );
    let processes = |prefix: &str| -> BTreeSet<u32> {
        transcript
            .lines()
            .filter_map(|line| line.strip_prefix(prefix))
            .map(|pid| pid.parse().expect("valid content PID"))
            .collect()
    };
    let started = processes("seatbelt-started ");
    assert!(
        !started.is_empty(),
        "no content process reported its baseline\n{transcript}"
    );
    assert_eq!(
        started,
        processes("seatbelt-checked "),
        "incomplete content checks\n{transcript}"
    );
    println!(
        "Verified Seatbelt file access in {} WebView content processes",
        started.len()
    );
}

fn main() {
    let mut token = None;
    let mut take_next = false;
    for arg in std::env::args() {
        if take_next {
            token = Some(arg);
            break;
        }
        if arg == "--content-process" {
            take_next = true;
        }
    }

    if let Some(token) = token {
        #[cfg(target_os = "macos")]
        return check_content_process(token);
        #[cfg(not(target_os = "macos"))]
        return run_content_process(token);
    }

    // See nextest custom test harness requirements:
    // <https://nexte.st/docs/design/custom-test-harnesses/>
    let args = std::env::args().collect::<Vec<_>>();

    // If there are no ignored tests or if the test harness doesn't support ignored tests,
    // the output MUST be empty
    if args.contains(&String::from("--ignored")) {
        return;
    }

    // Expected output:
    // ```
    // my-test-1: test
    // my-test-2: test
    // ```
    if args.contains(&String::from("--list")) {
        println!("test_multiprocess_preference_observer: test");
        println!("test_dedicated_worker_process_isolation: test");
        #[cfg(target_os = "macos")]
        println!("test_seatbelt_webview: test");
        return;
    }

    if args
        .iter()
        .any(|arg| arg == "--run-dedicated-worker-isolation")
    {
        dedicated_worker_process_isolation();
        return;
    }

    #[cfg(target_os = "macos")]
    {
        let requested_preference = args
            .iter()
            .any(|arg| arg == "test_multiprocess_preference_observer");
        if !args.iter().any(|arg| arg == "--run-seatbelt-webview") {
            if requested_preference {
                test_multiprocess_preference_observer();
                return;
            }
            return test_seatbelt_webview();
        }
    }
    test_multiprocess_preference_observer();
}
