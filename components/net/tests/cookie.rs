/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::time::{Duration, SystemTime};

use net::cookie::ServoCookie;
use net::cookie_storage::CookieStorage;
use net_traits::CookieSource;
use servo_url::ServoUrl;
use time::macros::datetime;

#[test]
fn test_domain_match() {
    assert!(ServoCookie::domain_match("foo.com", "foo.com"));
    assert!(ServoCookie::domain_match("bar.foo.com", "foo.com"));
    assert!(ServoCookie::domain_match("baz.bar.foo.com", "foo.com"));

    assert!(!ServoCookie::domain_match("bar.foo.com", "bar.com"));
    assert!(!ServoCookie::domain_match("bar.com", "baz.bar.com"));
    assert!(!ServoCookie::domain_match("foo.com", "bar.com"));

    assert!(!ServoCookie::domain_match("bar.com", "bbar.com"));

    assert!(ServoCookie::domain_match("FOO.com", "foo.com"));
    assert!(ServoCookie::domain_match("foo.com", "FOO.COM"));
    assert!(ServoCookie::domain_match("BAR.foo.com", "foo.com"));
    assert!(ServoCookie::domain_match("bar.FOO.com", "FOO.COM"));
    assert!(!ServoCookie::domain_match("bar.foo.com", "BAR.COM"));
    assert!(!ServoCookie::domain_match("foo.com", "BAR.COM"));
    assert!(!ServoCookie::domain_match("bar.com", "BBAR.COM"));

    assert!(ServoCookie::domain_match("235.132.2.3", "235.132.2.3"));
    assert!(!ServoCookie::domain_match("235.132.2.3", "1.1.1.1"));
    assert!(!ServoCookie::domain_match("235.132.2.3", ".2.3"));
}

#[test]
fn test_path_match() {
    assert!(ServoCookie::path_match("/", "/"));
    assert!(ServoCookie::path_match("/index.html", "/"));
    assert!(ServoCookie::path_match("/w/index.html", "/"));
    assert!(ServoCookie::path_match("/w/index.html", "/w/index.html"));
    assert!(ServoCookie::path_match("/w/index.html", "/w/"));
    assert!(ServoCookie::path_match("/w/index.html", "/w"));

    assert!(!ServoCookie::path_match("/", "/w/"));
    assert!(!ServoCookie::path_match("/a", "/w/"));
    assert!(!ServoCookie::path_match("/", "/w"));
    assert!(!ServoCookie::path_match("/w/index.html", "/w/index"));
    assert!(!ServoCookie::path_match("/windex.html", "/w/"));
    assert!(!ServoCookie::path_match("/windex.html", "/w"));
}

#[test]
fn cookie_domains_are_canonical_and_host_only_identity_is_distinct() {
    let root = ServoUrl::parse("https://example.co.uk/").unwrap();
    let child = ServoUrl::parse("https://shop.example.co.uk/").unwrap();
    let mut jar = CookieStorage::new(10);
    for source in [CookieSource::HTTP, CookieSource::NonHTTP] {
        assert!(ServoCookie::from_cookie_string("x=1; Domain=CO.UK", &child, source).is_none());
        assert!(ServoCookie::from_cookie_string("x=1; Domain=é.co.uk", &child, source).is_none());
    }
    let suffix = ServoUrl::parse("https://co.uk/").unwrap();
    assert!(
        ServoCookie::from_cookie_string("x=1; Domain=CO.UK", &suffix, CookieSource::HTTP)
            .unwrap()
            .host_only
    );
    add_cookie_to_storage(&mut jar, &root, "id=root; Path=/; HttpOnly");
    add_cookie_to_storage(&mut jar, &child, "id=shared; Domain=.EXAMPLE.Co.UK; Path=/");
    assert_eq!(
        jar.cookies_for_url(&root, CookieSource::NonHTTP).as_deref(),
        Some("id=shared")
    );
    assert_eq!(
        jar.cookies_for_url(&child, CookieSource::HTTP).as_deref(),
        Some("id=shared")
    );
    let replacement = ServoCookie::from_cookie_string(
        "id=updated; Domain=Example.Co.Uk; Path=/",
        &child,
        CookieSource::NonHTTP,
    )
    .unwrap();
    assert!(jar.push(replacement, &child, CookieSource::NonHTTP));
    assert_eq!(
        jar.cookies_for_url(&root, CookieSource::HTTP).as_deref(),
        Some("id=root; id=updated")
    );
    add_cookie_to_storage(
        &mut jar,
        &child,
        "id=; Domain=example.co.uk; Path=/; Max-Age=0",
    );
    assert_eq!(
        jar.cookies_for_url(&root, CookieSource::HTTP).as_deref(),
        Some("id=root")
    );
    assert_eq!(jar.cookies_for_url(&child, CookieSource::HTTP), None);
}

