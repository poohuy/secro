/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use content_security_policy as csp;
use cookie::Cookie as CookiePair;
use crossbeam_channel::{Receiver, unbounded};
use devtools_traits::{
    ChromeToDevtoolsControlMsg, DevtoolsControlMsg, HttpRequest as DevtoolsHttpRequest,
    HttpResponse as DevtoolsHttpResponse, HttpResponseBody as DevtoolsHttpResponseBody,
    NetworkEvent,
};
use embedder_traits::AuthenticationResponse;
use flate2::Compression;
use flate2::write::{GzEncoder, ZlibEncoder};
use headers::authorization::Basic;
use headers::{
    Authorization, ContentLength, Date, HeaderMapExt, Host, StrictTransportSecurity, UserAgent,
};
use http::header::{self, HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use http::uri::Authority;
use http::{HeaderName, Method, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Body, Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use itertools::Itertools;
use net::async_runtime::spawn_task;
use net::cookie::ServoCookie;
use net::cookie_storage::CookieStorage;
use net::fetch::methods::{self, CancellationListener};
use net::http_loader::{determine_requests_referrer, serialize_origin};
use net::test::DECODER_BUFFER_SIZE;
use net::test_util::make_frame_body;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::http_status::HttpStatus;
use net_traits::request::{
    BackpressureMode, CacheMode, CredentialsMode, Destination, Referrer, Request, RequestBuilder,
    RequestMode, TraversableForUserPrompts, create_request_body_with_content,
};
use net_traits::response::{CacheState, Response, ResponseBody};
use net_traits::{CookieSource, FetchTaskTarget, NetworkError, ReferrerPolicy, get_current_locale};
use parking_lot::{Mutex, RwLock};
use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
use servo_url::{ImmutableOrigin, ServoUrl};
use tokio::sync::{Notify, oneshot, watch};
use url::Url;

use crate::{
    create_generic_embedder_proxy_and_receiver, fetch, fetch_with_context, make_body, make_server,
    make_ssl_server, mock_origin, new_fetch_context, receive_credential_prompt_msgs,
    replace_host_table, spawn_blocking_task,
};

fn assert_cookie_for_domain(
    cookie_jar: &RwLock<CookieStorage>,
    domain: &str,
    cookie: Option<&str>,
) {
    let mut cookie_jar = cookie_jar.write();
    let url = ServoUrl::parse(domain).unwrap();
    let cookies = cookie_jar.cookies_for_url(&url, CookieSource::HTTP);
    assert_eq!(cookies.as_deref(), cookie);
}

fn local_network_context(
    proxy: embedder_traits::GenericEmbedderProxy<net::embedder::NetToEmbedderMsg>,
    proxy_url: &str,
) -> net::fetch::methods::FetchContext {
    let mut context = new_fetch_context(None, Some(proxy), None);
    enable_local_network_checks(&mut context, proxy_url);
    context
}

fn enable_local_network_checks(context: &mut net::fetch::methods::FetchContext, proxy_url: &str) {
    let state = Arc::get_mut(&mut context.state).unwrap();
    state.connection_pools = net::connector::HttpConnectionPools::new(
        net::connector::CACertificates::Default,
        false,
        state.override_manager.clone(),
        net::connector::ProxyConnector::for_test_local_network(proxy_url),
    );
}

fn accept_checked_connection(listener: &TcpListener) -> std::net::TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    listener.set_nonblocking(true).unwrap();
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return socket;
            },
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            },
            Err(e) => panic!("expected connection after consent: {e}"),
        }
    }
}

#[test]
fn local_network_permission_precedes_tcp_and_applies_to_the_exact_destination() {
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;

    use net::embedder::NetToEmbedderMsg;

    for allow in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let url = ServoUrl::parse(&format!("http://{address}/sample")).unwrap();
        let source = ServoUrl::parse("http://shop.example/").unwrap().origin();
        let expected = url.origin();
        let requester = source.clone();
        let (proxy, events) = create_generic_embedder_proxy_and_receiver();
        let mut context = local_network_context(proxy, "");
        let worker = std::thread::spawn(move || {
            loop {
                match events
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap()
                {
                    NetToEmbedderMsg::WebResourceRequested(..) => continue,
                    NetToEmbedderMsg::LocalNetworkAccess(request, reply) => {
                        assert_eq!(request.initiator.as_ref(), Some(&requester));
                        assert_eq!(request.destination, expected);
                        assert!(!request.proxy_dns);
                        listener.set_nonblocking(true).unwrap();
                        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
                        reply.send(allow).unwrap();
                        break;
                    },
                    _ => panic!("unexpected embedder event"),
                }
            }
            if allow {
                let mut socket = accept_checked_connection(&listener);
                let mut header = [0; 512];
                assert!(socket.read(&mut header).unwrap() > 0);
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nCache-Control: max-age=600\r\nConnection: close\r\n\r\nok",
                    )
                    .unwrap();
            }
        });
        let request = RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            UrlWithBlobClaim::for_url(url).unwrap(),
            Referrer::NoReferrer,
        )
        .origin(source)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::NoCors)
        .build();
        let response = fetch_with_context(request.clone(), &mut context);
        worker.join().unwrap();
        if allow {
            assert_eq!(response.actual_response().status, StatusCode::OK);
            let repeat = fetch_with_context(request, &mut context);
            assert!(matches!(
                repeat.get_network_error(),
                Some(NetworkError::LocalNetworkAccessDenied)
            ));
        } else {
            assert!(matches!(
                response.get_network_error(),
                Some(NetworkError::LocalNetworkAccessDenied)
            ));
        }
    }
}

#[test]
fn sandboxed_top_level_navigation_rejects_enforced_opener_policy() {
    use content_security_policy::sandboxing_directive::SandboxingFlagSet;
    use net_traits::{ChannelFetchTaskTarget, NavigationObserver};
    use servo_base::generic_channel::{self, GenericCallback};

    let (server, url) = make_server(|request, response| {
        let path = request.uri().path();
        if path != "/final" {
            response
                .headers_mut()
                .insert("cross-origin-opener-policy", "same-origin".parse().unwrap());
        }
        if matches!(path, "/sandbox" | "/redirect") {
            response.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY,
                "sandbox allow-same-origin".parse().unwrap(),
            );
        }
        if path == "/redirect" {
            *response.status_mut() = http::StatusCode::FOUND;
            response
                .headers_mut()
                .insert(header::LOCATION, "/final".parse().unwrap());
        }
        *response.body_mut() = make_body(b"document".to_vec());
    });
    for (path, flags, blocked) in [
        ("/plain", SandboxingFlagSet::empty(), false),
        (
            "/plain",
            SandboxingFlagSet::SANDBOXED_SCRIPTS_BROWSING_CONTEXT_FLAG,
            true,
        ),
        ("/sandbox", SandboxingFlagSet::empty(), true),
        ("/redirect", SandboxingFlagSet::empty(), true),
        (
            "/final",
            SandboxingFlagSet::SANDBOXED_SCRIPTS_BROWSING_CONTEXT_FLAG,
            false,
        ),
    ] {
        let request = RequestBuilder::new(
            None,
            UrlWithBlobClaim::for_url(url.join(path).unwrap()).unwrap(),
            Referrer::NoReferrer,
        )
        .mode(RequestMode::Navigate)
        .destination(Destination::Document)
        .origin(url.origin())
        .policy_container(Default::default())
        .build();
        let (observer, _observations) = generic_channel::channel().unwrap();
        let mut target = ChannelFetchTaskTarget {
            sender: GenericCallback::new(|_| {}).unwrap(),
            navigation_result: Some(NavigationObserver {
                sender: observer,
                ancestors: vec![],
                target_sandbox_flags: flags,
                handoff: None,
            }),
            expect_backpressure: false,
        };
        let context = new_fetch_context(None, None, None);
        let response =
            spawn_blocking_task(
                async move { methods::fetch(request, &mut target, &context).await },
            );
        assert_eq!(
            response.get_network_error(),
            blocked.then_some(&NetworkError::ContentSecurityPolicy),
            "{path}"
        );
    }
    server.close();
}

