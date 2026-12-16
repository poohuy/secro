/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Functional page tests.
//!
//! Small self-contained pages from `qa/functional/pages/<slug>/` are served
//! through `WebViewDelegate::load_web_resource` (no real network), executed in
//! a headless software-rendered WebView, checked through page-side assertions
//! (`window.__qa`) and compared against per-platform screenshot goldens.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dpi::PhysicalSize;
use embedder_traits::{
    ConsoleLogLevel, EventLoopWaker, InputEventId, InputEventResult, ScreenshotCaptureError,
    WebResourceResponse,
};
use http::{HeaderName, HeaderValue, StatusCode, header};
use image::RgbaImage;
use paint_api::rendering_context::SoftwareRenderingContext;
use servo::{
    InputEvent, JSValue, JavaScriptEvaluationError, Key, KeyState, KeyboardEvent, MouseButton,
    MouseButtonAction, MouseButtonEvent, MouseMoveEvent, Opts, PermissionRequest, Preferences,
    RenderingContext, Servo, ServoBuilder, WebResourceLoad, WebView, WebViewBuilder,
    WebViewDelegate,
};
use servo_config::prefs::PrefValue;
use webrender_api::units::DevicePoint;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_VIEWPORT: (u32, u32) = (800, 600);

fn functional_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("qa/functional")
}

fn artifacts_dir() -> PathBuf {
    std::env::temp_dir().join("secro-functional-artifacts")
}

fn env_flag(name: &str) -> bool {
    std::env::var_os(name)
        .and_then(|value| value.into_string().ok())
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn platform_name() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

struct EventLoopWakerImpl(Arc<AtomicBool>);

impl Clone for EventLoopWakerImpl {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl EventLoopWaker for EventLoopWakerImpl {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct PageHarness {
    servo: Servo,
    rendering_context: Rc<SoftwareRenderingContext>,
}

impl PageHarness {
    fn new(prefs: Preferences, profile_dir: &Path, viewport: (u32, u32)) -> Result<Self, String> {
        let storage_dir = profile_dir.join("storage");
        let cache_dir = profile_dir.join("cache");
        fs::create_dir_all(&storage_dir).map_err(|e| format!("create storage dir: {e}"))?;
        fs::create_dir_all(&cache_dir).map_err(|e| format!("create cache dir: {e}"))?;

        let rendering_context = Rc::new(
            SoftwareRenderingContext::new(PhysicalSize::new(viewport.0, viewport.1))
                .map_err(|e| format!("create software rendering context: {e:?}"))?,
        );
        rendering_context
            .make_current()
            .map_err(|e| format!("make rendering context current: {e:?}"))?;

        let mut opts = Opts::default();
        opts.multiprocess = false;
        opts.sandbox = false;
        opts.storage_directory = Some(storage_dir);
        opts.cache_directory = Some(cache_dir);

        let woken = Arc::new(AtomicBool::new(false));
        let servo = ServoBuilder::default()
            .opts(opts)
            .preferences(prefs)
            .event_loop_waker(Box::new(EventLoopWakerImpl(woken)))
            .build();

        Ok(Self {
            servo,
            rendering_context,
        })
    }

    fn spin(&self) {
        self.servo.spin_event_loop();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Debug)]
struct Check {
    name: String,
    ok: bool,
    got: String,
    expected: String,
}

struct LnaListener {
    port: u16,
    connected: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LnaListener {
    fn start() -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("bind loopback listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("listener local addr: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set listener nonblocking: {e}"))?;
        let connected = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_connected = connected.clone();
        let thread_stop = stop.clone();
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread_connected.store(true, Ordering::Relaxed);
                        respond_unexpected_local_connection(&mut stream);
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    },
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            port,
            connected,
            stop,
            thread: Some(thread),
        })
    }

    fn connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

impl Drop for LnaListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn respond_unexpected_local_connection(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buffer = [0u8; 512];
    let _ = stream.read(&mut buffer);
    let _ =
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
}

struct PageServer {
    pages_root: PathBuf,
    config: serde_json::Value,
    lna_port: Option<u16>,
    console_errors: RefCell<Vec<String>>,
    local_network_prompts: RefCell<Vec<String>>,
    crashes: Cell<usize>,
    handled_input_events: Cell<usize>,
    failed_input_events: Cell<usize>,
}

impl PageServer {
    fn new(pages_root: PathBuf, config: serde_json::Value, lna_port: Option<u16>) -> Self {
        Self {
            pages_root,
            config,
            lna_port,
            console_errors: RefCell::new(Vec::new()),
            local_network_prompts: RefCell::new(Vec::new()),
            crashes: Cell::new(0),
            handled_input_events: Cell::new(0),
            failed_input_events: Cell::new(0),
        }
    }

    fn serve_bytes(
        &self,
        load: WebResourceLoad,
        url: url::Url,
        body: Vec<u8>,
        content_type: &str,
        status: StatusCode,
    ) {
        let mut response = WebResourceResponse::new(url);
        response.status_code = status;
        if status != StatusCode::NO_CONTENT {
            response.headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(content_type)
                    .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            );
        }
        response
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        let request_path = load.request().url.clone().into_url();
        let request_path = request_path.path().to_string();
        if let Some(overrides) = self
            .config
            .get("response_headers")
            .and_then(|value| value.get(&request_path))
            .and_then(|value| value.as_object())
        {
            for (name, value) in overrides {
                if let (Ok(name), Some(Ok(value))) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    value.as_str().map(HeaderValue::from_str),
                ) {
                    response.headers.insert(name, value);
                }
            }
        }

        let mut stream = load.intercept(response);
        if status != StatusCode::NO_CONTENT && !body.is_empty() {
            stream.send_body_data(body);
        }
        stream.finish();
    }

    fn serve_file(&self, load: WebResourceLoad, url: url::Url, path: &Path) {
        match fs::read(path) {
            Ok(body) => {
                let content_type = content_type_for(path).unwrap_or("application/octet-stream");
                self.serve_bytes(load, url, body, content_type, StatusCode::OK);
            },
            Err(_) => {
                self.serve_bytes(load, url, Vec::new(), "text/plain", StatusCode::NOT_FOUND);
            },
        }
    }

    fn resolve_path(&self, request_path: &str) -> Option<PathBuf> {
        let trimmed = request_path.trim_start_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let mut path = self.pages_root.clone();
        for segment in trimmed.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\\') {
                return None;
            }
            path.push(segment);
        }
        Some(path)
    }
}

