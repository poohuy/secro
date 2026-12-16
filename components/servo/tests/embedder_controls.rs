/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! WebView embedder controls API unit tests.
mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use euclid::Point2D;
use servo::{
    DeviceIntPoint, EmbedderControl, InputMethodType, MouseButton, Scroll, WebViewBuilder,
    WebViewPoint, WebViewVector,
};
use url::Url;
use webrender_api::units::{DeviceIntSize, DevicePoint};

use crate::common::{
    ServoTest, WebViewDelegateImpl, click_at_point, evaluate_javascript,
    show_webview_and_wait_for_rendering_to_be_ready, wait_for_webview_scene_to_be_up_to_date,
};

#[test]
fn select_control_options_use_flat_ids_for_optgroups() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                    <select id=select style=\"position: absolute; top: 20px; left: 10px; width: 120px; height: 100px\">\
                        <option>Zero</option>\
                        <optgroup label=\"Group\">\
                            <option>One</option>\
                            <option>Two</option>\
                        </optgroup>\
                        <option selected>Three</option>\
                    </select>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    // Focus first so the subsequent click does not fire a focus event that
    // hides the freshly opened select control.
    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.getElementById('select').focus()",
    )
    .unwrap();
    click_at_point(&webview, Point2D::new(50., 50.), MouseButton::Primary);
    let deadline = Instant::now() + Duration::from_secs(10);
    servo_test.spin(|| delegate.number_of_controls_shown.get() == 0 && Instant::now() < deadline);
    assert_eq!(delegate.number_of_controls_shown.get(), 1);

    let control = delegate
        .controls_shown
        .borrow_mut()
        .pop()
        .expect("expected a select element control");
    let EmbedderControl::SelectElement(mut select) = control else {
        panic!("expected a select element control");
    };

    let mut labels = Vec::new();
    let mut next_id = 0;
    for option in select.options() {
        match option {
            servo::SelectElementOptionOrOptgroup::Option(option) => {
                assert_eq!(option.id, next_id);
                labels.push(option.label.clone());
                next_id += 1;
            },
            servo::SelectElementOptionOrOptgroup::Optgroup { options, .. } => {
                for option in options {
                    assert_eq!(option.id, next_id);
                    labels.push(option.label.clone());
                    next_id += 1;
                }
            },
        }
    }
    assert_eq!(labels, ["Zero", "One", "Two", "Three"]);
    assert_eq!(select.selected_options(), vec![3]);

    // Out-of-range identifiers are ignored, and flat identifiers map to the
    // expected option when submitted.
    select.select(vec![2, 99]);
    assert_eq!(select.selected_options(), vec![2]);
    select.submit();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let selected_index = evaluate_javascript(
            &servo_test,
            webview.clone(),
            "document.getElementById('select').selectedIndex",
        )
        .unwrap();
        if selected_index == servo::JSValue::Number(2.0) {
            break;
        }
        assert!(Instant::now() < deadline, "select response was not applied");
        servo_test.servo().spin_event_loop();
    }
}

#[test]
fn select_control_options_include_wrapped_options() {
    let servo_test = ServoTest::new();
    // Script-created DOM may place an option inside a wrapper element; option
    // ids and selected indices must still come from the same option traversal.
    let wrapped_delegate = Rc::new(WebViewDelegateImpl::default());
    let wrapped = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(wrapped_delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                    <select id=select style=\"position: absolute; top: 20px; left: 10px; width: 120px; height: 100px\">\
                        <option>Placeholder</option>\
                    </select>\
                    <script>\
                        const select = document.getElementById('select');\
                        select.innerHTML = '';\
                        const wrapper = document.createElement('div');\
                        select.appendChild(wrapper);\
                        wrapper.appendChild(new Option('Hidden'));\
                        select.appendChild(new Option('Visible'));\
                        select.selectedIndex = 1;\
                    </script>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &wrapped, &wrapped_delegate);
    evaluate_javascript(
        &servo_test,
        wrapped.clone(),
        "document.getElementById('select').focus()",
    )
    .unwrap();
    click_at_point(&wrapped, Point2D::new(50., 50.), MouseButton::Primary);
    let deadline = Instant::now() + Duration::from_secs(10);
    servo_test
        .spin(|| wrapped_delegate.number_of_controls_shown.get() == 0 && Instant::now() < deadline);
    assert_eq!(wrapped_delegate.number_of_controls_shown.get(), 1);

    let control = wrapped_delegate
        .controls_shown
        .borrow_mut()
        .pop()
        .expect("expected a wrapped select element control");
    let EmbedderControl::SelectElement(mut select) = control else {
        panic!("expected a wrapped select element control");
    };
    let mut labels = Vec::new();
    let mut next_id = 0;
    for option in select.options() {
        match option {
            servo::SelectElementOptionOrOptgroup::Option(option) => {
                assert_eq!(option.id, next_id);
                labels.push(option.label.clone());
                next_id += 1;
            },
            servo::SelectElementOptionOrOptgroup::Optgroup { options, .. } => {
                for option in options {
                    assert_eq!(option.id, next_id);
                    labels.push(option.label.clone());
                    next_id += 1;
                }
            },
        }
    }
    assert_eq!(labels, ["Hidden", "Visible"]);
    assert_eq!(select.selected_options(), vec![1]);
    select.select(vec![0]);
    select.submit();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let selected_index = evaluate_javascript(
            &servo_test,
            wrapped.clone(),
            "document.getElementById('select').selectedIndex",
        )
        .unwrap();
        if selected_index == servo::JSValue::Number(0.0) {
            break;
        }
        assert!(Instant::now() < deadline, "select response was not applied");
        servo_test.servo().spin_event_loop();
    }
}

