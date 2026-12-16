/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

/*
 * libFuzzer harness for the stateless C API boundary.
 *
 * It exercises options, preferences and protocol-handler registration with
 * arbitrary bytes as strings/numbers. It never calls servo_builder_build()
 * (Servo is one instance per process) and never evaluates JavaScript, so each
 * iteration remains cheap while still covering null/UTF-8/type/range checks.
 */

#include "servo/servo_capi.h"

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

static void fuzz_protocol_handler(
    const ServoProtocolRequest* request,
    ServoProtocolResponse* response,
    void* user_data)
{
    (void)request;
    (void)user_data;
    if (response != NULL) {
        servo_protocol_response_set_status(response, 200);
    }
}

static char* dup_c_string(const uint8_t* data, size_t length)
{
    char* result = (char*)malloc(length + 1);
    if (result == NULL) {
        return NULL;
    }
    if (length > 0) {
        memcpy(result, data, length);
    }
    result[length] = '\0';
    return result;
}

int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size)
{
    uint8_t selector = size > 0 ? data[0] : 0;
    const uint8_t* payload = size > 1 ? data + 1 : data;
    size_t payload_size = size > 1 ? size - 1 : 0;
    char* text = dup_c_string(payload, payload_size);
    if (text == NULL) {
        return 0;
    }

    // Options: null/invalid inputs and range validation.
    ServoOptions* options = servo_options_create();
    if (options != NULL) {
        servo_options_set_host_file(options, text);
        servo_options_set_shaders_path(options, text);
        servo_options_set_storage_dir(options, text);
        servo_options_set_cache_dir(options, text);
        servo_options_set_unminification_output_directory(options, text);
        servo_options_set_random_pipeline_closure_probability(options, (float)(selector - 128) / 16.0f);
        servo_options_set_random_pipeline_closure_seed(options, payload_size);
        servo_options_set_debug_option(options, (int)(int8_t)selector, (selector & 1) != 0);
        servo_options_free(options);
    }

    // Preferences: arbitrary names/values and wrong-type probes.
    ServoPreferences* preferences = servo_preferences_create();
    if (preferences != NULL) {
        servo_preferences_set_bool(preferences, text, (selector & 1) != 0);
        (void)servo_preferences_get_bool(preferences, text);
        servo_preferences_set_string(preferences, text, text);
        free(servo_preferences_get_string(preferences, text));
        servo_preferences_set_i64(preferences, text, (int64_t)payload_size - 7);
        (void)servo_preferences_get_i64(preferences, text);
        servo_preferences_set_u64(preferences, text, (uint64_t)payload_size);
        (void)servo_preferences_get_u64(preferences, text);
        servo_preferences_set_f64(preferences, text, (double)selector / 3.0);
        (void)servo_preferences_get_f64(preferences, text);
        double values[4] = { 0.0, 0.25, 0.5, 1.0 };
        servo_preferences_set_f64_array(preferences, text, values, selector % 5);
        (void)servo_preferences_get_f64_array(preferences, text, NULL, 0);
        servo_preferences_set_bool(preferences, "dom_notification_enabled", true);
        servo_preferences_set_bool(preferences, "dom_notification_enabled", false);
        servo_preferences_free(preferences);
    }

    // Protocol registration: scheme validation and duplicate handling.
    ServoBuilder* builder = servo_builder_create();
    if (builder != NULL) {
        (void)servo_builder_add_protocol_handler(
            builder, text, fuzz_protocol_handler, NULL, (selector & 2) != 0);
        (void)servo_builder_add_protocol_handler(
            builder, text, fuzz_protocol_handler, NULL, (selector & 4) != 0);
        servo_builder_free(builder);
    }

    free(text);
    return 0;
}
