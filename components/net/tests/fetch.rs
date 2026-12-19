/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs;
use std::iter::FromIterator;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use content_security_policy as csp;
use crossbeam_channel::{Sender, unbounded};
use devtools_traits::{
    HttpRequest as DevtoolsHttpRequest, HttpResponse as DevtoolsHttpResponse,
    HttpResponseBody as DevtoolsHttpResponseBody,
};
use headers::{
    AccessControlAllowCredentials, AccessControlAllowHeaders, AccessControlAllowMethods,
    AccessControlAllowOrigin, AccessControlMaxAge, CacheControl, ContentLength, ContentType, ETag,
    Expires, HeaderMapExt, IfNoneMatch, LastModified, Pragma, StrictTransportSecurity, UserAgent,
};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode};
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use mime::{self, Mime};
use net::async_runtime::spawn_blocking_task;
use net::connector::CACertificates;
use net::fetch::cors_cache::CorsCache;
use net::fetch::methods::{self, FetchContext};
use net::filemanager_thread::FileManager;
use net::hsts::HstsEntry;
use net::protocols::ProtocolRegistry;
use net::request_interceptor::RequestInterceptor;
use net_traits::blob_url_store::{BlobTokenCommunicator, UrlWithBlobClaim};
use net_traits::filemanager_thread::FileTokenCheck;
use net_traits::http_status::HttpStatus;
use net_traits::request::{
    Destination, RedirectMode, Referrer, Request, RequestBuilder, RequestMode,
};
use net_traits::response::{CacheState, Response, ResponseBody, ResponseType};
use net_traits::{
    FetchTaskTarget, IncludeSubdomains, NetworkError, ReferrerPolicy, get_current_locale,
};
use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
use servo_url::{ImmutableOrigin, ServoUrl};
use uuid::Uuid;

use crate::http_loader::{devtools_response_with_body, expect_devtools_http_request};
use crate::{
    DEFAULT_USER_AGENT, create_generic_embedder_proxy, create_generic_embedder_proxy_and_receiver,
    create_http_state, fetch, fetch_with_context, fetch_with_cors_cache, make_body, make_server,
    make_ssl_server, mock_origin, new_fetch_context,
};

// TODO write a struct that impls Handler for storing test values

#[test]
fn test_fetch_response_is_not_network_error() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    let fetch_response = fetch(request, None);
    server.close();

    if fetch_response.is_network_error() {
        panic!("fetch response shouldn't be a network error");
    }
}

#[test]
fn test_fetch_on_bad_port_is_network_error() {
    let url = ServoUrl::parse("http://www.example.org:6667").unwrap();
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();
    let fetch_response = fetch(request, None);
    assert!(fetch_response.is_network_error());
    let fetch_error = fetch_response.get_network_error().unwrap();
    assert_eq!(fetch_error, &NetworkError::InvalidPort)
}

#[test]
fn test_fetch_response_body_matches_const_message() {
    static MESSAGE: &[u8] = b"Hello World!";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    let fetch_response = fetch(request, None);
    server.close();

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.response_type, ResponseType::Basic);

    match *fetch_response.body.lock() {
        ResponseBody::Done(ref body) => {
            assert_eq!(&**body, MESSAGE);
        },
        _ => panic!(),
    };
}

#[test]
fn test_fetch_aboutblank() {
    let url = ServoUrl::parse("about:blank").unwrap();
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();

    let fetch_response = fetch(request, None);
    // We should see an opaque-filtered response.
    assert_eq!(fetch_response.response_type, ResponseType::Opaque);
    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.headers.len(), 0);
    let resp_body = fetch_response.body.lock();
    assert_eq!(*resp_body, ResponseBody::Empty);

    // The underlying response behind the filter should
    // have a 0-byte body.
    let actual_response = fetch_response.actual_response();
    assert!(!actual_response.is_network_error());
    let resp_body = actual_response.body.lock();
    assert_eq!(*resp_body, ResponseBody::Done(vec![]));
}

#[test]
fn test_fetch_blob() {
    use net_traits::blob_url_store::BlobBuf;

    const OBJECT_ID: Uuid = Uuid::from_u128(0x875214a7_ec07_4b6d_981a_ac77300d42fa);
    if let Some(log) =
        crate::capture_test_diagnostics("fetch::test_fetch_blob", "net::protocols::blob")
    {
        assert!(log.contains("Loading blob"), "missing load diagnostic");
        for private in [
            "blob:",
            "www.example.org",
            &OBJECT_ID.simple().to_string(),
            &OBJECT_ID.to_string(),
        ] {
            assert!(
                !log.contains(private),
                "blob diagnostic exposes its address"
            );
        }
        return;
    }

    struct FetchResponseCollector {
        sender: Sender<Response>,
        buffer: Vec<u8>,
        expected: Vec<u8>,
    }

    impl FetchTaskTarget for FetchResponseCollector {
        fn process_request_body(&mut self, _: &Request) {}
        fn process_response(&mut self, _: &Request, _: &Response) {}
        fn process_response_chunk(&mut self, _: &Request, chunk: bytes::Bytes) {
            self.buffer.extend_from_slice(&chunk);
        }
        /// Fired when the response is fully fetched
        fn process_response_eof(&mut self, _: &Request, response: &Response) {
            assert_eq!(self.buffer, self.expected);
            let _ = self.sender.send(response.clone());
        }
        fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}

        fn process_response_length_hint(&mut self, _: &Request, _: usize) {}
    }

    let context = new_fetch_context(None, None, None);

    let bytes = b"content";
    let blob_buf = BlobBuf {
        filename: Some("test .txt".into()),
        type_string: "text/plain".into(),
        size: bytes.len() as u64,
        bytes: bytes.to_vec(),
    };

    let origin = ServoUrl::parse("http://www.example.org/").unwrap();

    let id = OBJECT_ID;
    context
        .filemanager
        .promote_memory(id, blob_buf, true, origin.origin());
    let url = ServoUrl::parse(&format!("blob:{}{}", origin.as_str(), id.simple())).unwrap();

    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
        Referrer::NoReferrer,
    )
    .origin(origin.origin())
    .policy_container(Default::default())
    .build();

    let (sender, receiver) = unbounded();

    let mut target = FetchResponseCollector {
        sender,
        buffer: vec![],
        expected: bytes.to_vec(),
    };

    spawn_blocking_task(methods::fetch(request, &mut target, &context));

    let fetch_response = receiver.recv().unwrap();
    assert!(!fetch_response.is_network_error());

    assert_eq!(fetch_response.headers.len(), 2);

    let content_type: Mime = fetch_response
        .headers
        .typed_get::<ContentType>()
        .unwrap()
        .into();
    assert_eq!(content_type, mime::TEXT_PLAIN);

    let content_length: ContentLength = fetch_response.headers.typed_get().unwrap();
    assert_eq!(content_length.0, bytes.len() as u64);

    assert_eq!(*fetch_response.body.lock(), ResponseBody::Receiving(vec![]));
}

