/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include "test_support.h"

static void test_null_and_invalid_window_contexts(void)
{
    ServoRawDisplayHandle display = { 0 };
    ServoRawWindowHandle window = { 0 };
    display.kind = SERVO_DISPLAY_HANDLE_KIND_APP_KIT;
    window.kind = SERVO_WINDOW_HANDLE_KIND_APP_KIT;

    // NULL handle contract for every window rendering entry point.
    servo_window_rendering_context_free(NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_as_rendering_context(NULL) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "as_rendering_context") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_take_window(NULL) == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "take_window") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_set_window(NULL, window, 10, 10) == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "set_window") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create_offscreen(NULL, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "create_offscreen") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 0, 10) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "1x1") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 0) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "1x1") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 2147483648u, 10) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "32-bit") != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 2147483648u) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "32-bit") != NULL);

    // Unknown handle kinds are rejected before touching raw-window-handle.
    display.kind = 999;
    window.kind = SERVO_WINDOW_HANDLE_KIND_APP_KIT;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "display handle kind") != NULL);

    display.kind = SERVO_DISPLAY_HANDLE_KIND_WINDOWS;
    window.kind = 999;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "window handle kind") != NULL);

    // Missing native pointers for pointer-based raw handles are rejected.
    display.kind = SERVO_DISPLAY_HANDLE_KIND_APP_KIT;
    window.kind = SERVO_WINDOW_HANDLE_KIND_APP_KIT;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "pointer") != NULL);

    // The refresh-driver variant validates the same inputs and requires a
    // non-null driver.
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create_with_refresh_driver(
              display, window, 10, 10, NULL)
        == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "refresh driver") != NULL);

    ServoRefreshDriver* driver = servo_refresh_driver_create(NULL, NULL);
    CHECK(driver != NULL);
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create_with_refresh_driver(
              display, window, 10, 10, driver)
        == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "pointer") != NULL);

    display.kind = SERVO_DISPLAY_HANDLE_KIND_WINDOWS;
    window.kind = SERVO_WINDOW_HANDLE_KIND_XCB;
    window.value = 0;
    window.value2 = 0;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create_with_refresh_driver(
              display, window, 10, 10, driver)
        == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "XCB window") != NULL);

    window.kind = SERVO_WINDOW_HANDLE_KIND_WIN32;
    window.value = 0;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL
        && strstr(servo_last_error(), "Win32 HWND") != NULL);

    // Integer window identifiers that do not fit in 32 bits are rejected
    // instead of being silently truncated.
    display.kind = SERVO_DISPLAY_HANDLE_KIND_DRM;
    window.kind = SERVO_WINDOW_HANDLE_KIND_DRM;
    window.value = 4294967296ull;
    window.value2 = 0;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "DRM plane") != NULL);

    display.kind = SERVO_DISPLAY_HANDLE_KIND_WEB;
    window.kind = SERVO_WINDOW_HANDLE_KIND_WEB;
    window.value = 4294967296ull;
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_create(display, window, 10, 10) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "Web window") != NULL);

    // set_window validates the size and raw window handle before touching a
    // live context; a null context is rejected before either check.
    servo_clear_last_error();
    CHECK(servo_window_rendering_context_set_window(NULL, window, 0, 0) == -1);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "null context") != NULL);

    servo_refresh_driver_free(driver);
}

static void test_software_rendering_context_roundtrip(void)
{
    RenderingContext* context = servo_rendering_context_create_software(16, 16);
    CHECK(context != NULL);
    servo_rendering_context_free(context);

    ServoRefreshDriver* driver = servo_refresh_driver_create(NULL, NULL);
    CHECK(driver != NULL);
    RenderingContext* driven_context
        = servo_rendering_context_create_software_with_refresh_driver(16, 16, driver);
    CHECK(driven_context != NULL);
    servo_rendering_context_free(driven_context);
    servo_refresh_driver_free(driver);
}

int run_c_window_rendering_tests(void)
{
    printf("running window rendering context contract tests\n");
    test_null_and_invalid_window_contexts();
    test_software_rendering_context_roundtrip();
    printf("PASS: window rendering context contracts\n");
    return 0;
}