#[test]
fn a_fresh_cache_hit_needs_no_network_permission() {
    let (server, url) = make_server(|_, response| {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=600"),
        );
        *response.body_mut() = make_body(b"cached".to_vec());
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |mode| {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .origin(url.origin())
            .mode(RequestMode::SameOrigin)
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .cache_mode(mode)
            .build()
    };
    let seed = fetch_with_context(build(CacheMode::Default), &mut context);
    assert_eq!(seed.actual_response().status, StatusCode::OK);
    server.close();
    enable_local_network_checks(&mut context, "");
    let hit = fetch_with_context(build(CacheMode::Default), &mut context);
    assert_eq!(
        *hit.actual_response().body.lock(),
        ResponseBody::Done(b"cached".to_vec())
    );
    let reload = fetch_with_context(build(CacheMode::Reload), &mut context);
    assert!(matches!(
        reload.get_network_error(),
        Some(NetworkError::LocalNetworkAccessDenied)
    ));
}

#[test]
fn local_network_redirect_checks_the_new_listener_before_connecting() {
    use net::embedder::NetToEmbedderMsg;

    let denied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let target = denied.local_addr().unwrap();
    let (server, url) = make_server(move |_, response| {
        *response.status_mut() = StatusCode::FOUND;
        response.headers_mut().insert(
            header::LOCATION,
            format!("http://{target}/second").parse().unwrap(),
        );
    });
    let first = url.origin();
    let (proxy, events) = create_generic_embedder_proxy_and_receiver();
    let mut context = local_network_context(proxy, "");
    let decisions = std::thread::spawn(move || {
        for (origin, allow) in [
            (first, true),
            (
                ServoUrl::parse(&format!("http://{target}"))
                    .unwrap()
                    .origin(),
                false,
            ),
        ] {
            loop {
                if let NetToEmbedderMsg::LocalNetworkAccess(query, reply) =
                    events.recv_timeout(Duration::from_secs(10)).unwrap()
                {
                    assert_eq!(query.destination, origin);
                    assert_eq!(query.first_hop, allow);
                    reply.send(allow).unwrap();
                    break;
                }
            }
        }
    });
    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .mode(RequestMode::NoCors)
        .build();
    let response = fetch_with_context(request, &mut context);
    decisions.join().unwrap();
    server.close();
    assert!(matches!(
        response.get_network_error(),
        Some(NetworkError::LocalNetworkAccessDenied)
    ));
    denied.set_nonblocking(true).unwrap();
    assert_eq!(
        denied.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn proxy_connect_uses_the_authorized_name_after_consent() {
    use net::embedder::NetToEmbedderMsg;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let proxy_address = format!("http://{}", listener.local_addr().unwrap());
    let (proxy, events) = create_generic_embedder_proxy_and_receiver();
    let mut context = local_network_context(proxy, &proxy_address);
    let url = ServoUrl::parse("http://fixture.invalid/test").unwrap();
    let expected = url.origin();
    let server = std::thread::spawn(move || {
        loop {
            if let NetToEmbedderMsg::LocalNetworkAccess(query, reply) =
                events.recv_timeout(Duration::from_secs(10)).unwrap()
            {
                assert_eq!(query.destination, expected);
                assert!(query.proxy_dns && query.peers.is_empty());
                listener.set_nonblocking(true).unwrap();
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                reply.send(true).unwrap();
                break;
            }
        }
        let mut socket = accept_checked_connection(&listener);
        let mut headers = BufReader::new(&socket).lines();
        assert!(
            headers
                .next()
                .unwrap()
                .unwrap()
                .starts_with("CONNECT fixture.invalid:80 ")
        );
        while !headers.next().unwrap().unwrap().is_empty() {}
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .unwrap();
        let mut headers = BufReader::new(&socket).lines();
        assert!(headers.next().unwrap().unwrap().starts_with("GET "));
        while !headers.next().unwrap().unwrap().is_empty() {}
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::for_url(url).unwrap(),
        Referrer::NoReferrer,
    )
    .origin(mock_origin())
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .mode(RequestMode::NoCors)
    .build();
    let response = fetch_with_context(request, &mut context);
    server.join().unwrap();
    assert_eq!(response.actual_response().status, StatusCode::OK);
}

fn recv_http_request(devtools_port: &Receiver<DevtoolsControlMsg>) -> DevtoolsHttpRequest {
    match devtools_port.recv().unwrap() {
        DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::NetworkEvent(_, net_event)) => {
            match net_event {
                NetworkEvent::HttpRequest(req) => req,
                NetworkEvent::HttpRequestUpdate(req) => req,
                other => panic!("Expected HttpRequest but got: {:?}", other),
            }
        },
        other => panic!("Expected NetworkEvent but got: {:?}", other),
    }
}

fn recv_all_network_events(devtools_port: Receiver<DevtoolsControlMsg>) -> Vec<NetworkEvent> {
    let mut events = vec![];
    while let Ok(msg) = devtools_port.recv() {
        match msg {
            DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::NetworkEvent(
                _,
                net_event,
            )) => events.push(net_event),
            other => panic!("Expected NetworkEvent but got: {:?}", other),
        }
    }
    events
}

pub fn expect_devtools_http_request(
    devtools_port: &Receiver<DevtoolsControlMsg>,
) -> (DevtoolsHttpRequest, DevtoolsHttpRequest) {
    (
        recv_http_request(devtools_port),
        recv_http_request(devtools_port),
    )
}

fn pluck<F: Fn(&NetworkEvent) -> bool>(events: &mut Vec<NetworkEvent>, f: F) -> NetworkEvent {
    let Some(idx) = events.iter().position(f) else {
        panic!("No matching network event")
    };
    events.remove(idx)
}

#[track_caller]
fn expect_request(events: &mut Vec<NetworkEvent>) -> DevtoolsHttpRequest {
    let event = pluck(events, |event| {
        matches!(event, NetworkEvent::HttpRequest(_))
    });
    match event {
        NetworkEvent::HttpRequest(req) => req,
        _ => unreachable!(),
    }
}

#[track_caller]
fn expect_request_update(events: &mut Vec<NetworkEvent>) -> DevtoolsHttpRequest {
    let event = pluck(events, |event| {
        matches!(event, NetworkEvent::HttpRequestUpdate(_))
    });
    match event {
        NetworkEvent::HttpRequestUpdate(req) => req,
        _ => unreachable!(),
    }
}

#[track_caller]
fn expect_response(events: &mut Vec<NetworkEvent>) -> DevtoolsHttpResponse {
    let event = pluck(events, |event| {
        matches!(event, NetworkEvent::HttpResponse(_))
    });
    match event {
        NetworkEvent::HttpResponse(resp) => resp,
        _ => unreachable!(),
    }
}

pub fn expect_devtools_http_response(
    devtools_port: &Receiver<DevtoolsControlMsg>,
) -> DevtoolsHttpResponse {
    loop {
        match devtools_port.recv().unwrap() {
            DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::NetworkEvent(
                _,
                net_event_response,
            )) => match net_event_response {
                NetworkEvent::HttpResponse(httpresponse) => return httpresponse,
                NetworkEvent::SecurityInfo(_) => continue,
                other => panic!("Expected HttpResponse but got: {:?}", other),
            },
            other => panic!("Expected NetworkEvent but got: {:?}", other),
        }
    }
}

pub fn devtools_response_with_body(
    devtools_port: &Receiver<DevtoolsControlMsg>,
) -> DevtoolsHttpResponse {
    let devhttpresponses = vec![
        expect_devtools_http_response(devtools_port),
        expect_devtools_http_response(devtools_port),
    ];
    devhttpresponses
        .into_iter()
        .find(|resp| resp.body.is_some())
        .expect("One of the responses should have a body")
}

#[test]
fn test_check_default_headers_loaded_in_every_request() {
    let expected_headers = Arc::new(Mutex::new(None));
    let expected_headers_clone = expected_headers.clone();
    let handler = move |request: HyperRequest<Incoming>,
                        _: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
        assert_eq!(
            request.headers().clone(),
            expected_headers_clone.lock().take().unwrap()
        );
    };
    let (server, url) = make_server(handler);

    let mut headers = HeaderMap::new();

    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, deflate, br, zstd"),
    );

    headers.typed_insert(Host::from(
        format!("{}:{}", url.host_str().unwrap(), url.port().unwrap())
            .parse::<Authority>()
            .unwrap(),
    ));

    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );

    headers.insert(header::ACCEPT_LANGUAGE, get_current_locale().1.clone());

    headers.typed_insert::<UserAgent>(crate::DEFAULT_USER_AGENT.parse().unwrap());

    // Append fetch metadata headers
    headers.insert(
        HeaderName::from_static("sec-fetch-dest"),
        HeaderValue::from_static("document"),
    );
    headers.insert(
        HeaderName::from_static("sec-fetch-mode"),
        HeaderValue::from_static("no-cors"),
    );
    headers.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    );

    *expected_headers.lock() = Some(headers.clone());

    // Testing for method.GET
    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = dbg!(fetch(request, None));
    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );

    // Testing for method.POST
    let mut post_headers = headers.clone();
    post_headers.typed_insert(ContentLength(0_u64));
    let url_str = url.as_str();
    // request gets header "Origin: http://example.com" but expected_headers has
    // "Origin: http://example.com/" which do not match for equality so strip trailing '/'
    post_headers.insert(
        header::ORIGIN,
        HeaderValue::from_str(&url_str[..url_str.len() - 1]).unwrap(),
    );
    *expected_headers.lock() = Some(post_headers);
    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::POST)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);
    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );

    server.close();
}

#[test]
fn test_load_when_request_is_not_get_or_head_and_there_is_no_body_content_length_should_be_set_to_0()
 {
    let handler = move |request: HyperRequest<Incoming>,
                        _: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
        assert_eq!(
            request.headers().typed_get::<ContentLength>(),
            Some(ContentLength(0))
        );
    };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::POST)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);
    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );

    server.close();
}

#[test]
fn test_request_and_response_data_with_network_messages() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .typed_insert(Host::from("foo.bar".parse::<Authority>().unwrap()));
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut request_headers = HeaderMap::new();
    request_headers.typed_insert(Host::from("bar.foo".parse::<Authority>().unwrap()));
    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .headers(request_headers)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let (devtools_chan, devtools_port) = unbounded();
    let response = fetch(request, Some(devtools_chan));
    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );

    server.close();

    // notification received from devtools
    let devhttprequests = expect_devtools_http_request(&devtools_port);
    let devhttpresponse = devtools_response_with_body(&devtools_port);

    // Creating default headers for request
    let mut headers = HeaderMap::new();

    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );

    headers.insert(header::ACCEPT_LANGUAGE, get_current_locale().1.clone());

    headers.typed_insert::<UserAgent>(crate::DEFAULT_USER_AGENT.parse().unwrap());

    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, deflate, br, zstd"),
    );

    // Append fetch metadata headers
    headers.insert(
        HeaderName::from_static("sec-fetch-dest"),
        HeaderValue::from_static("document"),
    );
    headers.insert(
        HeaderName::from_static("sec-fetch-mode"),
        HeaderValue::from_static("no-cors"),
    );
    headers.insert(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("cross-site"),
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
        destination: Destination::Document,
        is_xhr: false,
        browsing_context_id: TEST_WEBVIEW_ID.into(),
    };

    let content = "Yay!";
    let mut response_headers = HeaderMap::new();
    response_headers.typed_insert(ContentLength(content.len() as u64));
    response_headers.typed_insert(Host::from("foo.bar".parse::<Authority>().unwrap()));
    response_headers.typed_insert(
        devhttpresponse
            .headers
            .as_ref()
            .unwrap()
            .typed_get::<Date>()
            .unwrap(),
    );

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
fn test_devtools_response_body_truncated_over_default_limit() {
    let limit =
        servo_config::prefs::Preferences::default().devtools_network_response_body_limit as usize;
    let content: Vec<u8> = (0..limit + 100).map(|i| (i % 251) as u8).collect();

    let content_for_handler = content.clone();
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(content_for_handler.clone());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let (devtools_chan, devtools_port) = unbounded();
    let response = fetch(request, Some(devtools_chan));
    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );
    server.close();

    let _ = expect_devtools_http_request(&devtools_port);
    let devhttpresponse = devtools_response_with_body(&devtools_port);

    assert!(
        devhttpresponse
            .body
            .as_ref()
            .expect("devtools should receive a body")
            .truncated
    );
    let body = devhttpresponse
        .body
        .expect("devtools should receive a body");
    assert_eq!(body.data.len(), limit);
    assert_eq!(&body.data[..], &content[..limit]);
    assert_eq!(body.content_size, content.len());
}

#[test]
fn test_request_and_response_message_from_devtool_without_pipeline_id() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .typed_insert(Host::from("foo.bar".parse::<Authority>().unwrap()));
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(None)
        .policy_container(Default::default())
        .build();

    let (devtools_chan, devtools_port) = unbounded();
    let response = fetch(request, Some(devtools_chan));
    assert!(response.actual_response().status.code().is_success());

    server.close();

    // notification received from devtools
    assert!(devtools_port.try_recv().is_err());
}

#[test]
fn test_redirected_request_to_devtools() {
    let post_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::GET);
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (post_server, post_url) = make_server(post_handler);

    let post_redirect_url = post_url.clone();
    let pre_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::POST);
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&post_redirect_url.to_string()).unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (pre_server, pre_url) = make_server(pre_handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), pre_url.clone(), Referrer::NoReferrer)
        .method(Method::POST)
        .destination(Destination::Document)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(mock_origin())
        .policy_container(Default::default())
        .build();

    let (devtools_chan, devtools_port) = unbounded();
    fetch(request, Some(devtools_chan));

    pre_server.close();
    post_server.close();

    let mut events = recv_all_network_events(devtools_port);
    let first_request = expect_request(&mut events);
    let first_request_update = expect_request_update(&mut events);
    let first_response = expect_response(&mut events);

    assert_eq!(first_request.method, Method::POST);
    assert_eq!(first_request.url, pre_url.url());
    assert_eq!(
        first_response.status,
        HttpStatus::from(StatusCode::MOVED_PERMANENTLY)
    );
    assert_eq!(first_request.method, first_request_update.method);
    assert_eq!(first_request.url, first_request_update.url);

    let second_request = expect_request(&mut events);
    let second_request_update = expect_request_update(&mut events);
    let second_response = expect_response(&mut events);

    assert_eq!(second_request.method, Method::GET);
    assert_eq!(second_request.url, post_url.url());
    assert_eq!(second_response.status, HttpStatus::default());
    assert_eq!(second_request.method, second_request_update.method);
    assert_eq!(second_request.url, second_request_update.url);
}