impl WebViewDelegate for PageServer {
    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let host = url.host_str().unwrap_or_default().to_owned();
        if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
            // Do not intercept loopback requests: let the network stack apply
            // the local-network permission policy.
            return;
        }
        let path = url.path().to_owned();
        if path == "/__qa/qa.js" {
            let script = self.pages_root.join("common/qa.js");
            self.serve_file(load, url, &script);
            return;
        }
        if path == "/__qa/config.json" {
            let body = format!("{{\"lna_port\":{}}}", self.lna_port.unwrap_or(0)).into_bytes();
            self.serve_bytes(load, url, body, "application/json", StatusCode::OK);
            return;
        }
        if path == "/favicon.ico" {
            self.serve_bytes(load, url, Vec::new(), "text/plain", StatusCode::NO_CONTENT);
            return;
        }
        let Some(file_path) = self.resolve_path(&path) else {
            self.serve_bytes(load, url, Vec::new(), "text/plain", StatusCode::NOT_FOUND);
            return;
        };
        self.serve_file(load, url, &file_path);
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        webview.paint();
    }

    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        if let Some(message) = request.local_network_message() {
            let origin = request.requesting_origin().unwrap_or_default().to_owned();
            self.local_network_prompts
                .borrow_mut()
                .push(format!("{origin}|{message}"));
        }
        request.deny();
    }

    fn show_console_message(&self, _: WebView, level: ConsoleLogLevel, message: String) {
        if matches!(level, ConsoleLogLevel::Error) {
            self.console_errors.borrow_mut().push(message);
        }
    }

    fn notify_crashed(&self, _: WebView, reason: String, _backtrace: Option<String>) {
        self.crashes.set(self.crashes.get() + 1);
        self.console_errors
            .borrow_mut()
            .push(format!("webview crashed: {reason}"));
    }

    fn notify_input_event_handled(
        &self,
        _: WebView,
        _event_id: InputEventId,
        result: InputEventResult,
    ) {
        if result.contains(InputEventResult::DispatchFailed) {
            self.failed_input_events
                .set(self.failed_input_events.get() + 1);
        } else {
            self.handled_input_events
                .set(self.handled_input_events.get() + 1);
        }
    }
}

fn content_type_for(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "html" => Some("text/html"),
        "js" => Some("application/javascript"),
        "css" => Some("text/css"),
        "json" => Some("application/json"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "wasm" => Some("application/wasm"),
        "txt" => Some("text/plain"),
        _ => None,
    }
}

fn evaluate(
    harness: &PageHarness,
    view: &WebView,
    script: impl ToString,
    timeout: Duration,
) -> Result<JSValue, String> {
    let slot: Rc<RefCell<Option<Result<JSValue, JavaScriptEvaluationError>>>> =
        Rc::new(RefCell::new(None));
    let callback_slot = slot.clone();
    view.evaluate_javascript(script, move |result| {
        *callback_slot.borrow_mut() = Some(result);
    });

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(result) = slot.borrow_mut().take() {
            return result.map_err(|error| format!("JS evaluation error: {error:?}"));
        }
        if Instant::now() >= deadline {
            return Err("JS evaluation timed out".into());
        }
        harness.spin();
    }
}

fn evaluate_json(
    harness: &PageHarness,
    view: &WebView,
    expression: &str,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let script = format!("JSON.stringify({expression})");
    match evaluate(harness, view, script, timeout)? {
        JSValue::String(raw) => {
            let raw: String = raw.into();
            serde_json::from_str(&raw).map_err(|error| format!("invalid JSON `{raw}`: {error}"))
        },
        JSValue::Undefined | JSValue::Null => Ok(serde_json::Value::Null),
        other => Err(format!("expected a JSON string, got {other:?}")),
    }
}

