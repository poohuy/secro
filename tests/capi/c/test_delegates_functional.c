/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include "test_support.h"

typedef struct delegate_state delegate_state_t;

struct delegate_state {
    struct Servo* servo;
    struct WebView* main_webview;
    struct WebView* child_webview;
    ServoWebViewDelegate delegate;

    int screen_geometry_calls;
    int load_complete;
    int new_frame_ready;
    int url_changed;
    int title_changed;
    int status_text_changed;
    int animating_changed;
    int cursor_changed;
    int custom_cursors_removed;
    int favicon_changed;
    int history_changed;
    int traversal_complete;
    int closed;
    int crashed;
    int media_session_events;
    int fullscreen_changed;
    int input_events_handled;
    int navigation_requests;
    int unload_requests;
    int move_requests;
    int resize_requests;
    int protocol_handler_requests;
    int create_new_requests;
    int permission_requests;
    int authentication_requests;
    int bluetooth_requests;
    int embedder_controls;
    int simple_dialogs;
    int ime_controls;
    int hide_controls;
    int resource_loads;
    int main_frame_loads;
    int redirect_loads;
    int notifications;
    int console_messages;
    int servo_console_messages;
    int servo_errors;
    int tree_updates;
    int input_event_handled;
    int allow_notification;
    int child_ready;
    int child_navigation_seen;

    char last_url[256];
    char last_title[128];
    char last_console[256];
    char last_dialog_message[128];
    char last_ime_text[128];
    char last_permission_origin[128];
    char last_notification_title[128];
    char last_notification_body[128];
    char last_notification_tag[128];
    char last_notification_icon[256];
    char last_accessibility_tree_id[128];
    uint64_t accessibility_node_id;
    int have_accessibility_node;
    char last_nav_url[256];
};

static void copy_optional(const char* source, char* destination, size_t capacity)
{
    if (source == NULL) {
        destination[0] = '\0';
        return;
    }
    snprintf(destination, capacity, "%s", source);
}

static ServoScreenGeometry on_screen_geometry(struct WebView* webview, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    state->screen_geometry_calls++;
    ServoScreenGeometry geometry;
    memset(&geometry, 0, sizeof(geometry));
    geometry.has_value = true;
    geometry.width = 800;
    geometry.height = 600;
    geometry.available_width = 800;
    geometry.available_height = 600;
    geometry.window_x = 0;
    geometry.window_y = 0;
    geometry.window_width = 400;
    geometry.window_height = 300;
    return geometry;
}

static void on_load_status_changed(struct WebView* webview, int32_t load_status, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    if (load_status == SERVO_LOAD_STATUS_COMPLETE) {
        state->load_complete += 1;
    }
}

static void on_new_frame_ready(struct WebView* webview, void* user_data)
{
    delegate_state_t* state = (delegate_state_t*)user_data;
    state->new_frame_ready += 1;
    servo_webview_paint(webview);
}

static void on_url_changed(struct WebView* webview, const char* url, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    state->url_changed += 1;
    copy_optional(url, state->last_url, sizeof(state->last_url));
}

static void on_page_title_changed(struct WebView* webview, const char* title, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    if (title != NULL && strcmp(title, "Popup Ready") == 0) {
        state->child_ready = 1;
    } else {
        state->title_changed += 1;
        copy_optional(title, state->last_title, sizeof(state->last_title));
    }
}

static void on_status_text_changed(struct WebView* webview, const char* status, void* user_data)
{
    (void)webview;
    (void)status;
    ((delegate_state_t*)user_data)->status_text_changed++;
}

static void on_animating_changed(struct WebView* webview, bool animating, void* user_data)
{
    (void)webview;
    (void)animating;
    ((delegate_state_t*)user_data)->animating_changed++;
}

static void on_cursor_changed(struct WebView* webview, ServoCursor cursor, void* user_data)
{
    (void)webview;
    (void)cursor;
    ((delegate_state_t*)user_data)->cursor_changed++;
}