#[test]
fn navigation_redirect_chain_publishes_only_final_headers_and_keeps_request_changes() {
    use net_traits::{ChannelFetchTaskTarget, FetchResponseMsg};
    use servo_base::generic_channel::{self, GenericCallback};

    let (seen_tx, seen) = unbounded();
    let final_seen = seen_tx.clone();
    let (destination_server, destination) = make_server(move |req, res| {
        final_seen
            .send((
                req.uri().path().to_owned(),
                req.method().clone(),
                req.headers().clone(),
            ))
            .unwrap();
        if req.uri().path() == "/hop" {
            *res.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            res.headers_mut()
                .insert(header::LOCATION, "/final".parse().unwrap());
        } else {
            res.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY_REPORT_ONLY,
                "sandbox".parse().unwrap(),
            );
            *res.body_mut() = make_body(b"final page".to_vec());
        }
    });
    let mut ip_destination = destination.url().into_url();
    ip_destination.set_host(Some("127.0.0.1")).unwrap();
    let destination = ServoUrl::from_url(ip_destination);
    let hop = destination.join("/hop").unwrap();
    let (source_server, source) = make_server(move |req, res| {
        seen_tx
            .send((
                req.uri().path().to_owned(),
                req.method().clone(),
                req.headers().clone(),
            ))
            .unwrap();
        *res.status_mut() = StatusCode::SEE_OTHER;
        res.headers_mut()
            .insert(header::LOCATION, hop.as_str().parse().unwrap());
    });
    let mut builder = RequestBuilder::new(None, source.clone(), Referrer::NoReferrer)
        .mode(RequestMode::Navigate)
        .destination(Destination::Document)
        .origin(source.origin())
        .method(Method::POST)
        .body(Some(create_request_body_with_content("form".to_owned())))
        .policy_container(Default::default());
    builder
        .headers
        .insert(header::AUTHORIZATION, "Bearer fixture".parse().unwrap());
    builder
        .headers
        .insert(header::COOKIE, "embedded=first".parse().unwrap());
    builder
        .headers
        .insert("cookie2", "embedded=legacy".parse().unwrap());
    builder
        .headers
        .insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
    let id = builder.id;
    let final_url = destination.join("/final").unwrap();
    let (observer, observations) = generic_channel::channel().unwrap();
    let (headers_tx, headers) = unbounded();
    let (selected_tx, selected) = unbounded();
    let (events_tx, events) = unbounded();
    let final_renderer = GenericCallback::new(move |msg| {
        let msg = msg.unwrap();
        if let FetchResponseMsg::ProcessResponse(request_id, Ok(ref metadata)) = msg {
            headers_tx
                .send((
                    request_id,
                    metadata.metadata().final_url.clone(),
                    observations
                        .try_recv()
                        .ok()
                        .expect("network observation precedes final renderer headers"),
                ))
                .unwrap();
        }
        events_tx.send(msg).unwrap();
    })
    .unwrap();
    let select = GenericCallback::new(move |msg| {
        selected_tx.send(msg.unwrap()).unwrap();
    })
    .unwrap();
    let (pre_tx, pre) = unbounded();
    let mut target = ChannelFetchTaskTarget {
        sender: GenericCallback::new(move |msg| {
            pre_tx.send(msg.unwrap()).unwrap();
        })
        .unwrap(),
        navigation_result: Some(net_traits::NavigationObserver {
            handoff: Some(net_traits::NavigationHandoff::new(select)),
            sender: observer,
            ancestors: vec![],
            target_sandbox_flags: Default::default(),
        }),
        expect_backpressure: false,
    };
    let context = new_fetch_context(None, None, None);
    let worker = std::thread::spawn(move || {
        spawn_blocking_task(
            async move { methods::fetch(builder.build(), &mut target, &context).await },
        )
    });
    let ready = selected
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    assert_eq!(ready.url, final_url);
    assert!(!ready.isolate);
    assert!(events.try_recv().is_err());
    ready.bind.send(final_renderer).unwrap();
    let response = worker.join().unwrap();
    let mut body = vec![];
    for event in events.try_iter() {
        if let FetchResponseMsg::ProcessResponseChunk(_, chunk) = event {
            body.extend_from_slice(&chunk);
        }
    }
    assert_eq!(body, b"final page");
    assert!(
        pre.try_iter()
            .all(|event| matches!(event, FetchResponseMsg::ProcessRequestBody(_)))
    );
    assert_eq!(response.actual_response().url(), Some(&final_url));
    let (received_id, delivered_url, receipt) = headers.try_recv().unwrap();
    assert_eq!(id, received_id);
    assert_eq!(delivered_url, final_url);
    assert_eq!(receipt.url, final_url);
    assert!(!receipt.origin_sandboxed);
    assert!(headers.try_recv().is_err());
    let hops: Vec<_> = seen.try_iter().collect();
    assert_eq!(hops.len(), 3);
    assert_eq!(hops[0].1, Method::POST);
    assert!(hops[0].2.contains_key(header::AUTHORIZATION));
    assert_eq!(hops[0].2[header::COOKIE], "embedded=first");
    assert_eq!(hops[0].2["cookie2"], "embedded=legacy");
    for ((path, method, headers), expected) in hops[1..].iter().zip(["/hop", "/final"]) {
        assert_eq!(path, expected);
        assert_eq!(method, Method::GET);
        assert!(!headers.contains_key(header::COOKIE));
        assert!(!headers.contains_key("cookie2"));
        assert!(!headers.contains_key(header::AUTHORIZATION));
        assert!(!headers.contains_key(header::CONTENT_TYPE));
        assert!(!headers.contains_key(header::CONTENT_LENGTH));
    }
    source_server.close();
    destination_server.close();
}

#[test]
fn cancelling_or_abandoning_a_sandboxed_navigation_keeps_the_document_in_the_network_component() {
    use net_traits::{ChannelFetchTaskTarget, NavigationHandoff, NavigationObserver};
    use servo_base::generic_channel::{self, GenericCallback};

    let (server, url) = make_server(|_, res| {
        res.headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, "sandbox".parse().unwrap());
        *res.body_mut() = make_body(b"private document".to_vec());
    });
    for cancel in [false, true] {
        let builder = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::Navigate)
            .destination(Destination::Document)
            .origin(url.origin())
            .policy_container(Default::default());
        let (observer, receipt) = generic_channel::channel().unwrap();
        let (select, selected) = GenericCallback::new_blocking().unwrap();
        let (original, events) = GenericCallback::new_blocking().unwrap();
        let mut target = ChannelFetchTaskTarget {
            sender: original,
            navigation_result: Some(NavigationObserver {
                sender: observer,
                ancestors: vec![],
                target_sandbox_flags: Default::default(),
                handoff: Some(NavigationHandoff::new(select)),
            }),
            expect_backpressure: false,
        };
        let context = new_fetch_context(None, None, None);
        let cancellation = context.cancellation_listener.clone();
        let (finished, response) = crossbeam_channel::bounded(1);
        let worker = std::thread::spawn(move || {
            let result = spawn_blocking_task(async move {
                methods::fetch(builder.build(), &mut target, &context).await
            });
            finished.send(result).unwrap();
        });
        let timeout = std::time::Duration::from_secs(10);
        let ready = selected
            .try_recv_timeout(timeout)
            .ok()
            .expect("final response selection");
        assert!(ready.isolate);
        assert_eq!(ready.url, url.url());
        if cancel {
            cancellation.cancel();
            // Keep the binder live to ensure cancellation alone releases the waiter.
            let result = response.recv_timeout(timeout).unwrap();
            assert!(matches!(
                result.get_network_error(),
                Some(NetworkError::LoadCancelled)
            ));
            drop(ready);
        } else {
            drop(ready);
            let result = response.recv_timeout(timeout).unwrap();
            assert!(matches!(
                result.get_network_error(),
                Some(NetworkError::LoadCancelled)
            ));
        }
        worker.join().unwrap();
        assert!(receipt.try_recv().is_err());
        assert!(events.try_recv().is_err());
    }
    server.close();
}

#[test]
fn fetch_delivers_only_authorized_body_bytes_after_the_final_headers() {
    use base64::Engine;
    use net_traits::{ChannelFetchTaskTarget, FetchResponseMsg, NavigationObserver};
    use servo_base::generic_channel::{self, GenericCallback};
    use sha2::{Digest, Sha256};

    let body = b"static document";
    let (server, url) = make_server(move |_, response| {
        response
            .headers_mut()
            .insert(header::X_FRAME_OPTIONS, "SAMEORIGIN".parse().unwrap());
        *response.body_mut() = make_body(body.to_vec());
    });
    let valid = format!(
        "sha256-{}",
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body))
    );
    let foreign = ServoUrl::parse("https://foreign.example/")
        .unwrap()
        .origin();
    for (ancestor, integrity, expected) in [
        (url.origin(), valid.as_str(), None),
        (
            url.origin(),
            "sha256-wrong",
            Some(NetworkError::SubresourceIntegrity),
        ),
        (
            url.origin(),
            "sha256-!",
            Some(NetworkError::SubresourceIntegrity),
        ),
        (foreign, "", Some(NetworkError::ContentSecurityPolicy)),
    ] {
        let (sender, receipts) = generic_channel::channel().unwrap();
        let (events_tx, events) = unbounded();
        let mut target = ChannelFetchTaskTarget {
            sender: GenericCallback::new(move |event| events_tx.send(event.unwrap()).unwrap())
                .unwrap(),
            navigation_result: Some(NavigationObserver {
                handoff: None,
                sender,
                ancestors: vec![ancestor],
                target_sandbox_flags: Default::default(),
            }),
            expect_backpressure: false,
        };
        let mut request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::Navigate)
            .origin(url.origin())
            .destination(Destination::Document)
            .policy_container(Default::default())
            .build();
        request.integrity_metadata = integrity.to_owned();
        let context = new_fetch_context(None, None, None);
        spawn_blocking_task(async move { methods::fetch(request, &mut target, &context).await });
        let mut headers = false;
        let mut eof = false;
        let mut bytes = Vec::new();
        for event in events.try_iter() {
            match event {
                FetchResponseMsg::ProcessResponse(_, result) => {
                    assert!(!headers);
                    assert_eq!(result.err(), expected);
                    headers = true;
                },
                FetchResponseMsg::ProcessResponseChunk(_, chunk) => {
                    assert!(headers && !eof && expected.is_none());
                    bytes.extend_from_slice(&chunk);
                },
                FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
                    assert!(headers && !eof);
                    assert_eq!(result.err(), expected);
                    eof = true;
                },
                _ => {},
            }
        }
        assert!(eof);
        assert_eq!(
            bytes,
            if expected.is_none() {
                body.as_slice()
            } else {
                &[]
            }
        );
        assert_eq!(receipts.try_recv().is_ok(), expected.is_none());
    }
    server.close();
}

#[test]
fn test_load_when_redirecting_from_a_post_should_rewrite_next_request_as_get() {
    let post_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::GET);
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (post_server, post_url) = make_server(post_handler);

    let post_redirect_url = post_url.clone();
    let pre_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::POST);
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&post_redirect_url.to_string()).unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (pre_server, pre_url) = make_server(pre_handler);

    let request = RequestBuilder::new(None, pre_url.clone(), Referrer::NoReferrer)
        .method(Method::POST)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    pre_server.close();
    post_server.close();

    assert!(response.to_actual().status.code().is_success());
}

#[test]
fn test_load_should_decode_the_response_as_deflate_when_response_headers_have_content_encoding_deflate()
 {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::CONTENT_ENCODING,
                HeaderValue::from_static("deflate"),
            );
            let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
            e.write_all(b"Yay!").unwrap();
            let encoded_content = e.finish().unwrap();
            *response.body_mut() = make_body(encoded_content);
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    let internal_response = response.internal_response.unwrap();
    assert!(internal_response.status.clone().code().is_success());
    assert_eq!(
        *internal_response.body.lock(),
        ResponseBody::Done(b"Yay!".to_vec())
    );
}

#[test]
fn test_load_should_decode_the_response_as_gzip_when_response_headers_have_content_encoding_gzip() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            let mut e = GzEncoder::new(Vec::new(), Compression::default());
            e.write_all(b"Yay!").unwrap();
            let encoded_content = e.finish().unwrap();
            *response.body_mut() = make_body(encoded_content);
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    let internal_response = response.internal_response.unwrap();
    assert!(internal_response.status.clone().code().is_success());
    assert_eq!(
        *internal_response.body.lock(),
        ResponseBody::Done(b"Yay!".to_vec())
    );
}

#[test]
fn test_load_doesnt_send_request_body_on_any_redirect() {
    let post_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(request.size_hint().exact(), Some(0));
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (post_server, post_url) = make_server(post_handler);

    let post_redirect_url = post_url.clone();
    let pre_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.size_hint().exact(), Some(13));
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&post_redirect_url.to_string()).unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (pre_server, pre_url) = make_server(pre_handler);

    let content = "Body on POST!";
    let request_body = create_request_body_with_content(content.to_string());

    let request = RequestBuilder::new(None, pre_url.clone(), Referrer::NoReferrer)
        .body(Some(request_body))
        .method(Method::POST)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    pre_server.close();
    post_server.close();

    assert!(response.to_actual().status.code().is_success());
}