#[test]
fn test_default_path() {
    assert_eq!(ServoCookie::default_path("/foo/bar/baz/"), "/foo/bar/baz");
    assert_eq!(ServoCookie::default_path("/foo/bar/baz"), "/foo/bar");
    assert_eq!(ServoCookie::default_path("/foo/"), "/foo");
    assert_eq!(ServoCookie::default_path("/foo"), "/");
    assert_eq!(ServoCookie::default_path("/"), "/");
    assert_eq!(ServoCookie::default_path(""), "/");
    assert_eq!(ServoCookie::default_path("foo"), "/");
}

#[test]
fn fn_cookie_constructor() {
    use net_traits::CookieSource;

    let url = &ServoUrl::parse("http://example.com/foo").unwrap();

    let gov_url = &ServoUrl::parse("http://gov.ac/foo").unwrap();
    // cookie name/value test
    assert!(cookie::Cookie::parse(" baz ").is_err());
    assert!(cookie::Cookie::parse(" = bar  ").is_err());
    assert!(cookie::Cookie::parse(" baz = ").is_ok());

    // cookie domains test
    let cookie = cookie::Cookie::parse(" baz = bar; Domain =  ").unwrap();
    assert!(ServoCookie::new_wrapped(cookie.clone(), url, CookieSource::HTTP).is_some());
    let cookie = ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).unwrap();
    assert_eq!(&**cookie.cookie.domain().as_ref().unwrap(), "example.com");

    // cookie public domains test
    let cookie = cookie::Cookie::parse(" baz = bar; Domain =  gov.ac").unwrap();
    assert!(ServoCookie::new_wrapped(cookie.clone(), url, CookieSource::HTTP).is_none());
    assert!(ServoCookie::new_wrapped(cookie, gov_url, CookieSource::HTTP).is_some());

    // cookie domain matching test
    let cookie = cookie::Cookie::parse(" baz = bar ; Secure; Domain = bazample.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let cookie = cookie::Cookie::parse(" baz = bar ; Secure; Path = /foo/bar/").unwrap();
    assert!(
        ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none(),
        "Cookie with \"Secure\" attribute from non-secure source should be rejected"
    );

    let cookie = cookie::Cookie::parse(" baz = bar ; HttpOnly").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::NonHTTP).is_none());

    let secure_url = &ServoUrl::parse("https://example.com/foo").unwrap();
    let cookie = cookie::Cookie::parse(" baz = bar ; Secure; Path = /foo/bar/").unwrap();
    let cookie = ServoCookie::new_wrapped(cookie, secure_url, CookieSource::HTTP).unwrap();
    assert_eq!(cookie.cookie.value(), "bar");
    assert_eq!(cookie.cookie.name(), "baz");
    assert!(cookie.cookie.secure().unwrap_or(false));
    assert_eq!(&cookie.cookie.path().as_ref().unwrap()[..], "/foo/bar/");
    assert_eq!(&cookie.cookie.domain().as_ref().unwrap()[..], "example.com");
    assert!(cookie.host_only);

    let u = &ServoUrl::parse("http://example.com/foobar").unwrap();
    let cookie = cookie::Cookie::parse("foobar=value;path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, u, CookieSource::HTTP).is_some());

    let cookie = cookie::Cookie::parse("foo=bar; max-age=99999999999999999999999999999").unwrap();
    let cookie = ServoCookie::new_wrapped(cookie, u, CookieSource::HTTP).unwrap();
    assert!(
        cookie
            .expiry_time
            .is_some_and(|exp| exp < SystemTime::now() + Duration::from_secs(401 * 24 * 60 * 60))
    );
}