#[test]
fn test_file() {
    let path = Path::new("../../components/net/tests/test.css")
        .canonicalize()
        .unwrap();
    let url = ServoUrl::from_file_path(path.clone()).unwrap();

    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();

    let mut context = new_fetch_context(None, None, None);
    let fetch_response = fetch_with_context(request, &mut context);

    // We should see an opaque-filtered response.
    assert_eq!(fetch_response.response_type, ResponseType::Opaque);

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.headers.len(), 0);
    let resp_body = fetch_response.body.lock();
    assert_eq!(*resp_body, ResponseBody::Empty);

    // The underlying response behind the filter should
    // have the file's MIME type and contents.
    let actual_response = fetch_response.actual_response();
    assert!(!actual_response.is_network_error());
    assert_eq!(actual_response.headers.len(), 2);
    let content_type: Mime = actual_response
        .headers
        .typed_get::<ContentType>()
        .unwrap()
        .into();
    assert_eq!(content_type, mime::TEXT_CSS);

    let file = fs::read(path).unwrap();

    let content_size: u64 = actual_response
        .headers
        .typed_get::<ContentLength>()
        .unwrap()
        .0;
    assert_eq!(content_size, file.len() as u64);

    let resp_body = actual_response.body.lock();

    match *resp_body {
        ResponseBody::Done(ref val) => {
            assert_eq!(val, &file);
        },
        _ => panic!(),
    }
}

#[test]
fn local_file_ranges_match_headers_and_body() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("range.bin");
    let bytes: Vec<_> = (0..32775).map(|i| (i % 251) as u8).collect();
    fs::write(&file, &bytes).unwrap();
    let url = ServoUrl::from_file_path(file).unwrap();
    for (value, status, bounds, header_value) in [
        (
            "bytes=32765-32770",
            206,
            32765..32771,
            "bytes 32765-32770/32775",
        ),
        ("bytes=-2", 206, 32773..32775, "bytes 32773-32774/32775"),
        ("bytes=32775-", 416, 0..0, "bytes */32775"),
    ] {
        let mut request = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .origin(url.origin())
        .mode(RequestMode::Navigate)
        .policy_container(Default::default())
        .build();
        request
            .headers
            .insert(header::RANGE, value.parse().unwrap());
        let mut context = new_fetch_context(None, None, None);
        let response = fetch_with_context(request, &mut context);
        let actual = response.actual_response();
        assert_eq!(actual.status.code().as_u16(), status);
        assert_eq!(actual.headers[header::CONTENT_RANGE], header_value);
        assert_eq!(
            actual.headers.typed_get::<ContentLength>().unwrap().0,
            bounds.len() as u64
        );
        match &*actual.body.lock() {
            ResponseBody::Done(data) => assert_eq!(data.as_slice(), &bytes[bounds]),
            ResponseBody::Empty if status == 416 => {},
            body => panic!("Unexpected local response body {body:?}"),
        }
    }
}

#[test]
fn test_fetch_ftp() {
    let url = ServoUrl::parse("ftp://not-supported").unwrap();
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();
    let fetch_response = fetch(request, None);
    assert!(fetch_response.is_network_error());
}

#[test]
fn test_fetch_bogus_scheme() {
    let url = ServoUrl::parse("bogus://whatever").unwrap();
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();
    let fetch_response = fetch(request, None);
    assert!(fetch_response.is_network_error());
}

#[test]
fn test_cors_preflight_fetch() {
    static ACK: &[u8] = b"ACK";
    let state = Arc::new(AtomicUsize::new(0));
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if request.method() == Method::OPTIONS
                && state.clone().fetch_add(1, Ordering::SeqCst) == 0
            {
                assert!(
                    request
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
                );
                assert!(
                    !request
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_REQUEST_HEADERS)
                );
                assert!(
                    !request
                        .headers()
                        .get(header::REFERER)
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .contains("a.html")
                );
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowOrigin::ANY);
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowCredentials);
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowMethods::from_iter(vec![Method::GET]));
            } else {
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowOrigin::ANY);
                *response.body_mut() = make_body(ACK.to_vec());
            }
        };
    let (server, url) = make_server(handler);

    let origin = url.origin();
    let target_url = url.clone().join("a.html").unwrap();
    let mut request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        url,
        Referrer::ReferrerUrl(target_url),
    )
    .origin(origin)
    .policy_container(Default::default())
    .build();
    request.referrer_policy = ReferrerPolicy::Origin;
    request.use_cors_preflight = true;
    request.mode = RequestMode::CorsMode;
    let fetch_response = fetch(request, None);
    server.close();

    assert!(!fetch_response.is_network_error());
    match *fetch_response.body.lock() {
        ResponseBody::Done(ref body) => assert_eq!(&**body, ACK),
        _ => panic!(),
    };
}

#[test]
fn test_cors_preflight_cache_fetch() {
    static ACK: &[u8] = b"ACK";
    let state = Arc::new(AtomicUsize::new(0));
    let counter = state.clone();
    let mut cache = CorsCache::default();
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if request.method() == Method::OPTIONS
                && state.clone().fetch_add(1, Ordering::SeqCst) == 0
            {
                assert!(
                    request
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
                );
                assert!(
                    !request
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_REQUEST_HEADERS)
                );
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowOrigin::ANY);
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowCredentials);
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowMethods::from_iter(vec![Method::GET]));
                response
                    .headers_mut()
                    .typed_insert(AccessControlMaxAge::from(Duration::new(6000, 0)));
            } else {
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowOrigin::ANY);
                *response.body_mut() = make_body(ACK.to_vec());
            }
        };
    let (server, url) = make_server(handler);

    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .policy_container(Default::default())
        .origin(mock_origin())
        .build();
    request.client = Some(net_traits::request::RequestClient {
        network_worker_token: None,
        network_document_token: None,
        network_worker_context_token: None,
        network_creator_worker_token: None,
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: request.origin.clone(),
        is_nested_browsing_context: false,
        insecure_requests_policy: net_traits::request::InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: true,
        network_partition_key: Some(net_traits::pub_domains::Site::from_origin(&mock_origin())),
    });
    request.use_cors_preflight = true;
    request.mode = RequestMode::CorsMode;
    let wrapped_request0 = request.clone();
    let wrapped_request1 = request.clone();
    let wrapped_request2 = request.clone();
    let wrapped_request3 = request;

    let fetch_response0 = fetch_with_cors_cache(wrapped_request0, &mut cache);
    let fetch_response1 = fetch_with_cors_cache(wrapped_request1, &mut cache);
    server.close();

    assert!(!fetch_response0.is_network_error() && !fetch_response1.is_network_error());

    // The response from the CORS-preflight cache was used
    assert_eq!(1, counter.load(Ordering::SeqCst));

    // The entry exists in the CORS-preflight cache
    assert!(cache.match_method(&wrapped_request2, &Method::GET));
    assert!(cache.match_method(&wrapped_request3, &Method::GET));

    match *fetch_response0.body.lock() {
        ResponseBody::Done(ref body) => assert_eq!(&**body, ACK),
        _ => panic!(),
    };
    match *fetch_response1.body.lock() {
        ResponseBody::Done(ref body) => assert_eq!(&**body, ACK),
        _ => panic!(),
    };
}