#[test]
fn test_load_doesnt_add_host_to_hsts_list_when_url_is_http_even_if_hsts_headers_are_present() {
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
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let mut context = new_fetch_context(None, None, None);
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
fn test_load_sets_cookies_in_the_resource_manager_when_it_get_set_cookie_header_in_response() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::SET_COOKIE,
                HeaderValue::from_static("mozillaIs=theBest"),
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut context = new_fetch_context(None, None, None);

    assert_cookie_for_domain(&context.state.cookie_jar, url.as_str(), None);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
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

    assert_cookie_for_domain(
        &context.state.cookie_jar,
        url.as_str(),
        Some("mozillaIs=theBest"),
    );
}

#[test]
fn test_load_sets_requests_cookies_header_for_url_by_getting_cookies_from_the_resource_manager() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(
                request.headers().get(header::COOKIE).unwrap().as_bytes(),
                b"mozillaIs=theBest"
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut context = new_fetch_context(None, None, None);

    {
        let mut cookie_jar = context.state.cookie_jar.write();
        let cookie = ServoCookie::new_wrapped(
            CookiePair::new("mozillaIs".to_owned(), "theBest".to_owned()),
            &url,
            CookieSource::HTTP,
        )
        .unwrap();
        cookie_jar.push(cookie, &url, CookieSource::HTTP);
    }

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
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
}

#[test]
fn test_load_sends_cookie_if_nonhttp() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(
                request.headers().get(header::COOKIE).unwrap().as_bytes(),
                b"mozillaIs=theBest"
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut context = new_fetch_context(None, None, None);

    {
        let mut cookie_jar = context.state.cookie_jar.write();
        let cookie = ServoCookie::new_wrapped(
            CookiePair::new("mozillaIs".to_owned(), "theBest".to_owned()),
            &url,
            CookieSource::NonHTTP,
        )
        .unwrap();
        cookie_jar.push(cookie, &url, CookieSource::HTTP);
    }

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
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
}

#[test]
fn test_cookie_set_with_httponly_should_not_be_available_using_getcookiesforurl() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::SET_COOKIE,
                HeaderValue::from_static("mozillaIs=theBest; HttpOnly"),
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut context = new_fetch_context(None, None, None);

    assert_cookie_for_domain(&context.state.cookie_jar, url.as_str(), None);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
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

    assert_cookie_for_domain(
        &context.state.cookie_jar,
        url.as_str(),
        Some("mozillaIs=theBest"),
    );
    let mut cookie_jar = context.state.cookie_jar.write();
    assert!(
        cookie_jar
            .cookies_for_url(&url, CookieSource::NonHTTP)
            .is_none()
    );
}

#[test]
fn test_when_cookie_received_marked_secure_is_ignored_for_http() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::SET_COOKIE,
                HeaderValue::from_static("mozillaIs=theBest; Secure"),
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut context = new_fetch_context(None, None, None);

    assert_cookie_for_domain(&context.state.cookie_jar, url.as_str(), None);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert!(response.actual_response().status.code().is_success());

    assert_cookie_for_domain(&context.state.cookie_jar, url.as_str(), None);
}

#[test]
fn test_load_sets_content_length_to_length_of_request_body() {
    let content = "This is a request body";
    let content_bytes = content.as_bytes();
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let content_length = ContentLength(content_bytes.len() as u64);
            assert_eq!(
                request.headers().typed_get::<ContentLength>(),
                Some(content_length)
            );
            *response.body_mut() = make_body(content_bytes.to_vec());
        };
    let (server, url) = make_server(handler);

    let request_body = create_request_body_with_content(content.to_string());

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::POST)
        .body(Some(request_body))
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();
    assert!(
        response.get_network_error().is_none(),
        "{:?}",
        response.get_network_error()
    );
    assert!(response.actual_response().status.code().is_success());
    assert_eq!(
        *response.actual_response().body.lock(),
        ResponseBody::Done(content_bytes.to_vec())
    );
}

#[test]
fn streamed_uploads_keep_byte_order_and_incomplete_buffered_uploads_stay_off_the_wire() {
    use ipc_channel::ipc;
    use ipc_channel::router::ROUTER;
    use net_traits::request::{BodyChunkRequest, BodyChunkResponse, BodySource, RequestBody};
    use servo_base::generic_channel::GenericSharedMemory;

    let (seen_tx, seen) = unbounded();
    let (server, url) = make_server(move |req, response| {
        seen_tx.send(()).unwrap();
        *response.body_mut() = req.into_body().boxed();
    });
    let chunks: Vec<Vec<u8>> = (0..32).map(|n| vec![n; 513]).collect();
    for (source, bytes, abort) in [
        (BodySource::Null, None, false),
        (BodySource::Object, Some(1), false),
        (BodySource::Object, Some(32 * 513 + 1), false),
        (BodySource::Object, None, true),
    ] {
        let success = source == BodySource::Null;
        let (request, input) = ipc::channel().unwrap();
        let pieces = chunks.clone();
        let mut index = 0;
        let mut output = None;
        ROUTER.add_typed_route(
            input,
            Box::new(move |msg| match msg {
                Ok(BodyChunkRequest::Connect(sender)) => output = Some(sender),
                Ok(BodyChunkRequest::Chunk) => {
                    if abort && index == 1 {
                        output = None;
                    } else if let Some(sender) = &output {
                        if let Some(piece) = pieces.get(index) {
                            let _ = sender.send(BodyChunkResponse::Chunk(
                                GenericSharedMemory::from_bytes(piece),
                            ));
                            index += 1;
                        } else {
                            let _ = sender.send(BodyChunkResponse::Done);
                            output = None;
                        }
                    }
                },
                _ => {},
            }),
        );
        let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .method(Method::POST)
            .mode(RequestMode::Navigate)
            .destination(Destination::Document)
            .origin(url.origin())
            .body(Some(RequestBody::new(request, source, bytes)))
            .policy_container(Default::default())
            .build();
        let response = fetch(request, None);
        if success {
            assert!(
                response.get_network_error().is_none(),
                "{:?}",
                response.get_network_error()
            );
            assert_eq!(
                *response.actual_response().body.lock(),
                ResponseBody::Done(chunks.concat())
            );
            assert!(seen.try_recv().is_ok());
        } else {
            assert!(matches!(
                response.get_network_error(),
                Some(NetworkError::ConnectionFailure)
            ));
            assert!(seen.try_recv().is_err());
        }
    }
    server.close();
}

#[test]
fn preserved_post_redirects_replay_the_complete_byte_source() {
    let (server, url) = make_server(|request, response| {
        assert_eq!(request.method(), Method::POST);
        match request.uri().path() {
            "/" => {
                *response.status_mut() = StatusCode::TEMPORARY_REDIRECT;
                response
                    .headers_mut()
                    .insert(header::LOCATION, "/next".parse().unwrap());
            },
            "/next" => {
                *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
                response
                    .headers_mut()
                    .insert(header::LOCATION, "/final".parse().unwrap());
            },
            "/final" => *response.body_mut() = request.into_body().boxed(),
            _ => unreachable!(),
        }
    });
    let content = "ordinary form data";
    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::POST)
        .mode(RequestMode::Navigate)
        .destination(Destination::Document)
        .origin(url.origin())
        .body(Some(create_request_body_with_content(content.to_owned())))
        .policy_container(Default::default())
        .build();
    let response = fetch(request, None);
    assert!(
        response.get_network_error().is_none(),
        "{:?}",
        response.get_network_error()
    );
    assert_eq!(
        *response.actual_response().body.lock(),
        ResponseBody::Done(content.as_bytes().to_vec())
    );
    server.close();
}

#[test]
fn test_load_uses_explicit_accept_from_headers_in_load_data() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(
                request
                    .headers()
                    .get(header::ACCEPT)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "text/html"
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut accept_headers = HeaderMap::new();
    accept_headers.insert(header::ACCEPT, HeaderValue::from_static("text/html"));
    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .headers(accept_headers)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );
}

#[test]
fn test_load_sets_default_accept_to_html_xhtml_xml_and_then_anything_else() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(
                request
                    .headers()
                    .get(header::ACCEPT)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );
}

#[test]
fn test_load_uses_explicit_accept_encoding_from_load_data_headers() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(
                request
                    .headers()
                    .get(header::ACCEPT_ENCODING)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "chunked"
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut accept_encoding_headers = HeaderMap::new();
    accept_encoding_headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("chunked"));
    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .headers(accept_encoding_headers)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );
}

#[test]
fn test_load_sets_default_accept_encoding_to_gzip_and_deflate() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(
                request
                    .headers()
                    .get(header::ACCEPT_ENCODING)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "gzip, deflate, br, zstd"
            );
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_success()
    );
}

#[test]
fn test_load_errors_when_there_a_redirect_loop() {
    let url_b_for_a = Arc::new(Mutex::new(None::<ServoUrl>));
    let url_b_for_a_clone = url_b_for_a.clone();
    let handler_a =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&url_b_for_a_clone.lock().as_ref().unwrap().to_string())
                    .unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (server_a, url_a) = make_server(handler_a);

    let url_a_for_b = url_a.clone();
    let handler_b =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&url_a_for_b.to_string()).unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (server_b, url_b) = make_server(handler_b);

    *url_b_for_a.lock() = Some(url_b.url());

    let request = RequestBuilder::new(None, url_a.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server_a.close();
    server_b.close();

    assert_eq!(
        response.get_network_error(),
        Some(&NetworkError::TooManyRedirects)
    );
}

#[test]
fn test_load_succeeds_with_a_redirect_loop() {
    let url_b_for_a = Arc::new(Mutex::new(None::<ServoUrl>));
    let url_b_for_a_clone = url_b_for_a.clone();
    let handled_a = AtomicBool::new(false);
    let handler_a =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if !handled_a.swap(true, Ordering::SeqCst) {
                response.headers_mut().insert(
                    header::LOCATION,
                    HeaderValue::from_str(&url_b_for_a_clone.lock().as_ref().unwrap().to_string())
                        .unwrap(),
                );
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
            } else {
                *response.body_mut() = make_body(b"Success".to_vec());
            }
        };
    let (server_a, url_a) = make_server(handler_a);

    let url_a_for_b = url_a.clone();
    let handler_b =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&url_a_for_b.to_string()).unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (server_b, url_b) = make_server(handler_b);

    *url_b_for_a.lock() = Some(url_b.url());

    let request = RequestBuilder::new(None, url_a.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server_a.close();
    server_b.close();

    let response = response.to_actual();
    assert_eq!(response.url_list, [url_a.url(), url_b.url(), url_a.url()]);
    assert_eq!(
        *response.body.lock(),
        ResponseBody::Done(b"Success".to_vec())
    );
}

#[test]
fn test_load_follows_a_redirect() {
    let post_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::GET);
            *response.body_mut() = make_body(b"Yay!".to_vec());
        };
    let (post_server, post_url) = make_server(post_handler);

    let post_redirect_url = post_url.clone();
    let pre_handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert_eq!(request.method(), Method::GET);
            response.headers_mut().insert(
                header::LOCATION,
                HeaderValue::from_str(&post_redirect_url.to_string()).unwrap(),
            );
            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
        };
    let (pre_server, pre_url) = make_server(pre_handler);

    let request = RequestBuilder::new(None, pre_url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    pre_server.close();
    post_server.close();

    let internal_response = response.internal_response.unwrap();
    assert!(internal_response.status.clone().code().is_success());
    assert_eq!(
        *internal_response.body.lock(),
        ResponseBody::Done(b"Yay!".to_vec())
    );
}

