/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#define _POSIX_C_SOURCE 200809L // required by `fork`/`waitpid` on POSIX
#include "servo/servo_capi.h"
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#else
#include <errno.h>
#include <signal.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#endif

static void sleep_ms(long period)
{
#ifdef _WIN32
    Sleep((DWORD)period);
#else
    struct timespec delay = { period / 1000, (period % 1000) * 1000000L };
    nanosleep(&delay, NULL);
#endif
}

#ifndef _WIN32

static int wait_child_with_timeout(pid_t pid, int timeout_ms, int* status)
{
    for (int elapsed = 0; elapsed < timeout_ms; elapsed += 5) {
        pid_t result = waitpid(pid, status, WNOHANG);
        if (result == pid)
            return 0;
        if (result < 0 && errno != EINTR)
            return -1;
        struct timespec delay = { 0, 5 * 1000 * 1000L };
        nanosleep(&delay, NULL);
    }
    kill(pid, SIGKILL);
    while (waitpid(pid, status, 0) < 0 && errno == EINTR) {
    }
    return -1;
}
#endif

static int tests_run;
static int tests_failed;

#define RUN_TEST(name)                                          \
    do {                                                        \
        tests_run++;                                            \
        printf("  RUN  %s\n", #name);                           \
        fflush(stdout);                                         \
        int result = name();                                    \
        if (result != 0) {                                      \
            printf("  FAIL %s (returned %d)\n", #name, result); \
            tests_failed++;                                     \
        }                                                       \
        fflush(stdout);                                         \
    } while (0)

#define CHECK(cond)                                                               \
    do {                                                                          \
        if (!(cond)) {                                                            \
            printf("  FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);              \
            return 1;                                                             \
        }                                                                         \
    } while (0)

static void noop_wake_callback(void) { }

static void protocol_handler_noop(const ServoProtocolRequest* request,
    ServoProtocolResponse* response, void* user_data)
{
    (void)request;
    (void)response;
    (void)user_data;
}

static void object_visitor_noop(const char* key, size_t key_length,
    const ServoJSValue* value, void* user_data)
{
    (void)key;
    (void)key_length;
    (void)value;
    (void)user_data;
}

typedef struct {
    int called;
    int error;
} js_callback_state_t;

static void on_javascript_error(const ServoJSValue* value, int32_t error, void* user_data)
{
    js_callback_state_t* state = (js_callback_state_t*)user_data;
    state->called++;
    state->error = error;
    if (value != NULL)
        state->error = -999;
}

static void on_screenshot_noop(const uint8_t* data, uint32_t width, uint32_t height,
    int32_t error, void* user_data)
{
    (void)data;
    (void)width;
    (void)height;
    (void)error;
    (void)user_data;
}

static int probe_screenshot_called;

static void on_screenshot_probe(const uint8_t* data, uint32_t width, uint32_t height,
    int32_t error, void* user_data)
{
    (void)data;
    (void)width;
    (void)height;
    (void)error;
    (void)user_data;
    probe_screenshot_called = 1;
}

static int test_content_process_entry_point(void)
{
#ifndef _WIN32
    // `servo_run_content_process` must fail closed on an invalid token. Run it
    // in a child process because the failure path terminates the process.
    pid_t pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        servo_run_content_process(NULL);
        _exit(0);
    }
    int status = 0;
    CHECK(wait_child_with_timeout(pid, 10000, &status) == 0);
    CHECK(WIFEXITED(status));
    CHECK(WEXITSTATUS(status) != 0);
    // A non-null but invalid token must also fail closed (never fall through
    // into creating a second Servo or sandboxed content process).
    pid = fork();
    if (pid < 0)
        return 1;
    if (pid == 0) {
        servo_run_content_process("invalid-token");
        _exit(0);
    }
    status = 0;
    CHECK(wait_child_with_timeout(pid, 10000, &status) == 0);
    CHECK(WIFEXITED(status));
    CHECK(WEXITSTATUS(status) != 0);
#else
    // The child-process failure path terminates the process; Windows has no
    // fork, so this test is explicitly skipped there rather than silently
    // passing as a no-op.
    printf("  SKIP test_content_process_entry_point (requires fork on POSIX)\n");
#endif
    return 0;
}

static int test_null_contracts(void)
{
    servo_clear_last_error();
    CHECK(servo_last_error() == NULL);
    servo_string_free(NULL);
    servo_builder_free(NULL);
    servo_options_free(NULL);
    servo_preferences_free(NULL);
    servo_rendering_context_free(NULL);
    servo_refresh_driver_free(NULL);
    servo_free(NULL);
    servo_spin_event_loop(NULL);
    servo_setup_logging(NULL);
    servo_webview_free(NULL);
    servo_webview_paint(NULL);
    servo_webview_resize(NULL, 10, 10);
    servo_webview_set_hidpi_scale_factor(NULL, 1.0f);
    CHECK(servo_webview_get_hidpi_scale_factor(NULL) == 1.0f);
    CHECK(servo_webview_load(NULL, "about:blank") == -1);
    servo_webview_builder_free(NULL);
    CHECK(servo_webview_builder_set_url(NULL, "about:blank") == -1);
    ServoWebViewDelegate empty_delegate;
    memset(&empty_delegate, 0, sizeof(empty_delegate));
    servo_webview_builder_set_delegate(NULL, empty_delegate);
    CHECK(servo_webview_builder_build(NULL) == NULL);
    servo_webview_take_screenshot(NULL, NULL, NULL);
    servo_webview_evaluate_javascript(NULL, NULL, NULL, NULL);
    servo_webview_builder_set_url(NULL, NULL);

    servo_builder_set_options(NULL, NULL);
    servo_builder_set_preferences(NULL, NULL);
    // A non-null owned handle is consumed even when the sibling argument is null.
    ServoOptions* orphan_options = servo_options_create();
    CHECK(orphan_options != NULL);
    servo_clear_last_error();
    servo_builder_set_options(NULL, orphan_options);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "null builder") != NULL);
    ServoPreferences* orphan_preferences = servo_preferences_create();
    CHECK(orphan_preferences != NULL);
    servo_clear_last_error();
    servo_builder_set_preferences(NULL, orphan_preferences);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "null builder") != NULL);
    RenderingContext* orphan_context = servo_rendering_context_create_software(8, 8);
    CHECK(orphan_context != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_builder_create(NULL, orphan_context) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "null servo") != NULL);
    struct ServoEventLoopWaker waker = { noop_wake_callback };
    servo_builder_set_event_loop_waker(NULL, waker);
    servo_clear_last_error();
    CHECK(servo_builder_build(NULL) == NULL);
    CHECK(servo_last_error() != NULL);
    CHECK(strstr(servo_last_error(), "null builder") != NULL);
    servo_clear_last_error();
    CHECK(servo_last_error() == NULL);

    CHECK(servo_builder_add_protocol_handler(NULL, "test", protocol_handler_noop, NULL, false) == -1);
    ServoBuilder* builder = servo_builder_create();
    CHECK(builder != NULL);
    CHECK(servo_builder_add_protocol_handler(builder, NULL, protocol_handler_noop, NULL, false) == -1);
    CHECK(servo_builder_add_protocol_handler(builder, "test", NULL, NULL, false) == -1);
    servo_clear_last_error();
    CHECK(servo_builder_add_protocol_handler(builder, "\xff", protocol_handler_noop, NULL, false) == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "UTF-8") != NULL);
    servo_builder_set_options(builder, NULL);
    servo_builder_set_preferences(builder, NULL);
    servo_builder_free(builder);

    // Options setters must reject a null handle without crashing.
    servo_options_enable_time_profiling_to_file(NULL, "/tmp/secro-prof.tsv");
    servo_options_set_time_profiler_trace_path(NULL, "/tmp/secro-trace.html");
    servo_options_enable_time_profiling_to_stdout(NULL, 0.5);
    servo_options_set_hard_fail(NULL, true);
    servo_options_set_multiprocess(NULL, false);
    servo_options_set_force_ipc(NULL, true);
    servo_options_set_background_hang_monitor(NULL, false);
    servo_options_set_sandbox(NULL, false);
    servo_options_set_ignore_certificate_errors(NULL, false);
    servo_options_set_unminify_js(NULL, true);
    servo_options_set_unminify_css(NULL, true);
    servo_options_set_certificate_path(NULL, "/tmp/cert.pem");
    servo_options_set_local_script_source(NULL, "/tmp");
    servo_options_set_shaders_path(NULL, "/tmp");
    servo_options_set_storage_dir(NULL, "/tmp/secro-storage");
    servo_options_set_cache_dir(NULL, "/tmp/secro-cache");
    servo_options_set_random_pipeline_closure_probability(NULL, 0.25f);
    servo_options_set_random_pipeline_closure_seed(NULL, 42);
    servo_options_set_debug_option(NULL, SERVO_DIAGNOSTICS_LOGGING_OPTION_STYLE_TREE, true);

    // Preferences reject null handles and return documented defaults.
    servo_preferences_set_bool(NULL, NULL, true);
    servo_preferences_set_string(NULL, NULL, NULL);
    servo_preferences_set_i64(NULL, NULL, 1);
    servo_preferences_set_u64(NULL, NULL, 1);
    servo_preferences_set_f64(NULL, NULL, 1.0);
    servo_preferences_set_f64_array(NULL, NULL, NULL, 0);
    CHECK(servo_preferences_get_bool(NULL, NULL) == false);
    CHECK(servo_preferences_get_string(NULL, NULL) == NULL);
    CHECK(servo_preferences_get_i64(NULL, NULL) == 0);
    CHECK(servo_preferences_get_u64(NULL, NULL) == 0);
    CHECK(servo_preferences_get_f64(NULL, NULL) == 0.0);
    CHECK(servo_preferences_get_f64_array(NULL, NULL, NULL, 0) == 0);

    // Refresh driver and rendering context lifetime contracts.
    ServoRefreshDriver* driver = servo_refresh_driver_create(NULL, NULL);
    CHECK(driver != NULL);
    servo_refresh_driver_start_frame(NULL);
    servo_refresh_driver_start_frame(driver);
    servo_refresh_driver_free(driver);
    servo_clear_last_error();
    CHECK(servo_rendering_context_create_software_with_refresh_driver(100, 100, NULL) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "refresh driver") != NULL);

    // JavaScript value accessors return documented defaults for null.
    CHECK(servo_js_value_kind(NULL) == SERVO_JS_VALUE_KIND_UNDEFINED);
    CHECK(servo_js_value_boolean(NULL) == false);
    CHECK(servo_js_value_number(NULL) == 0.0);
    uintptr_t length = 123;
    CHECK(servo_js_value_string(NULL, &length) == NULL);
    CHECK(length == 0);
    CHECK(servo_js_value_length(NULL) == 0);
    CHECK(servo_js_value_array_item(NULL, 0) == NULL);
    servo_js_value_object_visit(NULL, object_visitor_noop, NULL);
    servo_js_value_object_visit(NULL, NULL, NULL);
    length = 123;
    CHECK(servo_js_value_object_key(NULL, 0, &length) == NULL);
    CHECK(length == 0);
    CHECK(servo_js_value_object_key(NULL, 0, NULL) == NULL);
    CHECK(servo_js_value_object_value(NULL, 0) == NULL);

    // Protocol request/response accessors.
    CHECK(servo_protocol_request_url(NULL) == NULL);
    CHECK(servo_protocol_request_method(NULL) == NULL);
    servo_protocol_response_set_status(NULL, 200);
    servo_protocol_response_add_header(NULL, "Content-Type", "text/html");
    servo_protocol_response_set_body(NULL, NULL, 0);

    // Input functions reject null webviews.
    CHECK(servo_webview_notify_mouse_move(NULL, 1.0f, 1.0f) == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_webview_notify_mouse_button(NULL, SERVO_MOUSE_BUTTON_ACTION_DOWN, 0, 1.0f, 1.0f)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_webview_notify_wheel(NULL, 0.0, 0.0, 0.0, SERVO_WHEEL_MODE_PIXEL, 1.0f, 1.0f)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_webview_notify_keyboard(NULL, SERVO_KEY_STATE_DOWN, "a", NULL, 0)
        == SERVO_INPUT_EVENT_ID_INVALID);
    return 0;
}

