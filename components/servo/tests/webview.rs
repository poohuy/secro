/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! WebView API unit tests.
mod common;
#[path = "common/fixture_view.rs"]
mod fixture_view;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dpi::PhysicalSize;
use embedder_traits::{NamedCursor, RefreshDriver, UrlRequest};
use euclid::default::Size2D as UntypedSize2D;
use euclid::{Point2D, Size2D};
use http::{HeaderMap, HeaderValue, StatusCode};
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use image::RgbaImage;
use net::test_util::{make_body, make_server, make_server_with_listener, replace_host_table};
use servo::JSValue::Boolean;
use servo::profile_traits::mem::MemoryReportResult;
use servo::{
    CreateNewWebViewRequest, Cursor, EmbedderControl, InputEvent, InputMethodType, JSValue,
    LoadStatus, MouseButton, MouseLeftViewportEvent, MouseMoveEvent, PrefValue, RenderingContext,
    Scroll, SimpleDialog, Theme, WebView, WebViewBuilder, WebViewDelegate, WebViewPoint,
    WebViewVector,
};
use servo_base::generic_channel::GenericCallback;
use servo_config::prefs::Preferences;
use servo_url::ServoUrl;
use surfman::{Error, Surface, SurfaceTexture};
use url::Url;
use webrender_api::units::{DeviceIntRect, DeviceIntSize, DevicePoint, DeviceVector2D};

use crate::common::{
    ServoTest, WebViewDelegateImpl, click_at_point, evaluate_javascript,
    show_webview_and_wait_for_rendering_to_be_ready, wait_for_webview_scene_to_be_up_to_date,
};

/// The size of the display lists WebRender is holding.
fn retained_display_list_bytes(servo_test: &ServoTest) -> usize {
    let report: Arc<Mutex<Option<MemoryReportResult>>> = Arc::default();
    let report_from_callback = report.clone();
    let callback = GenericCallback::new(move |result| {
        if let Ok(result) = result {
            *report_from_callback.lock().unwrap() = Some(result);
        }
    })
    .expect("Should be able to create a memory report callback");
    servo_test.servo().create_memory_report(callback);

    let waiting = report.clone();
    servo_test.spin(move || waiting.lock().unwrap().is_none());

    let result = report
        .lock()
        .unwrap()
        .take()
        .expect("Should have a memory report once the spin loop ends");
    result
        .results
        .iter()
        .flat_map(|process| process.reports.iter())
        .filter(|report| report.path == ["webrender", "display-list"])
        .map(|report| report.size)
        .sum()
}

#[test]
fn test_create_webview() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    servo_test.spin(move || !delegate.url_changed.get());

    let url = webview.url();
    assert!(url.is_some());
    assert_eq!(url.unwrap().to_string(), "about:blank");
}

/// A [`RenderingContext`] that provides no surfman connection, which the trait
/// permits: `connection()` returns `None`. Every other method must forward to the
/// inner context; a defaulted `prepare_for_rendering` would bind no framebuffer.
struct ConnectionlessRenderingContext(Rc<dyn RenderingContext>);

impl RenderingContext for ConnectionlessRenderingContext {
    fn prepare_for_rendering(&self) {
        self.0.prepare_for_rendering();
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        self.0.read_to_image(source_rectangle)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.0.size()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        self.0.resize(size);
    }

    fn present(&self) {
        self.0.present();
    }

    fn make_current(&self) -> Result<(), Error> {
        self.0.make_current()
    }

    fn gleam_gl_api(&self) -> Rc<dyn gleam::gl::Gl> {
        self.0.gleam_gl_api()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.0.glow_gl_api()
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        self.0.create_texture(surface)
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        self.0.destroy_texture(surface_texture)
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        self.0.refresh_driver()
    }
}

#[test]
fn test_create_webview_without_surfman_connection() {
    let servo_test = ServoTest::new();
    let rendering_context = Rc::new(ConnectionlessRenderingContext(
        servo_test.rendering_context.clone(),
    ));
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), rendering_context)
        .delegate(delegate.clone())
        .build();

    servo_test.spin(move || !delegate.url_changed.get());

    let url = webview.url();
    assert!(url.is_some());
    assert_eq!(url.unwrap().to_string(), "about:blank");
}

#[test]
fn test_create_webview_http() {
    let servo_test = ServoTest::new();

    static MESSAGE: &[u8] = b"<!DOCTYPE html>\nHello";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let delegate = Rc::new(WebViewDelegateImpl::default());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url.as_url().clone())
        .build();

    servo_test.spin(move || !delegate.url_changed.get());

    server.close();

    let url = webview.url();
    assert!(url.is_some());
    let url = url.unwrap();
    assert_eq!(url.scheme(), "http");
    let host = url.host_str();
    assert!(host.is_some());
    assert_eq!(host.unwrap(), "localhost");
}

#[test]
fn test_create_webview_http_custom_host() {
    let servo_test = ServoTest::new();

    static MESSAGE: &[u8] = b"<!DOCTYPE html>\n<title>Hello</title>";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);
    let port = url.port().unwrap();

    let ip = "127.0.0.1".parse().unwrap();
    let mut host_table = HashMap::new();
    host_table.insert("www.example.com".to_owned(), ip);

    replace_host_table(host_table);

    let custom_url = ServoUrl::parse(&format!("http://www.example.com:{}", port)).unwrap();

    let delegate = Rc::new(WebViewDelegateImpl::default());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(custom_url.clone().into_url())
        .build();

    servo_test.spin(move || !delegate.load_status_changed.get() || !delegate.url_changed.get());

    server.close();

    let page_title = webview.page_title();
    assert!(page_title.is_some());
    assert_eq!(page_title.unwrap(), "Hello");

    let url = webview.url();
    assert!(url.is_some());
    assert_eq!(url.unwrap(), custom_url.into_url());
}

#[test]
fn test_create_webview_and_immediately_drop_webview_before_shutdown() {
    let servo_test = ServoTest::new();
    WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone()).build();
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "the scene is only observable through a memory report, which aborts \
              the process on Windows (#37238)"
)]
fn test_closing_a_webview_removes_its_pipelines_from_the_scene() {
    let servo_test = ServoTest::new();
    let page_url = Url::parse(
        "data:text/html,<!DOCTYPE html>\
            <style>div{width:100px;height:20px;background:red;margin:2px}</style>\
            <div></div><div></div><div></div><div></div><div></div>",
    )
    .unwrap();

    // Both `WebView`s share the rendering context:
    // `Paint::remove_webview` drops the painter after last `WebView` is gone,
    // so a closed `WebView`'s state is only observable while another is alive.
    let kept_delegate = Rc::new(WebViewDelegateImpl::default());
    let kept = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(kept_delegate.clone())
        .url(page_url.clone())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &kept, &kept_delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &kept);

    let baseline = retained_display_list_bytes(&servo_test);

    let closed_delegate = Rc::new(WebViewDelegateImpl::default());
    let closed = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(closed_delegate.clone())
        .url(page_url)
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &closed, &closed_delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &closed);

    let with_both = retained_display_list_bytes(&servo_test);
    assert!(
        with_both > baseline,
        "A second loaded WebView should add retained display lists \
         ({baseline} bytes to {with_both} bytes)"
    );

    drop(closed);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &kept);

    // Compare against the baseline rather than `with_both`: the root display
    // list is rebuilt on removal, so a plain decrease would pass even if the
    // closed WebView's pipelines were never removed.
    let after = retained_display_list_bytes(&servo_test);
    assert!(
        after.abs_diff(baseline) < with_both.abs_diff(baseline) / 2,
        "Closing a WebView should return the scene to its single-WebView size \
         (baseline {baseline}, with both {with_both}, after closing {after} bytes)"
    );
}