#[test]
fn top_level_get_redirect_selects_the_destination_cookie() {
    let shared_url_y = Arc::new(Mutex::new(None::<ServoUrl>));
    let shared_url_y_clone = shared_url_y.clone();
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let path = request.uri().path();
            if path == "/com/" {
                assert_eq!(
                    request.headers().get(header::COOKIE).unwrap().as_bytes(),
                    b"mozillaIsNot=dotOrg"
                );
                let location = shared_url_y.lock().as_ref().unwrap().to_string();
                response.headers_mut().insert(
                    header::LOCATION,
                    HeaderValue::from_str(&location.to_string()).unwrap(),
                );
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
            } else if path == "/org/" {
                assert_eq!(
                    request.headers().get(header::COOKIE).unwrap().as_bytes(),
                    b"mozillaIs=theBest"
                );
                *response.body_mut() = make_body(b"Yay!".to_vec());
            } else {
                panic!("unexpected path {:?}", path)
            }
        };
    let (server, url) = make_server(handler);
    let port = url.port().unwrap();

    assert_eq!(url.host_str(), Some("localhost"));
    let ip = "127.0.0.1".parse().unwrap();
    let mut host_table = HashMap::new();
    host_table.insert("mozilla.com".to_owned(), ip);
    host_table.insert("mozilla.org".to_owned(), ip);

    replace_host_table(host_table);

    let url_x = ServoUrl::parse(&format!("http://mozilla.com:{}/com/", port)).unwrap();
    let url_y = ServoUrl::parse(&format!("http://mozilla.org:{}/org/", port)).unwrap();
    *shared_url_y_clone.lock() = Some(url_y.clone());

    let mut context = new_fetch_context(None, None, None);
    {
        let mut cookie_jar = context.state.cookie_jar.write();
        let cookie_x = ServoCookie::new_wrapped(
            CookiePair::new("mozillaIsNot".to_owned(), "dotOrg".to_owned()),
            &url_x,
            CookieSource::HTTP,
        )
        .unwrap();

        cookie_jar.push(cookie_x, &url_x, CookieSource::HTTP);

        let cookie_y = ServoCookie::new_wrapped(
            CookiePair::new("mozillaIs".to_owned(), "theBest".to_owned()),
            &url_y,
            CookieSource::HTTP,
        )
        .unwrap();
        cookie_jar.push(cookie_y, &url_y, CookieSource::HTTP);
    }

    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url_x.clone(), None),
        Referrer::NoReferrer,
    )
    .mode(RequestMode::Navigate)
    .method(Method::GET)
    .destination(Destination::Document)
    .origin(mock_origin())
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .credentials_mode(CredentialsMode::Include)
    .policy_container(Default::default())
    .build();

    let response = fetch_with_context(request, &mut context);

    server.close();

    let internal_response = response.internal_response.unwrap();
    assert!(internal_response.status.clone().code().is_success());
    assert_eq!(
        *internal_response.body.lock(),
        ResponseBody::Done(b"Yay!".to_vec())
    );
}

#[test]
fn redirect_cookie_selection_uses_all_sites_and_the_current_method() {
    let (listener, source_url) = make_server_with_cookie_redirects();
    let mut destination_url = source_url.url().into_url();
    destination_url.set_host(Some("127.0.0.1")).unwrap();
    let destination = ServoUrl::from_url(destination_url);
    for (mode, target, status, expected_method, expected_cookie, can_store) in [
        (
            RequestMode::NoCors,
            Destination::Image,
            307,
            Method::POST,
            "",
            false,
        ),
        (
            RequestMode::Navigate,
            Destination::IFrame,
            303,
            Method::GET,
            "",
            false,
        ),
        (
            RequestMode::Navigate,
            Destination::Document,
            307,
            Method::POST,
            "",
            true,
        ),
        (
            RequestMode::Navigate,
            Destination::Document,
            303,
            Method::GET,
            "lax=start; default=start",
            true,
        ),
    ] {
        let mut context = new_fetch_context(None, None, None);
        for url in [source_url.url(), destination.clone()] {
            let mut jar = context.state.cookie_jar.write();
            for value in [
                "strict=start; SameSite=Strict",
                "lax=start; SameSite=Lax",
                "default=start",
            ] {
                let cookie =
                    ServoCookie::from_cookie_string(value, &url, CookieSource::HTTP).unwrap();
                jar.push(cookie, &url, CookieSource::HTTP);
            }
        }
        let url = source_url.url().join(&format!("/start?{status}")).unwrap();
        let request =
            RequestBuilder::new(None, UrlWithBlobClaim::new(url, None), Referrer::NoReferrer)
                .origin(source_url.origin())
                .mode(mode)
                .destination(target)
                .method(Method::POST)
                .credentials_mode(CredentialsMode::Include)
                .build();
        let response = fetch_with_context(request, &mut context);
        assert!(
            response.actual_response().status.is_success(),
            "{:?}",
            response.get_network_error()
        );
        let final_response = format!("{expected_method}|{expected_cookie}");
        assert_eq!(
            *response.actual_response().body.lock(),
            ResponseBody::Done(final_response.into_bytes())
        );
        for url in [source_url.url(), destination.clone()] {
            let cookies = context
                .state
                .cookie_jar
                .write()
                .cookies_for_url(&url, CookieSource::HTTP)
                .unwrap();
            assert_eq!(
                cookies.contains("stored=received"),
                can_store,
                "{url} {cookies}"
            );
        }
    }
    listener.close();
}

fn make_server_with_cookie_redirects() -> (net::test_util::Server, UrlWithBlobClaim) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    net::test_util::make_server_with_listener(listener, move |req, res| {
        let port = req.headers()[header::HOST]
            .to_str()
            .unwrap()
            .rsplit_once(':')
            .unwrap()
            .1;
        match req.uri().path() {
            "/start" => {
                *res.status_mut() =
                    StatusCode::from_bytes(req.uri().query().unwrap().as_bytes()).unwrap();
                res.headers_mut().insert(
                    header::LOCATION,
                    format!("http://127.0.0.1:{port}/middle").parse().unwrap(),
                );
            },
            "/middle" | "/final" => {
                res.headers_mut().insert(
                    header::SET_COOKIE,
                    "stored=received; SameSite=Strict".parse().unwrap(),
                );
                if req.uri().path() == "/middle" {
                    *res.status_mut() = StatusCode::TEMPORARY_REDIRECT;
                    res.headers_mut().insert(
                        header::LOCATION,
                        format!("http://localhost:{port}/final").parse().unwrap(),
                    );
                } else {
                    let cookie = req
                        .headers()
                        .get(header::COOKIE)
                        .map_or("", |value| value.to_str().unwrap());
                    *res.body_mut() = make_body(format!("{}|{cookie}", req.method()).into_bytes());
                }
            },
            path => panic!("unexpected path {path}"),
        }
    })
}

#[test]
fn test_redirect_from_x_to_x_provides_x_with_cookie_from_first_response() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let path = request.uri().path();
            if path == "/initial/" {
                response.headers_mut().insert(
                    header::SET_COOKIE,
                    HeaderValue::from_static("mozillaIs=theBest; path=/;"),
                );
                let location = "/subsequent/".to_string();
                response.headers_mut().insert(
                    header::LOCATION,
                    HeaderValue::from_str(&location.to_string()).unwrap(),
                );
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
            } else if path == "/subsequent/" {
                assert_eq!(
                    request.headers().get(header::COOKIE).unwrap().as_bytes(),
                    b"mozillaIs=theBest"
                );
                *response.body_mut() = make_body(b"Yay!".to_vec());
            } else {
                panic!("unexpected path {:?}", path)
            }
        };
    let (server, url) = make_server(handler);

    let url = url.join("/initial/").unwrap();

    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .method(Method::GET)
    .destination(Destination::Document)
    .origin(mock_origin())
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .credentials_mode(CredentialsMode::Include)
    .policy_container(Default::default())
    .build();

    let response = fetch(request, None);

    server.close();

    let internal_response = response.internal_response.unwrap();
    assert!(internal_response.status.clone().code().is_success());
    assert_eq!(
        *internal_response.body.lock(),
        ResponseBody::Done(b"Yay!".to_vec())
    );
}

#[test]
fn test_auth_ui_needs_www_auth() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.status_mut() = StatusCode::UNAUTHORIZED;
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .mode(RequestMode::Navigate)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let response = fetch(request, None);

    server.close();

    assert_eq!(
        response.internal_response.unwrap().status,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn test_determine_requests_referrer_shorter_than_4k() {
    let url_str = "http://username:password@example.com/such/short/referer?query#fragment";
    let referrer_source = ServoUrl::parse(url_str).unwrap();
    let current_url = ServoUrl::parse("http://example.com/current/url").unwrap();
    let referrer_policy = ReferrerPolicy::UnsafeUrl;

    let referer = determine_requests_referrer(referrer_policy, referrer_source, current_url);

    assert_eq!(
        referer.unwrap().as_str(),
        "http://example.com/such/short/referer?query"
    );
}

#[test]
fn test_determine_requests_referrer_longer_than_4k() {
    let long_url_str = format!(
        "http://username:password@example.com/such/{}/referer?query#fragment",
        "long".repeat(1024)
    );
    let referrer_source = ServoUrl::parse(&long_url_str).unwrap();
    let current_url = ServoUrl::parse("http://example.com/current/url").unwrap();
    let referrer_policy = ReferrerPolicy::UnsafeUrl;

    let referer = determine_requests_referrer(referrer_policy, referrer_source, current_url);

    assert_eq!(referer.unwrap().as_str(), "http://example.com/");
}

#[test]
fn test_fetch_compressed_response_update_count() {
    // contents of ../../tests/wpt/tests/fetch/content-encoding/br/resources/foo.text.br
    const DATA_BROTLI_COMPRESSED: [u8; 15] = [
        0xe1, 0x18, 0x48, 0xc1, 0x2f, 0x65, 0xf6, 0x16, 0x9f, 0x05, 0x01, 0xbb, 0x20, 0x00, 0x06,
    ];
    const DATA_DECOMPRESSED_LEN: usize = 10500;

    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            response
                .headers_mut()
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("br"));
            *response.body_mut() = make_body(DATA_BROTLI_COMPRESSED.to_vec());
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    struct FetchResponseCollector {
        sender: Option<tokio::sync::oneshot::Sender<usize>>,
        update_count: usize,
    }
    impl FetchTaskTarget for FetchResponseCollector {
        fn process_request_body(&mut self, _: &Request) {}
        fn process_response(&mut self, _: &Request, _: &Response) {}
        fn process_response_chunk(&mut self, _: &Request, _: bytes::Bytes) {
            self.update_count += 1;
        }
        /// Fired when the response is fully fetched
        fn process_response_eof(&mut self, _: &Request, _: &Response) {
            let _ = self.sender.take().unwrap().send(self.update_count);
        }
        fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}

        fn process_response_length_hint(&mut self, _: &Request, _: usize) {}
    }

    let (sender, receiver) = tokio::sync::oneshot::channel();
    let mut target = FetchResponseCollector {
        sender: Some(sender),
        update_count: 0,
    };
    let response_update_count = spawn_blocking_task(async move {
        methods::fetch(request, &mut target, &new_fetch_context(None, None, None)).await;
        receiver.await.unwrap()
    });

    server.close();

    const EXPECTED_UPDATE_COUNT: usize = DATA_DECOMPRESSED_LEN.div_ceil(DECODER_BUFFER_SIZE);
    assert_eq!(response_update_count, EXPECTED_UPDATE_COUNT);
}

#[test]
fn test_origin_serialization_compatibility() {
    let ensure_serialiations_match = |url_string| {
        let url = Url::parse(url_string).unwrap();
        let origin = ImmutableOrigin::new(&url);
        let serialized = format!("{}", serialize_origin(&origin));
        assert_eq!(serialized, origin.ascii_serialization().as_ref());
    };

    ensure_serialiations_match("https://example.com");
    ensure_serialiations_match("https://example.com:443");

    ensure_serialiations_match("http://example.com");
    ensure_serialiations_match("http://example.com:80");

    ensure_serialiations_match("https://example.com:1234");
    ensure_serialiations_match("http://example.com:1234");

    ensure_serialiations_match("data:,dataurltexta");
}