static void on_custom_cursors_removed(struct WebView* webview, const uint64_t* cursors,
    uintptr_t count, void* user_data)
{
    (void)webview;
    (void)cursors;
    (void)count;
    ((delegate_state_t*)user_data)->custom_cursors_removed++;
}

static void on_favicon_changed(struct WebView* webview, void* user_data)
{
    (void)webview;
    ((delegate_state_t*)user_data)->favicon_changed++;
}

static void on_history_changed(struct WebView* webview, const char* const* entries,
    uintptr_t count, uintptr_t current, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    state->history_changed++;
    if (count > 0 && entries != NULL) {
        CHECK(entries[0] != NULL);
        CHECK(current < count || current == 0);
    }
}

static void on_traversal_complete(struct WebView* webview, const char* traversal_id,
    void* user_data)
{
    (void)webview;
    (void)traversal_id;
    ((delegate_state_t*)user_data)->traversal_complete++;
}

static void on_closed(struct WebView* webview, void* user_data)
{
    (void)webview;
    ((delegate_state_t*)user_data)->closed++;
}

static void on_crashed(struct WebView* webview, const char* reason, const char* backtrace,
    void* user_data)
{
    (void)webview;
    (void)reason;
    (void)backtrace;
    ((delegate_state_t*)user_data)->crashed++;
}

static void on_media_session_event(struct WebView* webview,
    const ServoMediaSessionEvent* event, void* user_data)
{
    (void)webview;
    CHECK(event != NULL);
    CHECK(event->kind >= SERVO_MEDIA_SESSION_EVENT_KIND_SET_METADATA
        && event->kind <= SERVO_MEDIA_SESSION_EVENT_KIND_SET_POSITION_STATE);
    if (event->kind == SERVO_MEDIA_SESSION_EVENT_KIND_SET_METADATA) {
        CHECK(event->title != NULL && event->artist != NULL && event->album != NULL);
    }
    (void)event->playback_state;
    (void)event->duration;
    (void)event->playback_rate;
    (void)event->position;
    ((delegate_state_t*)user_data)->media_session_events++;
}

static void on_fullscreen_changed(struct WebView* webview, bool is_fullscreen, void* user_data)
{
    (void)webview;
    (void)is_fullscreen;
    ((delegate_state_t*)user_data)->fullscreen_changed++;
}

static void on_input_event_handled(struct WebView* webview, ServoInputEventId event_id,
    uint32_t result, void* user_data)
{
    (void)webview;
    (void)event_id;
    (void)result;
    delegate_state_t* state = (delegate_state_t*)user_data;
    state->input_events_handled++;
    state->input_event_handled = 1;
}

static void on_request_navigation(struct WebView* webview,
    struct ServoNavigationRequest* request, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(request != NULL);
    const char* url = servo_navigation_request_url(request);
    CHECK(url != NULL);
    copy_optional(url, state->last_nav_url, sizeof(state->last_nav_url));
    state->navigation_requests++;
    servo_navigation_request_allow(request);
}

static void on_request_unload(struct WebView* webview,
    struct ServoAllowOrDenyRequest* request, void* user_data)
{
    (void)webview;
    CHECK(request != NULL);
    ((delegate_state_t*)user_data)->unload_requests++;
    servo_allow_or_deny_request_allow(request);
}

static void on_request_move_to(struct WebView* webview, int32_t x, int32_t y, void* user_data)
{
    (void)webview;
    (void)x;
    (void)y;
    ((delegate_state_t*)user_data)->move_requests++;
}

static void on_request_protocol_handler(struct WebView* webview,
    const ServoProtocolHandlerRegistration* registration,
    struct ServoAllowOrDenyRequest* request, void* user_data)
{
    (void)webview;
    CHECK(registration != NULL);
    CHECK(registration->scheme != NULL && registration->scheme[0] != '\0');
    CHECK(registration->url != NULL);
    (void)registration->is_register;
    CHECK(request != NULL);
    ((delegate_state_t*)user_data)->protocol_handler_requests++;
    servo_allow_or_deny_request_allow(request);
}

