/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#define _POSIX_C_SOURCE 200809L // required by `nanosleep` in `<time.h>`
#include "servo/servo_capi.h"
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#else
#include <time.h>
#endif

#define log(fmt, ...)               \
    do {                            \
        printf(fmt, ##__VA_ARGS__); \
        fflush(stdout);             \
    } while (0)

static void sleep_ms(long period)
{
#ifdef _WIN32
    Sleep(period);
#else
    struct timespec delay;
    delay.tv_sec = period / 1000;
    delay.tv_nsec = (period % 1000) * 1000000;
    nanosleep(&delay, NULL);
#endif
}

typedef enum {
    TEST_STEP_STARTING = 0,
    TEST_STEP_HEAD_PARSED,
    TEST_STEP_LOAD_COMPLETE,
} test_step_t;

// State passed to the delegate callbacks.
typedef struct {
    // `step` is not atomic since it is modified by the delegate
    // callbacks that are run on the main thread during spin.
    test_step_t step;
} test_state_t;

static atomic_int waker_triggered;

static void wake_callback(void) { atomic_store(&waker_triggered, 1); }

// WebView delegate callbacks
static void on_load_status_changed(struct WebView* webview, int32_t load_status,
    void* user_data)
{
    (void)webview;
    log("  [delegate] load_status_changed -> %d\n", load_status);
    test_state_t* state = (test_state_t*)user_data;
    test_step_t new_step;
    switch (load_status) {
    case SERVO_LOAD_STATUS_STARTED:
        new_step = TEST_STEP_STARTING;
        break;
    case SERVO_LOAD_STATUS_HEAD_PARSED:
        new_step = TEST_STEP_HEAD_PARSED;
        break;
    case SERVO_LOAD_STATUS_COMPLETE:
        new_step = TEST_STEP_LOAD_COMPLETE;
        break;
    default:
        fprintf(stderr, "  FAIL: unexpected load_status %d\n", load_status);
        abort();
    }
    state->step = new_step;
}

// State passed to `on_javascript_result`.
typedef struct {
    // The error the evaluation is expected to fail with, or -1 if it is
    // expected to produce
    // `[undefined, null, true, 7, 'abc', {blah: 123}, window, document.body]`.
    int32_t expected_error;
    // Set once the result has arrived, and whether it was the expected one.
    int done;
    int failed;
} javascript_state_t;

// State passed to `visit_object_entry`.
typedef struct {
    int visited;
    int matches;
} object_visit_state_t;

static void visit_object_entry(const char* key, size_t key_length,
    const ServoJSValue* value, void* user_data)
{
    object_visit_state_t* state = (object_visit_state_t*)user_data;
    state->visited++;
    if (key != NULL && key_length == 4 && memcmp(key, "blah", 4) == 0
        && value != NULL
        && servo_js_value_kind(value) == SERVO_JS_VALUE_KIND_NUMBER
        && servo_js_value_number(value) == 123.0) {
        state->matches++;
    }
}

static void on_javascript_result(const ServoJSValue* value, int32_t error, void* user_data)
{
    javascript_state_t* state = (javascript_state_t*)user_data;
    state->done = 1;
    state->failed = 1;

    if (state->expected_error >= 0) {
        if (value != NULL || error != state->expected_error) {
            log("  [javascript] expected error %d, got %s (error=%d)\n",
                state->expected_error, value != NULL ? "a value" : "no value", error);
            return;
        }
        state->failed = 0;
        log("  [javascript] failed with the expected error %d\n", error);
        return;
    }

    if (value == NULL) {
        log("  [javascript] evaluation failed with error=%d\n", error);
        return;
    }
    if (servo_js_value_kind(value) != SERVO_JS_VALUE_KIND_ARRAY
        || servo_js_value_length(value) != 8) {
        log("  [javascript] expected an array of 8 items\n");
        return;
    }

    const ServoJSValue* item = servo_js_value_array_item(value, 0);
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_UNDEFINED) {
        log("  [javascript] item 0 is not undefined\n");
        return;
    }
    item = servo_js_value_array_item(value, 1);
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_NULL) {
        log("  [javascript] item 1 is not null\n");
        return;
    }
    item = servo_js_value_array_item(value, 2);
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_BOOLEAN
        || !servo_js_value_boolean(item)) {
        log("  [javascript] item 2 is not true\n");
        return;
    }
    item = servo_js_value_array_item(value, 3);
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_NUMBER
        || servo_js_value_number(item) != 7.0) {
        log("  [javascript] item 3 is not 7\n");
        return;
    }
    item = servo_js_value_array_item(value, 4);
    uintptr_t length = 0;
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_STRING) {
        log("  [javascript] item 4 is not a string\n");
        return;
    }
    const char* string = servo_js_value_string(item, &length);
    if (string == NULL || length != 3 || memcmp(string, "abc", 3) != 0) {
        log("  [javascript] item 4 is not 'abc'\n");
        return;
    }
    item = servo_js_value_array_item(value, 5);
    if (item == NULL
        || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_OBJECT
        || servo_js_value_length(item) != 1) {
        log("  [javascript] item 5 is not an object with 1 entry\n");
        return;
    }
    object_visit_state_t visit = {0, 0};
    // A null visitor is a no-op and non-object values are ignored.
    servo_js_value_object_visit(item, NULL, NULL);
    servo_js_value_object_visit(servo_js_value_array_item(value, 0), visit_object_entry, &visit);
    if (visit.visited != 0) {
        log("  [javascript] object visitor visited a non-object\n");
        return;
    }
    servo_js_value_object_visit(item, visit_object_entry, &visit);
    if (visit.visited != 1 || visit.matches != 1) {
        log("  [javascript] item 5 is not {blah: 123}\n");
        return;
    }
    // Also exercise direct key/value indexed access.
    size_t key_length = 0;
    const char* key = servo_js_value_object_key(item, 0, &key_length);
    if (key == NULL || key_length != 4 || memcmp(key, "blah", 4) != 0) {
        log("  [javascript] item 5 key 0 is not 'blah'\n");
        return;
    }
    const ServoJSValue* object_value = servo_js_value_object_value(item, 0);
    if (servo_js_value_kind(object_value) != SERVO_JS_VALUE_KIND_NUMBER
        || servo_js_value_number(object_value) != 123.0) {
        log("  [javascript] item 5 value 0 is not 123\n");
        return;
    }
    if (servo_js_value_object_key(item, 1, &key_length) != NULL || key_length != 0) {
        log("  [javascript] item 5 out-of-range key did not return NULL\n");
        return;
    }
    if (servo_js_value_object_value(item, 1) != NULL) {
        log("  [javascript] item 5 out-of-range value did not return NULL\n");
        return;
    }
    if (servo_js_value_object_key(item, 0, NULL) != NULL) {
        log("  [javascript] object key accepted a NULL length pointer\n");
        return;
    }
    const ServoJSValue* non_object = servo_js_value_array_item(value, 0);
    if (non_object == NULL) {
        log("  [javascript] missing non-object item\n");
        return;
    }
    key_length = 7;
    if (servo_js_value_object_key(non_object, 0, &key_length) != NULL || key_length != 0) {
        log("  [javascript] object key accepted a non-object value\n");
        return;
    }
    if (servo_js_value_object_value(non_object, 0) != NULL) {
        log("  [javascript] object value accepted a non-object value\n");
        return;
    }
    if (servo_js_value_array_item(value, 8) != NULL) {
        log("  [javascript] out-of-range array item did not return NULL\n");
        return;
    }
    // Identifiers differ between runs, so only check that there is one.
    item = servo_js_value_array_item(value, 6);
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_WINDOW) {
        log("  [javascript] item 6 is not a window\n");
        return;
    }
    length = 0;
    const char* window_id = servo_js_value_string(item, &length);
    if (window_id == NULL || length == 0) {
        log("  [javascript] item 6 has no identifier\n");
        return;
    }
    item = servo_js_value_array_item(value, 7);
    if (item == NULL || servo_js_value_kind(item) != SERVO_JS_VALUE_KIND_ELEMENT) {
        log("  [javascript] item 7 is not an element\n");
        return;
    }
    length = 0;
    const char* element_id = servo_js_value_string(item, &length);
    if (element_id == NULL || length == 0) {
        log("  [javascript] item 7 has no identifier\n");
        return;
    }

    state->failed = 0;
    log("  [javascript] all values verified\n");
}

