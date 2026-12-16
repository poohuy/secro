/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Minimal reference embedder ("golden embedder") for Secro.
//!
//! It demonstrates the full production embedding stack:
//! - `--content-process <token>` handshake before any Servo instance exists;
//! - production defaults (`multiprocess = true`, `sandbox = true`);
//! - `WindowRenderingContext` over a real `winit` window with event-loop waker;
//! - input forwarding, painting/presenting on frame-ready, deny-by-default
//!   permission and popup handling, and clean shutdown;
//! - `--smoke` automated scenario that loads a local data URL, verifies
//!   delegate ordering, captures a screenshot and exits with a status code.
//!
//! Usage:
//!   reference-shell [--smoke] [URL]
//!   reference-shell --content-process <token>

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dpi::LogicalSize;
use servo::{
    Code, ConsoleLogLevel, DevicePoint, EmbedderControl, EventLoopWaker, InputEvent, Key, KeyState,
    KeyboardEvent, LoadStatus, Location, Modifiers, MouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, NamedKey, PermissionRequest, RenderingContext,
    ScreenshotCaptureError, Servo, ServoBuilder, ServoDelegate, ServoError, WebView,
    WebViewBuilder, WebViewDelegate, WheelDelta, WheelEvent, WheelMode, WindowRenderingContext,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Window, WindowId};

const DEFAULT_VIEWPORT_WIDTH: u32 = 800;
const DEFAULT_VIEWPORT_HEIGHT: u32 = 600;
const SMOKE_TIMEOUT: Duration = Duration::from_secs(20);
const SPIN_INTERVAL: Duration = Duration::from_millis(8);

const DEFAULT_PAGE: &str = "data:text/html,<title>Reference%20Shell</title>\
<input%20id='field'%20value='reference'%20style='position:absolute;left:0;top:0;\
width:240px;height:60px'>\
<script>console.log('reference-shell-ready');</script>";

#[derive(Debug)]
enum ShellEvent {
    Wake,
}

#[derive(Clone)]
struct WinitWaker {
    proxy: Arc<Mutex<EventLoopProxy<ShellEvent>>>,
}

impl EventLoopWaker for WinitWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        if let Ok(proxy) = self.proxy.lock() {
            let _ = proxy.send_event(ShellEvent::Wake);
        }
    }
}

#[derive(Default)]
struct ShellState {
    events: Vec<String>,
    loaded: bool,
    url_changed: bool,
    frame_ready_count: usize,
    console_messages: Vec<String>,
    permission_requests: usize,
    permissions_denied: usize,
    embedder_controls: usize,
    crashed: Option<String>,
    closed: bool,
    screenshot_requested: bool,
    screenshot_result: Option<Result<(u32, u32), String>>,
}

impl ShellState {
    fn record(&mut self, event: impl Into<String>) {
        if self.events.len() >= 128 {
            self.events.remove(0);
        }
        self.events.push(event.into());
    }

    fn has_event(&self, event: &str) -> bool {
        self.events.iter().any(|entry| entry == event)
    }

    fn position(&self, event: &str) -> Option<usize> {
        self.events.iter().position(|entry| entry == event)
    }
}

struct ReferenceWebViewDelegate {
    state: Arc<Mutex<ShellState>>,
    rendering_context: Rc<WindowRenderingContext>,
}