static void on_request_resize_to(struct WebView* webview, int32_t width, int32_t height,
    void* user_data)
{
    (void)webview;
    (void)width;
    (void)height;
    ((delegate_state_t*)user_data)->resize_requests++;
}

static void on_request_create_new(struct WebView* parent,
    struct ServoCreateNewWebViewRequest* request, void* user_data)
{
    (void)parent;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(request != NULL);
    state->create_new_requests++;
    if (state->child_webview != NULL) {
        servo_create_new_webview_request_free(request);
        return;
    }
    RenderingContext* child_context = servo_rendering_context_create_software(200, 150);
    CHECK(child_context != NULL);
    ServoWebViewBuilder* builder
        = servo_create_new_webview_request_builder(request, child_context);
    CHECK(builder != NULL);
    servo_webview_builder_set_delegate(builder, state->delegate);
    state->child_webview = servo_webview_builder_build(builder);
    CHECK(state->child_webview != NULL);
}

static void on_request_permission(struct WebView* webview,
    struct ServoPermissionRequest* request, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(request != NULL);
    state->permission_requests++;
    ServoPermissionFeature feature = servo_permission_request_feature(request);
    CHECK(feature != SERVO_PERMISSION_FEATURE_UNKNOWN);
    int32_t wake_lock_type = servo_permission_request_wake_lock_type(request);
    if (feature != SERVO_PERMISSION_FEATURE_SCREEN_WAKE_LOCK) {
        CHECK(wake_lock_type == -1);
    } else {
        CHECK(wake_lock_type == SERVO_WAKE_LOCK_TYPE_SCREEN);
    }
    const char* origin = servo_permission_request_requesting_origin(request);
    copy_optional(origin, state->last_permission_origin, sizeof(state->last_permission_origin));
    const char* local_network_message = servo_permission_request_local_network_message(request);
    if (feature != SERVO_PERMISSION_FEATURE_LOCAL_NETWORK) {
        CHECK(local_network_message == NULL);
    } else {
        CHECK(local_network_message != NULL && local_network_message[0] != '\0');
    }
    if (feature == SERVO_PERMISSION_FEATURE_NOTIFICATIONS && state->allow_notification) {
        servo_permission_request_allow(request);
    } else {
        servo_permission_request_deny(request);
    }
}

static void on_request_authentication(struct WebView* webview,
    struct ServoAuthenticationRequest* request, void* user_data)
{
    (void)webview;
    if (request != NULL) {
        const char* url = servo_authentication_request_url(request);
        CHECK(url != NULL && url[0] != '\0');
        (void)servo_authentication_request_for_proxy(request);
        servo_authentication_request_cancel(request);
    }
    ((delegate_state_t*)user_data)->authentication_requests++;
}

static void on_show_bluetooth(struct WebView* webview,
    struct ServoBluetoothDeviceSelectionRequest* request, void* user_data)
{
    (void)webview;
    if (request != NULL) {
        size_t count = servo_bluetooth_device_selection_count(request);
        for (size_t i = 0; i < count; i++) {
            (void)servo_bluetooth_device_selection_address(request, i);
            (void)servo_bluetooth_device_selection_name(request, i);
        }
        servo_bluetooth_device_selection_cancel(request);
    }
    ((delegate_state_t*)user_data)->bluetooth_requests++;
}

