/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#include "test_support.h"

typedef struct {
    int called;
    ServoSiteDataError error;
} cookie_callback_state_t;

static void on_cookie_clear_done(ServoSiteDataError error, void* user_data)
{
    cookie_callback_state_t* state = (cookie_callback_state_t*)user_data;
    state->called += 1;
    state->error = error;
}

static void test_string_list_contracts(void)
{
    CHECK(servo_string_list_count(NULL) == 0);
    CHECK(servo_string_list_get(NULL, 0) == NULL);
    servo_string_list_free(NULL);
}

static void test_site_data_contracts(struct Servo* servo)
{
    servo_clear_last_error();
    CHECK(servo_site_data_list(NULL, SERVO_STORAGE_TYPE_COOKIES) == NULL);
    CHECK(servo_last_error() != NULL);
    servo_clear_last_error();
    CHECK(servo_site_data_list(servo, 0xffffffffu) == NULL);
    CHECK(servo_last_error() != NULL && strstr(servo_last_error(), "storage type") != NULL);

    ServoSiteDataListing* listing
        = servo_site_data_list(servo, SERVO_STORAGE_TYPE_COOKIES | SERVO_STORAGE_TYPE_LOCAL);
    CHECK(listing != NULL);
    size_t site_count = servo_site_data_listing_site_count(listing);
    for (size_t i = 0; i < site_count; i++) {
        char* name = servo_site_data_listing_site_name(listing, i);
        CHECK(name != NULL && name[0] != '\0');
        servo_string_free(name);
        CHECK(servo_site_data_listing_site_storage_types(listing, i) != 0);
    }
    CHECK(servo_site_data_listing_site_name(listing, site_count) == NULL);
    CHECK(servo_site_data_listing_site_storage_types(listing, site_count) == 0);

    size_t failure_count = servo_site_data_listing_failure_count(listing);
    for (size_t i = 0; i < failure_count; i++) {
        CHECK(servo_site_data_listing_failure_storage_type(listing, i) != 0);
        ServoStorageProfile profile = servo_site_data_listing_failure_profile(listing, i);
        CHECK(profile >= SERVO_STORAGE_PROFILE_PUBLIC
            && profile <= SERVO_STORAGE_PROFILE_BOTH);
        CHECK(servo_site_data_listing_failure_error(listing, i) != SERVO_SITE_DATA_ERROR_SUCCESS);
    }
    CHECK(servo_site_data_listing_failure_storage_type(listing, failure_count) == 0);
    CHECK(servo_site_data_listing_failure_profile(listing, failure_count)
        == SERVO_STORAGE_PROFILE_PUBLIC);
    CHECK(servo_site_data_listing_failure_error(listing, failure_count)
        == SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);

    CHECK(servo_site_data_listing_site_count(NULL) == 0);
    CHECK(servo_site_data_listing_site_name(NULL, 0) == NULL);
    CHECK(servo_site_data_listing_site_storage_types(NULL, 0) == 0);
    CHECK(servo_site_data_listing_failure_count(NULL) == 0);
    CHECK(servo_site_data_listing_failure_storage_type(NULL, 0) == 0);
    (void)servo_site_data_listing_failure_profile(NULL, 0);
    CHECK(servo_site_data_listing_failure_error(NULL, 0)
        == SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    servo_site_data_listing_free(listing);
    servo_site_data_listing_free(NULL);

    // Clearing with an empty storage mask is a no-op success.
    const char* sites[] = { "example.test" };
    CHECK(servo_site_data_clear(servo, NULL, 0, 0) == 0);
    CHECK(servo_site_data_clear(servo, sites, 1, 0) == 0);
    CHECK(servo_site_data_clear(NULL, sites, 1, 0) == -1);
    CHECK(servo_site_data_clear(servo, NULL, 1, 0) == -1);
    CHECK(servo_site_data_clear(servo, sites, 1, 0xffffffffu) == -1);

    const char* invalid_sites[] = { NULL };
    CHECK(servo_site_data_clear(servo, invalid_sites, 1, 0) == -1);
    const char* non_utf8_sites[] = { "\xff" };
    CHECK(servo_site_data_clear(servo, non_utf8_sites, 1, 0) == -1);

    CHECK(servo_site_data_cookies_for_url(NULL, "https://example.test/", 0) == NULL);
    CHECK(servo_site_data_cookies_for_url(servo, NULL, 0) == NULL);
    CHECK(servo_site_data_cookies_for_url(servo, "\xff", 0) == NULL);
    CHECK(servo_site_data_cookies_for_url(servo, "not a url", 0) == NULL);
    CHECK(servo_site_data_cookies_for_url(servo, "https://example.test/", 99) == NULL);

    ServoStringList* cookies = servo_site_data_cookies_for_url(
        servo, "https://example.test/", SERVO_COOKIE_SOURCE_HTTP);
    CHECK(cookies != NULL);
    size_t cookie_count = servo_string_list_count(cookies);
    for (size_t i = 0; i < cookie_count; i++) {
        const char* cookie = servo_string_list_get(cookies, i);
        CHECK(cookie != NULL);
        CHECK(cookie[0] != '\0');
    }
    CHECK(servo_string_list_get(cookies, cookie_count) == NULL);
    servo_string_list_free(cookies);

    CHECK(servo_site_data_set_cookie(NULL, "https://example.test/", "a=b") ==
        SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    CHECK(servo_site_data_set_cookie(servo, NULL, "a=b") ==
        SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    CHECK(servo_site_data_set_cookie(servo, "not a url", "a=b") ==
        SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    CHECK(servo_site_data_set_cookie(servo, "https://example.test/", NULL) ==
        SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    CHECK(servo_site_data_set_cookie(servo, "https://example.test/", "not-a-cookie") ==
        SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    CHECK(servo_site_data_set_cookie(servo, "\xff", "a=b") ==
        SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    CHECK(servo_site_data_set_cookie(servo, "https://example.test/", "a=b; Path=/") ==
        SERVO_SITE_DATA_ERROR_SUCCESS);
    test_spin_ms(servo, 100);
    cookies = servo_site_data_cookies_for_url(
        servo, "https://example.test/", SERVO_COOKIE_SOURCE_HTTP);
    CHECK(cookies != NULL);
    CHECK(servo_string_list_count(cookies) == 1);
    CHECK(strcmp(servo_string_list_get(cookies, 0), "a=b") == 0);
    servo_string_list_free(cookies);

    CHECK(servo_site_data_clear_cookies(NULL) == SERVO_SITE_DATA_ERROR_INVALID_ARGUMENT);
    servo_clear_last_error();
    ServoSiteDataError clear_sync = servo_site_data_clear_cookies(servo);
    if (clear_sync != SERVO_SITE_DATA_ERROR_SUCCESS) {
        CHECK(servo_last_error() != NULL);
    } else {
        CHECK(servo_last_error() == NULL);
    }

    cookie_callback_state_t async_state = { 0, SERVO_SITE_DATA_ERROR_SUCCESS };
    CHECK(servo_site_data_clear_cookies_async(
              NULL, on_cookie_clear_done, &async_state)
        == -1);
    CHECK(servo_site_data_clear_cookies_async(
              servo, on_cookie_clear_done, &async_state)
        == 0);
    cookie_callback_state_t session_state = { 0, SERVO_SITE_DATA_ERROR_SUCCESS };
    CHECK(servo_site_data_clear_session_cookies_async(
              NULL, on_cookie_clear_done, &session_state)
        == -1);
    CHECK(servo_site_data_clear_session_cookies_async(
              servo, on_cookie_clear_done, &session_state)
        == 0);
    CHECK(test_spin_until(servo, &async_state.called, 5000));
    CHECK(async_state.called == 1);
    CHECK(async_state.error == SERVO_SITE_DATA_ERROR_SUCCESS);
    CHECK(test_spin_until(servo, &session_state.called, 5000));
    CHECK(session_state.called == 1);
    CHECK(session_state.error == SERVO_SITE_DATA_ERROR_SUCCESS);

    // Scheduling with a NULL callback is allowed.
    CHECK(servo_site_data_clear_cookies_async(servo, NULL, NULL) == 0);
    CHECK(servo_site_data_clear_session_cookies_async(servo, NULL, NULL) == 0);
    test_spin_ms(servo, 100);
}

static void test_network_contracts(struct Servo* servo)
{
    CHECK(servo_network_set_online_state(NULL, true) == -1);
    CHECK(servo_network_set_online_state(servo, true) == 0);
    CHECK(servo_network_clear_cache(NULL) == -1);
    CHECK(servo_network_store_http_cache_to_disk(NULL) == -1);

    CHECK(servo_network_cache_entries(NULL) == NULL);
    ServoStringList* entries = servo_network_cache_entries(servo);
    CHECK(entries != NULL);
    size_t count = servo_string_list_count(entries);
    for (size_t i = 0; i < count; i++) {
        CHECK(servo_string_list_get(entries, i) != NULL);
    }
    servo_string_list_free(entries);

    CHECK(servo_network_clear_cache(servo) == 0);
    CHECK(servo_network_set_online_state(servo, false) == 0);
    CHECK(servo_network_store_http_cache_to_disk(servo) == 0);
}

static void test_memory_report_contracts(struct Servo* servo)
{
    CHECK(servo_create_memory_report(NULL) == NULL);
    CHECK(servo_memory_report_result_entry_count(NULL) == 0);
    CHECK(servo_memory_report_result_entry_pid(NULL, 0) == 0);
    CHECK(!servo_memory_report_result_entry_is_main_process(NULL, 0));
    (void)servo_memory_report_result_entry_kind(NULL, 0);
    CHECK(servo_memory_report_result_entry_size(NULL, 0) == 0);
    CHECK(servo_memory_report_result_entry_path(NULL, 0) == NULL);
    servo_memory_report_result_free(NULL);

    ServoMemoryReportResult* result = servo_create_memory_report(servo);
    CHECK(result != NULL);
    size_t count = servo_memory_report_result_entry_count(result);
    for (size_t i = 0; i < count && i < 8; i++) {
        (void)servo_memory_report_result_entry_pid(result, i);
        (void)servo_memory_report_result_entry_is_main_process(result, i);
        ServoMemoryReportKind kind = servo_memory_report_result_entry_kind(result, i);
        CHECK(kind >= SERVO_MEMORY_REPORT_KIND_EXPLICIT_JEMALLOC_HEAP_SIZE
            && kind <= SERVO_MEMORY_REPORT_KIND_NON_EXPLICIT_SIZE);
        (void)servo_memory_report_result_entry_size(result, i);
        char* path = servo_memory_report_result_entry_path(result, i);
        CHECK(path != NULL);
        CHECK(path[0] != '\0');
        servo_string_free(path);
    }
    CHECK(servo_memory_report_result_entry_pid(result, count) == 0);
    CHECK(!servo_memory_report_result_entry_is_main_process(result, count));
    CHECK(servo_memory_report_result_entry_size(result, count) == 0);
    CHECK(servo_memory_report_result_entry_path(result, count) == NULL);
    servo_memory_report_result_free(result);
}

int run_c_manager_tests(void)
{
    printf("running site data, network and memory report tests\n");
    test_string_list_contracts();
    struct Servo* servo = test_create_servo(NULL);
    test_site_data_contracts(servo);
    test_network_contracts(servo);
    test_memory_report_contracts(servo);
    servo_free(servo);
    printf("PASS: site data, network and memory report tests\n");
    return 0;
}
