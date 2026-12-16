/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

/* Objective-C header compatibility regression check. See build.rs. */
#include "servo/servo_capi.h"

__attribute__((objc_root_class))
@interface SecroHeaderCheck
@end

@implementation SecroHeaderCheck
@end

_Static_assert(sizeof(ServoLoadStatus) > 0, "ServoLoadStatus must be defined");
_Static_assert(sizeof(ServoWebViewDelegate) > 0, "ServoWebViewDelegate must be defined");
_Static_assert(sizeof(ServoServoDelegate) > 0, "ServoServoDelegate must be defined");
_Static_assert(sizeof(ServoNotification) > 0, "ServoNotification must be defined");

static void secro_load_status_cb(struct WebView* webview, int32_t load_status, void* user_data)
{
    (void)webview;
    (void)load_status;
    (void)user_data;
}

static void secro_error_cb(int32_t error_code, const char* message, void* user_data)
{
    (void)error_code;
    (void)message;
    (void)user_data;
}

static void secro_wake_cb(void) { }

int secro_header_check_objc(void)
{
    ServoEventLoopWaker waker = { secro_wake_cb };
    (void)waker;

    ServoWebViewDelegate webview_delegate = { 0 };
    webview_delegate.notify_load_status_changed = secro_load_status_cb;
    (void)webview_delegate;

    ServoServoDelegate servo_delegate = { 0 };
    servo_delegate.notify_error = secro_error_cb;
    (void)servo_delegate;

    ServoNotificationAction action = { 0 };
    action.name = "action";
    ServoNotification notification = { 0 };
    notification.title = "title";
    notification.actions = &action;
    notification.action_count = 1;
    (void)notification;
    return 0;
}