static void on_show_embedder_control(struct WebView* webview,
    struct ServoEmbedderControl* control, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(control != NULL);
    state->embedder_controls++;
    ServoEmbedderControlKind kind = servo_embedder_control_kind(control);
    CHECK(kind != SERVO_EMBEDDER_CONTROL_KIND_UNKNOWN);

    char* id = servo_embedder_control_id(control);
    CHECK(id != NULL && id[0] != '\0');
    free(id);
    ServoDeviceIntRect rect;
    (void)servo_embedder_control_position(control, &rect);

    if (kind == SERVO_EMBEDDER_CONTROL_KIND_SIMPLE_DIALOG) {
        state->simple_dialogs++;
        CHECK(servo_embedder_control_simple_dialog_kind(control)
            == SERVO_SIMPLE_DIALOG_KIND_ALERT);
        char* message = servo_embedder_control_simple_dialog_message(control);
        CHECK(message != NULL);
        snprintf(state->last_dialog_message, sizeof(state->last_dialog_message), "%s", message);
        free(message);
        char* current = servo_embedder_control_simple_dialog_current_value(control);
        if (current != NULL) {
            free(current);
        }
        CHECK(servo_embedder_control_confirm(control) == 0);
    } else if (kind == SERVO_EMBEDDER_CONTROL_KIND_INPUT_METHOD) {
        state->ime_controls++;
        CHECK(servo_embedder_control_input_method_type(control) == SERVO_INPUT_METHOD_TYPE_TEXT);
        char* text = servo_embedder_control_input_method_text(control);
        CHECK(text != NULL);
        snprintf(state->last_ime_text, sizeof(state->last_ime_text), "%s", text);
        free(text);
        CHECK(servo_embedder_control_input_method_insertion_point(control) >= 0);
        (void)servo_embedder_control_input_method_multiline(control);
        (void)servo_embedder_control_input_method_allow_virtual_keyboard(control);
        CHECK(servo_embedder_control_dismiss(control) == 0);
    } else {
        servo_embedder_control_free(control);
    }
}

static void on_hide_embedder_control(struct WebView* webview, const char* control_id,
    void* user_data)
{
    (void)webview;
    CHECK(control_id != NULL);
    ((delegate_state_t*)user_data)->hide_controls++;
}

static void on_load_web_resource(struct WebView* webview,
    struct ServoWebResourceLoad* load, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(load != NULL);
    state->resource_loads++;

    const char* url = servo_web_resource_load_url(load);
    const char* method = servo_web_resource_load_method(load);
    const char* destination = servo_web_resource_load_destination(load);
    const char* referrer = servo_web_resource_load_referrer(load);
    CHECK(url != NULL && method != NULL && destination != NULL);
    CHECK(method[0] != '\0' && destination[0] != '\0');
    (void)referrer;
    if (servo_web_resource_load_is_for_main_frame(load)) {
        state->main_frame_loads++;
    }
    if (servo_web_resource_load_is_redirect(load)) {
        state->redirect_loads++;
    }
    size_t header_count = servo_web_resource_load_header_count(load);
    for (size_t i = 0; i < header_count; i++) {
        CHECK(servo_web_resource_load_header_name(load, i) != NULL);
        CHECK(servo_web_resource_load_header_value(load, i) != NULL);
    }

    const char* html = NULL;
    if (strstr(url, "/popup") != NULL) {
        html = "<!DOCTYPE html><title>Popup Ready</title>";
    } else if (strstr(url, "/second") != NULL) {
        html = "<!DOCTYPE html><title>Second Page</title>"
               "<script>console.log('second-console');</script>";
    } else {
        html = "<!DOCTYPE html><title>Delegate Ready</title>"
               "<input id='field' type='text' value='servo' "
               "style='position:absolute;left:0;top:0;width:200px;height:80px'>"
               "<input id='btn' type='button' value='alert' "
               "style='position:absolute;left:0;top:100px;width:200px;height:80px' "
               "onclick=\"window.alert('Delegate alert')\">"
               "<a id='link' href='https://delegate.test/second' "
               "style='position:absolute;left:0;top:200px;width:200px;height:80px'>link</a>"
               "<script>console.log('delegate-console');</script>";
    }

    ServoWebResourceResponse* response = servo_web_resource_response_create(url);
    CHECK(response != NULL);
    CHECK(servo_web_resource_response_set_status_code(response, 200) == 0);
    CHECK(servo_web_resource_response_set_status_message(response, "OK") == 0);
    CHECK(servo_web_resource_response_add_header(response, "Content-Type", "text/html") == 0);
    CHECK(servo_web_resource_response_add_header(response, "Invalid Header", "x") == -1);
    ServoInterceptedWebResourceLoad* intercepted
        = servo_web_resource_load_intercept(load, response);
    CHECK(intercepted != NULL);
    CHECK(servo_intercepted_web_resource_load_send_body_data(
              intercepted, (const uint8_t*)html, strlen(html))
        == 0);
    servo_intercepted_web_resource_load_finish(intercepted);
}