#[test]
fn test_theme_change() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,page one").unwrap())
        .build();

    let is_dark_theme_script = "window.matchMedia('(prefers-color-scheme: dark)').matches";

    // The default theme is "light".
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(false)));

    // Changing the theme updates the current page.
    webview.notify_theme_change(Theme::Dark);
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));

    delegate.reset();
    webview.load(Url::parse("data:text/html,page two").unwrap());
    servo_test.spin(move || !delegate.url_changed.get());

    // The theme persists after a navigation.
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));

    // Now test the same thing, but setting the theme immediately after creating the WebView.
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,page one").unwrap())
        .build();
    webview.notify_theme_change(Theme::Dark);
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));
}

#[test]
fn test_theme_change_media_query_event() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                r#"data:text/html,<!DOCTYPE html><html><script>
            let mediaQueryChanges = 0;
            const mediaQueryList = window.matchMedia('(prefers-color-scheme: dark)');
            mediaQueryList.addEventListener('change', () => {
                mediaQueryChanges += 1;
                console.log(mediaQueryChanges);
            });
            </script></html>"#,
            )
            .unwrap(),
        )
        .build();

    // Check that we increment mediaQueryChanges each time the theme changes.

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let result = evaluate_javascript(&servo_test, webview.clone(), "mediaQueryChanges");
    assert_eq!(result, Ok(JSValue::Number(0.0)));

    webview.notify_theme_change(Theme::Dark);

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let result = evaluate_javascript(&servo_test, webview.clone(), "mediaQueryChanges");
    assert_eq!(result, Ok(JSValue::Number(1.0)));

    webview.notify_theme_change(Theme::Light);

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let result = evaluate_javascript(&servo_test, webview.clone(), "mediaQueryChanges");
    assert_eq!(result, Ok(JSValue::Number(2.0)));
}

#[test]
fn test_cursor_change() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><style> html { cursor: crosshair; margin: 0}</style><body>hello</body>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(10., 10.).into(),
    )));

    servo_test.spin(|| !delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Named(NamedCursor::Crosshair));

    delegate.reset();
    webview.notify_input_event(InputEvent::MouseLeftViewport(
        MouseLeftViewportEvent::default(),
    ));

    servo_test.spin(|| !delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::default());
}

// A test to ensure that the cursor doesn't change when hovering over a input with type color
#[test]
fn test_cursor_unchanged_input_color() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><body><input type=\"color\"><p>Test text for Cursor change</p></body>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(20., 65.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Named(NamedCursor::Text));

    delegate.reset();
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(20., 25.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::default());
}

#[test]
fn test_cursor_vertical_writing_modes() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.layout_css_writing_mode_enabled = true;
        builder.preferences(preferences)
    });

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                    <div style=\"width: 100px; height: 100px; writing-mode: vertical-rl; cursor: text;\"></div>
                ",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(50., 50.).into(),
    )));
    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Named(NamedCursor::VerticalText));
}

/// A test that ensure that negative resize requests do not get passed to the embedder.
#[test]
fn test_negative_resize_to_request() {
    let servo_test = ServoTest::new();
    struct WebViewResizeTestDelegate {
        rendering_context: Rc<dyn RenderingContext>,
        popup: RefCell<Option<WebView>>,
        resize_request: Cell<Option<DeviceIntSize>>,
    }

    impl WebViewDelegate for WebViewResizeTestDelegate {
        fn request_create_new(&self, parent_webview: WebView, request: CreateNewWebViewRequest) {
            let webview = request
                .builder(self.rendering_context.clone())
                .delegate(parent_webview.delegate())
                .build();
            self.popup.borrow_mut().replace(webview.clone());
        }

        fn request_resize_to(&self, _: WebView, requested_outer_size: DeviceIntSize) {
            self.resize_request.set(Some(requested_outer_size));
        }
    }

    let delegate = Rc::new(WebViewResizeTestDelegate {
        rendering_context: servo_test.rendering_context.clone(),
        popup: None.into(),
        resize_request: None.into(),
    });

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><script>\
                    let popup = window.open('about:blank');\
                    popup.resizeTo(-100, -100);\
                </script></body>",
            )
            .unwrap(),
        )
        .build();

    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    let popup = delegate
        .popup
        .borrow()
        .clone()
        .expect("Should have created popup");

    let load_webview = popup.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    // Resize requests should be floored to 1.
    assert_eq!(
        delegate.resize_request.get(),
        Some(DeviceIntSize::new(1, 1))
    );

    // Ensure that the popup WebView is released before the end of the test.
    *delegate.popup.borrow_mut() = None;
}

/// This test verifies that trying to set the WebView size to a negative value does
/// not crash Servo.
#[test]
fn test_resize_webview_zero() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<!DOCTYPE html><body>hello</body>").unwrap())
        .build();
    webview.resize(PhysicalSize::new(0, 0));

    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    // Reset the WebView size for other tests.
    webview.resize(PhysicalSize::new(500, 500));
}

/// This test ensure's that when a `WebView` is resize, input event are handled properly in the newly
/// exposed region.
#[test]
fn test_webview_resize_interactivity() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <style>\
                    html { margin: 0; }\
                    div { margin-top: 500px; width: 100px; height: 100px; cursor: crosshair; }\
                </style>\
                <body><div></div></body>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // Resize the WebView to expose the `<div>`.
    assert_eq!(webview.size(), Size2D::new(500., 500.));
    webview.resize(PhysicalSize::new(600, 600));

    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(20., 520.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Named(NamedCursor::Crosshair));
}

const CURSOR_HTML: &str = "data:text/html,<!DOCTYPE html>\
    <style>\
        div {\
            width: 100px;\
            height: 100px;\
            cursor: url(\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEklEQVQIW2P8z8AARAwMjDAGACwBA/+8RVWvAAAAAElFTkSuQmCC\"), default;\
        }\
    </style>\
    <body><div></div></body>\
";

/// This test tests that moving a cursor into a custom cursor area will change to a custom cursor.
/// It then confirms that moving out of the area will revert to the default cursor.
#[test]
fn test_webview_custom_cursor() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse(CURSOR_HTML).unwrap())
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // First put the mouse an area not covered by the cursor. The WebView is initialized to have
    // Pointer as the cursor. The hit test will return a default cursor, so need to detect this
    // cursor change.
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(150., 100.).into(),
    )));
    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert!(matches!(
        webview.cursor(),
        Cursor::Named(NamedCursor::Default)
    ));

    // Now move into the cursor area
    delegate.cursor_changed.set(false);
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(50., 50.).into(),
    )));

    // Wait until cursor changes to custom
    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert!(matches!(webview.cursor(), Cursor::Image(_)));

    // Move back to non-cursor area
    delegate.cursor_changed.set(false);
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(150., 100.).into(),
    )));
    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert!(matches!(
        webview.cursor(),
        Cursor::Named(NamedCursor::Default)
    ));
}