#[test]
fn cookies_require_their_declared_security_context() {
    let https = ServoUrl::parse("https://example.com/").unwrap();
    let http = ServoUrl::parse("http://example.com/").unwrap();
    for source in [CookieSource::HTTP, CookieSource::NonHTTP] {
        for (value, url, accepted) in [
            ("a=b; SameSite=None", &https, false),
            ("a=b; SameSite=None; Secure", &https, true),
            ("a=b; SameSite=None; Secure", &http, false),
            ("a=b; SameSite=Lax", &http, true),
            ("a=b; Partitioned; Secure", &https, false),
            ("a=b; Partitioned", &http, false),
        ] {
            assert_eq!(
                ServoCookie::from_cookie_string(value, url, source).is_some(),
                accepted
            );
        }
        let hostless = ServoUrl::parse("file:///example").unwrap();
        assert!(ServoCookie::from_cookie_string("a=b", &hostless, source).is_none());
    }
}

#[test]
fn stored_cookies_respect_octet_limits_and_control_character_rules() {
    let url = ServoUrl::parse("https://example.com/").expect("cookie origin");
    for source in [CookieSource::HTTP, CookieSource::NonHTTP] {
        // A two-byte UTF-8 name leaves exactly 4094 octets for the value.
        for (size, valid) in [(4094, true), (4095, false)] {
            let value = "x".repeat(size);
            let text = format!("ñ={value}; Path=/; Secure");
            assert_eq!(
                ServoCookie::from_cookie_string(&text, &url, source).is_some(),
                valid
            );
            let structured = cookie::Cookie::new("ñ", value);
            assert_eq!(
                ServoCookie::new_wrapped(structured, &url, source).is_some(),
                valid
            );
        }
        assert!(ServoCookie::from_cookie_string("id=v; note=x\u{7f}", &url, source).is_none());
        assert!(ServoCookie::from_cookie_string("id=v;\tPath=/", &url, source).is_some());
        let structured = cookie::Cookie::new("id", "a\u{1f}b");
        assert!(ServoCookie::new_wrapped(structured, &url, source).is_none());
        let expired = cookie::Cookie::build(("id", "expired"))
            .max_age(time::Duration::MIN)
            .build();
        let mut jar = CookieStorage::new(3);
        let expired = ServoCookie::new_wrapped(expired, &url, source).expect("expired cookie");
        assert!(jar.push(expired, &url, source));
        assert!(jar.cookie_site_descriptors().is_empty());
    }
}

#[test]
fn cookie_attributes_use_octet_limits_and_keep_the_name_separate_from_expiry() {
    let url = ServoUrl::parse("https://sub.example.com/dir/page").unwrap();
    let parse =
        |value: &str| ServoCookie::from_cookie_string(value, &url, CookieSource::HTTP).unwrap();
    assert!(!parse("expires=Wed, 09 Jun 2038 10:18:14 GMT").persistent);
    let expires = parse("n=v; Expires=Wed, 09 Jun 2021 10:18:14 GMT; Expires=invalid");
    assert!(expires.expiry_time.unwrap() < SystemTime::now());
    let boundary = format!("/a{}", "é".repeat(511));
    assert_eq!(boundary.len(), 1024);
    assert_eq!(
        parse(&format!("n=v; Path={boundary}")).cookie.path(),
        Some(boundary.as_str())
    );
    let longer = format!("{boundary}x");
    for attrs in [
        format!("Path=/ok; Path={longer}"),
        format!("Path={longer}; Path=/ok"),
    ] {
        assert_eq!(parse(&format!("n=v; {attrs}")).cookie.path(), Some("/ok"));
    }
    assert_eq!(
        parse(&format!("n=v; Path={longer}")).cookie.path(),
        Some("/dir")
    );
    let long_domain = "z".repeat(1025);
    let cookie = parse(&format!("n=v; Domain=example.com; Domain={long_domain}"));
    assert!(!cookie.host_only);
    assert_eq!(cookie.cookie.domain(), Some("example.com"));
}