#[test]
fn test_control_show_and_hide() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                        <select id=select style=\"position: absolute; top: 20px; left: 10px; width: 100px; height: 100px\">\
                            <option>one</option>\
                        </select>
                        <script>\
                            select.addEventListener('click', () => {\
                                setTimeout(() => select.parentNode.removeChild(select), 100);\
                            });\
                        </script>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    click_at_point(&webview, Point2D::new(50., 50.), MouseButton::Primary);

    // The form control should be shown and then immediately hidden.
    servo_test.spin(|| delegate.number_of_controls_shown.get() != 1);
    assert_eq!(
        delegate.last_embedder_control_rect().min,
        DeviceIntPoint::new(10, 20)
    );
    servo_test.spin(|| delegate.number_of_controls_hidden.get() != 1);
}

#[test]
fn test_control_rect_with_pinch_zoom() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                        <input id=input style=\"position: absolute; left: 100px; top: 50px; width: 100px; height: 50px; box-sizing: border-box;\">"
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // Pinch zoom at the origin.
    webview.adjust_pinch_zoom(2.0, Default::default());
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.getElementById('input').focus()",
    );

    // The form control should be shown and then immediately hidden.
    servo_test.spin(|| delegate.number_of_controls_shown.get() != 1);
    assert_eq!(
        delegate.last_embedder_control_rect().min,
        DeviceIntPoint::new(200, 100)
    );
    assert_eq!(
        delegate.last_embedder_control_rect().size(),
        DeviceIntSize::new(200, 100)
    );
}

#[test]
fn test_control_rect_with_scrolling() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                        <input id=input style=\"position: absolute; left: 100px; top: 200px; width: 100px; height: 100px\">
                        <div style=\"width: 10000px; height: 1000px\"></div>"
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    let point = DevicePoint::new(10., 10.);
    webview.notify_scroll_event(
        Scroll::Delta(WebViewVector::Device(point.to_vector())),
        WebViewPoint::Device(point),
    );
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.getElementById('input').focus()",
    );

    // The form control should be shown and then immediately hidden.
    servo_test.spin(|| delegate.number_of_controls_shown.get() != 1);
    assert_eq!(
        delegate.last_embedder_control_rect().min,
        DeviceIntPoint::new(90, 190)
    );
}

#[test]
fn test_control_rect_in_iframe() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                        <iframe id=frame style=\"position: absolute; translate: 20px 20px; left: 30px; top: 30px; border: 0;\" \
                        srcdoc=\"<input id=input style='position: absolute; left: 10px; top: 10px; width: 100px; height: 100px'>\">"
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.getElementById('frame').contentDocument.getElementById('input').focus({ preventScroll: true })",
    );

    // The form control should be shown and then immediately hidden.
    servo_test.spin(|| delegate.number_of_controls_shown.get() != 1);
    assert_eq!(
        delegate.last_embedder_control_rect().min,
        DeviceIntPoint::new(60, 60)
    );
}

#[test]
fn credential_management_is_disabled_by_default_in_a_secure_document() {
    let servo = ServoTest::new();
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(Url::parse("about:blank").unwrap())
        .build();
    assert_eq!(
        evaluate_javascript(
            &servo,
            view,
            "isSecureContext && !('credentials' in navigator)"
        )
        .unwrap(),
        servo::JSValue::Boolean(true)
    );
}