#[test]
fn fetch_finishes_with_an_error_when_the_client_origin_is_unresolved() {
    let url = ServoUrl::parse("https://example.test/").unwrap();
    let request =
        RequestBuilder::new(None, UrlWithBlobClaim::new(url, None), Referrer::NoReferrer).build();
    assert!(fetch(request, None).is_network_error());
}

#[test]
fn cors_preflight_uses_the_total_author_header_size() {
    let options = Arc::new(AtomicUsize::new(0));
    let count = options.clone();
    let gets = Arc::new(AtomicUsize::new(0));
    let received = gets.clone();
    let (server, url) = net::test_util::make_server_with_listener(
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .typed_insert(AccessControlAllowOrigin::ANY);
            if request.method() == Method::OPTIONS {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    request.headers()[header::ACCESS_CONTROL_REQUEST_HEADERS],
                    "accept"
                );
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowHeaders::from_iter([header::ACCEPT]));
            } else {
                assert_eq!(request.method(), Method::GET);
                received.fetch_add(1, Ordering::SeqCst);
            }
        },
    );
    let mut target = url.url().into_url();
    target.set_host(Some("127.0.0.1")).unwrap();
    let url = UrlWithBlobClaim::for_url(target.into()).unwrap();
    let mut context = new_fetch_context(None, None, None);
    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .origin(mock_origin())
        .mode(RequestMode::CorsMode)
        .unsafe_request(true)
        .policy_container(Default::default())
        .build();
    for _ in 0..8 {
        request.headers.append(
            header::ACCEPT,
            HeaderValue::from_bytes(&[b'a'; 128]).unwrap(),
        );
    }
    let first = fetch_with_context(request.clone(), &mut context);
    assert!(
        !first.is_network_error(),
        "1024 bytes: {:?}, GETs={}, OPTIONS={}",
        first.get_network_error(),
        gets.load(Ordering::SeqCst),
        options.load(Ordering::SeqCst)
    );
    assert_eq!(gets.load(Ordering::SeqCst), 1);
    assert_eq!(options.load(Ordering::SeqCst), 0);
    request
        .headers
        .append(header::ACCEPT, HeaderValue::from_static("a"));
    let second = fetch_with_context(request, &mut context);
    assert!(
        !second.is_network_error(),
        "1025 bytes: {:?}, GETs={}, OPTIONS={}",
        second.get_network_error(),
        gets.load(Ordering::SeqCst),
        options.load(Ordering::SeqCst)
    );
    assert_eq!(options.load(Ordering::SeqCst), 1);
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    server.close();
}

#[test]
fn keepalive_fetch_releases_its_body_budget_and_handles_missing_fetch_groups() {
    use http_body_util::BodyExt;
    use net_traits::request::{MAX_KEEPALIVE_BYTES, create_request_body_with_content};
    let received = Arc::new(AtomicUsize::new(0));
    let count = received.clone();
    let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let (server, _) =
        net::test_util::make_server_with_listener(listener, move |request, response| {
            count.fetch_add(1, Ordering::SeqCst);
            *response.body_mut() = request.into_body().boxed();
        });
    let url = UrlWithBlobClaim::for_url(ServoUrl::parse(&format!("http://{endpoint}/")).unwrap())
        .unwrap();
    let origin = url.origin();
    let base = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .origin(origin)
        .method(Method::POST)
        .keep_alive(true)
        .pipeline_id(Some(TEST_PIPELINE_ID));
    let mut context = new_fetch_context(None, None, None);
    for size in [MAX_KEEPALIVE_BYTES, MAX_KEEPALIVE_BYTES + 1, 1] {
        let request = base
            .clone()
            .body(Some(create_request_body_with_content(
                "x".repeat(size as usize),
            )))
            .build();
        let result = fetch_with_context(request, &mut context);
        assert_eq!(
            result.get_network_error(),
            (size > MAX_KEEPALIVE_BYTES).then_some(&NetworkError::TooManyInFlightKeepAliveRequests)
        );
        if size <= MAX_KEEPALIVE_BYTES {
            assert_eq!(
                *result.actual_response().body.lock(),
                ResponseBody::Done(vec![b'x'; size as usize])
            );
        }
    }
    let unattributed = base.pipeline_id(None);
    let no_group = unattributed
        .clone()
        .body(Some(create_request_body_with_content("x".into())))
        .build();
    assert!(fetch_with_context(no_group, &mut context).is_network_error());
    // Even bodyless keepalive requests require an attributed fetch group.
    assert!(fetch_with_context(unattributed.build(), &mut context).is_network_error());
    assert_eq!(received.load(Ordering::SeqCst), 2);
    server.close();
}

#[test]
fn test_cors_preflight_fetch_network_error() {
    static ACK: &[u8] = b"ACK";
    let state = Arc::new(AtomicUsize::new(0));
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if request.method() == Method::OPTIONS
                && state.clone().fetch_add(1, Ordering::SeqCst) == 0
            {
                assert!(
                    request
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
                );
                assert!(
                    !request
                        .headers()
                        .contains_key(header::ACCESS_CONTROL_REQUEST_HEADERS)
                );
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowOrigin::ANY);
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowCredentials);
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowMethods::from_iter(vec![Method::GET]));
            } else {
                response
                    .headers_mut()
                    .typed_insert(AccessControlAllowOrigin::ANY);
                *response.body_mut() = make_body(ACK.to_vec());
            }
        };
    let (server, url) = make_server(handler);

    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .policy_container(Default::default())
        .origin(mock_origin())
        .build();
    request.method = Method::from_bytes(b"CHICKEN").unwrap();
    request.use_cors_preflight = true;
    request.mode = RequestMode::CorsMode;
    let fetch_response = fetch(request, None);
    server.close();

    assert!(fetch_response.is_network_error());
}

#[test]
fn test_fetch_response_is_basic_filtered() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .insert(header::SET_COOKIE, HeaderValue::from_static(""));
            // this header is obsoleted, so hyper doesn't implement it, but it's still covered by the spec
            response.headers_mut().insert(
                HeaderName::from_static("set-cookie2"),
                HeaderValue::from_bytes(&[]).unwrap(),
            );

            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    let fetch_response = fetch(request, None);
    server.close();

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.response_type, ResponseType::Basic);

    let headers = fetch_response.headers;
    assert!(!headers.contains_key(header::SET_COOKIE));
    assert!(
        headers
            .get(HeaderName::from_static("set-cookie2"))
            .is_none()
    );
}

