/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include "test_support.h"

struct crash_state {
    int load_complete;
    int crashed;
    char reason[256];
    int have_backtrace;
};

static void on_load_status_changed(struct WebView* webview, int32_t load_status, void* user_data)
{
    (void)webview;
    if (load_status == SERVO_LOAD_STATUS_COMPLETE) {
        ((struct crash_state*)user_data)->load_complete += 1;
    }
}

static void on_crashed(struct WebView* webview, const char* reason, const char* backtrace,
    void* user_data)
{
    (void)webview;
    struct crash_state* state = (struct crash_state*)user_data;
    state->crashed += 1;
    if (reason != NULL) {
        snprintf(state->reason, sizeof(state->reason), "%s", reason);
    }
    state->have_backtrace = backtrace != NULL;
}

static void test_crash_notification(void)
{
    ServoPreferences* preferences = servo_preferences_create();
    CHECK(preferences != NULL);
    servo_preferences_set_bool(preferences, "dom_servo_helpers_enabled", true);

    struct crash_state state;
    memset(&state, 0, sizeof(state));
    ServoBuilder* servo_builder = servo_builder_create();
    CHECK(servo_builder != NULL);
    struct ServoEventLoopWaker waker = { test_noop_wake_callback };
    servo_builder_set_event_loop_waker(servo_builder, waker);
    ServoOptions* options = servo_options_create();
    CHECK(options != NULL);
    servo_options_set_multiprocess(options, false);
    servo_options_set_sandbox(options, false);
    // Crash notifications require hard_fail=false; hard_fail=true exits the
    // process on pipeline failure (the default for test harnesses).
    servo_options_set_hard_fail(options, false);
    servo_builder_set_options(servo_builder, options);
    servo_builder_set_preferences(servo_builder, preferences);
    struct Servo* servo = servo_builder_build(servo_builder);
    CHECK(servo != NULL);
    // Panic log records are routed to the constellation logger so that script
    // panics produce notify_crashed callbacks.
    servo_setup_logging(servo);

    ServoWebViewDelegate delegate;
    memset(&delegate, 0, sizeof(delegate));
    delegate.user_data = &state;
    delegate.notify_load_status_changed = on_load_status_changed;
    delegate.notify_crashed = on_crashed;

    RenderingContext* context = servo_rendering_context_create_software(200, 150);
    CHECK(context != NULL);
    ServoWebViewBuilder* builder = servo_webview_builder_create(servo, context);
    CHECK(builder != NULL);
    servo_webview_builder_set_delegate(builder, delegate);
    CHECK(servo_webview_builder_set_url(
              builder, "data:text/html,<title>Crash Ready</title><p>crash</p>")
        == 0);
    struct WebView* webview = servo_webview_builder_build(builder);
    CHECK(webview != NULL);

    CHECK(test_spin_until(servo, &state.load_complete, 10000));
    CHECK(state.load_complete > 0);
    CHECK(state.crashed == 0);

    servo_webview_evaluate_javascript(webview, "ServoTestUtils.panic()", NULL, NULL);
    CHECK(test_spin_until(servo, &state.crashed, 10000));
    CHECK(state.crashed == 1);
    CHECK(state.reason[0] != '\0');
    // A forced script panic must deliver exactly one crash notification.
    test_spin_ms(servo, 100);
    CHECK(state.crashed == 1);

    servo_webview_free(webview);
    servo_free(servo);
}

int run_c_crash_tests(void)
{
    printf("running crash notification tests\n");
    test_crash_notification();
    printf("PASS: crash notification tests\n");
    return 0;
}
