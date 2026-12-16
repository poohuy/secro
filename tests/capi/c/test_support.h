/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#ifndef SECRO_TEST_SUPPORT_H
#define SECRO_TEST_SUPPORT_H

#include "servo/servo_capi.h"
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#else
#include <time.h>
#endif

#define CHECK(expr)                                                          \
    do {                                                                     \
        if (!(expr)) {                                                       \
            fprintf(stderr, "%s:%d FAIL: %s\n", __FILE__, __LINE__, #expr);  \
            abort();                                                         \
        }                                                                    \
    } while (0)

static void test_sleep_ms(long period)
{
#ifdef _WIN32
    Sleep((DWORD)period);
#else
    struct timespec delay;
    delay.tv_sec = period / 1000;
    delay.tv_nsec = (period % 1000) * 1000000L;
    nanosleep(&delay, NULL);
#endif
}

static void test_noop_wake_callback(void)
{
}

static struct Servo* test_create_servo(ServoPreferences* preferences)
{
    ServoBuilder* builder = servo_builder_create();
    CHECK(builder != NULL);
    struct ServoEventLoopWaker waker = { test_noop_wake_callback };
    servo_builder_set_event_loop_waker(builder, waker);

    ServoOptions* options = servo_options_create();
    CHECK(options != NULL);
    servo_options_set_multiprocess(options, false);
    servo_options_set_sandbox(options, false);
    servo_builder_set_options(builder, options);
    if (preferences != NULL) {
        servo_builder_set_preferences(builder, preferences);
    }

    struct Servo* servo = servo_builder_build(builder);
    CHECK(servo != NULL);
    return servo;
}

static void test_spin_ms(struct Servo* servo, int total_ms)
{
    for (int elapsed = 0; elapsed < total_ms; elapsed += 5) {
        servo_spin_event_loop(servo);
        test_sleep_ms(5);
    }
}

static int test_spin_until(struct Servo* servo, int* flag, int timeout_ms)
{
    for (int elapsed = 0; elapsed < timeout_ms; elapsed += 5) {
        servo_spin_event_loop(servo);
        if (flag != NULL && *flag) {
            return 1;
        }
        test_sleep_ms(5);
    }
    return flag != NULL && *flag;
}

#endif /* SECRO_TEST_SUPPORT_H */