#[test]
fn test_fetch_response_is_cors_filtered() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            // this is mandatory for the Cors Check to pass
            // TODO test using different url encodings with this value ie. punycode
            response
                .headers_mut()
                .typed_insert(AccessControlAllowOrigin::ANY);

            // these are the headers that should be kept after filtering
            response.headers_mut().typed_insert(CacheControl::new());
            response.headers_mut().insert(
                header::CONTENT_LANGUAGE,
                HeaderValue::from_bytes(&[]).unwrap(),
            );
            response
                .headers_mut()
                .typed_insert(ContentType::from(mime::TEXT_HTML));
            response
                .headers_mut()
                .typed_insert(Expires::from(SystemTime::now() + Duration::new(86400, 0)));
            response
                .headers_mut()
                .typed_insert(LastModified::from(SystemTime::now()));
            response.headers_mut().typed_insert(Pragma::no_cache());

            // these headers should not be kept after filtering, even though they are given a pass
            response
                .headers_mut()
                .insert(header::SET_COOKIE, HeaderValue::from_static(""));
            response.headers_mut().insert(
                HeaderName::from_static("set-cookie2"),
                HeaderValue::from_bytes(&[]).unwrap(),
            );
            response
                .headers_mut()
                .typed_insert(AccessControlAllowHeaders::from_iter(vec![
                    HeaderName::from_static("set-cookie"),
                    HeaderName::from_static("set-cookie2"),
                ]));

            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    // an origin mis-match will stop it from defaulting to a basic filtered response
    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .policy_container(Default::default())
        .origin(mock_origin())
        .build();
    request.mode = RequestMode::CorsMode;
    let fetch_response = fetch(request, None);
    server.close();

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.response_type, ResponseType::Cors);

    let headers = fetch_response.headers;
    assert!(headers.contains_key(header::CACHE_CONTROL));
    assert!(headers.contains_key(header::CONTENT_LANGUAGE));
    assert!(headers.contains_key(header::CONTENT_TYPE));
    assert!(headers.contains_key(header::EXPIRES));
    assert!(headers.contains_key(header::LAST_MODIFIED));
    assert!(headers.contains_key(header::PRAGMA));

    assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    assert!(!headers.contains_key(header::SET_COOKIE));
    assert!(
        headers
            .get(HeaderName::from_static("set-cookie2"))
            .is_none()
    );
}

#[test]
fn test_fetch_response_is_opaque_filtered() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    // an origin mis-match will fall through to an Opaque filtered response
    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .policy_container(Default::default())
        .origin(ImmutableOrigin::new_opaque())
        .build();
    let fetch_response = fetch(request, None);
    server.close();

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.response_type, ResponseType::Opaque);

    assert!(fetch_response.url().is_none());
    assert!(fetch_response.url_list.is_empty());
    // this also asserts that status message is "the empty byte sequence"
    assert!(fetch_response.status.is_error());
    assert_eq!(fetch_response.headers, HeaderMap::new());
    match *fetch_response.body.lock() {
        ResponseBody::Empty => {},
        _ => panic!(),
    }
    match fetch_response.cache_state {
        CacheState::None => {},
        _ => panic!(),
    }
}

#[test]
fn test_fetch_response_is_opaque_redirect_filtered() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let redirects = request
                .uri()
                .path()
                .split("/")
                .collect::<String>()
                .parse::<u32>()
                .unwrap_or(0);

            if redirects == 1 {
                *response.body_mut() = make_body(MESSAGE.to_vec());
            } else {
                *response.status_mut() = StatusCode::FOUND;
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_static("1"));
            }
        };

    let (server, url) = make_server(handler);

    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    request.redirect_mode = RedirectMode::Manual;
    let fetch_response = fetch(request, None);
    server.close();

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.response_type, ResponseType::OpaqueRedirect);

    // this also asserts that status message is "the empty byte sequence"
    assert!(fetch_response.status.is_error());
    assert_eq!(fetch_response.headers, HeaderMap::new());
    match *fetch_response.body.lock() {
        ResponseBody::Empty => {},
        _ => panic!(),
    }
    match fetch_response.cache_state {
        CacheState::None => {},
        _ => panic!(),
    }
}

#[test]
fn test_fetch_with_local_urls_only() {
    // If flag `local_urls_only` is set, fetching a non-local URL must result in network error.

    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, server_url) = make_server(handler);

    let do_fetch = |url: UrlWithBlobClaim| {
        let mut request =
            RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
                .origin(url.origin())
                .policy_container(Default::default())
                .build();

        // Set the flag.
        request.local_urls_only = true;

        fetch(request, None)
    };

    let local_url = UrlWithBlobClaim::new(ServoUrl::parse("about:blank").unwrap(), None);
    let local_response = do_fetch(local_url);
    let server_response = do_fetch(server_url);

    server.close();

    assert!(!local_response.is_network_error());
    assert!(server_response.is_network_error());
}
// NOTE(emilio): If this test starts failing:
//
// openssl req -x509 -nodes -days 3650 -newkey rsa:2048 \
//   -keyout components/net/tests/privatekey_for_testing.key         \
//   -out components/net/tests/self_signed_certificate_for_testing.crt
//
// And make sure to specify `localhost` as the server name.
#[test]
fn hsts_upgrade_rejects_the_previously_approved_certificate() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };

    let (server, url) = make_ssl_server(handler);

    let embedder_proxy = create_generic_embedder_proxy();

    let mut context = FetchContext {
        state: Arc::new(create_http_state(None)),
        user_agent: DEFAULT_USER_AGENT.into(),
        devtools_chan: None,
        filemanager: FileManager::new(
            embedder_proxy.clone(),
            BlobTokenCommunicator::stub_for_testing(),
        ),
        file_token: FileTokenCheck::NotRequired,
        request_interceptor: RequestInterceptor::new(embedder_proxy),
        cancellation_listener: Arc::new(Default::default()),
        backpressure_listener: Default::default(),
        protocols: Arc::new(ProtocolRegistry::default()),
        websocket_chan: None,
        ca_certificates: CACertificates::Default,
        ignore_certificate_errors: false,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
    };

    // The server certificate is self-signed, so we need to add an override
    // so that the connection works properly.
    for certificate in server.certificates.as_ref().unwrap().iter() {
        context
            .state
            .override_manager
            .add_test_override(url.host_str().unwrap(), certificate);
    }

    {
        let mut list = context.state.hsts_list.write();
        list.push(
            HstsEntry::new("localhost".to_owned(), IncludeSubdomains::NotIncluded, None).unwrap(),
        );
    }
    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .mode(RequestMode::Navigate)
        .destination(Destination::Document)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    // Set the flag.
    request.local_urls_only = false;
    let response = fetch_with_context(request, &mut context);
    server.close();
    assert!(matches!(
        response.get_network_error(),
        Some(NetworkError::SslValidation(_, _, None))
    ));
}