impl WebViewDelegate for ReferenceWebViewDelegate {
    fn notify_url_changed(&self, _webview: WebView, _url: Url) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.url_changed = true;
        state.record("url-changed");
    }

    fn notify_load_status_changed(&self, _webview: WebView, status: LoadStatus) {
        let mut state = self.state.lock().expect("shell state poisoned");
        if matches!(status, LoadStatus::Complete) {
            state.loaded = true;
        }
        state.record(format!("load-status:{status:?}"));
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        webview.paint();
        self.rendering_context.present();
        let mut state = self.state.lock().expect("shell state poisoned");
        if state.frame_ready_count == 0 {
            state.record("new-frame-ready");
        }
        state.frame_ready_count += 1;
    }

    fn show_console_message(&self, _webview: WebView, _level: ConsoleLogLevel, message: String) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("console-message");
        state.console_messages.push(message);
    }

    fn request_permission(&self, _webview: WebView, request: PermissionRequest) {
        // Reference policy: deny every permission request. Real shells should
        // show UI bound to the verified origin/message and cache decisions.
        let feature = request.feature();
        let origin = request.requesting_origin().map(str::to_owned);
        request.deny();
        let mut state = self.state.lock().expect("shell state poisoned");
        state.permission_requests += 1;
        state.permissions_denied += 1;
        state.record(format!("permission-denied:{feature:?}"));
        log::info!("denied permission {feature:?} for {origin:?}");
    }

    fn show_embedder_control(&self, _webview: WebView, control: EmbedderControl) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.embedder_controls += 1;
        state.record("embedder-control");
        // Dropping a control replies with its safe default (cancel/dismiss).
        drop(control);
    }

    fn request_create_new(
        &self,
        _parent_webview: WebView,
        request: servo::CreateNewWebViewRequest,
    ) {
        // Reference shell is single-window: dropping the request denies the popup.
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("popup-denied");
        drop(request);
    }

    fn notify_crashed(&self, _webview: WebView, reason: String, backtrace: Option<String>) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("crashed");
        state.crashed = Some(match backtrace {
            Some(backtrace) => format!("{reason}\n{backtrace}"),
            None => reason,
        });
    }

    fn notify_closed(&self, _webview: WebView) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.closed = true;
        state.record("closed");
    }

    fn load_web_resource(&self, _webview: WebView, load: servo::WebResourceLoad) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("web-resource");
        // Dropping without intercepting lets the network request continue.
        drop(load);
    }
}

struct ReferenceServoDelegate {
    state: Arc<Mutex<ShellState>>,
}

impl ServoDelegate for ReferenceServoDelegate {
    fn notify_error(&self, error: ServoError) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("servo-error");
        log::error!("Servo error: {error:?}");
    }

    fn show_console_message(&self, _level: ConsoleLogLevel, message: String) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("engine-console-message");
        state.console_messages.push(message);
    }

    fn load_web_resource(&self, load: servo::WebResourceLoad) {
        let mut state = self.state.lock().expect("shell state poisoned");
        state.record("engine-web-resource");
        drop(load);
    }
}

struct ShellApp {
    smoke: bool,
    url: Url,
    state: Arc<Mutex<ShellState>>,
    proxy: EventLoopProxy<ShellEvent>,
    started: Instant,
    window: Option<Arc<Window>>,
    rendering_context: Option<Rc<WindowRenderingContext>>,
    servo: Option<Servo>,
    webview: Option<WebView>,
    cursor: DevicePoint,
    exited: bool,
    failure: Option<String>,
}

impl ShellApp {
    fn new(smoke: bool, url: Url, proxy: EventLoopProxy<ShellEvent>) -> Self {
        Self {
            smoke,
            url,
            state: Arc::new(Mutex::new(ShellState::default())),
            proxy,
            started: Instant::now(),
            window: None,
            rendering_context: None,
            servo: None,
            webview: None,
            cursor: DevicePoint::zero(),
            exited: false,
            failure: None,
        }
    }

    fn spin(&mut self) {
        if self.exited {
            return;
        }
        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, message: impl Into<String>) {
        let message = message.into();
        eprintln!("reference-shell: {message}");
        self.failure = Some(message);
        self.shutdown(event_loop);
    }

    fn shutdown(&mut self, event_loop: &ActiveEventLoop) {
        if self.exited {
            return;
        }
        self.exited = true;
        // Drop the WebView first, then Servo, then the rendering context and
        // the native window to keep the GL surface valid during teardown.
        self.webview.take();
        self.servo.take();
        self.rendering_context.take();
        self.window.take();
        event_loop.exit();
    }