/// This test checks if we correctly handle moving the cursor out of the custom cursor area before
/// the custom cursor image fetch is finished.
#[test]
fn test_webview_custom_cursor_quick_move_out_of_cursor_area() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse(CURSOR_HTML).unwrap())
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(100., 100.).into(),
    )));

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(150., 100.).into(),
    )));

    // Spin until the cursor is set to the default cursor.
    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());

    // Spin for 100 milliseconds to make sure we didn't switch back to the custom cursor.
    for _ in 0..100 {
        servo_test.servo.spin_event_loop();
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(matches!(
        webview.cursor(),
        Cursor::Named(NamedCursor::Default)
    ));

    // Move cursor back into the cursor area
    delegate.cursor_changed.set(false);
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(100., 100.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert!(matches!(webview.cursor(), Cursor::Image(_)));
}

#[test]
fn test_page_zoom() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    // Default zoom should be 1.0
    assert_eq!(webview.page_zoom(), 1.0);

    webview.set_page_zoom(1.5);
    assert_eq!(webview.page_zoom(), 1.5);

    webview.set_page_zoom(0.5);
    assert_eq!(webview.page_zoom(), 0.5);

    // Should clamp to minimum
    webview.set_page_zoom(-1.0);
    assert_eq!(webview.page_zoom(), 0.1);

    // Should clamp to maximum
    webview.set_page_zoom(100.0);
    assert_eq!(webview.page_zoom(), 10.0);
}

#[test]
fn test_viewport_meta_tag_initial_scale() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            viewport_meta_enabled: true,
            dom_visual_viewport_enabled: true,
            ..Default::default()
        })
    });

    let initial_scale: f64 = 2.0;

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                format!(
                    "data:text/html,\
                    <!DOCTYPE html>\
                    <meta name=viewport content=\"initial-scale={}\">",
                    initial_scale
                )
                .as_str(),
            )
            .unwrap(),
        )
        .build();

    // Initially HiDPI should be 1.0
    assert_eq!(webview.hidpi_scale_factor().get(), 1.0);

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // HiDPI should be same after parsing the viewport meta from page.
    assert_eq!(webview.hidpi_scale_factor().get(), 1.0);

    // devicePixelRatio should be unaffected by Meta Tag.
    assert_eq!(
        Ok(JSValue::Number(webview.hidpi_scale_factor().get() as f64)),
        evaluate_javascript(&servo_test, webview.clone(), "window.devicePixelRatio;")
    );

    // Meta Tag should affect VisualViewport Scale.
    assert_eq!(
        Ok(JSValue::Number(initial_scale)),
        evaluate_javascript(&servo_test, webview.clone(), "window.visualViewport.scale;")
    );
}

#[test]
fn test_show_and_hide_ime() {
    let servo_test = ServoTest::new();

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <input type=\"text\" value=\"servo\" style=\"width: 200px; height: 200px;\">",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    click_at_point(&webview, Point2D::new(150., 150.), MouseButton::Primary);

    // The form control should be shown.
    let captured_delegate = delegate.clone();
    servo_test.spin(move || captured_delegate.number_of_controls_shown.get() != 1);

    {
        let controls = delegate.controls_shown.borrow();
        assert_eq!(controls.len(), 1);
        let EmbedderControl::InputMethod(ime) = &controls[0] else {
            unreachable!("Expected embedder control to be an IME");
        };

        assert_eq!(ime.input_method_type(), InputMethodType::Text);
        assert_eq!(ime.text(), "servo");
        assert_eq!(ime.insertion_point(), Some(5));
    }

    click_at_point(&webview, Point2D::new(300., 300.), MouseButton::Primary);

    // The form control should be hidden when the field no longer has focus.
    let captured_delegate = delegate.clone();
    servo_test.spin(move || captured_delegate.number_of_controls_hidden.get() != 1);
}

#[test]
fn test_alert_dialog() {
    test_simple_dialog("window.alert('Alert');", |dialog| {
        let SimpleDialog::Alert(..) = dialog else {
            unreachable!("Expected dialog to be a SimpleDialog::Alert");
        };
        assert_eq!(dialog.message(), "Alert");
    });
}

#[test]
fn test_prompt_dialog() {
    test_simple_dialog("window.prompt('Prompt');", |dialog| {
        let SimpleDialog::Prompt(..) = dialog else {
            unreachable!("Expected dialog to be a SimpleDialog::Prompt");
        };
        assert_eq!(dialog.message(), "Prompt");
    });
}

#[test]
fn test_confirm_dialog() {
    test_simple_dialog("window.confirm('Confirm');", |dialog| {
        let SimpleDialog::Confirm(..) = dialog else {
            unreachable!("Expected dialog to be a SimpleDialog::Confirm");
        };
        assert_eq!(dialog.message(), "Confirm");
    });
}

// A helper function to share code among the dialog tests.
//
// `prompt` must be a string that can be used in the `onclick` attribute and therefore must
// be escaped correctly. Use single quotes instead of double quotes for string literals.
fn test_simple_dialog(prompt: &str, validate: impl Fn(&SimpleDialog)) {
    let make_test_html = |prompt: &str| {
        let html = format!(
            "data:text/html,<!DOCTYPE html>\
            <input type=\"button\" value=\"click\" style=\"width: 200px; height: 200px;\"\
            onclick=\"{}\">",
            prompt
        );
        Url::parse(&html).unwrap()
    };

    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(make_test_html(prompt))
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // The dialog should NOT be shown.
    assert!(delegate.active_dialog.borrow().is_none());

    click_at_point(&webview, Point2D::new(100., 100.), MouseButton::Primary);
    let captured_delegate = delegate.clone();
    servo_test.spin(move || captured_delegate.active_dialog.borrow().is_none());

    let active_dialog = delegate.active_dialog.borrow();
    validate(
        active_dialog
            .as_ref()
            .expect("the spin call above ensures this is not None"),
    );
}

#[test]
fn test_can_go_forward_and_can_go_back() {
    let servo_test = ServoTest::new();

    let page_1_url = Url::parse("data:text/html,<!DOCTYPE html> page 1").unwrap();
    let page_2_url = Url::parse("data:text/html,<!DOCTYPE html> page 2").unwrap();

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(page_1_url.clone())
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    assert!(!webview.can_go_forward());
    assert!(!webview.can_go_back());

    let load_webview = webview.clone();
    webview.load(page_2_url.clone());
    servo_test.spin(move || load_webview.url() != Some(page_2_url.clone()));

    assert!(!webview.can_go_forward());
    assert!(webview.can_go_back());

    webview.go_back(1);

    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.url() != Some(page_1_url.clone()));

    assert!(webview.can_go_forward());
    assert!(!webview.can_go_back());
}