typedef struct {
    struct WebView* webview;
    struct Servo* servo;
    int outer_done;
    int outer_ok;
    int inner_done;
    int inner_ok;
    int spin_ok;
} reentrant_evaluation_state_t;

static int javascript_number_equals(const ServoJSValue* value, int32_t error, double expected)
{
    return error == 0 && value != NULL
        && servo_js_value_kind(value) == SERVO_JS_VALUE_KIND_NUMBER
        && servo_js_value_number(value) == expected;
}

static void on_reentrant_inner_result(const ServoJSValue* value, int32_t error, void* user_data)
{
    reentrant_evaluation_state_t* state = (reentrant_evaluation_state_t*)user_data;
    state->inner_ok = javascript_number_equals(value, error, 42.0);
    state->inner_done = 1;
}

static void on_reentrant_outer_result(const ServoJSValue* value, int32_t error, void* user_data)
{
    reentrant_evaluation_state_t* state = (reentrant_evaluation_state_t*)user_data;
    state->outer_ok = javascript_number_equals(value, error, 7.0);
    state->outer_done = 1;

    // Queue nested work before reentrant spin and verify that the nested spin
    // delivers it while this callback is still on the stack. An implementation
    // that silently early-returns from reentrant spin would leave
    // `inner_done` false here and fail the test.
    servo_clear_last_error();
    servo_webview_evaluate_javascript(
        state->webview, "42", on_reentrant_inner_result, state);
    const char* nested_error = servo_last_error();
    if (nested_error != NULL) {
        log("  [javascript] reentrant evaluate failed: %s\n", nested_error);
        state->inner_ok = 0;
        state->inner_done = 1;
        state->spin_ok = 0;
        return;
    }

    int spin_ok = 1;
    int elapsed_ms = 0;
    while (elapsed_ms < 5000 && !state->inner_done) {
        servo_clear_last_error();
        servo_spin_event_loop(state->servo);
        if (servo_last_error() != NULL) {
            log("  [javascript] reentrant spin failed: %s\n", servo_last_error());
            spin_ok = 0;
            break;
        }
        sleep_ms(1);
        elapsed_ms++;
    }
    state->spin_ok = spin_ok && state->inner_done;
}