#[test]
fn protected_cookie_prefixes_require_their_original_attributes() {
    let https = ServoUrl::parse("https://example.com/").unwrap();
    for (header, accepted_http) in [
        ("__Http-id=v; Secure; HttpOnly", true),
        ("__Http-id=v; HttpOnly", false),
        ("__hTtP-id=v; Secure", false),
        ("__Host-Http-id=v; Secure; HttpOnly; Path=/", true),
        ("__Host-Http-id=v; Secure; Path=/", false),
        (
            "__Host-Http-id=v; HttpOnly; Secure; Domain=example.com; Path=/",
            false,
        ),
        ("__Host-Http-id=v; HttpOnly; Secure; Path=/nested", false),
        ("__Host-id=v; Secure; Path=", false),
        ("__Host-id=v; Secure; Path=relative", false),
    ] {
        assert_eq!(
            ServoCookie::from_cookie_string(header, &https, CookieSource::HTTP).is_some(),
            accepted_http,
            "{header}"
        );
        assert!(
            ServoCookie::from_cookie_string(header, &https, CookieSource::NonHTTP).is_none(),
            "{header}"
        );
    }
}

#[test]
fn test_cookie_secure_prefix() {
    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_some());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_some());
}

#[test]
fn test_cookie_host_prefix() {
    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Domain=example.com; Path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie =
        cookie::Cookie::parse("__Host-SID=12345; Secure; Domain=example.com; Path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_some());
}

fn delay_to_ensure_different_timestamp() {
    use std::thread;
    use std::time::Duration;

    // time::now()'s resolution on some platforms isn't granular enought to ensure
    // that two back-to-back calls to Cookie::new_wrapped generate different timestamps .
    thread::sleep(Duration::from_millis(500));
}

#[test]
fn test_sort_order() {
    use std::cmp::Ordering;

    let url = &ServoUrl::parse("http://example.com/foo").unwrap();
    let a_wrapped = cookie::Cookie::parse("baz=bar; Path=/foo/bar/").unwrap();
    let a = ServoCookie::new_wrapped(a_wrapped.clone(), url, CookieSource::HTTP).unwrap();
    delay_to_ensure_different_timestamp();
    let a_prime = ServoCookie::new_wrapped(a_wrapped, url, CookieSource::HTTP).unwrap();
    let b = cookie::Cookie::parse("baz=bar;Path=/foo/bar/baz/").unwrap();
    let b = ServoCookie::new_wrapped(b, url, CookieSource::HTTP).unwrap();

    assert!(b.cookie.path().as_ref().unwrap().len() > a.cookie.path().as_ref().unwrap().len());
    assert_eq!(CookieStorage::cookie_comparator(&a, &b), Ordering::Greater);
    assert_eq!(CookieStorage::cookie_comparator(&b, &a), Ordering::Less);
    assert_eq!(
        CookieStorage::cookie_comparator(&a, &a_prime),
        Ordering::Less
    );
    assert_eq!(
        CookieStorage::cookie_comparator(&a_prime, &a),
        Ordering::Greater
    );
    assert_eq!(CookieStorage::cookie_comparator(&a, &a), Ordering::Equal);
}

fn add_cookie_to_storage(storage: &mut CookieStorage, url: &ServoUrl, cookie_str: &str) {
    let source = CookieSource::HTTP;
    let cookie = cookie::Cookie::parse(cookie_str.to_owned()).unwrap();
    let cookie = ServoCookie::new_wrapped(cookie, url, source).unwrap();
    storage.push(cookie, url, source);
}

fn assert_ip_cookie_bucket_collision_eviction(ip_a: &str, ip_b: &str) {
    let mut storage = CookieStorage::new(5);
    let ip_a = ServoUrl::parse(ip_a).unwrap();
    let ip_b = ServoUrl::parse(ip_b).unwrap();
    let source = CookieSource::HTTP;

    for i in 1..=3 {
        add_cookie_to_storage(&mut storage, &ip_a, &format!("a{i}=val{i}"));
    }

    for i in 1..=5 {
        add_cookie_to_storage(&mut storage, &ip_b, &format!("b{i}=val{i}"));
    }

    let cookies_a = storage.cookies_for_url(&ip_a, source).unwrap();
    assert_eq!(cookies_a.split("; ").count(), 3);
    for i in 1..=3 {
        assert!(cookies_a.contains(&format!("a{i}=val{i}")));
    }
}

#[test]
fn test_ip_cookie_bucket_collision_eviction() {
    assert_ip_cookie_bucket_collision_eviction("http://192.168.0.1/path", "http://10.0.0.1/path");
    assert_ip_cookie_bucket_collision_eviction(
        "http://[2001:db8::1]/path",
        "http://[2001:db8::2]/path",
    );
}

#[test]
fn test_insecure_cookies_cannot_evict_secure_cookie() {
    let mut storage = CookieStorage::new(5);
    let secure_url = ServoUrl::parse("https://home.example.org:8888/cookie-parser?0001").unwrap();
    let source = CookieSource::HTTP;
    for header in [
        "foo=bar; Secure; Domain=home.example.org",
        "foo2=bar; Secure; Domain=.example.org",
        "foo3=bar; Secure; Path=/foo",
        "foo4=bar; Secure; Path=/foo/bar",
    ] {
        let bare_cookie = cookie::Cookie::parse(header).unwrap();
        let cookie = ServoCookie::new_wrapped(bare_cookie, &secure_url, source).unwrap();
        storage.push(cookie, &secure_url, source);
    }

    let insecure_url = ServoUrl::parse("http://home.example.org:8888/cookie-parser?0001").unwrap();

    add_cookie_to_storage(
        &mut storage,
        &insecure_url,
        "foo=value; Domain=home.example.org",
    );
    add_cookie_to_storage(
        &mut storage,
        &insecure_url,
        "foo2=value; Domain=.example.org",
    );
    add_cookie_to_storage(&mut storage, &insecure_url, "foo3=value; Path=/foo/bar");
    add_cookie_to_storage(&mut storage, &insecure_url, "foo4=value; Path=/foo");

    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&secure_url, source).unwrap(),
        "foo=bar; foo2=bar"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo3=bar; foo4=value; foo=bar; foo2=bar"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/bar/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo4=bar; foo3=bar; foo4=value; foo=bar; foo2=bar"
    );
}