#[test]
fn test_pinch_zoom_update_dom_visual_viewport() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        builder.preferences(Preferences {
            dom_visual_viewport_enabled: true,
            ..Default::default()
        })
    });

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<!DOCTYPE html><body>Hello world!</body>").unwrap())
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let eval_visual_viewport = |attribute: &str| match evaluate_javascript(
        &servo_test,
        webview.clone(),
        format!("window.visualViewport.{}", attribute),
    ) {
        Ok(JSValue::Number(number)) => Some(number),
        _ => None,
    };

    // Default value of the DOM visual viewport is initialized correctly.
    assert_eq!(eval_visual_viewport("scale"), Some(1.));
    assert_eq!(eval_visual_viewport("width"), Some(500.));
    assert_eq!(eval_visual_viewport("height"), Some(500.));
    assert_eq!(eval_visual_viewport("offsetLeft"), Some(0.));
    assert_eq!(eval_visual_viewport("offsetTop"), Some(0.));

    webview.adjust_pinch_zoom(5., DevicePoint::new(100., 100.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // The visual viewport size and offset is correct after a pinch zoom.
    assert_eq!(eval_visual_viewport("scale"), Some(5.));
    assert_eq!(eval_visual_viewport("width"), Some(100.));
    assert_eq!(eval_visual_viewport("height"), Some(100.));
    assert_eq!(eval_visual_viewport("offsetLeft"), Some(80.));
    assert_eq!(eval_visual_viewport("offsetTop"), Some(80.));

    // Note that the scroll vector will be affected by the pinch zoom scale.
    webview.notify_scroll_event(
        Scroll::Delta(WebViewVector::Device(DeviceVector2D::new(100., 100.))),
        WebViewPoint::Device(DevicePoint::zero()),
    );
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // The visual viewport size and offset is correct after the scroll event.
    assert_eq!(eval_visual_viewport("scale"), Some(5.));
    assert_eq!(eval_visual_viewport("width"), Some(100.));
    assert_eq!(eval_visual_viewport("height"), Some(100.));
    assert_eq!(eval_visual_viewport("offsetLeft"), Some(100.));
    assert_eq!(eval_visual_viewport("offsetTop"), Some(100.));
}

fn local_http_fixture() -> (ServoTest, TcpListener, Url) {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(servo::Preferences {
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            network_connection_timeout: common::LOOPBACK_TIMEOUT.as_secs(),
            ..Default::default()
        })
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    (servo, listener, origin)
}

#[test]
fn test_webview_load_with_headers() {
    let (servo_test, listener, origin) = local_http_fixture();
    let requests = Arc::new(Mutex::new(HashMap::new()));
    let captured = requests.clone();
    let (server, _) = make_server_with_listener(
        listener,
        move |req: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if matches!(req.uri().path(), "/initial" | "/headers") {
                captured
                    .lock()
                    .unwrap()
                    .insert(req.uri().path().to_owned(), req.headers().clone());
            }
            response.headers_mut().insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/html"),
            );
            *response.body_mut() =
                make_body(b"<!doctype html><title>Header fixture</title>".to_vec());
        },
    );
    let view = fixture_view::open_loopback_view(&servo_test, &origin);
    let initial = origin.join("initial").unwrap();
    view.load(initial.clone());
    fixture_view::wait_for_document(&servo_test, &view, &initial);

    let mut headers = HeaderMap::new();
    headers.insert("world", HeaderValue::from_static("hello"));
    headers.insert("second", HeaderValue::from_static("header"));
    headers.append(
        http::header::ACCEPT_ENCODING,
        HeaderValue::from_static("customzip"),
    );
    headers.append(
        http::header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    let target = origin.join("headers").unwrap();
    view.load_request(UrlRequest::new(target.clone()).headers(headers));
    fixture_view::wait_for_document(&servo_test, &view, &target);
    server.close();

    let requests = requests.lock().unwrap();
    let initial = requests
        .get("/initial")
        .expect("server received the initial navigation");
    assert!(!initial.contains_key("world") && !initial.contains_key("second"));
    assert!(initial.contains_key(http::header::ACCEPT_ENCODING));
    let submitted = requests
        .get("/headers")
        .expect("server received the navigation with headers");
    assert_eq!(submitted["world"], "hello");
    assert_eq!(submitted["second"], "header");
    let encodings: Vec<_> = submitted
        .get_all(http::header::ACCEPT_ENCODING)
        .iter()
        .flat_map(|value| value.to_str().unwrap().split(',').map(str::trim))
        .collect();
    assert_eq!(encodings, ["customzip", "identity"]);
}

#[test]
fn test_console_log_and_error_ordering() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let _webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!doctype html><script>\
                    console.log('Hello');\
                    DocumentFragment.prototype.querySelector.call(document, 'body');\
                </script>",
            )
            .unwrap(),
        )
        .build();

    // Wait until both messages have arrived through the embedder channel.
    let captured = delegate.clone();
    servo_test.spin(move || captured.console_messages.borrow().len() < 2);

    let messages = delegate.console_messages.borrow();
    assert_eq!(
        messages.len(),
        2,
        "Expected exactly 2 console messages, got: {messages:?}"
    );

    // The console.log("Hello") must arrive first.
    assert!(
        messages[0].1.contains("Hello"),
        "Expected first message to contain 'Hello', got: {:?}",
        messages[0].1
    );

    // The uncaught TypeError must arrive second.
    assert!(
        messages[1].1.contains("DocumentFragment") || messages[1].1.contains("querySelector"),
        "Expected second message to contain error info, got: {:?}",
        messages[1].1
    );
}

#[test]
fn test_preferences_change() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let test_page =
        Url::parse("data:text/html,<div id=\"target\" style=\"backdrop-filter: sepia(1)\"></div>")
            .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    assert_eq!(
        // The backdrop-filter style is feature flagged by the layout_css_backdrop_filter_enabled
        // preference, so when it is disabled, the backdrop-filter style specified in the
        // stylesheet won't parse and the computed value undefined
        Ok(JSValue::Array(vec![
            JSValue::String(String::new()),
            JSValue::String(String::new())
        ])),
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "let old_value = target.style.getPropertyValue('backdrop-filter');
            target.style.backdropFilter = 'sepia(1)';
            let new_value = target.style.getPropertyValue('backdrop-filter');
            [old_value, new_value]"
        )
    );

    servo_test
        .servo()
        .set_preference("layout_css_backdrop_filter_enabled", PrefValue::Bool(true));

    webview.reload();

    assert_eq!(
        // When layout_css_backdrop_filter_enabled is enabled, the backdrop-filter style specified
        // in the stylesheet will parse and the computed value will be that value
        Ok(JSValue::Array(vec![
            JSValue::String("sepia(1)".to_string()),
            JSValue::String("opacity(0.5)".to_string())
        ])),
        evaluate_javascript(
            &servo_test,
            webview,
            "let old_value = target.style.getPropertyValue('backdrop-filter');
            target.style.backdropFilter = 'opacity(0.5)';
            let new_value = target.style.getPropertyValue('backdrop-filter');
            [old_value, new_value]"
        )
    );
}

#[test]
fn test_fullscreen() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let test_page = Url::parse(
        "data:text/html,\
        <button onclick='this.requestFullscreen()'>click</button>\
        <a href=about:blank>click</a>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    click_at_point(&webview, Point2D::new(10., 10.), MouseButton::Primary);

    let captured = delegate.clone();
    servo_test.spin(move || !captured.fullscreen.get());

    assert!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "document.querySelector('a').click();"
        )
        .is_ok()
    );

    let captured = delegate.clone();
    servo_test.spin(move || captured.fullscreen.get());
}

#[test]
fn test_webview_title_updates_when_document_title_is_updated() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let test_page = Url::parse(
        "data:text/html,\
        <script>document.title='Success';</script>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();

    // Wait for the page to load
    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    assert_eq!(webview.page_title().as_deref(), Some("Success"));
}