/* Integration test that
 *  1. Creates a Servo instance
 *  2. Opens a WebView and waits for its page to load
 *  3. Evaluates JavaScript and verifies the values it produces.
 */
int test_webview_evaluate_javascript(void)
{
    log("running test_webview_evaluate_javascript\n");
    int result = 1; // default to fail
    struct Servo* servo = NULL;
    struct WebView* webview = NULL;
    test_state_t state;
    memset(&state, 0, sizeof(state));

    ServoBuilder* builder = servo_builder_create();

    struct ServoEventLoopWaker waker = { wake_callback };
    servo_builder_set_event_loop_waker(builder, waker);

    ServoOptions* options = servo_options_create();
    servo_options_set_multiprocess(options, false);
    servo_options_set_sandbox(options, false);
    servo_builder_set_options(builder, options);

    servo = servo_builder_build(builder);
    if (!servo) {
        log("  FAIL: servo_builder_build returned NULL\n");
        goto cleanup;
    }

    RenderingContext* context = servo_rendering_context_create_software(100, 100);
    if (!context) {
        log("  FAIL: servo_rendering_context_create_software returned NULL\n");
        goto cleanup;
    }

    ServoWebViewBuilder* webview_builder = servo_webview_builder_create(servo, context);
    if (!webview_builder) {
        log("  FAIL: servo_webview_builder_create returned NULL\n");
        goto cleanup;
    }

    ServoWebViewDelegate delegate = {
        .user_data = &state,
        .notify_load_status_changed = on_load_status_changed,
    };
    servo_webview_builder_set_delegate(webview_builder, delegate);

    const char* url = "data:text/html,<html><body></body></html>";
    if (servo_webview_builder_set_url(webview_builder, url) != 0) {
        log("  FAIL: servo_webview_builder_set_url failed for url '%s'\n", url);
        servo_webview_builder_free(webview_builder);
        goto cleanup;
    }

    webview = servo_webview_builder_build(webview_builder);
    if (!webview) {
        log("  FAIL: servo_webview_builder_build returned NULL\n");
        goto cleanup;
    }

    // Spin the event loop until the page loads or we timeout.
    log("  Spinning event loop... (timeout 30s)\n");
    {
        int elapsed_ms = 0;
        int poll_ms = 15;
        while (elapsed_ms < 30000) {
            servo_spin_event_loop(servo);
            if (state.step == TEST_STEP_LOAD_COMPLETE) {
                break;
            }
            sleep_ms(poll_ms);
            elapsed_ms += poll_ms;
        }
    }
    if (state.step != TEST_STEP_LOAD_COMPLETE) {
        log("  FAIL: page never finished loading (step=%d)\n", (int)state.step);
        goto cleanup;
    }

    // Evaluate a script that produces a value of each kind.
    javascript_state_t javascript_state = { -1, 0, 0 };
    const char* script = "[undefined, null, true, 7, 'abc', {blah: 123}, window, document.body]";
    servo_webview_evaluate_javascript(webview, script, on_javascript_result, &javascript_state);

    // Spin the event loop until the result arrives or we timeout.
    log("  Spinning event loop... (timeout 30s)\n");
    {
        int elapsed_ms = 0;
        int poll_ms = 15;
        while (elapsed_ms < 30000) {
            servo_spin_event_loop(servo);
            if (javascript_state.done) {
                break;
            }
            sleep_ms(poll_ms);
            elapsed_ms += poll_ms;
        }
    }
    if (!javascript_state.done) {
        log("  FAIL: evaluation callback never fired\n");
        goto cleanup;
    }
    if (javascript_state.failed) {
        log("  FAIL: unexpected evaluation result\n");
        goto cleanup;
    }

    // Evaluate a script that throws.
    javascript_state.expected_error = SERVO_JAVASCRIPT_EVALUATION_ERROR_EVALUATION_FAILURE;
    javascript_state.done = 0;
    servo_webview_evaluate_javascript(webview, "throw new Error()", on_javascript_result,
        &javascript_state);

    // Spin the event loop until the result arrives or we timeout.
    log("  Spinning event loop... (timeout 30s)\n");
    {
        int elapsed_ms = 0;
        int poll_ms = 15;
        while (elapsed_ms < 30000) {
            servo_spin_event_loop(servo);
            if (javascript_state.done) {
                break;
            }
            sleep_ms(poll_ms);
            elapsed_ms += poll_ms;
        }
    }
    if (!javascript_state.done) {
        log("  FAIL: evaluation callback never fired\n");
        goto cleanup;
    }
    if (javascript_state.failed) {
        log("  FAIL: unexpected evaluation result\n");
        goto cleanup;
    }

    // Reentrant spin and evaluation from the JavaScript result callback.
    reentrant_evaluation_state_t reentrant = {0};
    reentrant.webview = webview;
    reentrant.servo = servo;
    servo_webview_evaluate_javascript(
        webview, "7", on_reentrant_outer_result, &reentrant);
    {
        int elapsed_ms = 0;
        int poll_ms = 15;
        while (elapsed_ms < 30000
            && !(reentrant.outer_done && reentrant.inner_done)) {
            servo_spin_event_loop(servo);
            sleep_ms(poll_ms);
            elapsed_ms += poll_ms;
        }
    }
    if (!reentrant.outer_done || !reentrant.outer_ok || !reentrant.inner_done
        || !reentrant.inner_ok || !reentrant.spin_ok) {
        log("  FAIL: reentrant callback behavior failed "
            "(outer_done=%d outer_ok=%d inner_done=%d inner_ok=%d spin_ok=%d)\n",
            reentrant.outer_done, reentrant.outer_ok, reentrant.inner_done,
            reentrant.inner_ok, reentrant.spin_ok);
        goto cleanup;
    }

    result = 0;
    log("  PASS: all values verified\n");

cleanup:
    if (webview) {
        servo_webview_free(webview);
    }
    if (servo) {
        servo_free(servo);
    }
    return result;
}

// Entry point for the JavaScript integration test. This is called from the Rust-side test
// runner.
int run_c_javascript_tests(void)
{
    int result = test_webview_evaluate_javascript();
    log("%s\n", result == 0 ? "PASS" : "FAIL");
    return result;
}