#[test]
fn hsts_response_over_a_certificate_exception_does_not_update_policy() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .typed_insert(StrictTransportSecurity::excluding_subdomains(
                    Duration::from_secs(31536000),
                ));
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };

    let (server, mut url) = make_ssl_server(handler);
    url.as_mut_url().set_scheme("https").unwrap();

    let embedder_proxy = create_generic_embedder_proxy();

    let mut context = FetchContext {
        state: Arc::new(create_http_state(None)),
        user_agent: DEFAULT_USER_AGENT.into(),
        devtools_chan: None,
        filemanager: FileManager::new(
            embedder_proxy.clone(),
            BlobTokenCommunicator::stub_for_testing(),
        ),
        file_token: FileTokenCheck::NotRequired,
        request_interceptor: RequestInterceptor::new(embedder_proxy),
        cancellation_listener: Arc::new(Default::default()),
        backpressure_listener: Default::default(),
        protocols: Arc::new(ProtocolRegistry::default()),
        websocket_chan: None,
        ca_certificates: CACertificates::Default,
        ignore_certificate_errors: false,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
    };

    // The server certificate is self-signed, so we need to add an override
    // so that the connection works properly.
    for certificate in server.certificates.as_ref().unwrap().iter() {
        context
            .state
            .override_manager
            .add_test_override(url.host_str().unwrap(), certificate);
    }

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );
    assert!(
        !context
            .state
            .hsts_list
            .read()
            .is_host_secure(url.host_str().unwrap())
    );
}

#[test]
fn test_fetch_self_signed() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };

    let (server, mut url) = make_ssl_server(handler);
    url.as_mut_url().set_scheme("https").unwrap();

    let embedder_proxy = create_generic_embedder_proxy();

    let mut context = FetchContext {
        state: Arc::new(create_http_state(None)),
        user_agent: DEFAULT_USER_AGENT.into(),
        devtools_chan: None,
        filemanager: FileManager::new(
            embedder_proxy.clone(),
            BlobTokenCommunicator::stub_for_testing(),
        ),
        file_token: FileTokenCheck::NotRequired,
        request_interceptor: RequestInterceptor::new(embedder_proxy),
        cancellation_listener: Arc::new(Default::default()),
        backpressure_listener: Default::default(),
        protocols: Arc::new(ProtocolRegistry::default()),
        websocket_chan: None,
        ca_certificates: CACertificates::Default,
        ignore_certificate_errors: false,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
    };

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .mode(RequestMode::Navigate)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch_with_context(request, &mut context);

    assert!(matches!(
        response.get_network_error(),
        Some(NetworkError::SslValidation(_, _, Some(_)))
    ));

    // The server certificate is self-signed, so we need to add an override
    // so that the connection works properly.
    for certificate in server.certificates.as_ref().unwrap().iter() {
        context
            .state
            .override_manager
            .add_test_override(url.host_str().unwrap(), certificate);
    }

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch_with_context(request, &mut context);

    assert!(response.status.code().is_success());

    server.close();
}

#[test]
fn test_fetch_with_sri_network_error() {
    static MESSAGE: &[u8] = b"alert('Hello, Network Error');";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    // To calulate hash use :
    // echo -n "alert('Hello, Network Error');" | openssl dgst -sha384 -binary | openssl base64 -A
    request.integrity_metadata =
        "sha384-H8BRh8j48O9oYatfu5AZzq6A9RINhZO5H16dQZngK7T62em8MUt1FLm52t+eX6xO".to_owned();
    // Set the flag.
    request.local_urls_only = false;

    let response = fetch(request, None);

    server.close();
    assert!(response.is_network_error());
}

#[test]
fn test_fetch_with_sri_sucess() {
    static MESSAGE: &[u8] = b"alert('Hello, world.');";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    // To calulate hash use :
    // echo -n "alert('Hello, Network Error');" | openssl dgst -sha384 -binary | openssl base64 -A
    request.integrity_metadata =
        "sha384-H8BRh8j48O9oYatfu5AZzq6A9RINhZO5H16dQZngK7T62em8MUt1FLm52t+eX6xO".to_owned();
    // Set the flag.
    request.local_urls_only = false;

    let response = fetch(request, None);

    server.close();
    assert!(response_is_done(&response));
}

/// `fetch` should return a network error if there is a header `X-Content-Type-Options: nosniff`
#[test]
fn test_fetch_blocked_nosniff() {
    #[inline]
    fn test_nosniff_request(destination: Destination, mime: Mime, should_error: bool) {
        const MESSAGE: &[u8] = b"";
        const HEADER: &str = "x-content-type-options";
        const VALUE: &[u8] = b"nosniff";

        let handler =
            move |_: HyperRequest<Incoming>,
                  response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
                let mime_header = ContentType::from(mime.clone());
                response.headers_mut().typed_insert(mime_header);
                assert!(response.headers().contains_key(header::CONTENT_TYPE));
                // Add the nosniff header
                response.headers_mut().insert(
                    HeaderName::from_static(HEADER),
                    HeaderValue::from_bytes(VALUE).unwrap(),
                );

                *response.body_mut() = make_body(MESSAGE.to_vec());
            };

        let (server, url) = make_server(handler);

        let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
            .origin(url.origin())
            .destination(destination)
            .policy_container(Default::default())
            .build();
        let fetch_response = fetch(request, None);
        server.close();

        assert_eq!(fetch_response.is_network_error(), should_error);
    }

    let tests = vec![
        (Destination::Script, mime::TEXT_JAVASCRIPT, false),
        (Destination::Script, mime::TEXT_CSS, true),
        (Destination::Style, mime::TEXT_CSS, false),
        (Destination::Style, mime::TEXT_HTML, true),
        (Destination::Style, mime::TEXT_PLAIN, true),
    ];

    for test in tests {
        let (destination, mime, should_error) = test;
        test_nosniff_request(destination, mime, should_error);
    }
}