#[test]
fn test_origin_proxy_status_does_not_request_or_forward_credentials() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let handler = |request: HyperRequest<Incoming>,
                   response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
        assert!(!request.headers().contains_key(http::header::AUTHORIZATION));
        assert!(
            !request
                .headers()
                .contains_key(http::header::PROXY_AUTHORIZATION)
        );
        response.headers_mut().insert(
            http::header::PROXY_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=example"),
        );
        *response.status_mut() = StatusCode::PROXY_AUTHENTICATION_REQUIRED;
    };
    let (server, url) = make_server(handler);
    let mut request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .destination(Destination::Document)
        .mode(RequestMode::Navigate)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .build();
    request.traversable_for_user_prompts =
        TraversableForUserPrompts::TraversableNavigable(Default::default());

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();
    let prompted = std::sync::Arc::new(AtomicBool::new(false));
    let prompted_in_embedder = prompted.clone();
    let embedder_thread = std::thread::spawn(move || {
        while let Ok(message) = embedder_receiver.recv() {
            if let net::embedder::NetToEmbedderMsg::RequestAuthentication(_, _, _, response) =
                message
            {
                prompted_in_embedder.store(true, Ordering::Relaxed);
                let _ = response.send(None);
            }
        }
    });

    let mut context = new_fetch_context(None, Some(embedder_proxy), None);
    let response = fetch_with_context(request, &mut context);
    assert_eq!(
        response.internal_response.unwrap().status.code(),
        StatusCode::PROXY_AUTHENTICATION_REQUIRED
    );
    assert!(!prompted.load(Ordering::Relaxed));
    drop(context);
    embedder_thread.join().unwrap();
    server.close();
}

#[test]
fn test_prompt_credentials_when_client_receives_unauthorized_response() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let expected = Authorization::basic("username", "test");
            if let Some(credentials) = request.headers().typed_get::<Authorization<Basic>>() {
                if credentials == expected {
                    *response.status_mut() = StatusCode::OK;
                } else {
                    *response.status_mut() = StatusCode::UNAUTHORIZED;
                }
            } else {
                *response.status_mut() = StatusCode::UNAUTHORIZED;
            }

            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .mode(RequestMode::Navigate)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();
    let _ = receive_credential_prompt_msgs(
        embedder_receiver,
        Some(AuthenticationResponse {
            username: "username".into(),
            password: "test".into(),
        }),
    );
    let mut context = new_fetch_context(None, Some(embedder_proxy), None);

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert_eq!(
        response.internal_response.unwrap().status.code(),
        StatusCode::OK
    );
}

#[test]
fn test_dont_prompt_credentials_when_unauthorized_response_contains_no_www_authenticate_header() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            assert!(
                request
                    .headers()
                    .typed_get::<Authorization<Basic>>()
                    .is_none()
            );
            *response.status_mut() = StatusCode::UNAUTHORIZED;
        };

    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .mode(RequestMode::Navigate)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();
    let handle = std::thread::spawn(move || {
        loop {
            let Ok(msg) = embedder_receiver.recv() else {
                return;
            };
            match msg {
                net::embedder::NetToEmbedderMsg::RequestAuthentication(..) => {
                    panic!(
                        "Should not have requested authentication as there's no www-authenticate header"
                    );
                },
                net::embedder::NetToEmbedderMsg::WebResourceRequested(..) => {},
                _ => unreachable!(),
            }
        }
    });
    let mut context = new_fetch_context(None, Some(embedder_proxy), None);

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert_eq!(
        response.internal_response.unwrap().status.code(),
        StatusCode::UNAUTHORIZED
    );

    // Without this join we won't notice if the mock embedder thread panics!
    drop(context); // Dropping this context causes the embedder thread to exit.
    handle.join().unwrap();
}

#[test]
fn test_prompt_credentials_user_cancels_dialog_input() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let expected = Authorization::basic("username", "test");
            if let Some(credentials) = request.headers().typed_get::<Authorization<Basic>>() {
                if credentials == expected {
                    *response.status_mut() = StatusCode::OK;
                } else {
                    *response.status_mut() = StatusCode::UNAUTHORIZED;
                }
            } else {
                *response.status_mut() = StatusCode::UNAUTHORIZED;
            }
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .mode(RequestMode::Navigate)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();
    let _ = receive_credential_prompt_msgs(embedder_receiver, None);
    let mut context = new_fetch_context(None, Some(embedder_proxy), None);

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_client_error()
    );
}

#[test]
fn test_prompt_credentials_user_input_incorrect_credentials() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let expected = Authorization::basic("username", "test");
            if let Some(credentials) = request.headers().typed_get::<Authorization<Basic>>() {
                if credentials == expected {
                    *response.status_mut() = StatusCode::OK;
                } else {
                    *response.status_mut() = StatusCode::UNAUTHORIZED;
                }
            } else {
                *response.status_mut() = StatusCode::UNAUTHORIZED;
            }
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .mode(RequestMode::Navigate)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();
    let _ = receive_credential_prompt_msgs(
        embedder_receiver,
        Some(AuthenticationResponse {
            username: "test".into(),
            password: "test".into(),
        }),
    );
    let mut context = new_fetch_context(None, Some(embedder_proxy), None);

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert!(
        response
            .internal_response
            .unwrap()
            .status
            .code()
            .is_client_error()
    );
}

#[test]
fn test_prompt_credentials_user_input_incorrect_mode() {
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let expected = Authorization::basic("test", "test");
            if let Some(credentials) = request.headers().typed_get::<Authorization<Basic>>() {
                if credentials == expected {
                    *response.status_mut() = StatusCode::OK;
                } else {
                    *response.status_mut() = StatusCode::UNAUTHORIZED;
                }
            } else {
                *response.status_mut() = StatusCode::UNAUTHORIZED;
            }
        };
    let (server, url) = make_server(handler);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .mode(RequestMode::SameOrigin)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .policy_container(Default::default())
        .build();

    let (embedder_proxy, embedder_receiver) = create_generic_embedder_proxy_and_receiver();
    let _ = receive_credential_prompt_msgs(
        embedder_receiver,
        Some(AuthenticationResponse {
            username: "test".into(),
            password: "test".into(),
        }),
    );
    let mut context = new_fetch_context(None, Some(embedder_proxy), None);

    let response = fetch_with_context(request, &mut context);

    server.close();

    assert!(response.internal_response.is_none());
}

/// Collects all network events from the devtools channel.
/// Drains all available events after the fetch has completed.
fn collect_all_network_events(devtools_port: &Receiver<DevtoolsControlMsg>) -> Vec<NetworkEvent> {
    let mut events = Vec::new();

    // Drain all available events from the channel.
    // Since fetch has already completed, all events should be queued.
    while let Ok(msg) = devtools_port.try_recv() {
        if let DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::NetworkEvent(
            _,
            net_event,
        )) = msg
        {
            events.push(net_event);
        }
    }
    events
}

#[test]
fn test_security_info_for_https_connection() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(b"Hello HTTPS!".to_vec());
        };

    let (server, mut url) = make_ssl_server(handler);
    url.as_mut_url().set_scheme("https").unwrap();

    let (devtools_sender, devtools_receiver) = unbounded();

    let mut context = new_fetch_context(Some(devtools_sender), None, None);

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

    assert!(response.status.code().is_success());

    let events = collect_all_network_events(&devtools_receiver);
    let security_info_event = events.iter().find_map(|event| {
        if let NetworkEvent::SecurityInfo(info) = event {
            Some(info)
        } else {
            None
        }
    });

    assert!(
        security_info_event.is_some(),
        "Expected to receive a SecurityInfo event for HTTPS connection"
    );

    let security_info = security_info_event.unwrap();
    assert!(
        security_info.security_info.is_some(),
        "Expected security_info to contain TLS details for HTTPS connection"
    );

    let tls_info = security_info.security_info.as_ref().unwrap();
    assert!(
        tls_info.protocol_version.is_some(),
        "Expected protocol_version to be set for HTTPS connection"
    );

    let protocol = tls_info.protocol_version.as_ref().unwrap();
    assert!(
        format!("{:?}", protocol).starts_with("TLS"),
        "Expected TLS protocol version, got: {:?}",
        protocol
    );

    assert!(
        tls_info.cipher_suite.is_some(),
        "Expected cipher_suite to be set for HTTPS connection"
    );
}

#[test]
fn test_no_security_info_for_http_connection() {
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(b"Hello HTTP!".to_vec());
        };

    let (server, url) = make_server(handler);

    let (devtools_sender, devtools_receiver) = unbounded();

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build();

    let mut context = new_fetch_context(Some(devtools_sender), None, None);

    let response = fetch_with_context(request, &mut context);
    server.close();

    assert!(response.status.code().is_success());

    let events = collect_all_network_events(&devtools_receiver);
    let security_info_events: Vec<_> = events
        .iter()
        .filter_map(|event| {
            if let NetworkEvent::SecurityInfo(info) = event {
                Some(info)
            } else {
                None
            }
        })
        .collect();

    for security_info in &security_info_events {
        assert!(
            security_info.security_info.is_none(),
            "HTTP connection should not have TLS security info"
        );
    }
}

#[test]
fn test_stale_while_revalidate_serves_cached_and_revalidates_in_background() {
    let request_count = Arc::new(AtomicUsize::new(0));
    let request_count_clone = request_count.clone();
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            request_count_clone.fetch_add(1, Ordering::SeqCst);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("max-age=0, stale-while-revalidate=30"),
            );
            *response.body_mut() = make_body(b"content".to_vec());
        };
    let (server, url) = make_server(handler);

    let mut context = new_fetch_context(None, None, None);

    let build_request = || {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .method(Method::GET)
            .destination(Destination::Document)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .policy_container(Default::default())
            .build()
    };

    let response = fetch_with_context(build_request(), &mut context);
    assert!(response.actual_response().status.code().is_success());
    assert_eq!(request_count.load(Ordering::SeqCst), 1);

    // the stored response is stale but within the stale-while-revalidate window, so
    // it is served from cache immediately and a background revalidation is spawned.
    let response = fetch_with_context(build_request(), &mut context);
    assert!(response.actual_response().status.code().is_success());

    let deadline = Instant::now() + Duration::from_secs(5);
    while request_count.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        2,
        "exactly one background revalidation should have hit the server"
    );

    server.close();
}