#[test]
fn credential_requests_preserve_cancellation_and_report_an_unavailable_provider() {
    let servo = ServoTest::new_with_builder(|builder| {
        builder.preferences(servo::Preferences {
            dom_credential_management_enabled: true,
            ..Default::default()
        })
    });
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .url(Url::parse("data:text/html,<!doctype html><iframe></iframe>").unwrap())
        .build();
    evaluate_javascript(&servo, view.clone(), r#"
        (async () => {
            const credentials = navigator.credentials;
            const child = document.querySelector('iframe').contentWindow;
            for (const method of ['get', 'create']) {
                for (const reason of ['cancel', null, new child.Error('cancel')]) {
                    const signal = child.AbortSignal.abort(reason);
                    try { await credentials[method]({signal}); }
                    catch (e) { if (Object.is(reason, e)) continue; }
                    throw new Error(method + ' changed the abort reason');
                }
            }
            const local = new PasswordCredential({id: 'fixture', origin: location.origin, password: 'fixture'});
            for (const operation of [
                () => credentials.get({password: true, mediation: 'silent'}),
                () => credentials.create({}),
                () => credentials.store(local),
                () => credentials.preventSilentAccess(),
            ]) {
                try { await operation(); }
                catch (e) { if (e.name === 'NotSupportedError') continue; throw e; }
                throw new Error('Unexpected credential provider');
            }
            document.title = 'Checks passed';
        })().catch(e => { document.title = 'Check failed: ' + e.message; });
        void 0
    "#).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    servo.spin(|| {
        view.page_title().is_none_or(|title| title.is_empty()) && Instant::now() < deadline
    });
    assert_eq!(view.page_title().as_deref(), Some("Checks passed"));
}

#[test]
fn password_input_method_omits_editing_context_and_updates_while_focused() {
    let servo = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let view = WebViewBuilder::new(servo.servo(), servo.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!doctype html><input id=field type=password inputmode=numeric>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo, &view, &delegate);
    for (action, expected_type) in [
        (
            "field.value = 'fixture-only'; field.setSelectionRange(3, 3); field.focus()",
            InputMethodType::Password,
        ),
        ("field.removeAttribute('type')", InputMethodType::Number),
        ("field.type = 'password'", InputMethodType::Password),
        ("field.blur(); field.focus()", InputMethodType::Password),
    ] {
        delegate.reset();
        evaluate_javascript(&servo, view.clone(), action).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        servo.spin(|| delegate.controls_shown.borrow().is_empty() && Instant::now() < deadline);
        let controls = delegate.controls_shown.borrow();
        let [EmbedderControl::InputMethod(ime)] = controls.as_slice() else {
            panic!("expected one input method for {action}");
        };
        assert_eq!(ime.input_method_type(), expected_type);
        if expected_type == InputMethodType::Password {
            assert!(ime.text().is_empty());
            assert_eq!(ime.insertion_point(), None);
        } else {
            assert_eq!(ime.text(), "fixture-only");
            assert!(ime.insertion_point().is_some());
        }
    }
    assert_eq!(
        evaluate_javascript(&servo, view, "field.value").unwrap(),
        servo::JSValue::String("fixture-only".into())
    );
}

#[test]
fn test_input_mode_ime() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,\
                    <!DOCTYPE html>\
                    <input id=default>\
                    <input id=email inputmode=email>\
                    <input id=tel inputmode=tel>\
                    <input id=url inputmode=url>\
                    <input id=numeric inputmode=numeric>\
                    <input id=decimal inputmode=decimal>\
                    <input id=search inputmode=search>\
                    <input id=text inputmode=text>\
                    <input id=none inputmode=none>\
                    <input id=override type=email inputmode=tel>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    let cases = [
        ("default", InputMethodType::Text),
        ("email", InputMethodType::Email),
        ("tel", InputMethodType::Tel),
        ("url", InputMethodType::Url),
        ("numeric", InputMethodType::Number),
        ("decimal", InputMethodType::Number),
        ("search", InputMethodType::Search),
        ("text", InputMethodType::Text),
        ("none", InputMethodType::Text),
        ("override", InputMethodType::Email),
    ];

    for (id, expected_type) in cases {
        delegate.reset();
        let _ = evaluate_javascript(
            &servo_test,
            webview.clone(),
            format!("document.getElementById('{id}').focus()"),
        );
        let captured_delegate = delegate.clone();
        servo_test.spin(move || captured_delegate.number_of_controls_shown.get() != 1);
        let controls = delegate.controls_shown.borrow();
        assert_eq!(controls.len(), 1);
        let EmbedderControl::InputMethod(ime) = &controls[0] else {
            unreachable!("Expected embedder control to be an IME");
        };
        assert_eq!(ime.input_method_type(), expected_type);
    }
}
