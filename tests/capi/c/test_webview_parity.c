/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include "test_support.h"

static void test_builder_setter_contracts(void)
{
    CHECK(servo_webview_builder_set_private(NULL, true) == -1);
    CHECK(servo_webview_builder_set_hidpi_scale_factor(NULL, 1.0f) == -1);
    CHECK(servo_webview_builder_set_hidpi_scale_factor(NULL, NAN) == -1);
    CHECK(servo_webview_builder_set_user_content_manager(NULL, NULL) == -1);
    CHECK(servo_create_new_webview_request_builder(NULL, NULL) == NULL);
}

static void test_webview_parity_and_managers(void)
{
    ServoPreferences* preferences = servo_preferences_create();
    CHECK(preferences != NULL);
    servo_preferences_set_bool(preferences, "accessibility_enabled", true);
    struct Servo* servo = test_create_servo(preferences);

    ServoUserContentManager* manager = servo_user_content_manager_create(servo);
    CHECK(manager != NULL);
    CHECK(servo_user_content_manager_add_script(manager, NULL) == -1);
    CHECK(servo_user_content_manager_remove_script(manager, NULL) == -1);
    CHECK(servo_user_content_manager_add_style_sheet(manager, NULL) == -1);
    CHECK(servo_user_content_manager_remove_style_sheet(manager, NULL) == -1);

    CHECK(servo_user_script_create(NULL, NULL) == NULL);
    CHECK(servo_user_script_create("\xff", NULL) == NULL);
    ServoUserScript* script = servo_user_script_create("window.__parity = 1;", "parity.js");
    CHECK(script != NULL);
    CHECK(servo_user_script_create("1;", "\xff") == NULL);

    CHECK(servo_user_style_sheet_create(NULL, NULL) == NULL);
    CHECK(servo_user_style_sheet_create("body {}", "not a url") == NULL);
    ServoUserStyleSheet* style_sheet
        = servo_user_style_sheet_create("body { color: black; }", "https://example.test/style.css");
    CHECK(style_sheet != NULL);

    CHECK(servo_user_content_manager_add_script(manager, script) == 0);
    CHECK(servo_user_content_manager_remove_script(manager, script) == 0);
    CHECK(servo_user_content_manager_add_script(manager, script) == 0);
    CHECK(servo_user_content_manager_add_style_sheet(manager, style_sheet) == 0);
    CHECK(servo_user_content_manager_remove_style_sheet(manager, style_sheet) == 0);
    CHECK(servo_user_content_manager_add_style_sheet(manager, style_sheet) == 0);
    servo_user_script_free(script);
    servo_user_style_sheet_free(style_sheet);

    RenderingContext* context = servo_rendering_context_create_software(200, 150);
    CHECK(context != NULL);
    ServoWebViewBuilder* builder = servo_webview_builder_create(servo, context);
    CHECK(builder != NULL);
    CHECK(servo_webview_builder_set_user_content_manager(builder, manager) == 0);
    CHECK(servo_webview_builder_set_private(builder, true) == 0);
    CHECK(servo_webview_builder_set_hidpi_scale_factor(builder, 0.0f) == -1);
    CHECK(servo_webview_builder_set_hidpi_scale_factor(builder, INFINITY) == -1);
    CHECK(servo_webview_builder_set_hidpi_scale_factor(builder, 1.5f) == 0);
    CHECK(servo_webview_builder_set_url(
              builder, "data:text/html,<!DOCTYPE html><title>Parity Title</title>Parity")
        == 0);

    struct WebView* webview = servo_webview_builder_build(builder);
    CHECK(webview != NULL);

    CHECK(servo_webview_load(webview, NULL) == -1);
    CHECK(servo_webview_load(webview, "\xff") == -1);
    CHECK(servo_webview_load(webview, "not a valid url !!!") == -1);

    // Wait for the initial data URL to finish loading.
    int loaded = 0;
    for (int elapsed = 0; elapsed < 15000 && !loaded; elapsed += 5) {
        servo_spin_event_loop(servo);
        if (servo_webview_load_status(webview) == SERVO_LOAD_STATUS_COMPLETE) {
            loaded = 1;
        }
        test_sleep_ms(5);
    }
    CHECK(loaded == 1);

    char* url = servo_webview_url(webview);
    CHECK(url != NULL);
    CHECK(strncmp(url, "data:text/html", strlen("data:text/html")) == 0);
    servo_string_free(url);
    CHECK(servo_webview_url(NULL) == NULL);

    char* title = servo_webview_page_title(webview);
    CHECK(title != NULL && strcmp(title, "Parity Title") == 0);
    servo_string_free(title);
    CHECK(servo_webview_page_title(NULL) == NULL);

    char* status_text = servo_webview_status_text(webview);
    if (status_text != NULL) {
        servo_string_free(status_text);
    }
    CHECK(servo_webview_status_text(NULL) == NULL);

    servo_webview_resize(webview, 320, 240);
    test_spin_ms(servo, 100);
    uint32_t width = 0;
    uint32_t height = 0;
    CHECK(servo_webview_get_size(webview, &width, &height) == 0);
    CHECK(width == 320 && height == 240);
    CHECK(servo_webview_get_size(NULL, &width, &height) == -1);
    CHECK(servo_webview_get_size(webview, NULL, &height) == -1);
    CHECK(servo_webview_get_size(webview, &width, NULL) == -1);

    CHECK(!servo_webview_is_focused(NULL));
    servo_webview_set_focused(webview, true);
    CHECK(servo_webview_is_focused(webview));
    servo_webview_set_focused(webview, false);
    CHECK(!servo_webview_is_focused(webview));
    servo_webview_set_focused(NULL, true);

    CHECK(!servo_webview_is_animating(NULL));
    CHECK(!servo_webview_is_animating(webview));

    servo_webview_show(webview);
    servo_webview_hide(webview);
    servo_webview_show(NULL);
    servo_webview_hide(NULL);

    servo_webview_notify_theme_change(webview, SERVO_THEME_LIGHT);
    servo_webview_notify_theme_change(webview, SERVO_THEME_DARK);
    servo_webview_notify_theme_change(NULL, SERVO_THEME_DARK);

    CHECK(servo_webview_set_page_zoom(webview, 0.0f) == -1);
    CHECK(servo_webview_set_page_zoom(webview, -1.0f) == -1);
    CHECK(servo_webview_set_page_zoom(webview, NAN) == -1);
    CHECK(servo_webview_set_page_zoom(NULL, 1.0f) == -1);
    CHECK(servo_webview_set_page_zoom(webview, 1.5f) == 0);
    test_spin_ms(servo, 100);
    float zoom = servo_webview_page_zoom(webview);
    CHECK(zoom > 1.2f && zoom < 1.8f);
    CHECK(servo_webview_page_zoom(NULL) == 1.0f);
    CHECK(servo_webview_set_page_zoom(webview, 1.0f) == 0);

    CHECK(servo_webview_adjust_pinch_zoom(webview, NAN, 0.0f, 0.0f) == -1);
    CHECK(servo_webview_adjust_pinch_zoom(NULL, 2.0f, 0.0f, 0.0f) == -1);
    CHECK(servo_webview_adjust_pinch_zoom(webview, 2.0f, 100.0f, 75.0f) == 0);
    test_spin_ms(servo, 200);
    float pinch = servo_webview_pinch_zoom(webview);
    CHECK(pinch > 1.95f && pinch < 2.05f);
    CHECK(servo_webview_pinch_zoom(NULL) == 1.0f);

    CHECK(servo_webview_device_pixels_per_css_pixel(webview) > 0.0f);
    CHECK(servo_webview_device_pixels_per_css_pixel(NULL) == 1.0f);

    CHECK(servo_webview_notify_scroll_event(
              webview, SERVO_SCROLL_KIND_DELTA, 10.0f, 20.0f, 50.0f, 60.0f, true)
        == 0);
    CHECK(servo_webview_notify_scroll_event(
              webview, SERVO_SCROLL_KIND_DELTA, 10.0f, 20.0f, 50.0f, 60.0f, false)
        == 0);
    CHECK(servo_webview_notify_scroll_event(
              webview, SERVO_SCROLL_KIND_START, 0.0f, 0.0f, 50.0f, 60.0f, true)
        == 0);
    CHECK(servo_webview_notify_scroll_event(
              webview, SERVO_SCROLL_KIND_END, 0.0f, 0.0f, 50.0f, 60.0f, true)
        == 0);
    CHECK(servo_webview_notify_scroll_event(
              webview, SERVO_SCROLL_KIND_DELTA, NAN, 0.0f, 0.0f, 0.0f, true)
        == -1);
    CHECK(servo_webview_notify_scroll_event(
              NULL, SERVO_SCROLL_KIND_START, 0.0f, 0.0f, 0.0f, 0.0f, true)
        == -1);

    CHECK(servo_webview_notify_media_session_action(webview, SERVO_MEDIA_SESSION_ACTION_PLAY) == 0);
    CHECK(servo_webview_notify_media_session_action(webview, SERVO_MEDIA_SESSION_ACTION_STOP) == 0);
    CHECK(servo_webview_notify_media_session_action(NULL, SERVO_MEDIA_SESSION_ACTION_PLAY) == -1);

    servo_webview_exit_fullscreen(webview);
    servo_webview_exit_fullscreen(NULL);
    servo_webview_reload(webview);
    servo_webview_reload(NULL);
    servo_webview_clear_session_history(webview);
    servo_webview_clear_session_history(NULL);

    CHECK(!servo_webview_can_go_back(NULL));
    CHECK(!servo_webview_can_go_forward(NULL));
    CHECK(!servo_webview_can_go_back(webview));
    CHECK(!servo_webview_can_go_forward(webview));

    char* traversal_id = servo_webview_go_back(webview, 1);
    CHECK(traversal_id != NULL);
    servo_string_free(traversal_id);
    traversal_id = servo_webview_go_forward(webview, 1);
    CHECK(traversal_id != NULL);
    servo_string_free(traversal_id);
    CHECK(servo_webview_go_back(NULL, 1) == NULL);
    CHECK(servo_webview_go_forward(NULL, 1) == NULL);

    // Accessibility activation with the preference enabled yields a tree id
    // that can be supplied to forward_accessibility_action.
    CHECK(servo_webview_set_accessibility_active(NULL, true) == NULL);
    char* tree_id = servo_webview_set_accessibility_active(webview, true);
    CHECK(tree_id != NULL);
    char* initial_tree_id = servo_webview_accessibility_tree_id(webview);
    CHECK(initial_tree_id != NULL);
    CHECK(strcmp(initial_tree_id, tree_id) == 0);
    servo_string_free(initial_tree_id);
    CHECK(servo_forward_accessibility_action(
              servo, tree_id, 0, SERVO_ACCESSIBILITY_ACTION_CLICK)
        == 0);
    CHECK(servo_forward_accessibility_action(
              servo, "not-a-uuid", 0, SERVO_ACCESSIBILITY_ACTION_CLICK)
        == -1);
    CHECK(servo_forward_accessibility_action(
              NULL, tree_id, 0, SERVO_ACCESSIBILITY_ACTION_CLICK)
        == -1);
    CHECK(servo_forward_accessibility_action(
              servo, NULL, 0, SERVO_ACCESSIBILITY_ACTION_CLICK)
        == -1);
    CHECK(servo_forward_accessibility_action(
              servo, tree_id, 0, 999)
        == -1);
    servo_string_free(tree_id);
    CHECK(servo_webview_accessibility_tree_id(NULL) == NULL);
    char* deactivated = servo_webview_set_accessibility_active(webview, false);
    CHECK(deactivated == NULL);
    CHECK(servo_webview_accessibility_tree_id(webview) == NULL);

    uint32_t favicon_width = 0;
    uint32_t favicon_height = 0;
    CHECK(!servo_webview_favicon_size(webview, &favicon_width, &favicon_height));
    CHECK(!servo_webview_favicon_size(NULL, &favicon_width, &favicon_height));
    CHECK(!servo_webview_favicon_size(webview, NULL, &favicon_height));
    CHECK(servo_webview_favicon_format(webview) == SERVO_PIXEL_FORMAT_UNKNOWN);
    CHECK(servo_webview_favicon_format(NULL) == SERVO_PIXEL_FORMAT_UNKNOWN);
    uint8_t favicon_buffer[16];
    CHECK(servo_webview_copy_favicon(webview, favicon_buffer, sizeof(favicon_buffer)) == 0);
    CHECK(servo_webview_copy_favicon(NULL, favicon_buffer, sizeof(favicon_buffer)) == 0);

    servo_webview_free(webview);
    servo_user_content_manager_free(manager);
    servo_free(servo);
}

int run_c_webview_parity_tests(void)
{
    printf("running WebView parity and user content manager tests\n");
    test_builder_setter_contracts();
    test_webview_parity_and_managers();
    printf("PASS: WebView parity and user content manager tests\n");
    return 0;
}