#[test]
fn test_required_revalidation_rejects_stale_reuse_and_retries_unmatched_304() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (server, url) = make_server(move |request, response| {
        let index = count.fetch_add(1, Ordering::SeqCst);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=0, Must-Revalidate, stale-while-revalidate=60"),
        );
        let condition = request.headers().get(header::IF_NONE_MATCH);
        match index {
            0 => {
                assert!(condition.is_none());
                response
                    .headers_mut()
                    .insert(header::ETAG, HeaderValue::from_static("\"old\""));
                *response.body_mut() = make_body(b"old".to_vec());
            },
            1 => {
                assert_eq!(condition.unwrap(), "\"old\"");
                *response.status_mut() = StatusCode::NOT_MODIFIED;
                response
                    .headers_mut()
                    .insert(header::ETAG, HeaderValue::from_static("\"other\""));
            },
            2 => {
                assert!(condition.is_none());
                *response.body_mut() = make_body(b"new".to_vec());
            },
            _ => panic!("unexpected network fetch"),
        }
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |cache_mode| {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::SameOrigin)
            .cache_mode(cache_mode)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .build()
    };

    let response = fetch_with_context(build(CacheMode::Default), &mut context);
    assert_eq!(
        *response.actual_response().body.lock(),
        ResponseBody::Done(b"old".to_vec())
    );
    let blocked = fetch_with_context(build(CacheMode::OnlyIfCached), &mut context);
    assert!(matches!(
        blocked.get_network_error(),
        Some(NetworkError::CacheError)
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let refreshed = fetch_with_context(build(CacheMode::ForceCache), &mut context);
    assert_eq!(
        *refreshed.actual_response().body.lock(),
        ResponseBody::Done(b"new".to_vec())
    );
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    server.close();
}

#[test]
fn test_no_store_304_evicts_the_entry_and_retries_without_validators() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (server, url) = make_server(move |request, response| {
        let index = count.fetch_add(1, Ordering::SeqCst);
        let condition = request.headers().get(header::IF_NONE_MATCH);
        if index == 0 {
            assert!(condition.is_none());
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
            response
                .headers_mut()
                .insert(header::ETAG, HeaderValue::from_static("\"old\""));
            *response.body_mut() = make_body(b"old".to_vec());
        } else {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("max-age=900, No-Store"),
            );
            if index == 1 {
                assert_eq!(condition.unwrap(), "\"old\"");
                *response.status_mut() = StatusCode::NOT_MODIFIED;
            } else {
                assert!(condition.is_none());
                *response.body_mut() = make_body(b"new".to_vec());
            }
        }
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |cache_mode| {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::SameOrigin)
            .cache_mode(cache_mode)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .build()
    };
    let first = fetch_with_context(build(CacheMode::Default), &mut context);
    assert_eq!(
        *first.actual_response().body.lock(),
        ResponseBody::Done(b"old".to_vec())
    );

    let second = fetch_with_context(build(CacheMode::NoCache), &mut context);
    assert_eq!(
        *second.actual_response().body.lock(),
        ResponseBody::Done(b"new".to_vec())
    );
    assert_eq!(requests.load(Ordering::SeqCst), 3);

    let miss = fetch_with_context(build(CacheMode::OnlyIfCached), &mut context);
    assert!(matches!(
        miss.get_network_error(),
        Some(NetworkError::CacheError)
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    server.close();
}

#[test]
fn test_caller_conditional_no_store_304_evicts_without_an_unconditional_retry() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (server, url) = make_server(move |request, response| {
        count.fetch_add(1, Ordering::SeqCst);
        if let Some(condition) = request.headers().get(header::IF_NONE_MATCH) {
            assert_eq!(condition, "\"caller\"");
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            *response.status_mut() = StatusCode::NOT_MODIFIED;
        } else {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("max-age=900"),
            );
            response
                .headers_mut()
                .insert(header::ETAG, HeaderValue::from_static("\"caller\""));
            *response.body_mut() = make_body(b"old".to_vec());
        }
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |cache_mode, headers| {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::SameOrigin)
            .cache_mode(cache_mode)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .headers(headers)
            .build()
    };
    let first = fetch_with_context(build(CacheMode::Default, HeaderMap::new()), &mut context);
    assert_eq!(first.actual_response().status, StatusCode::OK);

    let mut headers = HeaderMap::new();
    headers.insert(
        header::IF_NONE_MATCH,
        HeaderValue::from_static("\"caller\""),
    );
    let conditional = fetch_with_context(build(CacheMode::Default, headers), &mut context);
    assert_eq!(
        conditional.actual_response().status,
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    let miss = fetch_with_context(
        build(CacheMode::OnlyIfCached, HeaderMap::new()),
        &mut context,
    );
    assert!(matches!(
        miss.get_network_error(),
        Some(NetworkError::CacheError)
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    server.close();
}

#[test]
fn test_request_no_store_neither_populates_nor_refreshes_the_cache() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (server, url) = make_server(move |request, response| {
        assert!(!request.headers().contains_key(header::IF_NONE_MATCH));
        let index = count.fetch_add(1, Ordering::SeqCst);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=900"),
        );
        response
            .headers_mut()
            .insert(header::ETAG, HeaderValue::from_static("\"stored\""));
        let body = if index == 1 { b"stored" } else { b"bypass" };
        *response.body_mut() = make_body(body.to_vec());
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |cache_mode, no_store| {
        let mut headers = HeaderMap::new();
        if no_store {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("No-Store"));
        }
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::SameOrigin)
            .cache_mode(cache_mode)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .headers(headers)
            .build()
    };
    let bypass = fetch_with_context(build(CacheMode::Default, true), &mut context);
    assert_eq!(
        *bypass.actual_response().body.lock(),
        ResponseBody::Done(b"bypass".to_vec())
    );
    let miss = fetch_with_context(build(CacheMode::OnlyIfCached, false), &mut context);
    assert!(matches!(
        miss.get_network_error(),
        Some(NetworkError::CacheError)
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let seed = fetch_with_context(build(CacheMode::Default, false), &mut context);
    assert_eq!(
        *seed.actual_response().body.lock(),
        ResponseBody::Done(b"stored".to_vec())
    );
    let bypass = fetch_with_context(build(CacheMode::NoCache, true), &mut context);
    assert_eq!(
        *bypass.actual_response().body.lock(),
        ResponseBody::Done(b"bypass".to_vec())
    );
    let cached = fetch_with_context(build(CacheMode::OnlyIfCached, false), &mut context);
    assert_eq!(
        *cached.actual_response().body.lock(),
        ResponseBody::Done(b"stored".to_vec())
    );
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    server.close();
}

#[test]
fn test_origin_authorization_bypasses_anonymous_http_cache_entries() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (server, url) = make_server(move |request, response| {
        count.fetch_add(1, Ordering::SeqCst);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=900"),
        );
        let body = if request.headers().contains_key(header::AUTHORIZATION) {
            b"authenticated".as_slice()
        } else {
            b"guest".as_slice()
        };
        *response.body_mut() = make_body(body.to_vec());
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |authenticated| {
        let mut headers = HeaderMap::new();
        if authenticated {
            headers.typed_insert(Authorization::basic("test-user", "test-password"));
        }
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::SameOrigin)
            .credentials_mode(CredentialsMode::Include)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .headers(headers)
            .build()
    };
    for (authenticated, expected) in [
        (false, b"guest".as_slice()),
        (true, b"authenticated".as_slice()),
        (false, b"guest".as_slice()),
    ] {
        let response = fetch_with_context(build(authenticated), &mut context);
        assert_eq!(
            *response.actual_response().body.lock(),
            ResponseBody::Done(expected.to_vec()),
        );
    }
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    server.close();
}

#[test]
fn test_failed_http_body_is_not_reused_by_the_cache() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let (server, url) = make_server(move |_, response| {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=900"),
        );
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            response
                .headers_mut()
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            *response.body_mut() = make_body(b"invalid gzip stream".to_vec());
        } else {
            *response.body_mut() = make_body(b"complete".to_vec());
        }
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |cache_mode| {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .cache_mode(cache_mode)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .build()
    };
    let failed = fetch_with_context(build(CacheMode::Default), &mut context);
    assert!(matches!(
        failed.get_network_error(),
        Some(NetworkError::DecompressionError)
    ));

    let next = fetch_with_context(build(CacheMode::ForceCache), &mut context);
    assert_eq!(
        *next.actual_response().body.lock(),
        ResponseBody::Done(b"complete".to_vec())
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    server.close();
}

#[test]
fn test_truncated_http_body_is_an_error_and_the_next_request_goes_to_network() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = ServoUrl::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let server = std::thread::spawn(move || {
        for body in [b"part".as_slice(), b"complete".as_slice()] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nCache-Control: max-age=900\r\nConnection: close\r\n\r\n",
            ).unwrap();
            stream.write_all(body).unwrap();
        }
    });
    let mut context = new_fetch_context(None, None, None);
    let build = |cache_mode| {
        RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .cache_mode(cache_mode)
        .origin(url.origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .build()
    };
    let failed = fetch_with_context(build(CacheMode::Default), &mut context);
    assert!(failed.is_network_error());
    let next = fetch_with_context(build(CacheMode::ForceCache), &mut context);
    assert_eq!(
        *next.actual_response().body.lock(),
        ResponseBody::Done(b"complete".to_vec())
    );
    server.join().unwrap();
}

#[test]
fn test_synchronous_http_load_notifies_a_waiting_cache_hit() {
    let release = Arc::new(Notify::new());
    let requests = Arc::new(AtomicUsize::new(0));
    let server_release = release.clone();
    let count = requests.clone();
    let (server, url) = make_server(move |_, response| {
        count.fetch_add(1, Ordering::SeqCst);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=900"),
        );
        let release = server_release.clone();
        *response.body_mut() = StreamBody::new(futures::stream::once(async move {
            release.notified().await;
            Ok(hyper::body::Frame::data(Bytes::from_static(b"shared")))
        }))
        .boxed();
    });

    struct HeadersReady(Option<oneshot::Sender<()>>);
    impl FetchTaskTarget for HeadersReady {
        fn process_request_body(&mut self, _: &Request) {}
        fn process_response(&mut self, _: &Request, _: &Response) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
        fn process_response_chunk(&mut self, _: &Request, _: Bytes) {}
        fn process_response_eof(&mut self, _: &Request, _: &Response) {}
        fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}
        fn process_response_length_hint(&mut self, _: &Request, _: usize) {}
    }

    let producer_context = new_fetch_context(None, None, None);
    let consumer_context = producer_context.clone();
    let build = |synchronous| {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .mode(RequestMode::SameOrigin)
            .synchronous(synchronous)
            .origin(url.clone().origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .build()
    };
    let producer_request = build(true);
    let consumer_request = build(false);
    let (headers_ready, ready) = oneshot::channel();
    let consumer = spawn_blocking_task(async {
        let mut producer_target = HeadersReady(Some(headers_ready));
        let mut consumer_target = net_traits::DiscardFetch;
        let consumer = async {
            ready.await.unwrap();
            let future = methods::fetch(consumer_request, &mut consumer_target, &consumer_context);
            tokio::pin!(future);
            std::future::poll_fn(|context| {
                assert!(future.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            release.notify_one();
            future.await
        };
        let (_, consumer) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                methods::fetch(producer_request, &mut producer_target, &producer_context),
                consumer
            )
        })
        .await
        .expect("the cache hit must be woken when the synchronous body completes");
        consumer
    });
    assert!(matches!(
        consumer.actual_response().cache_state,
        CacheState::Local
    ));
    assert_eq!(
        *consumer.actual_response().body.lock(),
        ResponseBody::Done(b"shared".to_vec())
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    server.close();
}

#[test]
fn test_backpressure() {
    let frames = vec!["foo", "bar", "baz", "qux"]
        .into_iter()
        .map(Bytes::from)
        .collect_vec();
    let (_server, url) =
        make_server(move |_, res| *res.body_mut() = make_frame_body(frames.clone()));
    let initial_bytes = 3 * 3;
    let (backpressure_sender, backpressure_receiver) = watch::channel::<u64>(initial_bytes);
    let context = new_fetch_context(None, None, Some(backpressure_receiver));

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .backpressure_mode(BackpressureMode::Controlled { initial_bytes })
        .build();

    struct LockstepFetchTarget {
        bytes_received: usize,
        requesting_more_bytes: bool,
        expecting_remaining_bytes: Arc<AtomicBool>,
        backpressure_sender: watch::Sender<u64>,
    }

    impl FetchTaskTarget for LockstepFetchTarget {
        fn process_request_body(&mut self, _: &Request) {}
        fn process_response(&mut self, _: &Request, _: &Response) {}

        fn process_response_chunk(&mut self, _: &Request, chunk: bytes::Bytes) {
            self.bytes_received += chunk.len();
            if !self.requesting_more_bytes {
                assert!(self.bytes_received <= 9);
                if self.bytes_received == 9 {
                    self.requesting_more_bytes = true;
                    let sender = self.backpressure_sender.clone();
                    let expecting_remaining_bytes = self.expecting_remaining_bytes.clone();
                    spawn_task(async move {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        expecting_remaining_bytes.store(true, Ordering::Release);
                        sender.send(u64::MAX).unwrap();
                    });
                }
            } else if !self.expecting_remaining_bytes.load(Ordering::Acquire) {
                panic!("Chunk arrived too early!")
            }
        }

        fn process_response_eof(&mut self, _: &Request, response: &Response) {
            assert_eq!(self.bytes_received, 12);
            assert!(response.status.is_success());
        }

        fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}
        fn process_response_length_hint(&mut self, _: &Request, _: usize) {}

        fn accept_backpressure(&mut self) -> bool {
            true
        }
    }

    let mut target = LockstepFetchTarget {
        bytes_received: 0,
        requesting_more_bytes: false,
        expecting_remaining_bytes: Arc::new(AtomicBool::new(false)),
        backpressure_sender,
    };

    spawn_blocking_task(async move {
        methods::fetch(request, &mut target, &context).await;
    });
}