#[test]
fn test_webview_title_updates_when_title_element_is_created_from_javascript() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let test_page = Url::parse(
        "data:text/html,\
        <body>\
        <script>\
        let title = document.createElement('title');\
        title.textContent = 'Success';\
        document.body.appendChild(title);\
        </script>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();

    // Wait for the page to load
    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    assert_eq!(webview.page_title().as_deref(), Some("Success"));
}

#[test]
fn test_webview_clear_history() {
    let session_history_changed = Rc::new(Cell::new(false));
    let entries = Rc::new(RefCell::new(vec![]));
    struct MyDelegate {
        session_history_changed: Rc<Cell<bool>>,
        entries: Rc<RefCell<Vec<Url>>>,
    }
    impl WebViewDelegate for MyDelegate {
        fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, _current: usize) {
            self.session_history_changed.set(true);
            *self.entries.borrow_mut() = entries;
        }
    }

    let servo_test = ServoTest::new();
    let delegate = Rc::new(MyDelegate {
        session_history_changed: session_history_changed.clone(),
        entries: entries.clone(),
    });

    let url_1 = Url::parse("data:text/html,<body><title>Success</title></body>").unwrap();
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url_1)
        .build();
    let wait_for_title = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(25);
        servo_test.spin(|| {
            webview.page_title().as_deref() != Some(expected) && Instant::now() < deadline
        });
        assert_eq!(
            webview.page_title().as_deref(),
            Some(expected),
            "history navigation, {:?}, current {:?}, entries {:?}",
            webview.load_status(),
            webview.url(),
            entries.borrow()
        );
    };
    wait_for_title("Success");
    let second_url =
        Url::parse("data:text/html,<script>document.title='Success2';</script>").unwrap();
    webview.load(second_url.clone());
    wait_for_title("Success2");

    webview.load(Url::parse("data:text/html,<script>document.title='Success3';</script>").unwrap());
    wait_for_title("Success3");

    assert!(webview.can_go_back());

    webview.go_back(1);
    wait_for_title("Success2");

    session_history_changed.set(false);
    entries.borrow_mut().clear();
    webview.clear_session_history();

    let deadline = Instant::now() + Duration::from_secs(25);
    servo_test.spin(|| !session_history_changed.get() && Instant::now() < deadline);
    assert!(
        session_history_changed.get(),
        "history cleared notification"
    );

    assert!(!webview.can_go_back());
    assert!(!webview.can_go_forward());
    assert_eq!(&*entries.borrow(), &vec![second_url]);
}

#[test]
fn local_directory_listing_preserves_names_and_links_only_to_entries() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("catalog&amp;");
    let child = directory.join("subfolder");
    let document = directory.join("price 🧾 #1.txt");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::write(&document, "local listing fixture").unwrap();

    let servo = ServoTest::new();
    for directory_url in [
        Url::from_directory_path(&directory).unwrap(),
        Url::from_file_path(&directory).unwrap(),
    ] {
        let mut annotated_url = directory_url.clone();
        annotated_url.set_query(Some("listing-private-view"));
        annotated_url.set_fragment(Some("listing-private-position"));
        let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(annotated_url.clone())
            .build();
        let wait_for_listing = |expected: &Url| {
            let deadline = Instant::now() + Duration::from_secs(25);
            servo.spin(|| {
                Instant::now() < deadline
                    && (view.url().as_ref() != Some(expected)
                        || view.load_status() != LoadStatus::Complete)
            });
            assert_eq!(view.url().as_ref(), Some(expected));
            assert_eq!(view.load_status(), LoadStatus::Complete);
        };
        wait_for_listing(&annotated_url);
        let result = evaluate_javascript(
            &servo,
            view.clone(),
            r#"
            JSON.stringify([
                document.title, document.querySelector("h1").textContent,
                document.querySelector(".parent_link").hidden,
                document.querySelector(".parent_link a").getAttribute("href"),
                ...["file", "directory"].map(kind => {
                    const a = document.querySelector(".entry." + kind + " .link");
                    return [a.textContent, a.href];
                })
            ])
        "#,
        )
        .unwrap();
        let JSValue::String(json) = result else {
            panic!("expected a directory listing")
        };
        let title = format!("Index of {directory_url}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::json!([
                title,
                title,
                true,
                null,
                [
                    "price 🧾 #1.txt",
                    Url::from_file_path(&document).unwrap().as_str()
                ],
                [
                    "subfolder",
                    Url::from_directory_path(&child).unwrap().as_str()
                ],
            ])
        );

        evaluate_javascript(
            &servo,
            view.clone(),
            "setTimeout(() => document.querySelector('.entry.directory .link').click(), 0); true",
        )
        .unwrap();
        wait_for_listing(&Url::from_directory_path(&child).unwrap());
        let parent = Url::from_directory_path(&directory).unwrap();
        let link = evaluate_javascript(
            &servo,
            view.clone(),
            "document.querySelector('.parent_link:not([hidden]) a[href]').href",
        )
        .unwrap();
        assert_eq!(link, JSValue::String(parent.to_string()));
        evaluate_javascript(
            &servo,
            view.clone(),
            "setTimeout(() => document.querySelector('.parent_link a').click(), 0); true",
        )
        .unwrap();
        wait_for_listing(&parent);
        assert_eq!(evaluate_javascript(&servo, view.clone(),
            "document.querySelector('.parent_link').hidden && !document.querySelector('.parent_link a[href]')").unwrap(),
            JSValue::Boolean(true));
    }
}

#[test]
fn local_directory_listing_pages_preserve_entries_and_directory_authority() {
    let directory = tempfile::tempdir().unwrap();
    for index in 0..130 {
        std::fs::File::create(directory.path().join(format!("entry #{index:03}"))).unwrap();
    }
    let root = Url::from_directory_path(directory.path()).unwrap();
    let servo = ServoTest::new();
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(root.clone())
        .build();
    let mut expected_url = root.clone();
    for (first, count, direction) in [(0, 128, "after"), (128, 2, "before"), (0, 128, "after")] {
        let deadline = Instant::now() + Duration::from_secs(25);
        servo.spin(|| {
            Instant::now() < deadline
                && (view.url().as_ref() != Some(&expected_url)
                    || view.load_status() != LoadStatus::Complete)
        });
        assert_eq!(view.url().as_ref(), Some(&expected_url));
        assert_eq!(view.load_status(), LoadStatus::Complete);
        let boundary = if direction == "after" {
            first + count - 1
        } else {
            first
        };
        let mut link = root.clone();
        link.query_pairs_mut()
            .append_pair(direction, &format!("entry #{boundary:03}"));
        let expected_names: Vec<_> = (first..first + count)
            .map(|i| format!("entry #{i:03}"))
            .collect();
        let page = evaluate_javascript(
            &servo,
            view.clone(),
            r#"
            JSON.stringify([
                Array.from(document.querySelectorAll('.listing .entry .link'), a => a.textContent),
                Array.from(document.querySelectorAll('nav a'), a => a.href),
                document.querySelector('.parent_link').hidden
            ])
        "#,
        )
        .unwrap();
        let JSValue::String(json) = page else {
            panic!("expected a directory page")
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::json!([expected_names, [link.as_str()], true])
        );
        if expected_url.query().is_some() && direction == "after" {
            break;
        }
        evaluate_javascript(
            &servo,
            view.clone(),
            "setTimeout(() => document.querySelector('nav a').click(), 0); true",
        )
        .unwrap();
        expected_url = link;
    }
}