#[test]
fn blocked_worker_script_response_does_not_record_policy() {
    use net_traits::request::{
        InsecureRequestsPolicy, NetworkWorkerToken, Origin as RequestOrigin, RequestClient,
    };
    use servo_base::id::TEST_PIPELINE_ID;

    static BLOCKED_MESSAGE: &[u8] = b"/* blocked worker script */";
    static VALID_MESSAGE: &[u8] = b"/* valid worker script */";
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if request.uri().path() == "/valid.js" {
                response
                    .headers_mut()
                    .typed_insert(ContentType::from(mime::TEXT_JAVASCRIPT));
                response.headers_mut().insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("connect-src *"),
                );
                *response.body_mut() = make_body(VALID_MESSAGE.to_vec());
            } else {
                response
                    .headers_mut()
                    .typed_insert(ContentType::from(mime::TEXT_PLAIN));
                response.headers_mut().insert(
                    HeaderName::from_static("x-content-type-options"),
                    HeaderValue::from_static("nosniff"),
                );
                response.headers_mut().insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("connect-src *"),
                );
                *response.body_mut() = make_body(BLOCKED_MESSAGE.to_vec());
            }
        };
    let (server, server_url) = make_server(handler);
    let document_url = (*server_url).clone();
    let blocked_worker_url = document_url.clone();
    let valid_worker_url = document_url.join("valid.js").unwrap();

    let make_request =
        |worker_url: &ServoUrl, worker_token: NetworkWorkerToken, destination: Destination| {
            let origin = document_url.origin();
            let site = net_traits::pub_domains::Site::from_origin(&origin);
            let client = RequestClient {
                network_worker_token: Some(worker_token),
                network_document_token: None,
                network_worker_context_token: None,
                network_creator_worker_token: None,
                preloaded_resources: Default::default(),
                policy_container: Default::default(),
                origin: RequestOrigin::Origin(origin.clone()),
                is_nested_browsing_context: false,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                upgrade_insecure_navigations_set: Default::default(),
                has_trustworthy_ancestor_origin: false,
                network_partition_key: Some(site),
            };
            let mut request = RequestBuilder::new(
                Some(TEST_WEBVIEW_ID),
                UrlWithBlobClaim::for_url(worker_url.clone()).unwrap(),
                Referrer::NoReferrer,
            )
            .origin(origin)
            .client(client)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .mode(RequestMode::SameOrigin)
            .destination(destination)
            .build();
            request.require_network_client = true;
            request
        };

    let mut blocked_context = new_fetch_context(None, None, None);
    let (_document_token, blocked_worker_token) = blocked_context
        .preloaded_resources
        .lock()
        .unwrap()
        .register_test_document_worker_pair(&document_url, &blocked_worker_url)
        .expect("register test document and process worker");
    let blocked = fetch_with_context(
        make_request(
            &blocked_worker_url,
            blocked_worker_token,
            Destination::Worker,
        ),
        &mut blocked_context,
    );
    assert!(blocked.is_network_error());
    assert!(matches!(
        blocked.get_network_error(),
        Some(NetworkError::Nosniff)
    ));
    let blocked_probe = fetch_with_context(
        make_request(&blocked_worker_url, blocked_worker_token, Destination::None),
        &mut blocked_context,
    );
    assert!(
        blocked_probe.is_network_error(),
        "a blocked worker script response must not record process worker policy"
    );

    // Positive control: a valid JavaScript response must record the worker
    // policy and authorize the same probe shape for that worker token.
    let mut valid_context = new_fetch_context(None, None, None);
    let (_valid_document_token, valid_worker_token) = valid_context
        .preloaded_resources
        .lock()
        .unwrap()
        .register_test_document_worker_pair(&document_url, &valid_worker_url)
        .expect("register positive-control document and process worker");
    let valid = fetch_with_context(
        make_request(&valid_worker_url, valid_worker_token, Destination::Worker),
        &mut valid_context,
    );
    assert!(
        !valid.is_network_error(),
        "valid worker script must load: {:?}",
        valid.get_network_error()
    );
    let valid_probe = fetch_with_context(
        make_request(&valid_worker_url, valid_worker_token, Destination::None),
        &mut valid_context,
    );
    server.close();
    assert!(
        !valid_probe.is_network_error(),
        "recorded worker policy must authorize the Destination::None probe: {:?}",
        valid_probe.get_network_error()
    );
}

fn setup_server_and_fetch(message: &'static [u8], redirect_cap: u32) -> Response {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let redirects = request
                .uri()
                .path()
                .split("/")
                .collect::<String>()
                .parse::<u32>()
                .unwrap_or(0);

            if redirects >= redirect_cap {
                *response.body_mut() = make_body(message.to_vec());
            } else {
                *response.status_mut() = StatusCode::FOUND;
                let url = format!("{redirects}", redirects = redirects + 1);
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_str(&url).unwrap());
            }
        };

    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    let fetch_response = fetch(request, None);
    server.close();
    fetch_response
}

#[test]
fn test_fetch_redirect_count_ceiling() {
    static MESSAGE: &[u8] = b"no more redirects";
    // how many redirects to cause
    let redirect_cap = 20;

    let fetch_response = setup_server_and_fetch(MESSAGE, redirect_cap);

    assert!(!fetch_response.is_network_error());
    assert_eq!(fetch_response.response_type, ResponseType::Basic);

    match *fetch_response.body.lock() {
        ResponseBody::Done(ref body) => {
            assert_eq!(&**body, MESSAGE);
        },
        _ => panic!(),
    };
}

#[test]
fn test_fetch_redirect_count_failure() {
    static MESSAGE: &[u8] = b"this message shouldn't be reachable";
    // how many redirects to cause
    let redirect_cap = 21;

    let fetch_response = setup_server_and_fetch(MESSAGE, redirect_cap);

    assert!(fetch_response.is_network_error());

    match *fetch_response.body.lock() {
        ResponseBody::Done(_) | ResponseBody::Receiving(_) => panic!(),
        _ => {},
    };
}

fn test_fetch_redirect_updates_method_runner(
    tx: Sender<bool>,
    status_code: StatusCode,
    method: Method,
) {
    let handler_method = method.clone();
    let handler_tx = Arc::new(tx);

    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let redirects = request
                .uri()
                .path()
                .split("/")
                .collect::<String>()
                .parse::<u32>()
                .unwrap_or(0);

            let mut test_pass = true;

            if redirects == 0 {
                *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_static("1"));
            } else if redirects == 1 {
                // this makes sure that the request method does't change from the wrong status code
                if handler_method != Method::GET && request.method() == Method::GET {
                    test_pass = false;
                }
                *response.status_mut() = status_code;
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_static("2"));
            } else if request.method() != Method::GET {
                test_pass = false;
            }

            // the first time this handler is reached, nothing is being tested, so don't send anything
            if redirects > 0 {
                handler_tx.send(test_pass).unwrap();
            }
        };

    let (server, url) = crate::make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .method(method)
        .policy_container(Default::default())
        .build();

    let _ = fetch(request, None);
    server.close();
}