static void on_show_notification(struct WebView* webview,
    const ServoNotification* notification, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(notification != NULL);
    state->notifications++;
    copy_optional(notification->title, state->last_notification_title,
        sizeof(state->last_notification_title));
    copy_optional(notification->body, state->last_notification_body,
        sizeof(state->last_notification_body));
    copy_optional(notification->tag, state->last_notification_tag,
        sizeof(state->last_notification_tag));
    copy_optional(notification->icon_url, state->last_notification_icon,
        sizeof(state->last_notification_icon));
    CHECK(notification->language != NULL);
    CHECK(!notification->require_interaction);
    CHECK(!notification->has_silent);
    CHECK(!notification->silent);
    CHECK(notification->badge_url == NULL);
    CHECK(notification->image_url == NULL);
    CHECK(notification->actions == NULL);
    CHECK(notification->action_count == 0);
}

static void on_show_console_message(struct WebView* webview, int32_t level,
    const char* message, void* user_data)
{
    (void)webview;
    delegate_state_t* state = (delegate_state_t*)user_data;
    CHECK(message != NULL);
    if (strcmp(message, "delegate-console") == 0 || strcmp(message, "second-console") == 0) {
        CHECK(level == SERVO_CONSOLE_LOG_LEVEL_LOG);
    }
    state->console_messages++;
    copy_optional(message, state->last_console, sizeof(state->last_console));
}

static void on_accessibility_tree_update(struct WebView* webview,
    const ServoAccessibilityTreeUpdate* update, void* user_data)
{
    delegate_state_t* state = (delegate_state_t*)user_data;
    (void)webview;
    CHECK(update != NULL);
    state->tree_updates++;
    const char* tree_id = servo_accessibility_tree_update_tree_id(update);
    CHECK(tree_id != NULL);
    copy_optional(tree_id, state->last_accessibility_tree_id,
        sizeof(state->last_accessibility_tree_id));
    uint64_t root = 0;
    (void)servo_accessibility_tree_update_root(update, &root);
    (void)servo_accessibility_tree_update_focus(update);
    size_t node_count = servo_accessibility_tree_update_node_count(update);
    for (size_t i = 0; i < node_count && i < 8; i++) {
        uint64_t node_id = 0;
        bool has_id = servo_accessibility_tree_update_node_id(update, i, &node_id);
        CHECK(has_id);
        CHECK(servo_accessibility_tree_update_node_role(update, i) != NULL);
        (void)servo_accessibility_tree_update_node_label(update, i);
        double x0 = 0.0;
        double y0 = 0.0;
        double x1 = 0.0;
        double y1 = 0.0;
        (void)servo_accessibility_tree_update_node_bounds(update, i, &x0, &y0, &x1, &y1);
        (void)servo_accessibility_tree_update_node_is_hidden(update, i);
        if (!state->have_accessibility_node) {
            state->accessibility_node_id = node_id;
            state->have_accessibility_node = 1;
        }
    }
}

// Servo-level delegate callbacks.

static void on_servo_error(int32_t error_code, const char* message, void* user_data)
{
    (void)error_code;
    CHECK(message != NULL);
    ((delegate_state_t*)user_data)->servo_errors++;
}

static void on_devtools_started(uint16_t port, const char* token, void* user_data)
{
    (void)port;
    (void)token;
    (void)user_data;
}