    fn check_smoke(&mut self, event_loop: &ActiveEventLoop) {
        let mut state = self.state.lock().expect("shell state poisoned");
        if let Some(reason) = state.crashed.clone() {
            drop(state);
            self.fail(event_loop, format!("content crashed: {reason}"));
            return;
        }
        if !state.loaded
            || !state.url_changed
            || state.frame_ready_count == 0
            || state.console_messages.is_empty()
        {
            let timed_out = self.started.elapsed() > SMOKE_TIMEOUT;
            if timed_out {
                let summary = format!(
                    "smoke timeout (loaded={}, url_changed={}, frames={}, console={})",
                    state.loaded,
                    state.url_changed,
                    state.frame_ready_count,
                    state.console_messages.len()
                );
                drop(state);
                self.fail(event_loop, summary);
            }
            return;
        }
        if !state.screenshot_requested {
            state.screenshot_requested = true;
            drop(state);
            if let Some(webview) = &self.webview {
                let state = self.state.clone();
                webview.take_screenshot(None, move |result| {
                    let mut state = state.lock().expect("shell state poisoned");
                    match result {
                        Ok(image) => {
                            let dimensions = (image.width(), image.height());
                            if let Ok(path) = std::env::var("SECRO_SHELL_SCREENSHOT") {
                                if let Err(error) = image.save(&path) {
                                    eprintln!(
                                        "reference-shell: failed to write screenshot: {error}"
                                    );
                                }
                            }
                            state.record("screenshot-captured");
                            state.screenshot_result = Some(Ok(dimensions));
                        },
                        Err(error) => {
                            let error = screenshot_error_message(error);
                            state.record("screenshot-failed");
                            state.screenshot_result = Some(Err(error));
                        },
                    }
                });
            }
            return;
        }
        let Some(result) = state.screenshot_result.clone() else {
            if self.started.elapsed() > SMOKE_TIMEOUT {
                drop(state);
                self.fail(event_loop, "smoke timeout waiting for screenshot");
            }
            return;
        };
        if let Err(error) = &result {
            drop(state);
            self.fail(event_loop, format!("screenshot failed: {error}"));
            return;
        }
        if let Err(error) = validate_smoke_order(&state) {
            drop(state);
            self.fail(event_loop, error);
            return;
        }
        let (width, height) = result.expect("screenshot error handled above");
        let events = state.events.clone();
        drop(state);
        println!(
            "reference-shell smoke PASS: {}x{} frame captured, events={events:?}",
            width, height
        );
        self.shutdown(event_loop);
    }

    fn forward_keyboard(&mut self, event: &winit::event::KeyEvent) {
        let Some(webview) = &self.webview else {
            return;
        };
        let state = match event.state {
            ElementState::Pressed => KeyState::Down,
            ElementState::Released => KeyState::Up,
        };
        let key = match event.text.as_ref() {
            Some(text) => Key::Character(text.to_string()),
            None => Key::Named(NamedKey::Unidentified),
        };
        let keyboard_event = KeyboardEvent::new_without_event(
            state,
            key,
            Code::Unidentified,
            Location::Standard,
            Modifiers::empty(),
            event.repeat,
            false,
        );
        webview.notify_input_event(InputEvent::Keyboard(keyboard_event));
    }
}

fn screenshot_error_message(error: ScreenshotCaptureError) -> String {
    format!("{error:?}")
}

fn validate_smoke_order(state: &ShellState) -> Result<(), String> {
    let url_changed = state
        .position("url-changed")
        .ok_or_else(|| "delegate never reported url-changed".to_owned())?;
    let load_complete = state
        .position("load-status:Complete")
        .ok_or_else(|| "delegate never reported load-status:Complete".to_owned())?;
    if load_complete < url_changed {
        return Err("delegate reported load complete before url change".to_owned());
    }
    if !state.has_event("new-frame-ready") {
        return Err("delegate never reported new-frame-ready".to_owned());
    }
    if !state.has_event("console-message") {
        return Err("delegate never reported console-message".to_owned());
    }
    if !state
        .console_messages
        .iter()
        .any(|line| line == "reference-shell-ready")
    {
        return Err("page script did not log reference-shell-ready".to_owned());
    }
    if state.permission_requests != state.permissions_denied {
        return Err("permission requests were not all denied".to_owned());
    }
    Ok(())
}