#[test]
fn test_hide_animating_webview() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<script>(function frame() { requestAnimationFrame(frame) })();</script>").unwrap())
        .build();

    // Show the WebView and wait for it to start animating.
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    servo_test.spin(|| !webview.animating());

    webview.hide();
    servo_test.spin(|| webview.animating());
}

#[test]
fn test_about_memory_page_loads() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    // Create a test page containing a custom MARKER
    let test_page = Url::parse(
        "data:text/html,\
        <body>\
        <h1>MARKER</h1>\
        <script>\
        let title = document.createElement('title');\
        title.textContent = 'Success';\
        document.body.appendChild(title);\
        </script>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();

    let wait_for_page = |view: &WebView, url: &Url| {
        let deadline = Instant::now() + Duration::from_secs(30);
        servo_test.spin(|| {
            assert!(
                Instant::now() < deadline,
                "Timed out loading {url}. Last URL {:?}, status {:?}",
                view.url(),
                view.load_status()
            );
            view.load_status() != LoadStatus::Complete || view.url().as_ref() != Some(url)
        });
    };
    let has_diagnostics = |view: &WebView| {
        evaluate_javascript(
            &servo_test,
            view.clone(),
            "typeof navigator.servo?.reportMemory === 'function'",
        )
        .unwrap()
    };
    wait_for_page(&webview, &test_page);
    assert_eq!(has_diagnostics(&webview), Boolean(false));

    let private_page = Url::parse("data:text/html,<h1>PRIVATE_ONLY</h1>").unwrap();
    let private_view =
        WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
            .private(true)
            .url(private_page.clone())
            .build();
    wait_for_page(&private_view, &private_page);
    assert_eq!(has_diagnostics(&private_view), Boolean(false));

    let about_memory_page = Url::parse("about:memory").unwrap();
    for (is_private, expected, excluded) in [
        (false, "MARKER", "PRIVATE_ONLY"),
        (true, "PRIVATE_ONLY", "MARKER"),
    ] {
        let diagnostics =
            WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
                .delegate(delegate.clone())
                .private(is_private)
                .url(about_memory_page.clone())
                .build();
        wait_for_page(&diagnostics, &about_memory_page);
        assert_eq!(has_diagnostics(&diagnostics), Boolean(true));
        evaluate_javascript(
            &servo_test,
            diagnostics.clone(),
            "document.querySelector('#startButton').click()",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        servo_test.spin(|| {
            assert!(Instant::now() < deadline, "Report omitted its profile's test page");
            let JSValue::String(headings) = evaluate_javascript(
                &servo_test,
                diagnostics.clone(),
                "Array.from(document.querySelectorAll('#reports h4'), element => element.textContent).join(' ')",
            ).unwrap() else {
                panic!("Expected report headings");
            };
            assert!(!headings.contains(excluded), "Report included a page in the other profile");
            !headings.contains(expected)
        });

        assert_eq!(
            evaluate_javascript(
                &servo_test,
                diagnostics,
                r#"
            const tree = new Map();
            insertNode(tree, {path: ['graphics', 'total'], size: 7});
            insertNode(tree, {path: ['graphics'], size: 3});
            const graphics = tree.get('graphics');
            graphics.total === 10 && graphics.children.get('total').total === 7
        "#
            )
            .unwrap(),
            Boolean(true)
        );
    }

    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "location.assign('about:memory')",
    )
    .unwrap();
    wait_for_page(&webview, &about_memory_page);
    assert_eq!(has_diagnostics(&webview), Boolean(false));
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview,
            "startButton.disabled && gcButton.disabled"
        )
        .unwrap(),
        Boolean(true)
    );
}

fn wait_for_favicon(servo: &ServoTest, view: &WebView, url: &Url, present: bool, stage: &str) {
    fixture_view::wait_for_document(servo, view, url);
    assert_eq!(
        evaluate_javascript(servo, view.clone(), "document.title").unwrap(),
        JSValue::String("Favicon fixture".into()),
        "{stage}"
    );
    let deadline = Instant::now() + common::LOOPBACK_TIMEOUT;
    servo.spin(|| {
        Instant::now() < deadline
            && (view.favicon().is_some() != present || view.url().as_ref() != Some(url))
    });
    assert_eq!(view.url().as_ref(), Some(url), "{stage}");
    assert_eq!(
        view.favicon().is_some(),
        present,
        "{stage}, {:?}",
        view.load_status()
    );
}

#[test]
fn test_favicon_cleared_and_restored_on_history_traversal() {
    let (servo_test, listener, origin) = local_http_fixture();
    static PAGE_WITHOUT_FAVICON: &[u8] = b"<!doctype html><title>Favicon fixture</title>";
    static PAGE_WITH_FAVICON: &[u8] = b"<!DOCTYPE html>\
        <title>Favicon fixture</title><!-- This is a 2x2 red square image -->
        <link rel=\"icon\" href=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEklEQVQIW2P8z8AARAwMjDAGACwBA/+8RVWvAAAAAElFTkSuQmCC\">
        Page with favicon";
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let body = match request.uri().path() {
                "/with-icon" => PAGE_WITH_FAVICON,
                "/without-icon" => PAGE_WITHOUT_FAVICON,
                "/favicon.ico" => {
                    *response.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
                _ => unreachable!("Asked for unknown URL"),
            };
            response.headers_mut().insert(
                hyper::header::CONTENT_TYPE,
                HeaderValue::from_static("text/html"),
            );
            *response.body_mut() = make_body(body.to_vec());
        };
    let (server, _) = make_server_with_listener(listener, handler);
    let with_icon_url = origin.join("/with-icon").unwrap();
    let without_icon_url = origin.join("/without-icon").unwrap();
    let webview = fixture_view::open_loopback_view(&servo_test, &origin);
    webview.load(with_icon_url.clone());
    wait_for_favicon(&servo_test, &webview, &with_icon_url, true, "first page");

    // Loading the page without a favicon should clear it.
    webview.load(without_icon_url.clone());
    wait_for_favicon(
        &servo_test,
        &webview,
        &without_icon_url,
        false,
        "second page",
    );

    // Traversing history to the previous page should load the icon again.
    webview.go_back(1);
    wait_for_favicon(&servo_test, &webview, &with_icon_url, true, "back");

    // Traversing history to the next page should clear the icon again.
    webview.go_forward(1);
    wait_for_favicon(&servo_test, &webview, &without_icon_url, false, "forward");

    server.close();
}

