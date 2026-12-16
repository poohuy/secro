/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include "test_support.h"

static void test_request_handle_null_contracts(void)
{
    CHECK(servo_navigation_request_url(NULL) == NULL);
    servo_navigation_request_allow(NULL);
    servo_navigation_request_deny(NULL);
    servo_navigation_request_free(NULL);

    servo_allow_or_deny_request_allow(NULL);
    servo_allow_or_deny_request_deny(NULL);
    servo_allow_or_deny_request_free(NULL);

    CHECK(servo_permission_request_feature(NULL) == SERVO_PERMISSION_FEATURE_UNKNOWN);
    CHECK(servo_permission_request_wake_lock_type(NULL) == -1);
    CHECK(servo_permission_request_requesting_origin(NULL) == NULL);
    CHECK(servo_permission_request_local_network_message(NULL) == NULL);
    servo_permission_request_allow(NULL);
    servo_permission_request_deny(NULL);
    servo_permission_request_free(NULL);

    CHECK(servo_authentication_request_url(NULL) == NULL);
    CHECK(!servo_authentication_request_for_proxy(NULL));
    CHECK(servo_authentication_request_authenticate(NULL, NULL, NULL) == -1);
    servo_authentication_request_cancel(NULL);
    servo_authentication_request_free(NULL);

    CHECK(servo_bluetooth_device_selection_count(NULL) == 0);
    CHECK(servo_bluetooth_device_selection_address(NULL, 0) == NULL);
    CHECK(servo_bluetooth_device_selection_name(NULL, 0) == NULL);
    CHECK(servo_bluetooth_device_selection_pick(NULL, NULL) == -1);
    servo_bluetooth_device_selection_cancel(NULL);
    servo_bluetooth_device_selection_free(NULL);

    servo_create_new_webview_request_free(NULL);
    CHECK(servo_create_new_webview_request_builder(NULL, NULL) == NULL);
    // A non-null rendering context is consumed even when the request is NULL.
    RenderingContext* orphan_context = servo_rendering_context_create_software(8, 8);
    CHECK(orphan_context != NULL);
    servo_clear_last_error();
    CHECK(servo_create_new_webview_request_builder(NULL, orphan_context) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "null argument") != NULL);

    ServoServoDelegate empty_servo_delegate = { 0 };
    servo_set_delegate(NULL, empty_servo_delegate);
}

