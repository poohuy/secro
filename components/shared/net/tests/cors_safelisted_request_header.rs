/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#[test]
fn cors_content_type_checks_the_entire_field_and_the_mime_essence() {
    use net_traits::request::is_cors_safelisted_request_header;

    for (value, allowed) in [
        (&b"Text/Plain;ignored"[..], true),
        (b"multipart/form-data; boundary=abc", true),
        (b"application/x-www-form-urlencoded; p=\xff", true),
        (b"text/plain, application/json", false),
        (b"application/json; type=text/plain", false),
        (b"text/plain; p=\x7f", false),
    ] {
        assert_eq!(
            is_cors_safelisted_request_header("content-type", value),
            allowed
        );
    }
    let mut value = Vec::from(b"text/plain;");
    value.resize(128, b'x');
    assert!(is_cors_safelisted_request_header("content-type", &value));
    value.push(b'x');
    assert!(!is_cors_safelisted_request_header("content-type", &value));
}

#[test]
fn test_is_cors_safelisted_request_range() {
    use net_traits::request::is_cors_safelisted_request_range;

    assert!(is_cors_safelisted_request_range(b"bytes=100-200"));
    assert!(is_cors_safelisted_request_range(b"bytes=200-"));
    assert!(!is_cors_safelisted_request_range(b"bytes=abc-def"));
    assert!(!is_cors_safelisted_request_range(b""));
    for invalid in [
        "bytes=2",
        "bytes=-5",
        "bytes=2-1",
        "bytes=0-1-2",
        "bytes=+0-",
        "bytes=1- ",
        " bytes=0-1",
    ] {
        assert!(
            !is_cors_safelisted_request_range(invalid.as_bytes()),
            "{invalid}"
        );
    }
    for valid in [
        "bytes=000-0",
        "bytes=00-0000",
        "bytes=18446744073709551616-18446744073709551617",
    ] {
        assert!(
            is_cors_safelisted_request_range(valid.as_bytes()),
            "{valid}"
        );
    }
}