static void on_request_devtools_connection(struct ServoAllowOrDenyRequest* request,
    void* user_data)
{
    (void)user_data;
    if (request != NULL) {
        servo_allow_or_deny_request_allow(request);
    }
}

static void on_request_devtools_connection_from(const char* peer,
    struct ServoAllowOrDenyRequest* request, void* user_data)
{
    (void)peer;
    on_request_devtools_connection(request, user_data);
}

static void on_show_devtools_connection_prompt(const char* id, const char* peer,
    struct ServoAllowOrDenyRequest* request, void* user_data)
{
    (void)id;
    (void)peer;
    on_request_devtools_connection(request, user_data);
}

static void on_dismiss_devtools_connection_prompt(const char* id, void* user_data)
{
    (void)id;
    (void)user_data;
}

static void on_servo_load_web_resource(struct ServoWebResourceLoad* load, void* user_data)
{
    (void)user_data;
    if (load != NULL) {
        servo_web_resource_load_free(load);
    }
}

static void on_servo_show_notification(const ServoNotification* notification, void* user_data)
{
    (void)notification;
    (void)user_data;
}

static void on_servo_show_console_message(int32_t level, const char* message, void* user_data)
{
    (void)level;
    CHECK(message != NULL);
    ((delegate_state_t*)user_data)->servo_console_messages++;
}

static void init_delegates(delegate_state_t* state)
{
    ServoWebViewDelegate delegate;
    memset(&delegate, 0, sizeof(delegate));
    delegate.user_data = state;
    delegate.notify_load_status_changed = on_load_status_changed;
    delegate.notify_new_frame_ready = on_new_frame_ready;
    delegate.notify_input_event_handled = on_input_event_handled;
    delegate.screen_geometry = on_screen_geometry;
    delegate.notify_url_changed = on_url_changed;
    delegate.notify_page_title_changed = on_page_title_changed;
    delegate.notify_status_text_changed = on_status_text_changed;
    delegate.notify_animating_changed = on_animating_changed;
    delegate.notify_cursor_changed = on_cursor_changed;
    delegate.notify_custom_cursors_removed = on_custom_cursors_removed;
    delegate.notify_favicon_changed = on_favicon_changed;
    delegate.notify_history_changed = on_history_changed;
    delegate.notify_traversal_complete = on_traversal_complete;
    delegate.notify_closed = on_closed;
    delegate.notify_crashed = on_crashed;
    delegate.notify_media_session_event = on_media_session_event;
    delegate.notify_fullscreen_state_changed = on_fullscreen_changed;
    delegate.request_navigation = on_request_navigation;
    delegate.request_unload = on_request_unload;
    delegate.request_move_to = on_request_move_to;
    delegate.request_protocol_handler = on_request_protocol_handler;
    delegate.request_resize_to = on_request_resize_to;
    delegate.request_create_new = on_request_create_new;
    delegate.request_permission = on_request_permission;
    delegate.request_authentication = on_request_authentication;
    delegate.show_bluetooth_device_dialog = on_show_bluetooth;
    delegate.show_embedder_control = on_show_embedder_control;
    delegate.hide_embedder_control = on_hide_embedder_control;
    delegate.load_web_resource = on_load_web_resource;
    delegate.show_notification = on_show_notification;
    delegate.show_console_message = on_show_console_message;
    delegate.notify_accessibility_tree_update = on_accessibility_tree_update;
    state->delegate = delegate;

    ServoServoDelegate servo_delegate;
    memset(&servo_delegate, 0, sizeof(servo_delegate));
    servo_delegate.user_data = state;
    servo_delegate.notify_error = on_servo_error;
    servo_delegate.notify_devtools_server_started = on_devtools_started;
    servo_delegate.request_devtools_connection = on_request_devtools_connection;
    servo_delegate.request_devtools_connection_from = on_request_devtools_connection_from;
    servo_delegate.show_devtools_connection_prompt = on_show_devtools_connection_prompt;
    servo_delegate.dismiss_devtools_connection_prompt = on_dismiss_devtools_connection_prompt;
    servo_delegate.load_web_resource = on_servo_load_web_resource;
    servo_delegate.show_notification = on_servo_show_notification;
    servo_delegate.show_console_message = on_servo_show_console_message;
    servo_set_delegate(state->servo, servo_delegate);
}