static void test_embedder_control_null_contracts(void)
{
    ServoDeviceIntRect rect = { 0 };
    ServoRgbColor color = { 0 };
    ServoContextMenuAction action = SERVO_CONTEXT_MENU_ACTION_GO_BACK;

    CHECK(servo_embedder_control_kind(NULL) == SERVO_EMBEDDER_CONTROL_KIND_UNKNOWN);
    CHECK(servo_embedder_control_id(NULL) == NULL);
    CHECK(!servo_embedder_control_position(NULL, &rect));
    CHECK(!servo_embedder_control_position(NULL, NULL));

    CHECK(servo_embedder_control_select_option_count(NULL) == 0);
    CHECK(servo_embedder_control_select_option_label(NULL, 0) == NULL);
    CHECK(!servo_embedder_control_select_option_disabled(NULL, 0));
    CHECK(servo_embedder_control_select_option_group(NULL, 0) == NULL);
    CHECK(!servo_embedder_control_select_allow_multiple(NULL));
    CHECK(servo_embedder_control_select_selected_count(NULL) == 0);
    CHECK(servo_embedder_control_select_selected_index(NULL, 0) == -1);
    CHECK(servo_embedder_control_select_set_selected(NULL, NULL, 0) == -1);

    CHECK(!servo_embedder_control_color_current(NULL, &color));
    CHECK(servo_embedder_control_color_select(NULL, false, 0, 0, 0) == -1);

    CHECK(servo_embedder_control_file_filter_count(NULL) == 0);
    CHECK(servo_embedder_control_file_filter_pattern(NULL, 0) == NULL);
    CHECK(!servo_embedder_control_file_allow_multiple(NULL));
    CHECK(!servo_embedder_control_file_select_directory(NULL));
    CHECK(servo_embedder_control_file_current_path_count(NULL) == 0);
    CHECK(servo_embedder_control_file_current_path(NULL, 0) == NULL);
    CHECK(servo_embedder_control_file_select_paths(NULL, NULL, 0) == -1);

    CHECK(servo_embedder_control_input_method_type(NULL) == SERVO_INPUT_METHOD_TYPE_TEXT);
    CHECK(servo_embedder_control_input_method_text(NULL) == NULL);
    CHECK(servo_embedder_control_input_method_insertion_point(NULL) == -1);
    CHECK(!servo_embedder_control_input_method_multiline(NULL));
    CHECK(!servo_embedder_control_input_method_allow_virtual_keyboard(NULL));

    CHECK(servo_embedder_control_simple_dialog_kind(NULL) == SERVO_SIMPLE_DIALOG_KIND_ALERT);
    CHECK(servo_embedder_control_simple_dialog_message(NULL) == NULL);
    CHECK(servo_embedder_control_simple_dialog_current_value(NULL) == NULL);
    CHECK(servo_embedder_control_simple_dialog_set_current_value(NULL, NULL) == -1);

    CHECK(servo_embedder_control_context_menu_item_count(NULL) == 0);
    CHECK(!servo_embedder_control_context_menu_item_is_separator(NULL, 0));
    CHECK(servo_embedder_control_context_menu_item_label(NULL, 0) == NULL);
    CHECK(!servo_embedder_control_context_menu_item_enabled(NULL, 0));
    CHECK(!servo_embedder_control_context_menu_item_action(NULL, 0, &action));
    CHECK(servo_embedder_control_context_menu_select(NULL, action) == -1);
    CHECK(servo_embedder_control_tooltip_text(NULL) == NULL);

    CHECK(servo_embedder_control_submit(NULL) == -1);
    CHECK(servo_embedder_control_dismiss(NULL) == -1);
    CHECK(servo_embedder_control_confirm(NULL) == -1);
    servo_embedder_control_free(NULL);
}