#[test]
fn test_favicon_fallback_to_favicon_ico() {
    let (servo_test, listener, origin) = local_http_fixture();
    static PAGE_WITHOUT_FAVICON: &[u8] = b"<!doctype html><title>Favicon fixture</title>";
    static RED_SQUARE_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xb6, 0x0d, 0x24, 0x00, 0x00, 0x00, 0x12, 0x49, 0x44, 0x41, 0x54, 0x08, 0x5b, 0x63, 0xfc,
        0xcf, 0xc0, 0x00, 0x44, 0x0c, 0x0c, 0x8c, 0x30, 0x06, 0x00, 0x2c, 0x01, 0x03, 0xff, 0xbc,
        0x45, 0x55, 0xaf, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let body = match request.uri().path() {
                "/without-icon" => {
                    response.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/html"),
                    );
                    PAGE_WITHOUT_FAVICON
                },
                "/favicon.ico" => {
                    *response.status_mut() = StatusCode::OK;
                    response.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        HeaderValue::from_static("image/png"),
                    );
                    RED_SQUARE_PNG
                },
                _ => unreachable!("Asked for unknown URL"),
            };
            *response.body_mut() = make_body(body.to_vec());
        };
    let (server, _) = make_server_with_listener(listener, handler);
    let without_icon_url = origin.join("/without-icon").unwrap();
    let webview = fixture_view::open_loopback_view(&servo_test, &origin);
    webview.load(without_icon_url.clone());

    // The page has no <link rel="icon">, but /favicon.ico should be fetched as a fallback.
    wait_for_favicon(&servo_test, &webview, &without_icon_url, true, "fallback");

    server.close();
}

#[test]
fn test_callbacks_capturing_last_webview_handle_do_not_reborrow() {
    let servo_test = ServoTest::new();

    // Cancelling a pending JS evaluation whose callback owns the last WebView
    // handle must release the evaluator borrow before dropping the callback.
    let view =
        WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone()).build();
    let captured = view.clone();
    view.evaluate_javascript("1", move |_| {
        let _ = &captured;
    });
    drop(view);
    servo_test.servo().cancel_pending_async_callbacks();

    // Cancelling a pending screenshot whose callback owns the last WebView
    // handle must also drop the callback after releasing the paint borrow.
    let view =
        WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone()).build();
    let captured = view.clone();
    view.take_screenshot(None, move |_| {
        let _ = &captured;
    });
    drop(view);
    servo_test.servo().cancel_pending_async_callbacks();

    // Completing a JS evaluation whose callback owns the last WebView handle
    // must invoke the callback outside the evaluator borrow as well.
    let view =
        WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone()).build();
    let completed = Rc::new(Cell::new(false));
    let completed_callback = completed.clone();
    let captured = view.clone();
    view.evaluate_javascript("1", move |_| {
        completed_callback.set(true);
        let _ = &captured;
    });
    drop(view);
    let deadline = Instant::now() + Duration::from_secs(10);
    let completed_wait = completed.clone();
    servo_test.spin(move || !completed_wait.get() && Instant::now() < deadline);
    assert!(
        completed.get(),
        "completed JavaScript evaluation callback did not run"
    );

    // A screenshot callback consuming the last handle of another WebView that
    // shares the same RenderingContext/Painter must also run outside the
    // paint-related RefCell borrows.
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let view_a = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .build();
    let view_b =
        WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone()).build();
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &view_a);

    let screenshot_called = Rc::new(Cell::new(false));
    let screenshot_callback = screenshot_called.clone();
    let captured_b = view_b.clone();
    view_a.take_screenshot(None, move |result| {
        assert!(result.is_ok());
        screenshot_callback.set(true);
        let _ = &captured_b;
    });
    drop(view_b);
    let deadline = Instant::now() + Duration::from_secs(10);
    let screenshot_wait = screenshot_called.clone();
    servo_test.spin(move || !screenshot_wait.get() && Instant::now() < deadline);
    assert!(screenshot_called.get(), "screenshot callback did not run");
}

#[derive(Default)]
struct NoPaintDelegate {
    paint_enabled: Cell<bool>,
    new_frame_seen: Cell<bool>,
    load_complete: Cell<bool>,
}

fn wait_for_new_frame(servo_test: &ServoTest, delegate: &NoPaintDelegate) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !delegate.new_frame_seen.get() {
        assert!(
            Instant::now() < deadline,
            "WebView did not produce a new frame"
        );
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct DropFlag(Rc<Cell<bool>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

impl WebViewDelegate for NoPaintDelegate {
    fn notify_load_status_changed(&self, _webview: WebView, status: LoadStatus) {
        if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
            self.load_complete.set(true);
        }
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        self.new_frame_seen.set(true);
        if self.paint_enabled.get() {
            webview.paint();
        }
    }
}

#[test]
fn test_shared_rendering_context_screenshot_cancelled_on_webview_drop() {
    let servo_test = ServoTest::new();
    let delegate_a = Rc::new(NoPaintDelegate::default());
    let delegate_b = Rc::new(NoPaintDelegate::default());
    let view_a = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate_a.clone())
        .build();
    let view_b = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate_b.clone())
        .build();

    let load_deadline = Instant::now() + Duration::from_secs(10);
    servo_test.spin(|| {
        (!delegate_a.load_complete.get() || !delegate_b.load_complete.get())
            && Instant::now() < load_deadline
    });
    assert!(
        delegate_a.load_complete.get() && delegate_b.load_complete.get(),
        "WebViews did not finish loading"
    );

    // Render once so display-list epochs are ready, waiting for the frame
    // notification instead of sleeping for a fixed number of iterations.
    delegate_a.paint_enabled.set(true);
    delegate_a.new_frame_seen.set(false);
    view_a.paint();
    wait_for_new_frame(&servo_test, &delegate_a);
    delegate_a.paint_enabled.set(false);

    let screenshot_called = Rc::new(Cell::new(false));
    let screenshot_callback_dropped = Rc::new(Cell::new(false));
    let screenshot_callback = screenshot_called.clone();
    let drop_flag = DropFlag(screenshot_callback_dropped.clone());
    view_a.take_screenshot(None, move |_| {
        let _drop_flag = drop_flag;
        screenshot_callback.set(true);
    });
    let view_a_id = view_a.id();

    // WebView B keeps a pending screenshot request alive on the same shared
    // Painter while A is closed.
    let b_called = Rc::new(Cell::new(false));
    let b_callback = b_called.clone();
    view_b.take_screenshot(None, move |result| {
        assert!(result.is_ok());
        b_callback.set(true);
    });
    let view_b_id = view_b.id();

    // Readiness requests a repaint without painting (paint is disabled), which
    // puts both requests in `WaitingOnFrame`. Check the request phase explicitly
    // so stale frame notifications cannot make this test pass vacuously.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !servo_test
        .servo()
        .screenshot_request_is_waiting_on_frame(view_a_id)
        || !servo_test
            .servo()
            .screenshot_request_is_waiting_on_frame(view_b_id)
    {
        assert!(
            Instant::now() < deadline,
            "screenshot requests never reached WaitingOnFrame"
        );
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!screenshot_called.get());
    assert!(!screenshot_callback_dropped.get());
    assert!(!b_called.get());

    // WebView A is closed while WebView B keeps the shared Painter alive. Its
    // callback must be dropped immediately, its request removed, and B's
    // pending request must remain unaffected.
    drop(view_a);
    assert!(
        !servo_test
            .servo()
            .screenshot_request_is_waiting_on_frame(view_a_id)
    );
    assert!(
        screenshot_callback_dropped.get(),
        "closing WebView A must drop its pending screenshot callback"
    );
    assert!(
        servo_test
            .servo()
            .screenshot_request_is_waiting_on_frame(view_b_id)
    );
    assert!(!screenshot_called.get());

    // Painting B completes B's screenshot; A's cancelled callback still must
    // not run.
    let paint_deadline = Instant::now() + Duration::from_secs(10);
    while !b_called.get() {
        assert!(
            Instant::now() < paint_deadline,
            "screenshot callback for WebView B never ran"
        );
        view_b.paint();
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!screenshot_called.get());
}