#[test]
fn test_secure_cookies_eviction() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://home.example.org:8888/cookie-parser?0001").unwrap();
    let source = CookieSource::HTTP;
    for header in [
        "foo=bar; Secure; Domain=home.example.org",
        "foo2=bar; Secure; Domain=.example.org",
        "foo3=bar; Secure; Path=/foo",
        "foo4=bar; Secure; Path=/foo/bar",
    ] {
        let bare_cookie = cookie::Cookie::parse(header).unwrap();
        let cookie = ServoCookie::new_wrapped(bare_cookie, &url, source).unwrap();
        storage.push(cookie, &url, source);
    }

    add_cookie_to_storage(&mut storage, &url, "foo=value; Domain=home.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo2=value; Domain=.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo3=value; Path=/foo/bar");
    add_cookie_to_storage(&mut storage, &url, "foo4=value; Path=/foo");

    let source = CookieSource::HTTP;
    assert_eq!(storage.cookies_for_url(&url, source).unwrap(), "foo2=value");

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo3=bar; foo4=value; foo2=value"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/bar/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo4=bar; foo3=value; foo3=bar; foo4=value; foo2=value"
    );
}

#[test]
fn test_secure_cookies_eviction_non_http_source() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://home.example.org:8888/cookie-parser?0001").unwrap();
    let source = CookieSource::NonHTTP;
    for header in [
        "foo=bar; Secure; Domain=home.example.org",
        "foo2=bar; Secure; Domain=.example.org",
        "foo3=bar; Secure; Path=/foo",
        "foo4=bar; Secure; Path=/foo/bar",
    ] {
        let bare_cookie = cookie::Cookie::parse(header).unwrap();
        let cookie = ServoCookie::new_wrapped(bare_cookie, &url, source).unwrap();
        storage.push(cookie, &url, source);
    }

    add_cookie_to_storage(&mut storage, &url, "foo=value; Domain=home.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo2=value; Domain=.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo3=value; Path=/foo/bar");
    add_cookie_to_storage(&mut storage, &url, "foo4=value; Path=/foo");

    let source = CookieSource::HTTP;
    assert_eq!(storage.cookies_for_url(&url, source).unwrap(), "foo2=value");

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo3=bar; foo4=value; foo2=value"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/bar/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo4=bar; foo3=value; foo3=bar; foo4=value; foo2=value"
    );
}