static int test_invalid_utf8_and_options(void)
{
    ServoBuilder* builder = servo_builder_create();
    CHECK(builder != NULL);

    ServoOptions* options = servo_options_create();
    CHECK(options != NULL);
    // Null string arguments are ignored without crashing.
    servo_options_enable_time_profiling_to_file(options, NULL);
    servo_options_set_time_profiler_trace_path(options, NULL);
    servo_options_set_certificate_path(options, NULL);
    servo_options_set_local_script_source(options, NULL);
    servo_options_set_shaders_path(options, NULL);
    servo_options_set_storage_dir(options, NULL);
    servo_options_set_cache_dir(options, NULL);
    servo_options_set_host_file(options, NULL);
    servo_options_set_unminification_output_directory(options, NULL);
    // Invalid UTF-8 is rejected and records an error for each setter.
#define CHECK_INVALID_UTF8_OPTION(call)                                  \
    do {                                                                 \
        servo_clear_last_error();                                        \
        call;                                                            \
        CHECK(servo_last_error() != NULL);                               \
        CHECK(strstr(servo_last_error(), "UTF-8") != NULL);             \
    } while (0)
    CHECK_INVALID_UTF8_OPTION(servo_options_enable_time_profiling_to_file(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_time_profiler_trace_path(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_certificate_path(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_local_script_source(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_shaders_path(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_storage_dir(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_cache_dir(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_host_file(options, "\xff"));
    CHECK_INVALID_UTF8_OPTION(servo_options_set_unminification_output_directory(options, "\xff"));
#undef CHECK_INVALID_UTF8_OPTION

    // Exercise every remaining option setter with valid values.
    servo_options_enable_time_profiling_to_file(options, "/tmp/secro-prof.tsv");
    servo_options_set_time_profiler_trace_path(options, "/tmp/secro-trace.html");
    servo_options_enable_time_profiling_to_stdout(options, 0.5);
    servo_options_set_hard_fail(options, false);
    servo_options_set_multiprocess(options, true);
    servo_options_set_force_ipc(options, false);
    servo_options_set_background_hang_monitor(options, true);
    servo_options_set_sandbox(options, false);
    servo_options_set_ignore_certificate_errors(options, false);
    servo_options_set_unminify_js(options, true);
    servo_options_set_unminify_css(options, true);
    servo_options_set_certificate_path(options, "/nonexistent/secro-test.pem");
    servo_options_set_local_script_source(options, "/tmp");
    servo_options_set_shaders_path(options, "/tmp");
    servo_options_set_storage_dir(options, "/tmp/secro-test-storage");
    servo_options_set_cache_dir(options, "/tmp/secro-test-cache");
    servo_options_set_host_file(options, "/tmp/secro-hosts");
    servo_options_set_unminification_output_directory(options, "/tmp/secro-unminified");
    servo_options_set_random_pipeline_closure_probability(options, 0.5f);
    servo_clear_last_error();
    servo_options_set_random_pipeline_closure_probability(options, 1.5f);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "probability") != NULL);
    servo_clear_last_error();
    servo_options_set_random_pipeline_closure_probability(options, NAN);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "probability") != NULL);
    servo_options_set_random_pipeline_closure_seed(options, 42);
    servo_options_set_debug_option(
        options, SERVO_DIAGNOSTICS_LOGGING_OPTION_STYLE_TREE, true);
    servo_clear_last_error();
    servo_options_set_debug_option(options, 9999, true);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "diagnostics") != NULL);
    servo_builder_set_options(builder, options);

    ServoPreferences* preferences = servo_preferences_create();
    CHECK(preferences != NULL);
    // Invalid UTF-8 name/value is ignored.
    servo_preferences_set_bool(preferences, "\xff", true);
    CHECK(servo_preferences_get_bool(preferences, "\xff") == false);
    servo_preferences_set_string(preferences, "user_agent", "\xff");
    // Unknown or mistyped preference names are ignored.
    CHECK(servo_preferences_get_bool(preferences, "does_not_exist") == false);
    servo_preferences_set_bool(preferences, "user_agent", true);
    servo_preferences_set_string(preferences, "dom_gamepad_enabled", "yes");
    servo_preferences_set_i64(preferences, "user_agent", 1);
    servo_preferences_set_u64(preferences, "user_agent", 1);
    servo_preferences_set_f64(preferences, "user_agent", 1.0);
    const double wrong_count[3] = { 0.0, 0.0, 0.0 };
    servo_preferences_set_f64_array(
        preferences, "shell_background_color_rgba", wrong_count, 3);
    CHECK(servo_preferences_get_f64_array(
              preferences, "shell_background_color_rgba", NULL, 4)
        == 0);
    CHECK(servo_preferences_get_f64_array(
              preferences, "shell_background_color_rgba", NULL, 0)
        == 4);
    servo_preferences_set_f64_array(
        preferences, "shell_background_color_rgba", NULL, 0);
    // Wrong type roundtrips are ignored.
    CHECK(servo_preferences_get_string(preferences, "dom_gamepad_enabled") == NULL);
    CHECK(servo_preferences_get_i64(preferences, "user_agent") == 0);
    CHECK(servo_preferences_get_u64(preferences, "user_agent") == 0);
    CHECK(servo_preferences_get_f64(preferences, "user_agent") == 0.0);
    servo_preferences_free(preferences);
    servo_builder_set_preferences(builder, NULL);

    // Protocol scheme validation.
    CHECK(servo_builder_add_protocol_handler(
              builder, "secrotest", protocol_handler_noop, NULL, true)
        == 0);
    CHECK(servo_builder_add_protocol_handler(
              builder, "secrotest", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "secrotest") != NULL);
    CHECK(servo_builder_add_protocol_handler(
              builder, "http", protocol_handler_noop, NULL, true)
        == -1);
    // Scheme checks are case-insensitive: mixed-case forbidden schemes and
    // case-variant duplicates are rejected, and invalid scheme syntax is
    // rejected with an error.
    servo_clear_last_error();
    CHECK(servo_builder_add_protocol_handler(
              builder, "DATA", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "ForbiddenScheme") != NULL);
    CHECK(servo_builder_add_protocol_handler(
              builder, "FILE", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_builder_add_protocol_handler(
              builder, "BLOB", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_builder_add_protocol_handler(
              builder, "HTTP", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_builder_add_protocol_handler(
              builder, "SECROTEST", protocol_handler_noop, NULL, true)
        == -1);
    servo_clear_last_error();
    CHECK(servo_builder_add_protocol_handler(
              builder, "bad scheme", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "InvalidScheme") != NULL);
    CHECK(servo_builder_add_protocol_handler(
              builder, "foo:", protocol_handler_noop, NULL, true)
        == -1);
    CHECK(servo_builder_add_protocol_handler(
              builder, "", protocol_handler_noop, NULL, true)
        == -1);
    servo_builder_free(builder);

    // WebView builder URL parsing and UTF-8 validation are covered by
    // `test_servo_webview_contracts`, which owns the single Servo instance
    // allowed per process.
    return 0;
}

static int test_servo_webview_contracts(void)
{
    // Building with an invalid sandbox/multiprocess combination must fail
    // closed and report an error message.
    ServoBuilder* invalid_builder = servo_builder_create();
    CHECK(invalid_builder != NULL);
    ServoOptions* invalid_options = servo_options_create();
    CHECK(invalid_options != NULL);
    servo_options_set_multiprocess(invalid_options, false);
    servo_options_set_sandbox(invalid_options, true);
    servo_clear_last_error();
    servo_builder_set_options(invalid_builder, invalid_options);
    CHECK(servo_builder_build(invalid_builder) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "multiprocess") != NULL);

    ServoBuilder* builder = servo_builder_create();
    CHECK(builder != NULL);
    struct ServoEventLoopWaker waker = { noop_wake_callback };
    servo_builder_set_event_loop_waker(builder, waker);
    ServoOptions* options = servo_options_create();
    CHECK(options != NULL);
    servo_options_set_multiprocess(options, false);
    servo_options_set_sandbox(options, false);
    servo_builder_set_options(builder, options);
    struct Servo* servo = servo_builder_build(builder);
    CHECK(servo != NULL);

    RenderingContext* context = servo_rendering_context_create_software(100, 100);
    CHECK(context != NULL);
    ServoWebViewBuilder* webview_builder = servo_webview_builder_create(servo, context);
    CHECK(webview_builder != NULL);
    CHECK(servo_webview_builder_set_url(webview_builder, NULL) == -1);
    CHECK(servo_webview_builder_set_url(webview_builder, "\xff") == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "UTF-8") != NULL);
    CHECK(servo_webview_builder_set_url(webview_builder, "not a valid url !!!") == -1);
    CHECK(servo_webview_builder_set_url(webview_builder, "about:blank") == 0);
    struct WebView* webview = servo_webview_builder_build(webview_builder);
    CHECK(webview != NULL);

    // HiDPI validation: non-finite and non-positive values are rejected.
    servo_webview_set_hidpi_scale_factor(webview, 0.0f);
    CHECK(servo_webview_get_hidpi_scale_factor(webview) == 1.0f);
    servo_webview_set_hidpi_scale_factor(webview, -1.0f);
    CHECK(servo_webview_get_hidpi_scale_factor(webview) == 1.0f);
    servo_webview_set_hidpi_scale_factor(webview, NAN);
    CHECK(servo_webview_get_hidpi_scale_factor(webview) == 1.0f);
    servo_webview_set_hidpi_scale_factor(webview, INFINITY);
    CHECK(servo_webview_get_hidpi_scale_factor(webview) == 1.0f);
    servo_webview_set_hidpi_scale_factor(webview, 2.0f);
    CHECK(servo_webview_get_hidpi_scale_factor(webview) == 2.0f);
    servo_webview_set_hidpi_scale_factor(webview, 1.0f);
    CHECK(servo_webview_get_hidpi_scale_factor(webview) == 1.0f);

    servo_webview_resize(webview, 0, 0);
    servo_webview_paint(webview);

    // Input validation on a live WebView and specific diagnostics.
    servo_clear_last_error();
    CHECK(servo_webview_notify_mouse_button(webview, 999, 0, 1.0f, 1.0f)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "mouse button action") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_mouse_button(
              webview, SERVO_MOUSE_BUTTON_ACTION_DOWN, 5, 1.0f, 1.0f)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "mouse button") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_wheel(webview, 0.0, 0.0, 0.0, 999, 1.0f, 1.0f)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "wheel mode") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_keyboard(webview, 999, "a", NULL, 0)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "key state") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_keyboard(webview, SERVO_KEY_STATE_DOWN, NULL, NULL, 0)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "null key") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_keyboard(webview, SERVO_KEY_STATE_DOWN, "\xff", NULL, 0)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "UTF-8") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_keyboard(webview, SERVO_KEY_STATE_DOWN, "a", "\xff", 0)
        == SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "UTF-8") != NULL);

    // Invalid enum discriminants are rejected instead of being transmuted.
    servo_clear_last_error();
    CHECK(servo_webview_notify_scroll_event(
              webview, 999, 0.0f, 0.0f, 0.0f, 0.0f, true)
        == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "scroll kind") != NULL);
    servo_clear_last_error();
    CHECK(servo_webview_notify_media_session_action(webview, 999) == -1);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "media session action") != NULL);
    servo_clear_last_error();
    servo_webview_notify_theme_change(webview, 999);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "theme") != NULL);
    servo_clear_last_error();
    CHECK(servo_forward_accessibility_action(
              servo, "not-a-uuid", 0, 999)
        == -1);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "accessibility action") != NULL);
    (void)servo_webview_notify_mouse_move(webview, 1.0f, 1.0f);
    (void)servo_webview_notify_mouse_button(
        webview, SERVO_MOUSE_BUTTON_ACTION_DOWN, 0, 1.0f, 1.0f);
    (void)servo_webview_notify_mouse_button(
        webview, SERVO_MOUSE_BUTTON_ACTION_UP, 0, 1.0f, 1.0f);
    (void)servo_webview_notify_wheel(
        webview, 1.0, 2.0, 0.0, SERVO_WHEEL_MODE_PIXEL, 1.0f, 1.0f);
    (void)servo_webview_notify_keyboard(webview, SERVO_KEY_STATE_DOWN, "Enter", "Enter", 0);
    (void)servo_webview_notify_keyboard(webview, SERVO_KEY_STATE_UP, "Enter", "Enter", 0);

    // Invalid UTF-8 JavaScript is reported through the callback.
    js_callback_state_t js_state = { 0, 0 };
    servo_clear_last_error();
    servo_webview_evaluate_javascript(webview, "\xff", on_javascript_error, &js_state);
    CHECK(js_state.called == 1);
    CHECK(js_state.error == SERVO_JAVASCRIPT_EVALUATION_ERROR_INTERNAL_ERROR);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "servo_webview_evaluate_javascript") != NULL);
    servo_webview_evaluate_javascript(webview, NULL, on_javascript_error, &js_state);
    CHECK(js_state.called == 1);

    servo_webview_take_screenshot(webview, on_screenshot_noop, NULL);
    servo_webview_take_screenshot(webview, NULL, NULL);

    // Make sure the page is loaded and a screenshot can complete through the
    // C API. Deterministic WaitingOnFrame screenshot, cookie, and JavaScript
    // cancellation coverage lives in the Rust test
    // `test_cancel_pending_async_callbacks_prevents_cookie_js_and_screenshot_delivery`.
    probe_screenshot_called = 0;
    servo_webview_take_screenshot(webview, on_screenshot_probe, NULL);
    {
        int elapsed_ms = 0;
        while (elapsed_ms < 10000 && !probe_screenshot_called) {
            servo_spin_event_loop(servo);
            servo_webview_paint(webview);
            sleep_ms(5);
            elapsed_ms += 5;
        }
    }
    CHECK(probe_screenshot_called == 1);

    servo_free(servo);
    servo_webview_free(webview);
    return 0;
}

int run_c_contract_tests(void)
{
    tests_run = 0;
    tests_failed = 0;

    RUN_TEST(test_content_process_entry_point);
    RUN_TEST(test_null_contracts);
    RUN_TEST(test_invalid_utf8_and_options);
    RUN_TEST(test_servo_webview_contracts);

    printf("\n%d tests, %d passed, %d failed\n", tests_run,
        tests_run - tests_failed, tests_failed);
    return tests_failed > 0 ? 1 : 0;
}