#[test]
fn test_cancel_pending_async_callbacks_prevents_cookie_js_and_screenshot_delivery() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(NoPaintDelegate::default());
    let view = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();
    let load_deadline = Instant::now() + Duration::from_secs(10);
    servo_test.spin(|| !delegate.load_complete.get() && Instant::now() < load_deadline);
    assert!(
        delegate.load_complete.get(),
        "WebView did not finish loading"
    );

    delegate.paint_enabled.set(true);
    delegate.new_frame_seen.set(false);
    view.paint();
    wait_for_new_frame(&servo_test, &delegate);
    delegate.paint_enabled.set(false);

    let screenshot_called = Rc::new(Cell::new(false));
    let screenshot_dropped = Rc::new(Cell::new(false));
    let screenshot_callback = screenshot_called.clone();
    let screenshot_flag = DropFlag(screenshot_dropped.clone());
    view.take_screenshot(None, move |_| {
        let _screenshot_flag = screenshot_flag;
        screenshot_callback.set(true);
    });
    let view_id = view.id();

    let waiting_deadline = Instant::now() + Duration::from_secs(10);
    while !servo_test
        .servo()
        .screenshot_request_is_waiting_on_frame(view_id)
    {
        assert!(
            Instant::now() < waiting_deadline,
            "screenshot request never reached WaitingOnFrame"
        );
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!screenshot_called.get());
    assert!(!screenshot_dropped.get());

    // Register the cookie and JavaScript callbacks only after the screenshot
    // request has reached WaitingOnFrame, then cancel before the next spin so
    // none of the callbacks can complete before cancellation.
    let cookie_called = Rc::new(Cell::new(false));
    let cookie_dropped = Rc::new(Cell::new(false));
    let cookie_callback = cookie_called.clone();
    let cookie_flag = DropFlag(cookie_dropped.clone());
    servo_test
        .servo()
        .site_data_manager()
        .clear_cookies_with_result(move |_| {
            let _cookie_flag = cookie_flag;
            cookie_callback.set(true);
        });

    let session_called = Rc::new(Cell::new(false));
    let session_dropped = Rc::new(Cell::new(false));
    let session_callback = session_called.clone();
    let session_flag = DropFlag(session_dropped.clone());
    servo_test
        .servo()
        .site_data_manager()
        .clear_session_cookies_with_result(move |_| {
            let _session_flag = session_flag;
            session_callback.set(true);
        });

    let js_called = Rc::new(Cell::new(false));
    let js_dropped = Rc::new(Cell::new(false));
    let js_callback = js_called.clone();
    let js_flag = DropFlag(js_dropped.clone());
    view.evaluate_javascript("1", move |_| {
        let _js_flag = js_flag;
        js_callback.set(true);
    });

    assert!(!cookie_called.get());
    assert!(!session_called.get());
    assert!(!js_called.get());
    assert!(!screenshot_called.get());

    servo_test.servo().cancel_pending_async_callbacks();
    assert!(
        !servo_test
            .servo()
            .screenshot_request_is_waiting_on_frame(view_id)
    );
    assert!(cookie_dropped.get(), "cookie callback was not cancelled");
    assert!(
        session_dropped.get(),
        "session cookie callback was not cancelled"
    );
    assert!(js_dropped.get(), "JavaScript callback was not cancelled");
    assert!(
        screenshot_dropped.get(),
        "screenshot callback was not cancelled"
    );

    // Control operations prove the event loop still delivers results; late
    // responses for the cancelled operations must not invoke their callbacks.
    let control_cookie = Rc::new(Cell::new(false));
    let control_cookie_flag = control_cookie.clone();
    servo_test
        .servo()
        .site_data_manager()
        .clear_cookies_with_result(move |_| control_cookie_flag.set(true));
    let control_js = Rc::new(Cell::new(false));
    let control_js_flag = control_js.clone();
    view.evaluate_javascript("2", move |result| {
        assert!(result.is_ok());
        control_js_flag.set(true);
    });
    let control_deadline = Instant::now() + Duration::from_secs(10);
    while !control_cookie.get() || !control_js.get() {
        assert!(
            Instant::now() < control_deadline,
            "control callbacks never ran after cancellation"
        );
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
    view.paint();
    servo_test.servo().spin_event_loop();
    assert!(!cookie_called.get(), "cancelled cookie callback ran");
    assert!(
        !session_called.get(),
        "cancelled session cookie callback ran"
    );
    assert!(!js_called.get(), "cancelled JavaScript callback ran");
    assert!(
        !screenshot_called.get(),
        "cancelled screenshot callback ran"
    );
}

#[test]
fn test_completed_screenshot_batch_skips_callback_for_destroyed_webview() {
    let servo_test = ServoTest::new();
    let delegate_a = Rc::new(NoPaintDelegate::default());
    let delegate_b = Rc::new(NoPaintDelegate::default());
    let view_a = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate_a.clone())
        .build();
    let view_b = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate_b.clone())
        .build();
    let view_b_id = view_b.id();

    let load_deadline = Instant::now() + Duration::from_secs(10);
    servo_test.spin(|| {
        (!delegate_a.load_complete.get() || !delegate_b.load_complete.get())
            && Instant::now() < load_deadline
    });
    assert!(
        delegate_a.load_complete.get() && delegate_b.load_complete.get(),
        "WebViews did not finish loading"
    );

    delegate_a.paint_enabled.set(true);
    delegate_a.new_frame_seen.set(false);
    view_a.paint();
    wait_for_new_frame(&servo_test, &delegate_a);
    delegate_a.paint_enabled.set(false);

    let a_called = Rc::new(Cell::new(false));
    let b_called = Rc::new(Cell::new(false));
    let b_handle = Rc::new(RefCell::new(Some(view_b.clone())));
    let a_callback_called = a_called.clone();
    let captured_b = b_handle.clone();
    view_a.take_screenshot(None, move |result| {
        assert!(result.is_ok());
        a_callback_called.set(true);
        // Drop the last handle to WebView B while the completed screenshot
        // batch is still being flushed.
        drop(captured_b.borrow_mut().take());
    });
    let b_callback_called = b_called.clone();
    view_b.take_screenshot(None, move |_| {
        b_callback_called.set(true);
    });
    drop(view_b);

    let deadline = Instant::now() + Duration::from_secs(10);
    while !servo_test
        .servo()
        .screenshot_request_is_waiting_on_frame(view_a.id())
        || !servo_test
            .servo()
            .screenshot_request_is_waiting_on_frame(view_b_id)
    {
        assert!(
            Instant::now() < deadline,
            "both screenshot requests must reach WaitingOnFrame"
        );
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!a_called.get());
    assert!(!b_called.get());

    let paint_deadline = Instant::now() + Duration::from_secs(10);
    while !a_called.get() {
        assert!(
            Instant::now() < paint_deadline,
            "screenshot callback for WebView A never ran"
        );
        view_a.paint();
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !b_called.get(),
        "completed screenshot callback must not run after its WebView was destroyed"
    );
}