#[test]
fn test_fetch_redirect_updates_method() {
    let (tx, rx) = unbounded();

    test_fetch_redirect_updates_method_runner(
        tx.clone(),
        StatusCode::MOVED_PERMANENTLY,
        Method::POST,
    );
    assert!(rx.recv().unwrap());
    assert!(rx.recv().unwrap());
    // make sure the test doesn't send more data than expected
    assert!(rx.try_recv().is_err());

    test_fetch_redirect_updates_method_runner(tx.clone(), StatusCode::FOUND, Method::POST);
    assert!(rx.recv().unwrap());
    assert!(rx.recv().unwrap());
    assert!(rx.try_recv().is_err());

    test_fetch_redirect_updates_method_runner(tx.clone(), StatusCode::SEE_OTHER, Method::GET);
    assert!(rx.recv().unwrap());
    assert!(rx.recv().unwrap());
    assert!(rx.try_recv().is_err());

    let extension = Method::from_bytes(b"FOO").unwrap();

    test_fetch_redirect_updates_method_runner(
        tx.clone(),
        StatusCode::MOVED_PERMANENTLY,
        extension.clone(),
    );
    assert!(rx.recv().unwrap());
    // for MovedPermanently and Found, Method should only be changed if it was Post
    assert!(!rx.recv().unwrap());
    assert!(rx.try_recv().is_err());

    test_fetch_redirect_updates_method_runner(tx.clone(), StatusCode::FOUND, extension.clone());
    assert!(rx.recv().unwrap());
    assert!(!rx.recv().unwrap());
    assert!(rx.try_recv().is_err());

    test_fetch_redirect_updates_method_runner(tx.clone(), StatusCode::SEE_OTHER, extension.clone());
    assert!(rx.recv().unwrap());
    // for SeeOther, Method should always be changed, so this should be true
    assert!(rx.recv().unwrap());
    assert!(rx.try_recv().is_err());
}

fn response_is_done(response: &Response) -> bool {
    let response_complete = match response.response_type {
        ResponseType::Default | ResponseType::Basic | ResponseType::Cors => {
            (*response.body.lock()).is_done()
        },
        // if the internal response cannot have a body, it shouldn't block the "done" state
        ResponseType::Opaque | ResponseType::OpaqueRedirect | ResponseType::Error(..) => true,
    };

    let internal_complete = if let Some(ref res) = response.internal_response {
        res.body.lock().is_done()
    } else {
        true
    };

    response_complete && internal_complete
}

#[test]
fn test_fetch_async_returns_complete_response() {
    static MESSAGE: &[u8] = b"this message should be retrieved in full";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
    let fetch_response = fetch(request, None);

    server.close();
    assert!(response_is_done(&fetch_response));
}

#[test]
fn test_response_cache_status_is_local() {
    static MESSAGE: &[u8] = b"cacheable content";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            // Mark this response as cacheable.
            response
                .headers_mut()
                .typed_insert(CacheControl::new().with_max_age(Duration::from_secs(604800)));
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();

    // Use the same HttpCache for both fetches.
    let mut context = new_fetch_context(None, None, None);

    // Cold request - response should come from the server.
    let initial_response = fetch_with_context(request.clone(), &mut context);
    assert!(matches!(initial_response.cache_state, CacheState::None));

    // Warm request - response should come from the cache.
    let cached_response = fetch_with_context(request.clone(), &mut context);
    assert!(matches!(cached_response.cache_state, CacheState::Local));

    server.close();
}

#[test]
fn test_response_cache_status_is_validated() {
    static MESSAGE: &[u8] = b"cacheable content";
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            // Check for the revalidation request.
            if request.headers().typed_get::<IfNoneMatch>().is_some() {
                *response.status_mut() = StatusCode::NOT_MODIFIED;
                return;
            }
            // Mark this cacheable reponse as requiring revalidation upon refetch.
            response
                .headers_mut()
                .typed_insert(CacheControl::new().with_no_cache());
            response
                .headers_mut()
                .typed_insert(ETag::from_str("\"1234abcd\"").unwrap());
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();

    // Use the same HttpCache for both fetches.
    let mut context = new_fetch_context(None, None, None);

    // Cold request - response should come from the server.
    let initial_response = fetch_with_context(request.clone(), &mut context);
    assert!(matches!(initial_response.cache_state, CacheState::None));

    // Warm request - response should come from the cache after revalidation with server.
    let revalidated_response = fetch_with_context(request, &mut context);
    assert!(matches!(
        revalidated_response.cache_state,
        CacheState::Validated
    ));

    server.close();
}

#[test]
fn test_opaque_filtered_fetch_async_returns_complete_response() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    // an origin mis-match will fall through to an Opaque filtered response
    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .policy_container(Default::default())
        .origin(ImmutableOrigin::new_opaque())
        .build();
    let fetch_response = fetch(request, None);

    server.close();

    assert_eq!(fetch_response.response_type, ResponseType::Opaque);
    assert!(response_is_done(&fetch_response));
}

#[test]
fn test_opaque_redirect_filtered_fetch_async_returns_complete_response() {
    static MESSAGE: &[u8] = b"";
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let redirects = request
                .uri()
                .path()
                .split("/")
                .collect::<String>()
                .parse::<u32>()
                .unwrap_or(0);

            if redirects == 1 {
                *response.body_mut() = make_body(MESSAGE.to_vec());
            } else {
                *response.status_mut() = StatusCode::FOUND;
                response
                    .headers_mut()
                    .insert(header::LOCATION, HeaderValue::from_static("1"));
            }
        };

    let (server, url) = make_server(handler);
    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .redirect_mode(RedirectMode::Manual)
        .policy_container(Default::default())
        .build();

    let fetch_response = fetch(request, None);

    server.close();

    assert_eq!(fetch_response.response_type, ResponseType::OpaqueRedirect);
    assert!(response_is_done(&fetch_response));
}

#[test]
fn test_fetch_with_devtools() {
    static MESSAGE: &[u8] = b"Yay!";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };

    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .origin(url.origin())
        .redirect_mode(RedirectMode::Manual)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let (devtools_chan, devtools_port) = unbounded();

    let _ = fetch(request, Some(devtools_chan));
    server.close();

    // notification received from devtools
    let devhttprequests = expect_devtools_http_request(&devtools_port);
    let mut devhttpresponse = devtools_response_with_body(&devtools_port);

    // Creating default headers for request
    let mut headers = HeaderMap::new();

    headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));

    headers.insert(header::ACCEPT_LANGUAGE, get_current_locale().1.clone());

    headers.typed_insert::<UserAgent>(DEFAULT_USER_AGENT.parse().unwrap());

    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, deflate, br, zstd"),
    );

    // Append fetch metadata headers
    headers.insert(
        HeaderName::from_static("sec-fetch-dest"),
        HeaderValue::from_static("empty"),
    );
    headers.insert(
        HeaderName::from_static("sec-fetch-mode"),
        HeaderValue::from_static("no-cors"),
    );
    headers.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );

    let httprequest = DevtoolsHttpRequest {
        url: url.url(),
        method: Method::GET,
        headers,
        body: Some(vec![].into()),
        pipeline_id: TEST_PIPELINE_ID,
        started_date_time: devhttprequests.1.started_date_time,
        time_stamp: devhttprequests.1.time_stamp,
        connect_time: devhttprequests.1.connect_time,
        send_time: devhttprequests.1.send_time,
        destination: Destination::None,
        is_xhr: true,
        browsing_context_id: TEST_WEBVIEW_ID.into(),
    };

    let content = "Yay!";
    let mut response_headers = HeaderMap::new();
    response_headers.typed_insert(ContentLength(content.len() as u64));
    devhttpresponse
        .headers
        .as_mut()
        .unwrap()
        .remove(header::DATE);

    let httpresponse = DevtoolsHttpResponse {
        headers: Some(response_headers),
        status: HttpStatus::default(),
        body: Some(DevtoolsHttpResponseBody {
            data: content.as_bytes().to_vec().into(),
            truncated: false,
            content_size: content.len(),
        }),
        from_cache: false,
        pipeline_id: TEST_PIPELINE_ID,
        browsing_context_id: TEST_WEBVIEW_ID.into(),
    };

    assert_eq!(devhttprequests.1, httprequest);
    assert_eq!(devhttpresponse, httpresponse);
}

