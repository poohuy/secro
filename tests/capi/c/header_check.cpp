/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

/* C++17 header compatibility regression check. Compiled from
 * `tests/capi/build.rs` with warnings treated as errors. C++ embedders wrap
 * the C header in `extern "C"`. */

extern "C" {
#include "servo/servo_capi.h"
}

#include <cstddef>
#include <cstdint>

static_assert(sizeof(ServoLoadStatus) > 0, "ServoLoadStatus must be defined");
static_assert(sizeof(ServoWebViewDelegate) > 0, "ServoWebViewDelegate must be defined");
static_assert(sizeof(ServoServoDelegate) > 0, "ServoServoDelegate must be defined");
static_assert(sizeof(ServoNotification) > 0, "ServoNotification must be defined");

static void protocol_handler_cb(const ServoProtocolRequest* request,
    ServoProtocolResponse* response, void* user_data)
{
    (void)request;
    (void)response;
    (void)user_data;
}

static void object_visitor_cb(const char* key, std::size_t key_length,
    const ServoJSValue* value, void* user_data)
{
    (void)key;
    (void)key_length;
    (void)value;
    (void)user_data;
}

static void wake_cb(void) { }

static void load_status_cb(struct WebView* webview, int32_t load_status, void* user_data)
{
    (void)webview;
    (void)load_status;
    (void)user_data;
}

static ServoScreenGeometry screen_geometry_cb(struct WebView* webview, void* user_data)
{
    ServoScreenGeometry geometry = {};
    (void)webview;
    (void)user_data;
    return geometry;
}

static void navigation_request_cb(struct WebView* webview,
    struct ServoNavigationRequest* request, void* user_data)
{
    (void)webview;
    (void)request;
    (void)user_data;
}

static void error_cb(int32_t error_code, const char* message, void* user_data)
{
    (void)error_code;
    (void)message;
    (void)user_data;
}

int header_check_cpp(void)
{
    int (*add_protocol_handler)(ServoBuilder*, const char*,
        void (*)(const ServoProtocolRequest*, ServoProtocolResponse*, void*), void*,
        bool)
        = servo_builder_add_protocol_handler;
    void (*object_visit)(const ServoJSValue*,
        void (*)(const char*, std::size_t, const ServoJSValue*, void*), void*)
        = servo_js_value_object_visit;
    void (*set_webview_delegate)(ServoWebViewBuilder*, ServoWebViewDelegate)
        = servo_webview_builder_set_delegate;
    void (*set_servo_delegate)(struct Servo*, ServoServoDelegate)
        = servo_set_delegate;
    int32_t (*send_body)(ServoInterceptedWebResourceLoad*, const uint8_t*, std::size_t)
        = servo_intercepted_web_resource_load_send_body_data;
    (void)add_protocol_handler;
    (void)object_visit;
    (void)set_webview_delegate;
    (void)set_servo_delegate;
    (void)send_body;
    (void)protocol_handler_cb;
    (void)object_visitor_cb;
    (void)&servo_last_error;
    (void)&servo_clear_last_error;
    (void)&servo_string_free;

    ServoEventLoopWaker waker = { wake_cb };
    (void)waker;

    ServoWebViewDelegate webview_delegate = {};
    webview_delegate.user_data = nullptr;
    webview_delegate.notify_load_status_changed = load_status_cb;
    webview_delegate.screen_geometry = screen_geometry_cb;
    webview_delegate.request_navigation = navigation_request_cb;
    (void)webview_delegate;

    ServoServoDelegate servo_delegate = {};
    servo_delegate.notify_error = error_cb;
    (void)servo_delegate;

    ServoNotificationAction action = {};
    action.name = "action";
    action.title = "title";
    action.icon_url = nullptr;
    ServoNotification notification = {};
    notification.title = "title";
    notification.body = "body";
    notification.tag = "tag";
    notification.language = "en";
    notification.require_interaction = true;
    notification.has_silent = false;
    notification.silent = false;
    notification.actions = &action;
    notification.action_count = 1;
    (void)notification;
    return 0;
}
