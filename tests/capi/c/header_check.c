/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

/* Compile-time regression check for the generated public header.
 *
 * This file is compiled as C11 and C17 from `tests/capi/build.rs` with
 * warnings treated as errors. It verifies that the public delegate,
 * notification, callback and callback-registration signatures are complete
 * and type-compatible. */

#include "servo/servo_capi.h"
#include <stddef.h>

_Static_assert(sizeof(ServoLoadStatus) > 0, "ServoLoadStatus must be defined");
_Static_assert(sizeof(ServoEmbedderControlKind) > 0, "control kind must be defined");
_Static_assert(sizeof(ServoNotification) >= sizeof(void*), "notification must be laid out");

static void protocol_handler_cb(const ServoProtocolRequest* request,
    ServoProtocolResponse* response, void* user_data)
{
    (void)request;
    (void)response;
    (void)user_data;
}

static void object_visitor_cb(const char* key, size_t key_length,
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
    ServoScreenGeometry geometry = { 0 };
    (void)webview;
    (void)user_data;
    return geometry;
}

static void url_changed_cb(struct WebView* webview, const char* url, void* user_data)
{
    (void)webview;
    (void)url;
    (void)user_data;
}

static void navigation_request_cb(struct WebView* webview,
    struct ServoNavigationRequest* request, void* user_data)
{
    (void)webview;
    (void)request;
    (void)user_data;
}

static void permission_request_cb(struct WebView* webview,
    struct ServoPermissionRequest* request, void* user_data)
{
    (void)webview;
    (void)request;
    (void)user_data;
}

static void authentication_request_cb(struct WebView* webview,
    struct ServoAuthenticationRequest* request, void* user_data)
{
    (void)webview;
    (void)request;
    (void)user_data;
}

static void embedder_control_cb(struct WebView* webview,
    struct ServoEmbedderControl* control, void* user_data)
{
    (void)webview;
    (void)control;
    (void)user_data;
}

static void web_resource_load_cb(struct WebView* webview,
    struct ServoWebResourceLoad* load, void* user_data)
{
    (void)webview;
    (void)load;
    (void)user_data;
}

static void accessibility_tree_cb(struct WebView* webview,
    const ServoAccessibilityTreeUpdate* update, void* user_data)
{
    (void)webview;
    (void)update;
    (void)user_data;
}

static void crashed_cb(struct WebView* webview, const char* reason,
    const char* backtrace, void* user_data)
{
    (void)webview;
    (void)reason;
    (void)backtrace;
    (void)user_data;
}

static void error_cb(int32_t error_code, const char* message, void* user_data)
{
    (void)error_code;
    (void)message;
    (void)user_data;
}

static void servo_console_cb(int32_t level, const char* message, void* user_data)
{
    (void)level;
    (void)message;
    (void)user_data;
}

int header_check_c(void)
{
    int (*add_protocol_handler)(ServoBuilder*, const char*,
        void (*)(const ServoProtocolRequest*, ServoProtocolResponse*, void*), void*,
        bool)
        = servo_builder_add_protocol_handler;
    void (*object_visit)(const ServoJSValue*,
        void (*)(const char*, size_t, const ServoJSValue*, void*), void*)
        = servo_js_value_object_visit;
    void (*set_webview_delegate)(ServoWebViewBuilder*, ServoWebViewDelegate)
        = servo_webview_builder_set_delegate;
    void (*set_servo_delegate)(struct Servo*, ServoServoDelegate)
        = servo_set_delegate;
    int32_t (*send_body)(ServoInterceptedWebResourceLoad*, const uint8_t*, size_t)
        = servo_intercepted_web_resource_load_send_body_data;
    (void)add_protocol_handler;
    (void)object_visit;
    (void)set_webview_delegate;
    (void)set_servo_delegate;
    (void)send_body;
    (void)protocol_handler_cb;
    (void)object_visitor_cb;
    (void)servo_last_error;
    (void)servo_string_free;

    ServoEventLoopWaker waker = { wake_cb };
    (void)waker;

    ServoWebViewDelegate webview_delegate = { 0 };
    webview_delegate.user_data = NULL;
    webview_delegate.notify_load_status_changed = load_status_cb;
    webview_delegate.screen_geometry = screen_geometry_cb;
    webview_delegate.notify_url_changed = url_changed_cb;
    webview_delegate.request_navigation = navigation_request_cb;
    webview_delegate.request_permission = permission_request_cb;
    webview_delegate.request_authentication = authentication_request_cb;
    webview_delegate.show_embedder_control = embedder_control_cb;
    webview_delegate.load_web_resource = web_resource_load_cb;
    webview_delegate.notify_accessibility_tree_update = accessibility_tree_cb;
    webview_delegate.notify_crashed = crashed_cb;
    (void)webview_delegate;

    ServoServoDelegate servo_delegate = { 0 };
    servo_delegate.notify_error = error_cb;
    servo_delegate.show_console_message = servo_console_cb;
    (void)servo_delegate;

    ServoNotificationAction action = { 0 };
    action.name = "action";
    action.title = "title";
    action.icon_url = NULL;
    ServoNotification notification = { 0 };
    notification.title = "title";
    notification.body = "body";
    notification.tag = "tag";
    notification.language = "en";
    notification.require_interaction = true;
    notification.has_silent = false;
    notification.silent = false;
    notification.icon_url = NULL;
    notification.badge_url = NULL;
    notification.image_url = NULL;
    notification.actions = &action;
    notification.action_count = 1;
    (void)notification;

    ServoDeviceIntRect rect = { 0, 0, 1, 1 };
    (void)rect;
    ServoRgbColor color = { 1, 2, 3 };
    (void)color;

    return 0;
}