#[test]
fn test_fetch_request_intercepted() {
    static BODY_PART1: &[u8] = b"Request is";
    static BODY_PART2: &[u8] = b" intercepted";
    static EXPECTED_BODY: &[u8] = b"Request is intercepted";
    static HEADERNAME: &str = "custom-header";
    static HEADERVALUE: &str = "custom-value";
    static STATUS_MESSAGE: &[u8] = b"custom status message";

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();

    std::thread::spawn(move || {
        let embedder_msg = embedder_receiver.recv().unwrap();
        match embedder_msg {
            net::embedder::NetToEmbedderMsg::WebResourceRequested(
                _,
                web_resource_request,
                response_sender,
            ) => {
                assert!(web_resource_request.is_redirect);
                assert_eq!(web_resource_request.url.path(), "/current");
                let mut headers = HeaderMap::new();
                headers.insert(
                    HeaderName::from_static(HEADERNAME),
                    HeaderValue::from_static(HEADERVALUE),
                );
                let response =
                    embedder_traits::WebResourceResponse::new(web_resource_request.url.into_url())
                        .headers(headers)
                        .status_code(StatusCode::FOUND)
                        .status_message(STATUS_MESSAGE.to_vec());
                let msg = embedder_traits::WebResourceResponseMsg::Start(response);
                let _ = response_sender.send(msg);
                let msg2 =
                    embedder_traits::WebResourceResponseMsg::SendBodyData(BODY_PART1.to_vec());
                let _ = response_sender.send(msg2);
                let msg3 =
                    embedder_traits::WebResourceResponseMsg::SendBodyData(BODY_PART2.to_vec());
                let _ = response_sender.send(msg3);
                let _ = response_sender.send(embedder_traits::WebResourceResponseMsg::FinishLoad);
            },
            _ => unreachable!(),
        }
    });

    let mut context = FetchContext {
        state: Arc::new(create_http_state(None)),
        user_agent: DEFAULT_USER_AGENT.into(),
        devtools_chan: None,
        filemanager: FileManager::new(
            embedder_proxy.clone(),
            BlobTokenCommunicator::stub_for_testing(),
        ),
        file_token: FileTokenCheck::NotRequired,
        request_interceptor: RequestInterceptor::new(embedder_proxy),
        cancellation_listener: Arc::new(Default::default()),
        backpressure_listener: Default::default(),
        protocols: Arc::new(ProtocolRegistry::default()),
        websocket_chan: None,
        ca_certificates: CACertificates::Default,
        ignore_certificate_errors: false,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
    };

    let blocked_url = ServoUrl::parse("http://example.test:25/").unwrap();
    let blocked = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(blocked_url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(blocked_url.origin())
    .policy_container(Default::default())
    .build();
    assert_eq!(
        fetch_with_context(blocked, &mut context).get_network_error(),
        Some(&NetworkError::InvalidPort)
    );

    let url = ServoUrl::parse("http://www.example.org").unwrap();
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .url_list(vec![
        UrlWithBlobClaim::new(url.clone(), None),
        UrlWithBlobClaim::new(url.join("/current").unwrap(), None),
    ])
    .origin(url.origin())
    .policy_container(Default::default())
    .build();
    let response = fetch_with_context(request, &mut context);

    assert!(
        response
            .headers
            .get(HEADERNAME)
            .is_some_and(|value| value == HEADERVALUE),
        "The custom header does not exist or has an incorrect value!"
    );

    let body = response.body.lock();
    match &*body {
        ResponseBody::Done(data) => {
            assert_eq!(data, &EXPECTED_BODY, "Body content does not match");
        },
        _ => panic!("Expected ResponseBody::Done, but got {:?}", *body),
    }

    assert_eq!(
        response.status.code(),
        StatusCode::FOUND,
        "Status code does not match!"
    );

    assert_eq!(
        response.status.message(),
        STATUS_MESSAGE,
        "The status_message was not set correctly!"
    );
}

#[test]
fn cancelling_a_paused_embedder_response_finishes_fetch() {
    let (proxy, requests) = create_generic_embedder_proxy_and_receiver();
    let mut context = new_fetch_context(None, Some(proxy), None);
    let cancellation = context.cancellation_listener.clone();
    let url = ServoUrl::parse("https://example.test/slow").unwrap();
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();
    let (finished, result) = unbounded();
    let worker = std::thread::spawn(move || {
        let response = fetch_with_context(request, &mut context);
        finished
            .send(response.get_network_error().cloned())
            .unwrap();
    });
    let net::embedder::NetToEmbedderMsg::WebResourceRequested(_, _, sender) =
        requests.recv_timeout(Duration::from_secs(5)).unwrap()
    else {
        panic!("expected intercepted request")
    };
    sender
        .send(embedder_traits::WebResourceResponseMsg::Start(
            embedder_traits::WebResourceResponse::new(url.into_url()),
        ))
        .unwrap();
    cancellation.cancel();
    assert_eq!(
        result.recv_timeout(Duration::from_secs(5)).unwrap(),
        Some(NetworkError::LoadCancelled)
    );
    assert!(sender.is_closed());
    worker.join().unwrap();
}

#[test]
fn an_intercepted_response_cannot_succeed_with_an_incomplete_body() {
    let (proxy, requests) = create_generic_embedder_proxy_and_receiver();
    let mut context = new_fetch_context(None, Some(proxy), None);
    let url = ServoUrl::parse("https://example.test/partial").unwrap();
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .build();
    let worker = std::thread::spawn(move || {
        let net::embedder::NetToEmbedderMsg::WebResourceRequested(_, request, sender) =
            requests.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected intercepted request")
        };
        sender
            .send(embedder_traits::WebResourceResponseMsg::Start(
                embedder_traits::WebResourceResponse::new(request.url.into_url()),
            ))
            .unwrap();
        sender
            .send(embedder_traits::WebResourceResponseMsg::SendBodyData(
                b"partial".to_vec(),
            ))
            .unwrap();
    });
    assert_eq!(
        fetch_with_context(request, &mut context).get_network_error(),
        Some(&NetworkError::LoadCancelled)
    );
    worker.join().unwrap();
}