fn add_retrieve_cookies(
    set_location: &str,
    set_cookies: &[String],
    final_location: &str,
) -> String {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse(set_location).unwrap();
    let source = CookieSource::HTTP;

    // Add all cookies to the store
    for str_cookie in set_cookies {
        let cookie = ServoCookie::from_cookie_string(str_cookie, &url, source).unwrap();
        storage.push(cookie, &url, source);
    }

    // Get cookies for the test location
    let url = ServoUrl::parse(final_location).unwrap();
    storage.cookies_for_url(&url, source).unwrap_or_default()
}

#[test]
fn test_cookie_eviction_expired() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!(
            "extra{}=bar; Secure; expires=Sun, 18-Apr-2000 21:06:29 GMT",
            i
        );
        vec.push(st);
    }
    vec.push("foo=bar; Secure; expires=Sun, 18-Apr-2127 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(&r, "foo=bar");
}

#[test]
fn test_cookie_eviction_all_secure_one_nonsecure() {
    let mut vec = Vec::new();
    for i in 1..5 {
        let st = format!(
            "extra{}=bar; Secure; expires=Sun, 18-Apr-2126 21:06:29 GMT",
            i
        );
        vec.push(st);
    }
    vec.push("foo=bar; expires=Sun, 18-Apr-2126 21:06:29 GMT".to_owned());
    vec.push("foo2=bar; Secure; expires=Sun, 18-Apr-2128 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra1=bar; extra2=bar; extra3=bar; extra4=bar; foo2=bar"
    );
}

#[test]
fn test_cookie_eviction_all_secure_new_nonsecure() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!(
            "extra{}=bar; Secure; expires=Sun, 18-Apr-2126 21:06:29 GMT",
            i
        );
        vec.push(st);
    }
    vec.push("foo=bar; expires=Sun, 18-Apr-2177 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra1=bar; extra2=bar; extra3=bar; extra4=bar; extra5=bar"
    );
}

#[test]
fn test_cookie_eviction_all_nonsecure_new_secure() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!("extra{}=bar; expires=Sun, 18-Apr-2126 21:06:29 GMT", i);
        vec.push(st);
    }
    vec.push("foo=bar; Secure; expires=Sun, 18-Apr-2177 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra2=bar; extra3=bar; extra4=bar; extra5=bar; foo=bar"
    );
}

