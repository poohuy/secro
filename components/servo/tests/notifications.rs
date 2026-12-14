/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod common;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use embedder_traits::WebResourceResponse;
use servo::{
    JSValue, Notification, PermissionFeature, PermissionRequest, Preferences, WebResourceLoad,
    WebView, WebViewBuilder, WebViewDelegate,
};

use crate::common::{ServoTest, evaluate_javascript};

const ORIGIN: &str = "https://notifications.test";
const FRAME_ORIGIN: &str = "https://frame.notifications.test";

#[derive(Default)]
struct NotificationPage {
    allow: bool,
    prompts: Cell<usize>,
    defer: Cell<bool>,
    pending: RefCell<Option<PermissionRequest>>,
    titles: RefCell<Vec<String>>,
}

impl WebViewDelegate for NotificationPage {
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        match request.feature() {
            PermissionFeature::Notifications => {
                assert_eq!(request.requesting_origin(), Some(ORIGIN));
                self.prompts.set(self.prompts.get() + 1);
                if self.defer.get() {
                    assert!(self.pending.replace(Some(request)).is_none());
                } else if self.allow {
                    request.allow()
                } else {
                    request.deny()
                }
            },
            _ => request.deny(),
        }
    }

    fn load_web_resource(&self, _: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        let origin = url.origin().ascii_serialization();
        let allowed = origin == ORIGIN || origin == FRAME_ORIGIN;
        let html = match (allowed, url.path()) {
            (true, "/") => Some("<!doctype html><title>Ready</title>"),
            (true, "/frame") => Some(
                "<!doctype html><script>
                Notification.requestPermission().then(value => parent.postMessage(value, '*'));
                </script>",
            ),
            (true, "/nest") => Some(
                "<!doctype html><body><script>
                const child = document.createElement('iframe');
                child.src = 'https://notifications.test/frame';
                addEventListener('message', event => {
                    if (event.source === child.contentWindow && event.origin === new URL(child.src).origin)
                        parent.postMessage('nested ' + event.data, '*');
                });
                document.body.append(child);
                </script>"
            ),
            _ => None,
        };
        let mut response = WebResourceResponse::new(url);
        let Some(html) = html else {
            response.status_code = http::StatusCode::NOT_FOUND;
            load.intercept(response).finish();
            return;
        };
        response.headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/html"),
        );
        let mut stream = load.intercept(response);
        stream.send_body_data(html.as_bytes().to_vec());
        stream.finish();
    }

    fn show_notification(&self, _: WebView, notification: Notification) {
        self.titles.borrow_mut().push(notification.title);
    }
}

fn wait_for_title(servo: &ServoTest, view: &WebView, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| view.page_title().as_deref() != Some(expected) && Instant::now() < deadline);
    assert_eq!(view.page_title().as_deref(), Some(expected));
}