fn page_diagnostics(harness: &PageHarness, view: &WebView) -> String {
    let expression = "JSON.stringify({title: document.title, readyState: document.readyState, \
        href: location.href, qa: window.__qa ? {done: window.__qa.done, generation: window.__qa.generation, \
        skipped: window.__qa.skipped, errors: window.__qa.errors, checks: window.__qa.checks} : null, \
        text: document.body ? document.body.textContent.slice(0, 200) : null})";
    match evaluate_json(harness, view, expression, Duration::from_millis(800)) {
        Ok(value) => value.to_string(),
        Err(error) => format!("<unavailable: {error}>"),
    }
}

fn wait_for_expression(
    harness: &PageHarness,
    view: &WebView,
    expression: &str,
    timeout: Duration,
    label: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let eval_timeout = remaining.min(Duration::from_millis(1500));
        let script = format!("!!({expression})");
        if let Ok(JSValue::Boolean(true)) = evaluate(harness, view, script, eval_timeout) {
            return Ok(());
        }
        harness.spin();
    }
    Err(format!(
        "timeout after {timeout:?} waiting for {label} (`{expression}`); page state: {}",
        page_diagnostics(harness, view)
    ))
}

fn wait_for_page_done(
    harness: &PageHarness,
    view: &WebView,
    label: &str,
    timeout: Duration,
) -> Result<(), String> {
    wait_for_expression(
        harness,
        view,
        "window.__qa && window.__qa.done",
        timeout,
        label,
    )
}

fn collect_checks(
    harness: &PageHarness,
    view: &WebView,
    path: Option<&str>,
) -> Result<(Vec<Check>, Option<String>), String> {
    let expression = match path {
        Some(path) => format!("window.__qa && window.__qa.{path}"),
        None => "window.__qa".to_owned(),
    };
    let value = evaluate_json(harness, view, &expression, Duration::from_secs(5))?;
    if value.is_null() {
        return Err(format!("missing page QA state (`{expression}`)"));
    }
    let skipped = value
        .get("skipped")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let mut checks = Vec::new();
    if let Some(list) = value.get("checks").and_then(|value| value.as_array()) {
        for item in list {
            checks.push(Check {
                name: item
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unnamed")
                    .to_owned(),
                ok: item
                    .get("ok")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
                got: item
                    .get("got")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                expected: item
                    .get("expected")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }
    Ok((checks, skipped))
}

fn failed_checks(checks: &[Check]) -> Vec<String> {
    checks
        .iter()
        .filter(|check| !check.ok)
        .map(|check| {
            format!(
                "{}: got `{}`, expected `{}`",
                check.name, check.got, check.expected
            )
        })
        .collect()
}

fn wait_for_input_events(
    harness: &PageHarness,
    delegate: &PageServer,
    expected: usize,
    label: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let failed = delegate.failed_input_events.get();
        if failed > 0 {
            return Err(format!(
                "input event dispatch failed for {label}: {failed} failed events"
            ));
        }
        let handled = delegate.handled_input_events.get();
        if handled >= expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timeout waiting for {label}: handled {handled} of {expected} events ({failed} dispatch failures)"
            ));
        }
        harness.spin();
    }
}

fn click_selector(
    harness: &PageHarness,
    view: &WebView,
    delegate: &PageServer,
    selector: &str,
) -> Result<(), String> {
    let value = evaluate_json(
        harness,
        view,
        &format!(
            "(() => {{ const element = document.querySelector({selector:?}); \
             if (!element) return {{found: false}}; \
             const box = element.getBoundingClientRect(); \
             const x = box.left + box.width / 2; \
             const y = box.top + box.height / 2; \
             const hit = document.elementFromPoint(x, y); \
             return {{ found: true, x, y, \
               viewport: [window.innerWidth, window.innerHeight], \
               width: box.width, height: box.height, \
               hitSelf: !!hit && (hit === element || element.contains(hit)) }}; }})()"
        ),
        Duration::from_secs(5),
    )?;
    if !value
        .get("found")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        return Err(format!("selector `{selector}` not found"));
    }
    let number = |name: &str| -> Result<f64, String> {
        value
            .get(name)
            .and_then(|value| value.as_f64())
            .ok_or_else(|| format!("missing click {name} for `{selector}`"))
    };
    let x = number("x")?;
    let y = number("y")?;
    let width = number("width")?;
    let height = number("height")?;
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return Err(format!("non-finite click geometry for `{selector}`"));
    }
    if width <= 0.0 || height <= 0.0 {
        return Err(format!(
            "selector `{selector}` has a zero-sized layout box {width}x{height}"
        ));
    }
    let viewport = value
        .get("viewport")
        .and_then(|value| value.as_array())
        .and_then(|array| Some((array.first()?.as_f64()?, array.get(1)?.as_f64()?)))
        .ok_or_else(|| format!("missing viewport for click `{selector}`"))?;
    if x < 0.0 || y < 0.0 || x >= viewport.0 || y >= viewport.1 {
        return Err(format!(
            "click point ({x:.1},{y:.1}) for `{selector}` is outside the viewport {}x{}",
            viewport.0, viewport.1
        ));
    }
    if !value
        .get("hitSelf")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        return Err(format!(
            "click point for `{selector}` is covered by another element"
        ));
    }
    let x = x as f32;
    let y = y as f32;
    let point: DevicePoint = DevicePoint::new(x, y);
    let point = point.into();
    let before = delegate.handled_input_events.get();
    view.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point)));
    view.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
        MouseButtonAction::Down,
        MouseButton::Primary,
        point,
    )));
    view.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
        MouseButtonAction::Up,
        MouseButton::Primary,
        point,
    )));
    wait_for_input_events(harness, delegate, before + 3, &format!("click {selector}"))
}