#[test]
fn test_cookie_eviction_all_nonsecure_new_nonsecure() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!("extra{}=bar; expires=Sun, 18-Apr-2126 21:06:29 GMT", i);
        vec.push(st);
    }
    vec.push("foo=bar; expires=Sun, 18-Apr-2177 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra2=bar; extra3=bar; extra4=bar; extra5=bar; foo=bar"
    );
}

#[test]
fn test_parse_date() {
    assert_eq!(
        ServoCookie::parse_date("26 Jun 2024 15:35:10 GMT"), // without day of week
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26-Jun-2024 15:35:10 GMT"), // dashed
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26 Jun 2024 15:35:10"), // no GMT
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26 Jun 24 15:35:10 GMT"), // 2-digit year
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26 jun 2024 15:35:10 gmt"), // Lowercase
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
}

#[test]
fn test_clear_storage_for_url_expires_matching_cookies() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("foo=bar")
    );

    storage.clear_storage(Some(&url));

    storage.remove_expired_cookies_for_url(&url);
    assert_eq!(storage.cookies_for_url(&url, source), None);
}

#[test]
fn empty_cookie_lookups_and_deletions_leave_no_site_record() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://unused.example/").unwrap();
    assert_eq!(storage.cookies_for_url(&url, CookieSource::HTTP), None);
    assert!(storage.query_cookies(&url, None, false).is_empty());
    assert!(storage.cookie_site_descriptors().is_empty());
    add_cookie_to_storage(&mut storage, &url, "cart=; Max-Age=0");
    assert!(storage.cookie_site_descriptors().is_empty());
    add_cookie_to_storage(&mut storage, &url, "cart=item");
    assert_eq!(storage.cookie_site_descriptors().len(), 1);
    add_cookie_to_storage(&mut storage, &url, "cart=; Max-Age=0");
    assert!(storage.cookie_site_descriptors().is_empty());
}

#[test]
fn test_clear_storage_without_url_clears_everything() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();
    let other_url = ServoUrl::parse("http://example.org/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &other_url, "baz=qux");

    storage.clear_storage(None);

    assert!(storage.cookie_site_descriptors().is_empty());
    assert_eq!(storage.cookies_for_url(&url, source), None);
    assert_eq!(storage.cookies_for_url(&other_url, source), None);
}

#[test]
fn test_delete_cookie_with_name_expires_only_matching_cookie() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &url, "baz=qux");

    storage.delete_cookies_for_url(&url, Some("foo"));

    storage.remove_expired_cookies_for_url(&url);
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("baz=qux")
    );
}

#[test]
fn test_delete_cookie_with_name_does_not_affect_other_domains() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();
    let other_url = ServoUrl::parse("http://example.org/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &other_url, "foo=bar");

    storage.delete_cookies_for_url(&url, Some("foo"));

    storage.remove_all_expired_cookies();
    assert_eq!(storage.cookies_for_url(&url, source), None);
    assert_eq!(
        storage.cookies_for_url(&other_url, source).as_deref(),
        Some("foo=bar")
    );
}