fn map_mouse_button(button: winit::event::MouseButton) -> MouseButton {
    match button {
        winit::event::MouseButton::Left => MouseButton::Primary,
        winit::event::MouseButton::Right => MouseButton::Secondary,
        winit::event::MouseButton::Middle => MouseButton::Auxiliary,
        winit::event::MouseButton::Back => MouseButton::Back,
        winit::event::MouseButton::Forward => MouseButton::Forward,
        winit::event::MouseButton::Other(button) => MouseButton::Other(button),
    }
}

impl ApplicationHandler<ShellEvent> for ShellApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.servo.is_some() || self.exited {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("Secro Reference Shell")
            .with_inner_size(LogicalSize::new(
                f64::from(DEFAULT_VIEWPORT_WIDTH),
                f64::from(DEFAULT_VIEWPORT_HEIGHT),
            ));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                self.fail(event_loop, format!("failed to create window: {error}"));
                return;
            },
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            self.fail(event_loop, "window has zero-sized surface");
            return;
        }

        let display_handle = match window.display_handle() {
            Ok(handle) => handle,
            Err(error) => {
                self.fail(event_loop, format!("no display handle: {error}"));
                return;
            },
        };
        let window_handle = match window.window_handle() {
            Ok(handle) => handle,
            Err(error) => {
                self.fail(event_loop, format!("no window handle: {error}"));
                return;
            },
        };
        let rendering_context = match WindowRenderingContext::new(
            display_handle,
            window_handle,
            dpi::PhysicalSize::new(size.width, size.height),
        ) {
            Ok(context) => Rc::new(context),
            Err(error) => {
                self.fail(
                    event_loop,
                    format!("failed to create rendering context: {error:?}"),
                );
                return;
            },
        };

        if self.smoke {
            // Smoke-test window replacement on a live native context: the
            // previous surface must be unbound, the new surface bound, and the
            // reported size updated.
            let replacement_handle = match window.window_handle() {
                Ok(handle) => handle,
                Err(error) => {
                    self.fail(event_loop, format!("no replacement window handle: {error}"));
                    return;
                },
            };
            if let Err(error) = rendering_context.set_window(
                replacement_handle,
                dpi::PhysicalSize::new(size.width, size.height),
            ) {
                self.fail(event_loop, format!("failed to replace window: {error:?}"));
                return;
            }
            if rendering_context.size() != dpi::PhysicalSize::new(size.width, size.height) {
                self.fail(
                    event_loop,
                    "window replacement did not update the rendering context size",
                );
                return;
            }
            let offscreen = rendering_context.offscreen_context(dpi::PhysicalSize::new(64, 64));
            if offscreen.size() != dpi::PhysicalSize::new(64, 64) {
                self.fail(
                    event_loop,
                    "offscreen rendering context reported an unexpected size",
                );
                return;
            }
        }

        let waker = WinitWaker {
            proxy: Arc::new(Mutex::new(self.proxy.clone())),
        };
        // Production defaults are kept: multiprocess and sandbox stay enabled.
        // On unsupported platforms/kernels try_build fails closed here.
        let servo = match ServoBuilder::default()
            .event_loop_waker(Box::new(waker))
            .try_build()
        {
            Ok(servo) => servo,
            Err(error) => {
                self.fail(event_loop, format!("failed to start Servo: {error}"));
                return;
            },
        };
        servo.set_delegate(Rc::new(ReferenceServoDelegate {
            state: self.state.clone(),
        }));

        let delegate = Rc::new(ReferenceWebViewDelegate {
            state: self.state.clone(),
            rendering_context: rendering_context.clone(),
        });
        let context_as_rendering_context: Rc<dyn RenderingContext> = rendering_context.clone();
        let webview = WebViewBuilder::new(&servo, context_as_rendering_context)
            .delegate(delegate)
            .url(self.url.clone())
            .build();

        self.window = Some(window);
        self.rendering_context = Some(rendering_context);
        self.webview = Some(webview);
        self.servo = Some(servo);
        self.started = Instant::now();
        log::info!("reference shell started with url {}", self.url);
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + SPIN_INTERVAL));
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: ShellEvent) {
        match event {
            ShellEvent::Wake => self.spin(),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.exited {
            return;
        }
        self.spin();
        if self.smoke {
            self.check_smoke(event_loop);
        } else if self.state.lock().is_ok_and(|state| state.closed) {
            self.shutdown(event_loop);
            return;
        }
        if !self.exited {
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + SPIN_INTERVAL));
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                if self.smoke {
                    self.fail(event_loop, "window closed before smoke completed");
                } else {
                    self.shutdown(event_loop);
                }
            },
            WindowEvent::Resized(size) => {
                if let Some(webview) = &self.webview {
                    webview.resize(size);
                }
                self.spin();
            },
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(webview) = &self.webview {
                    webview.set_hidpi_scale_factor(euclid::Scale::new(scale_factor as f32));
                }
                self.spin();
            },
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = DevicePoint::new(position.x as f32, position.y as f32);
                if let Some(webview) = &self.webview {
                    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                        self.cursor.into(),
                    )));
                }
            },
            WindowEvent::MouseInput { state, button, .. } => {
                let action = match state {
                    ElementState::Pressed => MouseButtonAction::Down,
                    ElementState::Released => MouseButtonAction::Up,
                };
                if let Some(webview) = &self.webview {
                    webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                        action,
                        map_mouse_button(button),
                        self.cursor.into(),
                    )));
                }
            },
            WindowEvent::MouseWheel { delta, .. } => {
                let wheel_delta = match delta {
                    MouseScrollDelta::LineDelta(x, y) => WheelDelta {
                        x: f64::from(x),
                        y: f64::from(y),
                        z: 0.0,
                        mode: WheelMode::DeltaLine,
                    },
                    MouseScrollDelta::PixelDelta(position) => WheelDelta {
                        x: position.x,
                        y: position.y,
                        z: 0.0,
                        mode: WheelMode::DeltaPixel,
                    },
                };
                if let Some(webview) = &self.webview {
                    webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        wheel_delta,
                        self.cursor.into(),
                        Modifiers::empty(),
                    )));
                }
            },
            WindowEvent::KeyboardInput { event, .. } => self.forward_keyboard(&event),
            _ => {},
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--content-process") {
        let Some(token) = args.get(index + 1) else {
            eprintln!("reference-shell: --content-process requires a token");
            std::process::exit(2);
        };
        if token.is_empty() {
            eprintln!("reference-shell: empty content process token");
            std::process::exit(2);
        }
        // The content-process child must never create its own window or Servo
        // instance. Invalid tokens fail closed with a non-zero exit code.
        let token = token.clone();
        if std::panic::catch_unwind(move || servo::run_content_process(token)).is_err() {
            eprintln!("reference-shell: content process handshake failed");
            std::process::exit(1);
        }
        return;
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let smoke = args.iter().any(|arg| arg == "--smoke");
    let url_arg = args
        .iter()
        .skip(1)
        .find(|arg| !arg.starts_with("--"))
        .cloned()
        .unwrap_or_else(|| DEFAULT_PAGE.to_owned());
    let url = match Url::parse(&url_arg) {
        Ok(url) => url,
        Err(error) => {
            eprintln!("reference-shell: invalid URL {url_arg:?}: {error}");
            std::process::exit(2);
        },
    };

    let event_loop = match EventLoop::<ShellEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("reference-shell: failed to create event loop: {error}");
            std::process::exit(1);
        },
    };
    let proxy = event_loop.create_proxy();
    let mut app = ShellApp::new(smoke, url, proxy);
    event_loop.set_control_flow(ControlFlow::Wait);
    if let Err(error) = event_loop.run_app(&mut app) {
        eprintln!("reference-shell: event loop failed: {error}");
        std::process::exit(1);
    }
    if let Some(failure) = app.failure {
        eprintln!("reference-shell: FAIL: {failure}");
        std::process::exit(1);
    }
}