fn type_text(
    harness: &PageHarness,
    view: &WebView,
    delegate: &PageServer,
    text: &str,
) -> Result<(), String> {
    let before = delegate.handled_input_events.get();
    let mut events = Vec::new();
    for character in text.chars() {
        events.push(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
            KeyState::Down,
            Key::Character(character.to_string()),
        )));
        events.push(InputEvent::Keyboard(KeyboardEvent::from_state_and_key(
            KeyState::Up,
            Key::Character(character.to_string()),
        )));
    }
    let count = events.len();
    for event in events {
        view.notify_input_event(event);
    }
    wait_for_input_events(harness, delegate, before + count, "type text")
}

fn capture_screenshot(harness: &PageHarness, view: &WebView) -> Result<RgbaImage, String> {
    let slot: Rc<RefCell<Option<Result<RgbaImage, ScreenshotCaptureError>>>> =
        Rc::new(RefCell::new(None));
    let callback_slot = slot.clone();
    view.take_screenshot(None, move |result| {
        *callback_slot.borrow_mut() = Some(result);
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(result) = slot.borrow_mut().take() {
            return result.map_err(|error| format!("screenshot failed: {error:?}"));
        }
        if Instant::now() >= deadline {
            return Err("screenshot request timed out".into());
        }
        harness.spin();
    }
}

fn save_png(image: &RgbaImage, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    image
        .save(path)
        .map_err(|e| format!("save {}: {e}", path.display()))
}

fn save_failure_artifact(slug: &str, image: Option<&RgbaImage>, log: &str) -> Option<PathBuf> {
    let directory = artifacts_dir().join(slug);
    fs::create_dir_all(&directory).ok()?;
    if let Some(image) = image {
        let _ = save_png(image, &directory.join("actual.png"));
    }
    let log_path = directory.join("failure.log");
    fs::write(&log_path, log).ok()?;
    Some(directory)
}

enum GoldenCheck {
    Matched,
    Updated(PathBuf),
    Missing(PathBuf),
}

fn check_golden(
    slug: &str,
    image: &RgbaImage,
    goldens_root: &Path,
    config: &serde_json::Value,
) -> Result<GoldenCheck, String> {
    let directory = goldens_root.join(platform_name());
    let path = directory.join(format!("{slug}.png"));
    if env_flag("SECRO_QA_UPDATE_GOLDENS") {
        save_png(image, &path)?;
        return Ok(GoldenCheck::Updated(path));
    }
    if !path.exists() {
        return Ok(GoldenCheck::Missing(path));
    }

    let expected = image::open(&path)
        .map_err(|error| format!("open {}: {error}", path.display()))?
        .to_rgba8();
    if expected.dimensions() != image.dimensions() {
        return Err(format!(
            "size mismatch: actual {}x{}, golden {}x{}",
            image.width(),
            image.height(),
            expected.width(),
            expected.height()
        ));
    }

    let channel_tolerance = match config.get("golden_channel_tolerance") {
        Some(value) => {
            let tolerance = value
                .as_u64()
                .ok_or_else(|| "golden_channel_tolerance must be an integer".to_owned())?;
            if tolerance > 255 {
                return Err(format!(
                    "golden_channel_tolerance must be within 0..=255, got {tolerance}"
                ));
            }
            tolerance
        },
        None => 12,
    };
    let max_diff_ratio = match config.get("golden_max_diff_ratio") {
        Some(value) => {
            let ratio = value
                .as_f64()
                .ok_or_else(|| "golden_max_diff_ratio must be a number".to_owned())?;
            if !ratio.is_finite() || !(0.0..=1.0).contains(&ratio) {
                return Err(format!(
                    "golden_max_diff_ratio must be finite and within 0.0..=1.0, got {ratio}"
                ));
            }
            ratio
        },
        None => 0.001,
    };
    let mut diff_pixels = 0usize;
    let total_pixels = (image.width() * image.height()) as usize;
    let mut diff_image = RgbaImage::new(image.width(), image.height());
    for ((actual_pixel, expected_pixel), diff_pixel) in image
        .pixels()
        .zip(expected.pixels())
        .zip(diff_image.pixels_mut())
    {
        let differs = actual_pixel
            .0
            .iter()
            .zip(expected_pixel.0.iter())
            .any(|(actual, expected)| u64::from((*actual).abs_diff(*expected)) > channel_tolerance);
        if differs {
            diff_pixels += 1;
            *diff_pixel = image::Rgba([255, 0, 0, 255]);
        } else {
            *diff_pixel = image::Rgba([32, 32, 32, 255]);
        }
    }
    let ratio = diff_pixels as f64 / total_pixels.max(1) as f64;
    if ratio > max_diff_ratio {
        let directory = artifacts_dir().join(slug);
        let _ = save_png(image, &directory.join("actual.png"));
        let _ = save_png(&expected, &directory.join("expected.png"));
        let _ = save_png(&diff_image, &directory.join("diff.png"));
        return Err(format!(
            "pixel diff {diff_pixels}/{total_pixels} ({:.4}%) > {:.4}%; artifacts in {}",
            ratio * 100.0,
            max_diff_ratio * 100.0,
            directory.display()
        ));
    }
    Ok(GoldenCheck::Matched)
}

fn parse_pair(value: Option<&serde_json::Value>) -> Option<(u32, u32)> {
    let array = value?.as_array()?;
    let width = u32::try_from(array.first()?.as_u64()?).ok()?;
    let height = u32::try_from(array.get(1)?.as_u64()?).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

fn build_preferences(config: &serde_json::Value) -> Result<Preferences, String> {
    let mut preferences = Preferences::default();
    preferences.network_http_proxy_uri.clear();
    preferences.network_https_proxy_uri.clear();
    preferences.network_http_no_proxy.clear();
    // Deterministic screenshots: no blinking caret.
    preferences.editing_caret_blink_time = 0;
    if let Some(prefs) = config.get("prefs").and_then(|value| value.as_object()) {
        for (name, value) in prefs {
            if !Preferences::exists(name) {
                return Err(format!("unknown preference `{name}`"));
            }
            let mut pref_value =
                PrefValue::try_from(value).map_err(|error| format!("pref `{name}`: {error}"))?;
            // JSON integers decode as PrefValue::Int; accept them for float prefs.
            if let PrefValue::Int(integer) = pref_value
                && Preferences::type_of(name) == "f64"
            {
                pref_value = PrefValue::Float(integer as f64);
            }
            preferences
                .try_set_value(name, pref_value)
                .map_err(|error| format!("pref `{name}`: {error}"))?;
        }
    }
    Ok(preferences)
}

fn collect_delegate_failures(
    delegate: &PageServer,
    config: &serde_json::Value,
    expect_lna_prompt: bool,
    prefix: &str,
) -> Vec<String> {
    let mut failures = Vec::new();
    if expect_lna_prompt && delegate.local_network_prompts.borrow().is_empty() {
        failures.push(format!(
            "{prefix}expected a local-network permission prompt, got none"
        ));
    }
    if !config
        .get("allow_console_errors")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
        && !delegate.console_errors.borrow().is_empty()
    {
        failures.push(format!(
            "{prefix}console errors: {}",
            delegate.console_errors.borrow().join(" | ")
        ));
    }
    if delegate.crashes.get() > 0 {
        failures.push(format!(
            "{prefix}webview crashed {} time(s)",
            delegate.crashes.get()
        ));
    }
    failures
}

#[derive(Debug, PartialEq, Eq)]
enum ChildOutcome {
    Passed,
    Skipped,
}

fn parse_child_outcome(
    combined: &str,
    slug: &str,
    exit_success: bool,
) -> Result<ChildOutcome, String> {
    let count_status = |prefix: &str| {
        combined
            .lines()
            .filter(|line| line.starts_with(prefix) && line.split_whitespace().nth(1) == Some(slug))
            .count()
    };
    let pass = count_status("PASS ");
    let skip = count_status("SKIP ");
    let fail = count_status("FAIL ");
    let foreign_status = combined.lines().any(|line| {
        (line.starts_with("PASS ") || line.starts_with("SKIP ") || line.starts_with("FAIL "))
            && line.split_whitespace().nth(1) != Some(slug)
    });
    if fail > 0 {
        return Err(combined
            .lines()
            .find(|line| line.starts_with("FAIL ") && line.split_whitespace().nth(1) == Some(slug))
            .unwrap_or("child reported failure")
            .to_owned());
    }
    if !exit_success {
        let tail = combined
            .lines()
            .filter(|line| !line.trim().is_empty())
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!("{slug}: child process failed\n{tail}"));
    }
    if foreign_status {
        return Err(format!(
            "{slug}: child reported a status line for another page"
        ));
    }
    // The child runs the functional test binary with a filter, so other unit
    // tests in this file are reported as `filtered out`; only the single passed
    // functional test is required.
    let ran_single_test = combined
        .lines()
        .any(|line| line.trim().starts_with("test result: ok. 1 passed; 0 failed;"));
    if !ran_single_test {
        return Err(format!(
            "{slug}: child did not report exactly one passed test"
        ));
    }
    match (pass, skip) {
        (1, 0) => Ok(ChildOutcome::Passed),
        (0, 1) => Ok(ChildOutcome::Skipped),
        (0, 0) => Err(format!(
            "{slug}: child exited successfully without a PASS/SKIP line"
        )),
        _ => Err(format!("{slug}: child printed duplicate result lines")),
    }
}

enum Outcome {
    Pass(Option<String>),
    Skip(String),
    Fail(String),
}

fn run_page(
    slug: &str,
    config: &serde_json::Value,
    global_viewport: (u32, u32),
    pages_root: &Path,
    goldens_root: &Path,
) -> Outcome {
    match run_page_inner(slug, config, global_viewport, pages_root, goldens_root) {
        Ok(outcome) => outcome,
        Err(error) => {
            let log = format!("page: {slug}\nfailures:\n{error}\nchecks:\n");
            let suffix = save_failure_artifact(slug, None, &log)
                .map(|path| format!("; artifacts in {}", path.display()))
                .unwrap_or_default();
            Outcome::Fail(format!("{error}{suffix}"))
        },
    }
}

fn run_page_inner(
    slug: &str,
    config: &serde_json::Value,
    global_viewport: (u32, u32),
    pages_root: &Path,
    goldens_root: &Path,
) -> Result<Outcome, String> {
    let timeout_ms = match config.get("timeout_ms") {
        Some(value) => value
            .as_u64()
            .filter(|milliseconds| *milliseconds > 0)
            .ok_or_else(|| "timeout_ms must be a positive integer".to_owned())?,
        None => DEFAULT_TIMEOUT.as_millis() as u64,
    };
    let timeout = Duration::from_millis(timeout_ms);
    let viewport = match config.get("viewport") {
        Some(value) => parse_pair(Some(value))
            .ok_or_else(|| "viewport must be [width, height] with positive integers".to_owned())?,
        None => global_viewport,
    };
    let url_string = config
        .get("url")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("https://qa.test/{slug}/index.html"));
    let url: url::Url = url_string
        .parse()
        .map_err(|error| format!("invalid page URL `{url_string}`: {error}"))?;

    let profile = tempfile::tempdir().map_err(|error| format!("create profile dir: {error}"))?;
    let preferences = build_preferences(config)?;
    let lna_listener = if config
        .get("lna_listener")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        Some(LnaListener::start()?)
    } else {
        None
    };
    let lna_port = lna_listener.as_ref().map(|listener| listener.port);

    let harness = PageHarness::new(preferences, profile.path(), viewport)?;
    if config
        .get("offline")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        harness.servo.network_manager().set_online_state(false);
    }

    let delegate = Rc::new(PageServer::new(
        pages_root.to_path_buf(),
        config.clone(),
        lna_port,
    ));
    let view = WebViewBuilder::new(&harness.servo, harness.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url.clone())
        .build();
    view.show();
    view.set_focused(true);

    let mut all_checks = Vec::new();
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let mut skipped = None;
    let mut golden_skip = None;

    let page_run = (|| -> Result<(), String> {
        wait_for_page_done(&harness, &view, "initial page done", timeout)?;
        let (checks, skip_reason) = collect_checks(&harness, &view, None)?;
        all_checks.extend(checks);
        if let Some(reason) = skip_reason {
            skipped = Some(reason);
        }

        if skipped.is_none() {
            if config
                .get("reload")
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
            {
                view.reload();
                wait_for_expression(
                    &harness,
                    &view,
                    "window.__qa && window.__qa.generation === 2 && window.__qa.done",
                    timeout,
                    "reloaded page done",
                )?;
                let (checks, _) = collect_checks(&harness, &view, None)?;
                all_checks.extend(checks);
            }

            if let Some(steps) = config.get("steps").and_then(|value| value.as_array()) {
                for step in steps {
                    let action = step
                        .get("action")
                        .and_then(|value| value.as_str())
                        .unwrap_or_default();
                    match action {
                        "click" => {
                            let selector = step
                                .get("selector")
                                .and_then(|value| value.as_str())
                                .ok_or_else(|| "click step missing selector".to_owned())?;
                            click_selector(&harness, &view, &delegate, selector)?;
                        },
                        "type" => {
                            let text = step
                                .get("text")
                                .and_then(|value| value.as_str())
                                .ok_or_else(|| "type step missing text".to_owned())?;
                            type_text(&harness, &view, &delegate, text)?;
                        },
                        "resize" => {
                            let width = step
                                .get("width")
                                .and_then(|value| value.as_u64())
                                .ok_or_else(|| "resize step missing width".to_owned())?
                                as u32;
                            let height = step
                                .get("height")
                                .and_then(|value| value.as_u64())
                                .ok_or_else(|| "resize step missing height".to_owned())?
                                as u32;
                            view.resize(PhysicalSize::new(width, height));
                        },
                        "wait" => {
                            let expression = step
                                .get("expression")
                                .and_then(|value| value.as_str())
                                .ok_or_else(|| "wait step missing expression".to_owned())?;
                            let step_timeout = Duration::from_millis(
                                step.get("timeout_ms")
                                    .and_then(|value| value.as_u64())
                                    .unwrap_or(5000),
                            );
                            wait_for_expression(
                                &harness,
                                &view,
                                expression,
                                step_timeout,
                                "step condition",
                            )?;
                            if let Some(path) = step.get("checks").and_then(|value| value.as_str())
                            {
                                let (checks, _) = collect_checks(&harness, &view, Some(path))?;
                                all_checks.extend(checks);
                            }
                        },
                        other => return Err(format!("unknown step action `{other}`")),
                    }
                }
            }

            if let Ok(errors) = evaluate_json(
                &harness,
                &view,
                "window.__qa && window.__qa.errors",
                Duration::from_secs(2),
            ) && let Some(errors) = errors.as_array()
                && !errors.is_empty()
            {
                let messages = errors
                    .iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ");
                all_checks.push(Check {
                    name: "post-interaction-js-errors".into(),
                    ok: false,
                    got: messages,
                    expected: String::new(),
                });
            }
        }
        Ok(())
    })();
    if let Err(error) = page_run {
        failures.push(error);
    }

    failures.extend(failed_checks(&all_checks));
    let expect_lna_prompt = config
        .get("expect_lna_prompt")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    failures.extend(collect_delegate_failures(
        &delegate,
        config,
        expect_lna_prompt,
        "",
    ));

    let mut screenshot = None;
    if skipped.is_none() {
        match capture_screenshot(&harness, &view) {
            Ok(image) => screenshot = Some(image),
            Err(error) => failures.push(error),
        }
    }

    if failures.is_empty()
        && skipped.is_none()
        && config
            .get("golden")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        && let Some(image) = screenshot.as_ref()
    {
        match check_golden(slug, image, goldens_root, config) {
            Ok(GoldenCheck::Matched) => {},
            Ok(GoldenCheck::Updated(path)) => {
                warnings.push(format!("golden updated: {}", path.display()));
            },
            Ok(GoldenCheck::Missing(path)) => {
                golden_skip = Some(format!(
                    "golden missing: {} (run with SECRO_QA_UPDATE_GOLDENS=1)",
                    path.display()
                ));
            },
            Err(error) => failures.push(error),
        }
    }

    if skipped.is_none()
        && config
            .get("private_isolation")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    {
        drop(view);
        for _ in 0..10 {
            harness.spin();
        }

        let private_delegate = Rc::new(PageServer::new(
            pages_root.to_path_buf(),
            config.clone(),
            lna_port,
        ));
        let mut private_url = url.clone();
        private_url.query_pairs_mut().append_pair("mode", "private");
        let private_view = WebViewBuilder::new(&harness.servo, harness.rendering_context.clone())
            .delegate(private_delegate.clone())
            .private(true)
            .url(private_url)
            .build();
        private_view.show();
        private_view.set_focused(true);

        let mut private_checks = Vec::new();
        let private_run = (|| -> Result<(), String> {
            wait_for_page_done(&harness, &private_view, "private page done", timeout)?;
            let (checks, private_skip) = collect_checks(&harness, &private_view, None)?;
            private_checks = checks;
            if let Some(reason) = private_skip {
                return Err(format!(
                    "reported skip `{reason}` (private isolation was not verified)"
                ));
            }
            Ok(())
        })();
        if let Err(error) = private_run {
            failures.push(format!("private view: {error}"));
        }
        failures.extend(
            failed_checks(&private_checks)
                .into_iter()
                .map(|failure| format!("private view: {failure}")),
        );
        all_checks.extend(private_checks);
        failures.extend(collect_delegate_failures(
            &private_delegate,
            config,
            false,
            "private view: ",
        ));
        drop(private_view);
        for _ in 0..5 {
            harness.spin();
        }
    }

    if lna_listener.as_ref().is_some_and(LnaListener::connected) {
        failures.push("blocked local-network request reached the loopback listener".into());
    }

    if !failures.is_empty() {
        let log = format!(
            "page: {slug}\nurl: {url}\nfailures:\n{}\nchecks:\n{}",
            failures.join("\n"),
            all_checks
                .iter()
                .map(|check| format!(
                    "  [{}] {} (got `{}`, expected `{}`)",
                    if check.ok { "ok" } else { "FAIL" },
                    check.name,
                    check.got,
                    check.expected
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let artifact = save_failure_artifact(slug, screenshot.as_ref(), &log);
        let suffix = artifact
            .map(|path| format!("; artifacts in {}", path.display()))
            .unwrap_or_default();
        return Ok(Outcome::Fail(format!("{}{suffix}", failures.join("; "))));
    }

    if let Some(reason) = skipped {
        return Ok(Outcome::Skip(reason));
    }
    if let Some(reason) = golden_skip {
        return Ok(Outcome::Skip(reason));
    }
    Ok(Outcome::Pass(
        (!warnings.is_empty()).then(|| warnings.join("; ")),
    ))
}

fn load_manifest(functional: &Path) -> serde_json::Value {
    let manifest_path = functional.join("manifest.json");
    serde_json::from_str(
        &fs::read_to_string(&manifest_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", manifest_path.display())),
    )
    .expect("manifest.json must be valid JSON")
}

fn run_single_page_child(slug: &str) {
    let functional = functional_root();
    let manifest = load_manifest(&functional);
    let global_viewport = parse_pair(manifest.get("viewport")).unwrap_or(DEFAULT_VIEWPORT);
    let config = manifest
        .get("pages")
        .and_then(|pages| pages.get(slug))
        .unwrap_or_else(|| panic!("unknown functional page `{slug}`"));
    let started = Instant::now();
    match run_page(
        slug,
        config,
        global_viewport,
        &functional.join("pages"),
        &functional.join("goldens"),
    ) {
        Outcome::Pass(warning) => {
            let extra = warning
                .as_ref()
                .map(|warning| format!(" [{warning}]"))
                .unwrap_or_default();
            eprintln!("PASS {slug} ({:?}){extra}", started.elapsed());
            if let Some(warning) = warning {
                eprintln!("warning: {slug}: {warning}");
            }
        },
        Outcome::Skip(reason) => {
            eprintln!("SKIP {slug} ({:?}): {reason}", started.elapsed());
        },
        Outcome::Fail(reason) => {
            eprintln!("FAIL {slug} ({:?}): {reason}", started.elapsed());
            panic!("functional page `{slug}` failed: {reason}");
        },
    }
}

#[test]
fn child_outcome_requires_one_explicit_status_line() {
    let summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
    assert_eq!(
        parse_child_outcome(&format!("PASS page (1ms)\n{summary}"), "page", true),
        Ok(ChildOutcome::Passed)
    );
    assert_eq!(
        parse_child_outcome(
            &format!("SKIP page (1ms): missing golden\n{summary}"),
            "page",
            true
        ),
        Ok(ChildOutcome::Skipped)
    );
    assert!(parse_child_outcome(summary, "page", true).is_err());
    assert!(
        parse_child_outcome(
            "test result: ok. 0 passed; 0 failed; 0 filtered out\n",
            "page",
            true
        )
        .is_err()
    );
    assert!(
        parse_child_outcome(
            &format!("PASS page (1ms)\nPASS page (1ms)\n{summary}"),
            "page",
            true
        )
        .is_err()
    );
    assert!(parse_child_outcome(&format!("PASS other (1ms)\n{summary}"), "page", true).is_err());
    assert!(parse_child_outcome("FAIL page (1ms): boom", "page", false).is_err());
}

#[test]
fn wrong_type_preference_is_reported_instead_of_panicking() {
    let config = serde_json::json!({"prefs": {"dom_webrtc_enabled": "not-a-bool"}});
    assert!(build_preferences(&config).is_err());
}

#[test]
fn integer_json_is_accepted_for_float_preferences() {
    let config = serde_json::json!({"prefs": {"dom_geolocation_test_latitude": 1}});
    let preferences = build_preferences(&config).unwrap();
    assert_eq!(preferences.dom_geolocation_test_latitude, 1.0);
}

#[test]
fn missing_golden_is_reported_as_skip() {
    if env_flag("SECRO_QA_UPDATE_GOLDENS") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let image = RgbaImage::new(1, 1);
    let config = serde_json::json!({});
    match check_golden("missing-page", &image, directory.path(), &config) {
        Ok(GoldenCheck::Missing(path)) => {
            assert!(path.ends_with("missing-page.png"));
        },
        Ok(GoldenCheck::Matched) => panic!("missing golden must not match"),
        Ok(GoldenCheck::Updated(_)) => panic!("golden must not be updated"),
        Err(error) => panic!("missing golden must not be an error: {error}"),
    }
}

fn run_all_pages_parent() {
    let functional = functional_root();
    let manifest = load_manifest(&functional);
    let pages = manifest
        .get("pages")
        .and_then(|value| value.as_object())
        .expect("manifest.json must contain a `pages` object");
    let filter = std::env::var("SECRO_QA_PAGE").ok();
    let executable = std::env::current_exe().expect("current test executable");

    let mut failures = Vec::new();
    let mut passed = 0usize;
    let mut skipped = 0usize;

    for slug in pages.keys() {
        if filter.as_ref().is_some_and(|filter| filter != slug) {
            continue;
        }
        // Servo options are process-global: every page must run in its own
        // process so it can pick its own preferences and profile.
        let output = std::process::Command::new(&executable)
            .args([
                "--exact",
                "functional_pages_render_and_pass_checks",
                // libtest captures output for passing tests; --nocapture keeps
                // the child's PASS/SKIP protocol line visible in the pipe.
                "--nocapture",
            ])
            .env("SECRO_QA_CHILD_PAGE", slug)
            .output()
            .unwrap_or_else(|error| panic!("spawn child for `{slug}`: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}\n{stderr}");
        let status_lines = combined
            .lines()
            .filter(|line| {
                line.starts_with("PASS ")
                    || line.starts_with("FAIL ")
                    || line.starts_with("SKIP ")
                    || line.starts_with("warning: ")
            })
            .collect::<Vec<_>>();
        for line in &status_lines {
            eprintln!("{line}");
        }
        match parse_child_outcome(&combined, slug, output.status.success()) {
            Ok(ChildOutcome::Passed) => passed += 1,
            Ok(ChildOutcome::Skipped) => skipped += 1,
            Err(detail) => {
                eprintln!("{combined}");
                failures.push(detail);
            },
        }
    }

    eprintln!(
        "functional pages: {passed} passed, {skipped} skipped, {} failed",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "functional page failures:\n{}",
        failures.join("\n")
    );
    assert!(
        passed + skipped > 0,
        "no functional pages ran (check SECRO_QA_PAGE)"
    );
}

#[test]
fn functional_pages_render_and_pass_checks() {
    if let Ok(slug) = std::env::var("SECRO_QA_CHILD_PAGE") {
        run_single_page_child(&slug);
        return;
    }
    run_all_pages_parent();
}