static void test_web_resource_null_contracts(void)
{
    CHECK(servo_web_resource_load_url(NULL) == NULL);
    CHECK(servo_web_resource_load_method(NULL) == NULL);
    CHECK(servo_web_resource_load_destination(NULL) == NULL);
    CHECK(servo_web_resource_load_referrer(NULL) == NULL);
    CHECK(!servo_web_resource_load_is_for_main_frame(NULL));
    CHECK(!servo_web_resource_load_is_redirect(NULL));
    CHECK(servo_web_resource_load_header_count(NULL) == 0);
    CHECK(servo_web_resource_load_header_name(NULL, 0) == NULL);
    CHECK(servo_web_resource_load_header_value(NULL, 0) == NULL);
    servo_web_resource_load_free(NULL);

    CHECK(servo_web_resource_response_create(NULL) == NULL);
    CHECK(servo_web_resource_response_create("\xff") == NULL);
    CHECK(servo_web_resource_response_create("not a url") == NULL);
    CHECK(servo_web_resource_response_set_status_code(NULL, 200) == -1);
    CHECK(servo_web_resource_response_set_status_message(NULL, NULL) == -1);
    CHECK(servo_web_resource_response_add_header(NULL, NULL, NULL) == -1);
    CHECK(servo_web_resource_load_intercept(NULL, NULL) == NULL);
    servo_web_resource_response_free(NULL);

    // Status codes outside the valid HTTP 100..=599 range are rejected while
    // the response handle remains valid.
    ServoWebResourceResponse* response
        = servo_web_resource_response_create("https://example.test/");
    CHECK(response != NULL);
    CHECK(servo_web_resource_response_set_status_code(response, 0) == -1);
    CHECK(servo_web_resource_response_set_status_code(response, 99) == -1);
    servo_clear_last_error();
    CHECK(servo_web_resource_response_set_status_code(response, 600) == -1);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "100-599") != NULL);
    CHECK(servo_web_resource_response_set_status_code(response, 999) == -1);
    CHECK(servo_web_resource_response_set_status_code(response, 1000) == -1);
    CHECK(servo_web_resource_response_set_status_code(response, 65535) == -1);
    CHECK(servo_web_resource_response_set_status_code(response, 200) == 0);
    CHECK(servo_web_resource_response_set_status_code(response, 100) == 0);
    CHECK(servo_web_resource_response_set_status_code(response, 599) == 0);
    CHECK(servo_web_resource_response_set_status_code(response, 200) == 0);
    CHECK(servo_web_resource_response_set_status_message(response, NULL) == -1);
    servo_clear_last_error();
    CHECK(servo_web_resource_response_set_status_message(response, "bad\r\nvalue") == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "CR or LF") != NULL);
    CHECK(servo_web_resource_response_set_status_message(response, "OK") == 0);
    CHECK(servo_web_resource_response_add_header(response, "Invalid Header", "value") == -1);
    CHECK(servo_web_resource_response_add_header(response, "X-Test", "bad\r\nvalue") == -1);
    CHECK(servo_web_resource_response_add_header(response, "X-Test", "value") == 0);
    // Header values are HTTP byte strings and accept non-UTF-8 obs-text octets.
    CHECK(servo_web_resource_response_add_header(response, "X-Obs-Text", "\xff") == 0);
    servo_web_resource_response_free(response);

    CHECK(servo_intercepted_web_resource_load_send_body_data(NULL, NULL, 0) == -1);
    servo_intercepted_web_resource_load_finish(NULL);
    servo_intercepted_web_resource_load_cancel(NULL);
    servo_intercepted_web_resource_load_free(NULL);
}

static void test_accessibility_update_and_memory_report_contracts(void)
{
    uint64_t id = 0;
    double x0 = 0.0;
    double y0 = 0.0;
    double x1 = 0.0;
    double y1 = 0.0;
    CHECK(servo_accessibility_tree_update_tree_id(NULL) == NULL);
    CHECK(!servo_accessibility_tree_update_root(NULL, &id));
    CHECK(servo_accessibility_tree_update_focus(NULL) == 0);
    CHECK(servo_accessibility_tree_update_node_count(NULL) == 0);
    CHECK(!servo_accessibility_tree_update_node_id(NULL, 0, &id));
    CHECK(servo_accessibility_tree_update_node_role(NULL, 0) == NULL);
    CHECK(servo_accessibility_tree_update_node_label(NULL, 0) == NULL);
    CHECK(!servo_accessibility_tree_update_node_bounds(NULL, 0, &x0, &y0, &x1, &y1));
    CHECK(!servo_accessibility_tree_update_node_is_hidden(NULL, 0));

    CHECK(servo_memory_report_result_entry_count(NULL) == 0);
    CHECK(servo_memory_report_result_entry_pid(NULL, 0) == 0);
    CHECK(!servo_memory_report_result_entry_is_main_process(NULL, 0));
    (void)servo_memory_report_result_entry_kind(NULL, 0);
    CHECK(servo_memory_report_result_entry_size(NULL, 0) == 0);
    CHECK(servo_memory_report_result_entry_path(NULL, 0) == NULL);
    servo_memory_report_result_free(NULL);
}

int run_c_delegate_contract_tests(void)
{
    printf("running delegate request and control null contract tests\n");
    test_request_handle_null_contracts();
    test_embedder_control_null_contracts();
    test_web_resource_null_contracts();
    test_accessibility_update_and_memory_report_contracts();
    printf("PASS: delegate contract tests\n");
    return 0;
}