static void click_at(struct WebView* webview, float x, float y)
{
    (void)servo_webview_notify_mouse_move(webview, x, y);
    CHECK(servo_webview_notify_mouse_button(
              webview, SERVO_MOUSE_BUTTON_ACTION_DOWN, 0, x, y)
        != SERVO_INPUT_EVENT_ID_INVALID);
    CHECK(servo_webview_notify_mouse_button(
              webview, SERVO_MOUSE_BUTTON_ACTION_UP, 0, x, y)
        != SERVO_INPUT_EVENT_ID_INVALID);
}

static void spin_until_flag(struct Servo* servo, const int* flag, int timeout_ms)
{
    for (int elapsed = 0; elapsed < timeout_ms; elapsed += 5) {
        servo_spin_event_loop(servo);
        if (*flag) {
            return;
        }
        test_sleep_ms(5);
    }
}

static void test_delegate_flows(void)
{
    ServoPreferences* preferences = servo_preferences_create();
    CHECK(preferences != NULL);
    servo_preferences_set_bool(preferences, "dom_notification_enabled", true);
    servo_preferences_set_bool(preferences, "dom_permissions_enabled", true);
    servo_preferences_set_bool(preferences, "accessibility_enabled", true);

    delegate_state_t state;
    memset(&state, 0, sizeof(state));
    state.allow_notification = 1;
    state.servo = test_create_servo(preferences);
    init_delegates(&state);

    RenderingContext* context = servo_rendering_context_create_software(400, 300);
    CHECK(context != NULL);
    ServoWebViewBuilder* builder = servo_webview_builder_create(state.servo, context);
    CHECK(builder != NULL);
    servo_webview_builder_set_delegate(builder, state.delegate);
    CHECK(servo_webview_builder_set_url(builder, "https://delegate.test/") == 0);
    struct WebView* webview = servo_webview_builder_build(builder);
    CHECK(webview != NULL);
    state.main_webview = webview;
    servo_webview_set_focused(webview, true);
    char* initial_tree_id = servo_webview_set_accessibility_active(webview, true);
    CHECK(initial_tree_id != NULL);
    free(initial_tree_id);

    // Wait for the intercepted page to load, console log to arrive and
    // accessibility updates to be delivered.
    for (int elapsed = 0; elapsed < 20000; elapsed += 5) {
        servo_spin_event_loop(state.servo);
        if (state.load_complete > 0 && state.console_messages > 0 && state.tree_updates > 0
            && state.screen_geometry_calls > 0 && state.resource_loads > 0) {
            break;
        }
        test_sleep_ms(5);
    }
    CHECK(state.load_complete > 0);
    CHECK(state.resource_loads > 0);
    CHECK(state.main_frame_loads > 0);
    CHECK(state.redirect_loads == 0);
    CHECK(state.console_messages > 0);
    CHECK(strcmp(state.last_console, "delegate-console") == 0);
    CHECK(state.tree_updates > 0);
    CHECK(state.last_accessibility_tree_id[0] != '\0');
    CHECK(state.have_accessibility_node);
    CHECK(state.url_changed > 0);
    CHECK(strncmp(state.last_url, "https://delegate.test/", strlen("https://delegate.test/")) == 0);
    CHECK(state.history_changed > 0);
    CHECK(state.screen_geometry_calls > 0);
    CHECK(state.title_changed > 0);
    CHECK(strcmp(state.last_title, "Delegate Ready") == 0);
    CHECK(servo_forward_accessibility_action(state.servo, state.last_accessibility_tree_id,
              state.accessibility_node_id, SERVO_ACCESSIBILITY_ACTION_CLICK)
        == 0);

    // Notification permission request and notification delivery.
    servo_webview_evaluate_javascript(webview, "void Notification.requestPermission()", NULL, NULL);
    spin_until_flag(state.servo, &state.permission_requests, 5000);
    CHECK(state.permission_requests > 0);
    CHECK(strstr(state.last_permission_origin, "delegate.test") != NULL);
    servo_webview_evaluate_javascript(webview,
        "new Notification('Delegate notice', "
        "{body:'Body text', tag:'delegate-tag', icon:'https://delegate.test/icon.png'});",
        NULL, NULL);
    spin_until_flag(state.servo, &state.notifications, 5000);
    CHECK(state.notifications > 0);
    CHECK(strcmp(state.last_notification_title, "Delegate notice") == 0);
    CHECK(strcmp(state.last_notification_body, "Body text") == 0);
    CHECK(strcmp(state.last_notification_tag, "delegate-tag") == 0);
    CHECK(strstr(state.last_notification_icon, "delegate.test/icon.png") != NULL);

    // Clicking the button triggers an alert SimpleDialog.
    click_at(webview, 50.0f, 130.0f);
    spin_until_flag(state.servo, &state.simple_dialogs, 10000);
    CHECK(state.simple_dialogs > 0);
    CHECK(strcmp(state.last_dialog_message, "Delegate alert") == 0);
    spin_until_flag(state.servo, &state.input_events_handled, 2000);
    CHECK(state.input_events_handled > 0);

    // Clicking the text input triggers an InputMethod embedder control; then
    // clicking outside hides it.
    click_at(webview, 50.0f, 40.0f);
    spin_until_flag(state.servo, &state.ime_controls, 10000);
    CHECK(state.ime_controls > 0);
    CHECK(strcmp(state.last_ime_text, "servo") == 0);
    click_at(webview, 350.0f, 250.0f);
    spin_until_flag(state.servo, &state.hide_controls, 10000);
    CHECK(state.hide_controls > 0);

    // Following the link triggers a navigation request which the delegate
    // allows, loading the second page.
    click_at(webview, 50.0f, 230.0f);
    for (int elapsed = 0; elapsed < 15000; elapsed += 5) {
        servo_spin_event_loop(state.servo);
        if (state.navigation_requests > 0 && state.url_changed > 0
            && strcmp(state.last_url, "https://delegate.test/second") == 0) {
            break;
        }
        test_sleep_ms(5);
    }
    CHECK(state.navigation_requests > 0);
    CHECK(strcmp(state.last_nav_url, "https://delegate.test/second") == 0);
    CHECK(strcmp(state.last_url, "https://delegate.test/second") == 0);
    for (int elapsed = 0; elapsed < 10000; elapsed += 5) {
        servo_spin_event_loop(state.servo);
        if (strcmp(state.last_title, "Second Page") == 0) {
            break;
        }
        test_sleep_ms(5);
    }
    CHECK(strcmp(state.last_title, "Second Page") == 0);

    // window.open triggers request_create_new; the callback builds a child.
    servo_webview_evaluate_javascript(webview, "window.open('https://delegate.test/popup')", NULL, NULL);
    for (int elapsed = 0; elapsed < 10000; elapsed += 5) {
        servo_spin_event_loop(state.servo);
        if (state.create_new_requests > 0 && state.child_webview != NULL) {
            break;
        }
        test_sleep_ms(5);
    }
    CHECK(state.create_new_requests > 0);
    CHECK(state.child_webview != NULL);
    test_spin_ms(state.servo, 300);
    if (state.child_webview != NULL) {
        servo_webview_free(state.child_webview);
        state.child_webview = NULL;
    }

    servo_webview_free(webview);
    state.main_webview = NULL;
    servo_free(state.servo);
    CHECK(state.crashed == 0);
}

int run_c_delegate_functional_tests(void)
{
    printf("running functional delegate tests\n");
    test_delegate_flows();
    printf("PASS: functional delegate tests\n");
    return 0;
}