#[test]
fn notification_grants_do_not_cross_views_and_revocation_stops_delivery() {
    let servo = ServoTest::new_with_builder(|b| {
        b.preferences(Preferences {
            dom_notification_enabled: true,
            dom_permissions_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let url = url::Url::parse(ORIGIN).unwrap();
    let frame_url = url::Url::parse(FRAME_ORIGIN).unwrap();
    let open = |private: bool| {
        let page = Rc::new(NotificationPage {
            allow: !private,
            ..Default::default()
        });
        let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
            .url(url.clone())
            .private(private)
            .delegate(page.clone())
            .build();
        view.show();
        wait_for_title(&servo, &view, "Ready");
        (page, view)
    };
    let (page, view) = open(false);
    view.set_focused(true);
    let request = "void Notification.requestPermission().then(s => document.title = s)";
    let show = "const n = new Notification('fixture notice'); n.onshow = () => document.title = 'shown'; n.onerror = () => document.title = 'rejected'; void 0";
    view.set_focused(false);
    evaluate_javascript(&servo, view.clone(), request).unwrap();
    wait_for_title(&servo, &view, "denied");
    assert_eq!(page.prompts.get(), 0);
    assert_eq!(
        evaluate_javascript(&servo, view.clone(), "Notification.permission").unwrap(),
        JSValue::String("default".into())
    );
    view.set_focused(true);
    page.defer.set(true);
    view.evaluate_javascript(
        "let callbacks = []; void Promise.all([
          Notification.requestPermission(value => callbacks.push(value)),
          navigator.permissions.request({name:'notifications'}).then(value => value.state)
        ]).then(values => document.title = [...callbacks, ...values].join('/'));
        setTimeout(() => document.title = 'choosing', 0); void 0",
        |result| {
            result.unwrap();
        },
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| {
        (page.pending.borrow().is_none() || view.page_title().as_deref() != Some("choosing"))
            && Instant::now() < deadline
    });
    let before_decision = view.page_title();
    let prompt = page
        .pending
        .take()
        .expect("the foreground page should own the prompt");
    prompt.allow();
    assert_eq!(before_decision.as_deref(), Some("choosing"));
    wait_for_title(&servo, &view, "granted/granted/granted");
    page.defer.set(false);
    evaluate_javascript(&servo, view.clone(), show).unwrap();
    wait_for_title(&servo, &view, "shown");
    let deadline = Instant::now() + Duration::from_secs(10);
    servo.spin(|| page.titles.borrow().is_empty() && Instant::now() < deadline);
    assert_eq!(&*page.titles.borrow(), &["fixture notice"]);
    assert_eq!(page.prompts.get(), 1);

    evaluate_javascript(
        &servo,
        view.clone(),
        "
        const closing = new Notification('closed before display');
        let closeEvents = 0;
        closing.onclose = () => {
            ++closeEvents;
            setTimeout(() => document.title = 'closed ' + closeEvents, 0);
        };
        closing.close(); closing.close(); void 0;
    ",
    )
    .unwrap();
    wait_for_title(&servo, &view, "closed 1");
    assert_eq!(&*page.titles.borrow(), &["fixture notice"]);

    let (private_page, private) = open(true);
    assert_eq!(
        evaluate_javascript(&servo, private.clone(), "Notification.permission").unwrap(),
        JSValue::String("default".into())
    );
    private.set_focused(true);
    evaluate_javascript(&servo, private.clone(), request).unwrap();
    wait_for_title(&servo, &private, "denied");
    evaluate_javascript(&servo, private.clone(), show).unwrap();
    wait_for_title(&servo, &private, "rejected");
    assert_eq!(private_page.prompts.get(), 1);
    assert!(private_page.titles.borrow().is_empty());

    view.set_focused(true);
    evaluate_javascript(
        &servo,
        view.clone(),
        "
        const pending = new Notification('permission revoked before display');
        pending.onerror = () => document.title = 'revoked ' + Notification.permission;
        void navigator.permissions.revoke({name:'notifications'});
    ",
    )
    .unwrap();
    wait_for_title(&servo, &view, "revoked default");
    evaluate_javascript(&servo, view.clone(), format!("{{ {show} }}")).unwrap();
    wait_for_title(&servo, &view, "rejected");
    assert_eq!(&*page.titles.borrow(), &["fixture notice"]);
    assert_eq!(page.prompts.get(), 1);

    page.defer.set(true);
    view.evaluate_javascript(request, |result| {
        result.unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    servo.spin(|| page.pending.borrow().is_none() && Instant::now() < deadline);
    let stale_prompt = page
        .pending
        .take()
        .expect("revoked state should prompt again");
    view.evaluate_javascript(
        "void navigator.permissions.revoke({name:'notifications'})",
        |result| {
            result.unwrap();
        },
    );
    wait_for_title(&servo, &view, "denied");
    stale_prompt.allow();
    page.defer.set(false);
    assert_eq!(
        evaluate_javascript(&servo, view.clone(), "Notification.permission").unwrap(),
        JSValue::String("default".into())
    );

    for action in ["blur", "hide"] {
        page.defer.set(true);
        view.evaluate_javascript(
            format!(
                "void Notification.requestPermission().then(s => document.title = '{action} ' + s)"
            ),
            |result| {
                result.unwrap();
            },
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        servo.spin(|| page.pending.borrow().is_none() && Instant::now() < deadline);
        let prompt = page
            .pending
            .take()
            .expect("expected a pending prompt before the view changed");
        if action == "blur" {
            view.set_focused(false);
        } else {
            view.hide();
        }
        prompt.allow();
        view.show();
        view.set_focused(true);
        wait_for_title(&servo, &view, &format!("{action} denied"));
        assert_eq!(
            evaluate_javascript(&servo, view.clone(), "Notification.permission").unwrap(),
            JSValue::String("default".into())
        );
    }
    page.defer.set(false);
    for (base, path, expected) in [
        (&url, "/frame", "frame granted"),
        (&frame_url, "/frame", "frame denied"),
        (&frame_url, "/nest", "frame nested denied"),
    ] {
        let src = base.join(path).unwrap();
        evaluate_javascript(&servo, view.clone(), format!("
            {{
                const frame = document.createElement('iframe');
                frame.src = '{}';
                const done = ev => {{
                    if (ev.source === frame.contentWindow && ev.origin === new URL(frame.src).origin) {{
                        removeEventListener('message', done);
                        document.title = 'frame ' + ev.data;
                        frame.remove();
                    }}
                }};
                addEventListener('message', done);
                document.body.append(frame);
            }} void 0", src)).unwrap();
        wait_for_title(&servo, &view, expected);
        assert_eq!(page.prompts.get(), 5);
    }
    assert_eq!(
        evaluate_javascript(&servo, view.clone(), "Notification.permission").unwrap(),
        JSValue::String("default".into())
    );
}

#[test]
fn disabled_notifications_cannot_prompt_through_permissions_api() {
    let servo = ServoTest::new_with_builder(|b| {
        b.preferences(Preferences {
            dom_permissions_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let url = url::Url::parse(ORIGIN).unwrap();
    let page = Rc::new(NotificationPage {
        allow: true,
        ..Default::default()
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url(url)
        .build();
    view.show();
    view.set_focused(true);
    wait_for_title(&servo, &view, "Ready");
    assert_eq!(
        evaluate_javascript(
            &servo,
            view.clone(),
            "isSecureContext && typeof Notification === 'undefined'"
        )
        .unwrap(),
        JSValue::Boolean(true)
    );
    evaluate_javascript(
        &servo,
        view.clone(),
        "
        void Promise.all([navigator.permissions.query({name:'notifications'}),
                          navigator.permissions.request({name:'notifications'})])
            .then(results => document.title = results.map(value => value.state).join('/'))",
    )
    .unwrap();
    wait_for_title(&servo, &view, "denied/denied");
    assert_eq!(page.prompts.get(), 0);
}

#[test]
fn revoked_notification_permission_stays_revoked_after_profile_restart() {
    const PROFILE: &str = "SECRO_TEST_NOTIFICATION_RESTART_DIR";
    const PHASE: &str = "SECRO_TEST_NOTIFICATION_RESTART_PHASE";
    let Some(directory) = std::env::var_os(PROFILE) else {
        let profile = tempfile::tempdir().unwrap();
        for phase in ["grant-and-revoke", "restore"] {
            let process = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "revoked_notification_permission_stays_revoked_after_profile_restart",
                    "--nocapture",
                ])
                .env(PROFILE, profile.path())
                .env(PHASE, phase)
                .status()
                .unwrap();
            assert!(process.success(), "profile restart phase {phase}");
        }
        return;
    };
    let servo = ServoTest::new_with_builder(|b| {
        b.opts(servo::Opts {
            storage_directory: Some(directory.into()),
            ..crate::common::test_opts()
        })
        .preferences(Preferences {
            dom_notification_enabled: true,
            dom_permissions_enabled: true,
            network_http_proxy_uri: String::new(),
            network_https_proxy_uri: String::new(),
            ..Default::default()
        })
    });
    let page = Rc::new(NotificationPage {
        allow: true,
        ..Default::default()
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(page.clone())
        .url(url::Url::parse(ORIGIN).unwrap())
        .build();
    view.show();
    view.set_focused(true);
    wait_for_title(&servo, &view, "Ready");
    match std::env::var(PHASE).unwrap().as_str() {
        "grant-and-revoke" => {
            evaluate_javascript(
                &servo,
                view.clone(),
                "localStorage.setItem('restart-control', 'same profile');
                 void Notification.requestPermission().then(s => document.title = s)",
            )
            .unwrap();
            wait_for_title(&servo, &view, "granted");
            evaluate_javascript(&servo, view.clone(),
                "void navigator.permissions.revoke({name:'notifications'}).then(s => document.title = s.state)").unwrap();
            wait_for_title(&servo, &view, "prompt");
            assert_eq!(page.prompts.get(), 1);
        },
        "restore" => {
            assert_eq!(
                evaluate_javascript(
                    &servo,
                    view.clone(),
                    "localStorage.getItem('restart-control') + '/' + Notification.permission"
                )
                .unwrap(),
                JSValue::String("same profile/default".into())
            );
            evaluate_javascript(&servo, view.clone(),
                "const n = new Notification('revoked fixture'); n.onerror = () => document.title = 'denied'; void 0").unwrap();
            wait_for_title(&servo, &view, "denied");
            assert_eq!(page.prompts.get(), 0);
            assert!(page.titles.borrow().is_empty());
        },
        phase => panic!("unexpected profile restart phase: {phase}"),
    }
}