#[test]
fn service_worker_fetch_obeys_creator_worker_src() {
    use net_traits::policy_container::PolicyContainer;

    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let (_server, url) = make_server(move |_, response| {
        server_hits.fetch_add(1, Ordering::SeqCst);
        *response.body_mut() = make_body(b"/* worker */".to_vec());
    });
    for (disposition, blocked) in [
        (csp::PolicyDisposition::Enforce, true),
        (csp::PolicyDisposition::Report, false),
    ] {
        let policy = PolicyContainer {
            csp_list: Some(csp::CspList::parse(
                "worker-src 'none'",
                csp::PolicySource::Header,
                disposition,
            )),
            ..Default::default()
        };
        let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .destination(Destination::ServiceWorker)
            .mode(RequestMode::SameOrigin)
            .origin(url.origin())
            .policy_container(Arc::new(policy))
            .build();
        let response = fetch(request, None);
        if blocked {
            assert!(matches!(
                response.get_network_error(),
                Some(NetworkError::ContentSecurityPolicy)
            ));
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        } else {
            assert!(response.status.is_success());
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }
}

#[test]
fn service_worker_scope_respects_the_main_script_response() {
    use net_traits::fetch::headers::service_worker_scope_allowed;

    let script = ServoUrl::parse("https://site.test/scripts/sw.js?v=7").unwrap();
    for (allowed, requested, expected) in [
        (None, "/scripts/pages/", true),
        (None, "/scripts-other/", false),
        (None, "/", false),
        (Some("/"), "/", true),
        (Some("../pages/"), "/pages/news?x=1", true),
        (Some("/pages/"), "/pages", false),
        (Some("/pages"), "/pages-old/", true),
        (Some(""), "/scripts/pages/", false),
        (Some("//other.test/"), "/scripts/pages/", false),
        (Some("https://site.test:8443/"), "/scripts/pages/", false),
        (Some("/"), "https://other.test/", false),
    ] {
        let mut headers = HeaderMap::new();
        if let Some(value) = allowed {
            headers.insert("service-worker-allowed", HeaderValue::from_static(value));
        }
        let scope = script.join(requested).unwrap();
        assert_eq!(
            service_worker_scope_allowed(&script, &scope, Some(&headers)),
            Ok(expected),
            "header {allowed:?}, scope {requested}"
        );
    }
    let mut malformed = HeaderMap::new();
    malformed.insert(
        "service-worker-allowed",
        HeaderValue::from_static("https://["),
    );
    assert!(service_worker_scope_allowed(&script, &script, Some(&malformed)).is_err());
}

#[test]
fn http_fetch_can_be_cancelled_before_response_headers() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = ServoUrl::parse(&format!(
        "http://{}/worker.js",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let mut context = new_fetch_context(None, None, None);
    let cancel = context.cancellation_listener.clone();
    let (finished, wait_for_fetch) = crossbeam_channel::bounded(1);
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut request_line = String::new();
        BufReader::new(&stream)
            .read_line(&mut request_line)
            .unwrap();
        assert!(request_line.starts_with("GET /worker.js "));
        cancel.cancel();
        // Keep the connection open without sending any response headers.
        wait_for_fetch.recv_timeout(Duration::from_secs(5)).is_ok()
    });
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::for_url(url.clone()).unwrap(),
        Referrer::NoReferrer,
    )
    .destination(Destination::ServiceWorker)
    .origin(url.origin())
    .build();
    let response = fetch_with_context(request, &mut context);
    let _ = finished.send(());
    assert!(server.join().unwrap());
    assert!(matches!(
        response.get_network_error(),
        Some(NetworkError::LoadCancelled)
    ));
}

#[test]
fn synchronous_fetch_shutdown_wakes_a_silent_response() {
    use net_traits::request::RequestId;
    use net_traits::{CoreResourceMsg, FetchResponseMsg};
    use servo_base::generic_channel;

    let request_id = RequestId::default();
    let (network, commands) = generic_channel::channel().unwrap();
    let (_keep_response_open, responses) = unbounded();
    let (stop, shutdown) = crossbeam_channel::bounded::<()>(0);
    let reader = std::thread::spawn(move || {
        FetchResponseMsg::recv_or_cancel(&responses, &shutdown, &network, request_id)
    });
    stop.send_timeout((), Duration::from_secs(5)).unwrap();
    let command = commands.try_recv_timeout(Duration::from_secs(5));
    assert!(matches!(command, Ok(CoreResourceMsg::Cancel(ids)) if ids == [request_id]));
    assert!(matches!(
        reader.join().unwrap(),
        Err(NetworkError::LoadCancelled)
    ));
}

#[test]
fn synchronous_fetch_prioritizes_shutdown_over_queued_data() {
    use net_traits::request::RequestId;
    use net_traits::{CoreResourceMsg, FetchResponseMsg};
    use servo_base::generic_channel;

    let request_id = RequestId::default();
    let (network, commands) = generic_channel::channel().unwrap();
    let (send, responses) = unbounded();
    let (stop, shutdown) = unbounded::<()>();
    send.send(Ok(FetchResponseMsg::ProcessContentLength(request_id, 7)))
        .unwrap();
    assert!(matches!(
        FetchResponseMsg::recv_or_cancel(&responses, &shutdown, &network, request_id),
        Ok(FetchResponseMsg::ProcessContentLength(id, 7)) if id == request_id
    ));
    assert!(commands.try_recv().is_err());

    send.send(Ok(FetchResponseMsg::ProcessContentLength(request_id, 8)))
        .unwrap();
    drop(stop);
    assert!(matches!(
        FetchResponseMsg::recv_or_cancel(&responses, &shutdown, &network, request_id),
        Err(NetworkError::LoadCancelled)
    ));
    assert!(matches!(commands.try_recv(), Ok(CoreResourceMsg::Cancel(ids)) if ids == [request_id]));
    assert_eq!(responses.len(), 1);
}

#[test]
fn test_cancellation_amid_backpressure() {
    let frames = vec!["1 sheep", "2 sheep", "3 sheep", "zzzzzZZZZ"]
        .into_iter()
        .map(Bytes::from)
        .collect_vec();
    const EXPECTED_BYTES: usize = 7 * 3;
    let (_server, url) =
        make_server(move |_, res| *res.body_mut() = make_frame_body(frames.clone()));
    let (_backpressure_sender, backpressure_receiver) =
        watch::channel::<u64>(EXPECTED_BYTES as u64);
    let context = new_fetch_context(None, None, Some(backpressure_receiver));

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .backpressure_mode(BackpressureMode::Controlled {
            initial_bytes: EXPECTED_BYTES as u64,
        })
        .build();

    struct ImpatientFetchTarget {
        bytes_received: usize,
        cancellation_listener: Arc<CancellationListener>,
    }

    impl FetchTaskTarget for ImpatientFetchTarget {
        fn process_request_body(&mut self, _: &Request) {}
        fn process_response(&mut self, _: &Request, _: &Response) {}

        fn process_response_chunk(&mut self, _: &Request, chunk: bytes::Bytes) {
            self.bytes_received += chunk.len();
            assert!(self.bytes_received <= EXPECTED_BYTES);
            if self.bytes_received == EXPECTED_BYTES {
                let cancellation_listener = self.cancellation_listener.clone();
                spawn_task(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    cancellation_listener.cancel();
                });
            }
        }

        fn process_response_eof(&mut self, _: &Request, response: &Response) {
            assert!(response.aborted.load(Ordering::Acquire));
            assert_eq!(self.bytes_received, EXPECTED_BYTES);
        }

        fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}
        fn process_response_length_hint(&mut self, _: &Request, _: usize) {}

        fn accept_backpressure(&mut self) -> bool {
            true
        }
    }

    let mut target = ImpatientFetchTarget {
        bytes_received: 0,
        cancellation_listener: context.cancellation_listener.clone(),
    };

    spawn_blocking_task(async move {
        methods::fetch(request, &mut target, &context).await;
    });
}

#[test]
fn test_backpressure_following_redirect() {
    const FIRST_HALF: &str = "You found ";
    const SECOND_HALF: &str = "me!";

    let late_init_url = Arc::new(Mutex::new(Option::<String>::None));
    let late_init_url2 = late_init_url.clone();

    let (_server, url) = make_server(move |request, response| {
        if request.uri().path() != "/destination" {
            let first_url = late_init_url2.try_lock().unwrap().take().unwrap();
            let destination_url = format!("{}destination", first_url);
            let location_value = HeaderValue::from_str(&destination_url).unwrap();
            let redirect_frames = vec!["This padding shouldn't ", " get stuck"]
                .into_iter()
                .map(Bytes::from)
                .collect();

            *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
            response.headers_mut().insert("Location", location_value);
            *response.body_mut() = make_frame_body(redirect_frames);
        } else {
            *response.body_mut() = make_frame_body(vec![
                Bytes::from(FIRST_HALF.as_bytes()),
                Bytes::from(SECOND_HALF.as_bytes()),
            ])
        }
    });

    late_init_url.try_lock().unwrap().replace(url.to_string());

    let (backpressure_sender, backpressure_receiver) =
        watch::channel::<u64>(FIRST_HALF.len() as u64);
    let context = new_fetch_context(None, None, Some(backpressure_receiver));

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .backpressure_mode(BackpressureMode::Controlled {
            initial_bytes: FIRST_HALF.len() as u64,
        })
        .build();

    struct LockstepFetchTarget {
        expected_next: Arc<Mutex<Option<String>>>,
        backpressure_sender: watch::Sender<u64>,
        completed: bool,
    }

    impl FetchTaskTarget for LockstepFetchTarget {
        fn process_request_body(&mut self, _: &Request) {}
        fn process_response(&mut self, _: &Request, _: &Response) {}

        fn process_response_chunk(&mut self, _: &Request, chunk: bytes::Bytes) {
            let frame_string = String::from_utf8(chunk.to_vec()).unwrap();
            let expected = self.expected_next.try_lock().unwrap().take();
            assert_eq!(Some(&frame_string), expected.as_ref());

            if frame_string.as_str() == FIRST_HALF {
                let expected_next = self.expected_next.clone();
                let backpressure_sender = self.backpressure_sender.clone();
                spawn_task(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    expected_next
                        .try_lock()
                        .unwrap()
                        .replace(SECOND_HALF.to_string());
                    backpressure_sender.send(u64::MAX)
                });
            } else {
                assert_eq!(Some(frame_string.as_str()), Some(SECOND_HALF));
                self.completed = true;
            }
        }

        fn process_response_eof(&mut self, _: &Request, response: &Response) {
            assert!(
                self.completed,
                "redirected body incomplete, status {:?}, error {:?}",
                response.status,
                response.get_network_error()
            );
        }

        fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}
        fn process_response_length_hint(&mut self, _: &Request, _: usize) {}

        fn accept_backpressure(&mut self) -> bool {
            true
        }
    }

    let mut target = LockstepFetchTarget {
        expected_next: Arc::new(Mutex::new(Some(FIRST_HALF.to_string()))),
        backpressure_sender,
        completed: false,
    };

    spawn_blocking_task(async move {
        methods::fetch(request, &mut target, &context).await;
    });
}