#[test]
fn closing_a_document_revokes_only_its_cookie_store() {
    use net_traits::request::NetworkDocumentToken;
    use net_traits::{CookieAsyncResponse, CookieData, CookieStoreContext};
    use servo_base::generic_channel::GenericCallback;
    let mut jar = CookieStorage::new(10);
    let url = ServoUrl::parse("https://shop.example.com/account").unwrap();
    let first = NetworkDocumentToken::issue();
    let second = NetworkDocumentToken::issue();
    let register = |jar: &mut CookieStorage, document| {
        let (tx, rx) = std::sync::mpsc::channel();
        let listener = GenericCallback::new(move |message| {
            if let Ok(CookieAsyncResponse {
                data: CookieData::Closed,
            }) = message
            {
                let _ = tx.send(());
            }
        })
        .unwrap();
        let token = jar.add_listener(
            CookieStoreContext {
                top_level_site: net_traits::pub_domains::Site::from_origin(&url.origin()),
                creation_url: url.clone(),
                change_url: url.clone(),
                document,
                cross_site: document.is_none(),
            },
            listener,
        );
        (token, rx)
    };
    let (one, closed) = register(&mut jar, Some(first));
    let (two, _other) = register(&mut jar, Some(second));
    let (worker, _worker) = register(&mut jar, None);
    let site = net_traits::pub_domains::Site::from_origin(&url.origin());
    assert_eq!(
        jar.query_target(one),
        Some((
            url.clone(),
            net::cookie::CookieAccess::for_script(&site, false)
        ))
    );
    jar.revoke_document(first);
    closed.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(jar.query_target(one), None);
    assert_eq!(
        jar.query_target(two),
        Some((
            url.clone(),
            net::cookie::CookieAccess::for_script(&site, false)
        ))
    );
    assert_eq!(
        jar.query_target(worker),
        Some((url, net::cookie::CookieAccess::for_script(&site, true)))
    );
}

#[test]
fn webdriver_cookie_deletion_observes_host_path_and_transport() {
    let item = ServoUrl::parse("http://shop.example.com/items/one").unwrap();
    let secure = ServoUrl::parse("https://shop.example.com/items/one").unwrap();
    let sibling = ServoUrl::parse("https://account.example.com/items/one").unwrap();
    let other_path = ServoUrl::parse("https://shop.example.com/settings").unwrap();
    for name in [None, Some("session")] {
        let mut jar = CookieStorage::new(20);
        add_cookie_to_storage(&mut jar, &item, "session=item; Path=/items; HttpOnly");
        add_cookie_to_storage(
            &mut jar,
            &item,
            "session=common; Domain=example.com; Path=/",
        );
        add_cookie_to_storage(&mut jar, &secure, "secure=test; Path=/; Secure");
        add_cookie_to_storage(&mut jar, &sibling, "session=sibling; Path=/");
        add_cookie_to_storage(&mut jar, &other_path, "session=settings; Path=/settings");
        add_cookie_to_storage(&mut jar, &item, "visible=test; Path=/");
        jar.delete_cookies_for_url(&item, name);
        assert_eq!(
            jar.cookies_for_url(&sibling, CookieSource::HTTP).as_deref(),
            Some("session=sibling")
        );
        let path_cookies = jar
            .cookies_for_url(&other_path, CookieSource::HTTP)
            .unwrap();
        assert!(path_cookies.contains("session=settings"));
        assert!(path_cookies.contains("secure=test"));
        assert_eq!(
            jar.cookies_for_url(&item, CookieSource::HTTP).as_deref(),
            name.map(|_| "visible=test")
        );
    }
}

#[test]
fn test_expired_cookie_removes_existing_cookie_without_being_stored() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &url, "baz=qux");
    add_cookie_to_storage(&mut storage, &url, "foo=bar; max-age=0");

    // The existing cookie is removed right away, without waiting for expired cookies to be evicted.
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("baz=qux")
    );
}

#[test]
fn test_expired_cookie_is_not_stored() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar; max-age=0");
    add_cookie_to_storage(
        &mut storage,
        &url,
        "baz=qux; expires=Sun, 18-Apr-2000 21:06:29 GMT",
    );

    assert_eq!(storage.cookies_for_url(&url, source), None);
}

#[test]
fn test_expired_cookie_does_not_evict_cookie_when_storage_is_full() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    for i in 1..6 {
        add_cookie_to_storage(&mut storage, &url, &format!("extra{i}=bar"));
    }
    add_cookie_to_storage(&mut storage, &url, "foo=bar; max-age=0");

    storage.remove_expired_cookies_for_url(&url);
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("extra1=bar; extra2=bar; extra3=bar; extra4=bar; extra5=bar")
    );
}
