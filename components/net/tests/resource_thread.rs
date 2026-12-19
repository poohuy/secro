/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use content_security_policy::Destination;
use http::Method;
use net::async_runtime::spawn_task;
use net::connector::CACertificates;
use net::protocols::ProtocolRegistry;
use net::resource_thread::{new_core_resource_channels, new_core_resource_thread};
use net::test::parse_hostsfile;
use net::test_util::{make_frame_body, make_server};
use net_traits::CoreResourceMsg::{self, Fetch};
use net_traits::request::{BackpressureMode, Referrer, RequestBuilder};
use net_traits::{FetchChannels, FetchResponseMsg};
use profile_traits::mem::ProfilerChan as MemProfilerChan;
use profile_traits::time::ProfilerChan;
use servo_base::generic_channel::{self, GenericCallback};
use servo_base::id::TEST_PIPELINE_ID;
use tempfile::TempDir;

use crate::create_generic_embedder_proxy;

fn permission_for_test_listener(
    before_reply: impl Fn(&net_traits::request::LocalNetworkAccess) + Send + 'static,
) -> embedder_traits::GenericEmbedderProxy<net::embedder::NetToEmbedderMsg> {
    net::test_util::ensure_async_runtime();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (proxy, events) = crate::create_generic_embedder_proxy_and_receiver();
    std::thread::spawn(move || {
        for event in events {
            if let net::embedder::NetToEmbedderMsg::LocalNetworkAccess(query, reply) = event {
                let local = match query.destination.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain(name)) => name == "localhost",
                    None => false,
                };
                let allowed = local
                    && query.pipeline == TEST_PIPELINE_ID
                    && query.webview == servo_base::id::TEST_WEBVIEW_ID;
                before_reply(&query);
                let _ = reply.send(allowed);
            }
        }
    });
    proxy
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

/// Browser-register a worker context token and record its initial policy from a
/// data URL worker script response so tests can exercise authorized worker
/// network requests without a local-network round trip.
fn register_worker_context(
    net: &net_traits::BrowserResourceThreads,
    manager: net_traits::request::NetworkWorkerToken,
    context_token: net_traits::request::NetworkWorkerToken,
    manager_context: &net_traits::request::NetworkClientContext,
    client_origin: &servo_url::ImmutableOrigin,
    client_site: &net_traits::pub_domains::Site,
) {
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{
        CacheMode, CredentialsMode, Destination, InsecureRequestsPolicy, Origin, Referrer,
        RequestBuilder, RequestClient, RequestMode, ServiceWorkersMode,
    };
    use servo_base::id::TEST_WEBVIEW_ID;
    use servo_url::ServoUrl;

    let script_url = ServoUrl::parse("about:blank").unwrap();
    let (ready, registered) = generic_channel::channel::<()>().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::RegisterNetworkWorkerContext(
            manager,
            context_token,
            script_url.clone(),
            None,
        ))
        .unwrap();
    // Re-registering the identical manager context acts as a FIFO barrier on the
    // browser port without clearing the expected context token.
    net.browser
        .core_thread
        .send(CoreResourceMsg::SetNetworkWorkerContext(
            manager,
            Some(manager_context.clone()),
            Some(ready),
        ))
        .unwrap();
    assert!(registered.try_recv_timeout(Duration::from_secs(5)).is_ok());

    let client = RequestClient {
        network_worker_token: Some(manager),
        network_document_token: None,
        network_worker_context_token: Some(context_token),
        network_creator_worker_token: None,
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(client_origin.clone()),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: true,
        network_partition_key: Some(client_site.clone()),
    };
    let request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(script_url, None),
        Referrer::NoReferrer,
    )
    .origin(client_origin.clone())
    .client(client)
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .destination(Destination::ServiceWorker)
    .mode(RequestMode::NoCors)
    .service_workers_mode(ServiceWorkersMode::None)
    .credentials_mode(CredentialsMode::Omit)
    .cache_mode(CacheMode::NoStore);
    let (notify, events) = GenericCallback::new_blocking().unwrap();
    let events = events.route_preserving_errors();
    net.content
        .core_thread
        .send(Fetch(
            Box::new(request),
            FetchChannels::ResponseMsg(notify, None),
        ))
        .unwrap();
    loop {
        if let FetchResponseMsg::ProcessResponseEOF(_, result, _) = events
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap()
        {
            result.unwrap();
            break;
        }
    }
}

#[test]
fn confirmed_cookie_deletion_survives_process_kill() {
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::Instant;

    const CHILD_PROFILE: &str = "SECRO_COOKIE_CRASH_TEST_DIRECTORY";
    let child_directory = std::env::var_os(CHILD_PROFILE).map(PathBuf::from);
    let directory;
    let profile = if let Some(child_profile) = &child_directory {
        child_profile.as_path()
    } else {
        directory = TempDir::new().unwrap();
        directory.path()
    };
    let acknowledged = profile.join("deletion-confirmed");

    if child_directory.is_none() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "resource_thread::confirmed_cookie_deletion_survives_process_kill",
            ])
            .env(CHILD_PROFILE, profile)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !acknowledged.exists()
            && Instant::now() < deadline
            && child.try_wait().unwrap().is_none()
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let ready = acknowledged.exists();
        let killed = child.kill();
        let status = child.wait().unwrap();
        assert!(
            ready && killed.is_ok() && !status.success(),
            "child did not reach the acknowledged deletion: {status}"
        );
    }

    net::test_util::ensure_async_runtime();
    let (time_profiler, _time_rx) = generic_channel::channel().unwrap();
    let (mem_profiler, _mem_rx) = generic_channel::channel().unwrap();
    let (public, _private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(time_profiler)),
        MemProfilerChan(mem_profiler),
        create_generic_embedder_proxy(),
        profile.into(),
        profile.into(),
        CACertificates::Default,
        false,
        Arc::new(ProtocolRegistry::default()),
    );
    let erase = servo_url::ServoUrl::parse("https://erase.example/").unwrap();
    let keep = servo_url::ServoUrl::parse("https://keep.example/").unwrap();
    let source = net_traits::CookieSource::HTTP;
    if child_directory.is_some() {
        for (url, value) in [(&erase, "erase-marker"), (&keep, "keep-marker")] {
            public.browser.set_cookie_for_url_sync(
                url.clone(),
                cookie::Cookie::build(("stored", value)).permanent().build(),
                source,
            );
        }
        public
            .browser
            .clear_cookies_for_sites(&["unrelated.example"])
            .unwrap();
        let saved = std::fs::read_to_string(profile.join("cookie_jar.json")).unwrap();
        assert!(saved.contains("erase-marker") && saved.contains("keep-marker"));
        public
            .browser
            .clear_cookies_for_sites(&["erase.example"])
            .unwrap();
        std::fs::write(acknowledged, b"").unwrap();
        std::thread::park_timeout(Duration::from_secs(60));
        panic!("parent did not terminate the network process");
    }
    assert!(public.browser.cookies_for_url(erase, source).is_empty());
    let cookies = public.browser.cookies_for_url(keep, source);
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].value(), "keep-marker");
    let (reply, closed) = generic_channel::oneshot().unwrap();
    public
        .browser
        .core_thread
        .send(CoreResourceMsg::Exit(reply))
        .unwrap();
    closed.recv().unwrap();
}

#[test]
fn content_and_browser_network_ports_keep_profile_boundaries_and_browser_shutdown() {
    net::test_util::ensure_async_runtime();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (sender, receiver) = generic_channel::oneshot().unwrap();
    let temporary_directory = TempDir::new().unwrap();
    let url = servo_url::ServoUrl::parse("https://shop.example/").unwrap();
    let legacy = servo_url::ServoUrl::parse("https://legacy.example/").unwrap();
    // This fixture follows the version 1 on-disk format written by older builds.
    let future = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let oversized = format!("oversized={}", "z".repeat(4096));
    let records = [
        (oversized.as_str(), true, Some(future)),
        ("keep=v; Secure", true, Some(future)),
        ("__SeCuRe-old=v", true, Some(future)),
        ("__Http-old=v; Secure", true, Some(future)),
        ("partition=v; Partitioned; Secure", true, Some(future)),
        ("insecure=v; SameSite=None", true, Some(future)),
        ("oldsession=v", false, None),
        ("expired=v", true, Some(1)),
        ("missing_expiry=v", true, None),
    ]
    .map(|(attributes, persistent, expiry)| {
        let expiry = expiry.map_or_else(
            || "null".to_owned(),
            |secs| format!(r#"{{"secs_since_epoch":{secs},"nanos_since_epoch":0}}"#),
        );
        format!(
            r#"{{
            "cookie":"{attributes}; Domain=legacy.example; Path=/",
            "host_only":true,
            "persistent":{persistent},
            "creation_time":{{"secs_since_epoch":1,"nanos_since_epoch":0}},
            "last_access":{{"secs_since_epoch":1,"nanos_since_epoch":0}},
            "expiry_time":{expiry}
        }}"#
        )
    })
    .join(",");
    let scope_record = |cookie: &str, host_only: bool| {
        format!(
            r#"{{"cookie":"{cookie}; Path=/","host_only":{host_only},"persistent":true,
        "creation_time":{{"secs_since_epoch":1,"nanos_since_epoch":0}},
        "last_access":{{"secs_since_epoch":1,"nanos_since_epoch":0}},
        "expiry_time":{{"secs_since_epoch":{future},"nanos_since_epoch":0}}}}"#
        )
    };
    let old_bucket = [
        scope_record("scoped=ok; Domain=Example.CO.UK", false),
        scope_record("__Host-old=v; Secure; Domain=Example.CO.UK", false),
        scope_record("suffix=invalid; Domain=CO.UK", false),
        scope_record("clash=old; Domain=Example.CO.UK", false),
    ]
    .join(",");
    let canonical_bucket = scope_record("clash=other; Domain=example.co.uk", false);
    std::fs::write(
        temporary_directory.path().join("cookie_jar.json"),
        format!(
            r#"{{"version":1,"max_per_host":150,"cookies_map":{{"legacy.example":[{records}],"co.uk":[{old_bucket}],"example.co.uk":[{canonical_bucket}]}}}}"#
        ),
    )
    .unwrap();
    let (public, private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        create_generic_embedder_proxy(),
        temporary_directory.path().to_owned(),
        temporary_directory.path().to_owned(),
        CACertificates::Default,
        false, /* ignore_certificate_errors */
        std::sync::Arc::new(ProtocolRegistry::default()),
    );
    {
        use net_traits::blob_url_store::BlobBuf;
        use net_traits::filemanager_thread::{BlobClient, FileManagerThreadMsg};
        use net_traits::request::{NetworkClientContext, NetworkWorkerToken};
        let origin = legacy.origin();
        let bind = |group: &net_traits::BrowserResourceThreads, site: &str| {
            let token = NetworkWorkerToken::issue();
            let (reply, ready) = generic_channel::channel().unwrap();
            let owner = NetworkClientContext {
                origin: origin.clone(),
                top_level_site: net_traits::pub_domains::Site::from_origin(
                    &servo_url::ServoUrl::parse(site).unwrap().origin(),
                ),
                cross_site: true,
            };
            group
                .browser
                .core_thread
                .send(CoreResourceMsg::SetNetworkWorkerContext(
                    token,
                    Some(owner),
                    Some(reply),
                ))
                .unwrap();
            ready.recv().unwrap();
            token
        };
        let a = bind(&public, "https://first.example");
        let same_partition = bind(&public, "https://first.example");
        let b = bind(&public, "https://second.example");
        let isolated = bind(&private, "https://first.example");
        let blob = uuid::Uuid::new_v4();
        public
            .content
            .core_thread
            .send(CoreResourceMsg::ClientFileManager(
                BlobClient::Worker(a),
                FileManagerThreadMsg::PromoteMemory(
                    blob,
                    BlobBuf {
                        filename: None,
                        type_string: "text/plain".into(),
                        size: 1,
                        bytes: vec![1],
                    },
                    true,
                    origin.clone(),
                ),
            ))
            .unwrap();
        let claim = |group: &net_traits::BrowserResourceThreads, token, claimed_origin| {
            let (reply, received) = generic_channel::channel().unwrap();
            group
                .content
                .core_thread
                .send(CoreResourceMsg::ClientFileManager(
                    BlobClient::Worker(token),
                    FileManagerThreadMsg::GetTokenForFile(blob, claimed_origin, reply),
                ))
                .unwrap();
            received.recv().unwrap()
        };
        for (group, source, claimed_origin, available) in [
            (&public, a, origin.clone(), true),
            (&public, same_partition, origin.clone(), true),
            (&public, b, origin.clone(), false),
            (&private, isolated, origin.clone(), false),
            (&public, a, servo_url::ImmutableOrigin::new_opaque(), false),
        ] {
            let result = claim(group, source, claimed_origin);
            assert_eq!(result.token.is_some(), available);
            if let Some(token) = result.token {
                result
                    .revoke_sender
                    .send(CoreResourceMsg::RevokeTokenForFile(
                        net_traits::BlobTokenRevocationRequest {
                            blob_id: blob,
                            token,
                        },
                    ))
                    .unwrap();
            }
        }
        let (reply, ready) = generic_channel::channel().unwrap();
        public
            .browser
            .core_thread
            .send(CoreResourceMsg::SetNetworkWorkerContext(
                a,
                None,
                Some(reply),
            ))
            .unwrap();
        ready.recv().unwrap();
        assert!(
            claim(&public, same_partition, origin.clone())
                .token
                .is_none()
        );
        assert!(claim(&public, a, origin).token.is_none());
    }
    let (reply, stored) = generic_channel::channel().unwrap();
    let metadata_token = net_traits::request::PageMetadataToken::issue();
    let (ready, granted) = generic_channel::channel().unwrap();
    public
        .browser
        .core_thread
        .send(CoreResourceMsg::SetNetworkDocumentContext(
            net_traits::request::NetworkDocumentToken::issue(),
            None,
            Some((metadata_token, ready)),
        ))
        .unwrap();
    let grant = granted.recv().unwrap().unwrap();
    assert_eq!(grant.page_metadata_token, metadata_token);
    assert!(grant.token.is_none());
    assert!(!grant.allows_browser_internals);
    public
        .browser
        .core_thread
        .send(CoreResourceMsg::GetCookieStringForUrl(
            legacy.clone(),
            reply,
            net_traits::CookieSource::HTTP,
        ))
        .unwrap();
    assert_eq!(stored.recv().unwrap().as_deref(), Some("keep=v"));
    let child = servo_url::ServoUrl::parse("https://shop.example.co.uk/").unwrap();
    let (reply, stored) = generic_channel::channel().unwrap();
    public
        .browser
        .core_thread
        .send(CoreResourceMsg::GetCookieStringForUrl(
            child.clone(),
            reply,
            net_traits::CookieSource::HTTP,
        ))
        .unwrap();
    assert_eq!(stored.recv().unwrap().as_deref(), Some("scoped=ok"));
    // HTTP navigation is started by the browser. An ordinary Fetch listener must still
    // receive both terminal notifications when it supplies this mode.
    let request = RequestBuilder::new(
        None,
        net_traits::blob_url_store::UrlWithBlobClaim::from_url_without_having_claimed_blob(
            url.clone(),
        ),
        Referrer::NoReferrer,
    )
    .mode(net_traits::request::RequestMode::Navigate);
    let id = request.id;
    let (reply, responses) = GenericCallback::new_blocking().unwrap();
    let responses = responses.route_preserving_errors();
    public
        .content
        .core_thread
        .send(Fetch(
            Box::new(request),
            FetchChannels::ResponseMsg(reply, None),
        ))
        .unwrap();
    assert!(
        matches!(responses.recv_timeout(Duration::from_secs(5)), Ok(Ok(FetchResponseMsg::ProcessResponse(actual, Err(_)))) if actual == id)
    );
    assert!(
        matches!(responses.recv_timeout(Duration::from_secs(5)), Ok(Ok(FetchResponseMsg::ProcessResponseEOF(actual, Err(_), _))) if actual == id)
    );
    for (group, value) in [(&public, "regular"), (&private, "private")] {
        let cookie = cookie::Cookie::build(("profile", value))
            .permanent()
            .build();
        group.browser.set_cookie_for_url_sync(
            url.clone(),
            cookie,
            net_traits::CookieSource::NonHTTP,
        );
    }
    for (group, expected) in [(&public, "profile=regular"), (&private, "profile=private")] {
        let (reply, denied) = generic_channel::channel().unwrap();
        group
            .content
            .core_thread
            .send(CoreResourceMsg::GetCacheEntries(reply))
            .unwrap();
        assert!(matches!(
            denied.try_recv_timeout(Duration::from_secs(5)),
            Err(generic_channel::TryReceiveError::ReceiveError(
                generic_channel::ReceiveError::Disconnected
            ))
        ));
        assert!(group.browser.cache_entries().is_empty());
        let (reply, denied) = generic_channel::channel().unwrap();
        group
            .content
            .core_thread
            .send(CoreResourceMsg::GetCookieStringForUrl(
                url.clone(),
                reply,
                net_traits::CookieSource::NonHTTP,
            ))
            .unwrap();
        assert!(matches!(
            denied.try_recv_timeout(Duration::from_secs(5)),
            Err(generic_channel::TryReceiveError::ReceiveError(
                generic_channel::ReceiveError::Disconnected
            ))
        ));
        let (reply, allowed) = generic_channel::channel().unwrap();
        group
            .browser
            .core_thread
            .send(CoreResourceMsg::GetCookieStringForUrl(
                url.clone(),
                reply,
                net_traits::CookieSource::NonHTTP,
            ))
            .unwrap();
        assert_eq!(allowed.recv().unwrap().as_deref(), Some(expected));
    }
    let session_url = servo_url::ServoUrl::parse("https://session-only.example/").unwrap();
    public.browser.set_cookie_for_url_sync(
        session_url.clone(),
        cookie::Cookie::new("transient", "session-marker"),
        net_traits::CookieSource::HTTP,
    );
    let (reply, stored) = generic_channel::channel().unwrap();
    public
        .browser
        .core_thread
        .send(CoreResourceMsg::GetCookieStringForUrl(
            session_url,
            reply,
            net_traits::CookieSource::HTTP,
        ))
        .unwrap();
    assert_eq!(
        stored.recv().unwrap().as_deref(),
        Some("transient=session-marker")
    );
    let cookie_file = temporary_directory.path().join("cookie_jar.json");
    let before = std::fs::read(&cookie_file).unwrap();
    private.browser.clear_cookies().unwrap();
    assert_eq!(std::fs::read(&cookie_file).unwrap(), before);

    let erase = servo_url::ServoUrl::parse("https://erase.example/").unwrap();
    public.browser.set_cookie_for_url_sync(
        erase.clone(),
        cookie::Cookie::build(("target", "delete-marker"))
            .permanent()
            .build(),
        net_traits::CookieSource::HTTP,
    );
    public
        .browser
        .clear_cookies_for_sites(&["unrelated.example"])
        .unwrap();
    let saved = std::fs::read_to_string(&cookie_file).unwrap();
    assert!(saved.contains("delete-marker") && !saved.contains("session-marker"));
    let previous = temporary_directory.path().join("previous.json");
    std::fs::rename(&cookie_file, &previous).unwrap();
    std::fs::create_dir(&cookie_file).unwrap();
    assert_eq!(
        public.browser.clear_cookies_for_sites(&["erase.example"]),
        Err(net_traits::SiteDataError::Storage)
    );
    std::fs::remove_dir(&cookie_file).unwrap();
    std::fs::rename(previous, &cookie_file).unwrap();
    public
        .browser
        .clear_cookies_for_sites(&["erase.example"])
        .unwrap();
    let mut reopened: net::cookie_storage::CookieStorage =
        servo_base::read_bounded_json(std::fs::File::open(&cookie_file).unwrap(), u64::MAX)
            .unwrap();
    assert!(
        reopened
            .cookies_for_url(&erase, net_traits::CookieSource::HTTP)
            .is_none()
    );
    assert_eq!(
        reopened
            .cookies_for_url(&url, net_traits::CookieSource::HTTP)
            .as_deref(),
        Some("profile=regular")
    );
    let session = servo_url::ServoUrl::parse("https://session-only.example/").unwrap();
    assert!(
        public
            .browser
            .cookies_for_url(session, net_traits::CookieSource::HTTP)
            .iter()
            .any(|cookie| cookie.value() == "session-marker")
    );
    private
        .browser
        .core_thread
        .send(CoreResourceMsg::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();
    let saved =
        std::fs::read_to_string(temporary_directory.path().join("cookie_jar.json")).unwrap();
    for absent in [
        "session-marker",
        "session-only.example",
        "oldsession",
        "missing_expiry",
        "expired=v",
        "oversized=",
        "clash=",
        "suffix=invalid",
        "__SeCuRe-old",
        "__Http-old",
        "__Host-old",
    ] {
        assert!(
            !saved.contains(absent),
            "unexpected cookie data in the saved profile"
        );
    }
    let Ok(mut persisted) = servo_base::read_json_from_file::<net::cookie_storage::CookieStorage>(
        temporary_directory.path(),
        "cookie_jar.json",
    ) else {
        panic!("expected the ordinary profile cookie jar after shutdown");
    };
    assert_eq!(
        persisted
            .cookies_for_url(&child, net_traits::CookieSource::HTTP)
            .as_deref(),
        Some("scoped=ok")
    );
    assert_eq!(
        persisted
            .cookies_for_url(&url, net_traits::CookieSource::NonHTTP)
            .as_deref(),
        Some("profile=regular")
    );
    assert_eq!(
        persisted
            .cookies_for_url(&legacy, net_traits::CookieSource::HTTP)
            .as_deref(),
        Some("keep=v")
    );
    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(100));
}

#[test]
fn test_parse_hostsfile() {
    let mock_hosts_file_content = "127.0.0.1 foo.bar.com\n127.0.0.2 servo.test.server";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_parse_malformed_hostsfile() {
    let mock_hosts_file_content =
        "malformed file\n127.0.0.1 foo.bar.com\nservo.test.server 127.0.0.1";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(1, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_line_comment() {
    let mock_hosts_file_content =
        "# this is a line comment\n127.0.0.1 foo.bar.com\n# anothercomment";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(1, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_end_of_line_comment() {
    let mock_hosts_file_content =
        "127.0.0.1 foo.bar.com # line ending comment\n127.0.0.2 servo.test.server #comment";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_parse_hostsfile_with_2_hostnames_for_1_address() {
    let mock_hosts_file_content = "127.0.0.1 foo.bar.com baz.bar.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("baz.bar.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_4_hostnames_for_1_address() {
    let mock_hosts_file_content = "127.0.0.1 moz.foo.com moz.bar.com moz.baz.com moz.moz.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(4, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.foo.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.bar.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.baz.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.moz.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_tabs_instead_spaces() {
    let mock_hosts_file_content = "127.0.0.1\tfoo.bar.com\n127.0.0.2\tservo.test.server";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_parse_hostsfile_with_valid_ipv4_addresses() {
    let mock_hosts_file_content =
        "255.255.255.255 foo.bar.com\n169.0.1.201 servo.test.server\n192.168.5.0 servo.foo.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(3, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_invalid_ipv4_addresses() {
    let mock_hosts_file_content = "256.255.255.255 foo.bar.com\n169.0.1000.201 servo.test.server \
                                   \n192.168.5.500 servo.foo.com\n192.abc.100.2 test.servo.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(0, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_valid_ipv6_addresses() {
    let mock_hosts_file_content = "2001:0db8:0000:0000:0000:ff00:0042:8329 foo.bar.com\n\
                                   2001:db8:0:0:0:ff00:42:8329 moz.foo.com\n\
                                   2001:db8::ff00:42:8329 foo.moz.com moz.moz.com\n\
                                   0000:0000:0000:0000:0000:0000:0000:0001 bar.moz.com\n\
                                   ::1 foo.bar.baz baz.foo.com\n\
                                   2001:0DB8:85A3:0042:1000:8A2E:0370:7334 baz.bar.moz\n\
                                   :: unspecified.moz.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(9, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_invalid_ipv6_addresses() {
    let mock_hosts_file_content = "12001:0db8:0000:0000:0000:ff00:0042:8329 foo.bar.com\n\
                                   2001:zdb8:0:0:0:gg00:42:t329 moz.foo.com\n\
                                   2002:0DB8:85A3:0042:1000:8A2E:0370:7334/1289 baz3.bar.moz";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(0, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_end_of_line_whitespace() {
    let mock_hosts_file_content = "127.0.0.1 foo.bar.com \n\
                                   2001:db8:0:0:0:ff00:42:8329 moz.foo.com\n \
                                   127.0.0.2 servo.test.server ";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(3, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("2001:db8:0:0:0:ff00:42:8329"),
        *hosts_table.get("moz.foo.com").unwrap()
    );
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_backpressure_end_to_end() {
    let frames: Vec<Bytes> = vec!["foo", "bar", "baz", "qux"]
        .into_iter()
        .map(Bytes::from)
        .collect();
    let (_server, url) =
        make_server(move |_, res| *res.body_mut() = make_frame_body(frames.clone()));
    let initial_bytes = 3 * 3;

    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();

    let temporary_directory = TempDir::new().unwrap();
    let temporary_directory_path = temporary_directory.path().to_path_buf();

    let (resource_thread, _private_resource_thread) = new_core_resource_thread(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        permission_for_test_listener(|_| {}),
        temporary_directory_path.clone(),
        temporary_directory_path,
        CACertificates::Default,
        false, /* ignore_certificate_errors */
        std::sync::Arc::new(ProtocolRegistry::default()),
    );

    let request = RequestBuilder::new(
        Some(servo_base::id::TEST_WEBVIEW_ID),
        url.clone(),
        Referrer::NoReferrer,
    )
    .method(Method::GET)
    .destination(Destination::Document)
    .origin(url.clone().origin())
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .policy_container(Default::default())
    .backpressure_mode(BackpressureMode::Controlled { initial_bytes });

    let (cbtx, cbrx) = GenericCallback::new_blocking().unwrap();
    resource_thread
        .send(Fetch(
            Box::new(request),
            FetchChannels::ResponseMsg(cbtx, None),
        ))
        .unwrap();

    let mut bytes_received = 0;
    let mut requesting_more_bytes = false;
    let expecting_remaining_bytes = Arc::new(AtomicBool::new(false));
    let mut resource_thread = Some(resource_thread);
    loop {
        let msg = cbrx.recv();
        match msg.unwrap() {
            FetchResponseMsg::ProcessResponseChunk(request_id, chunk) => {
                bytes_received += chunk.len();
                if requesting_more_bytes {
                    assert!(
                        expecting_remaining_bytes.load(Ordering::Acquire),
                        "Chunk arrived too early!"
                    );
                    continue;
                }
                assert!(bytes_received <= 9);
                if bytes_received != 9 {
                    continue;
                }
                requesting_more_bytes = true;
                let resource_thread = resource_thread.take().unwrap();
                let expecting_remaining_bytes = expecting_remaining_bytes.clone();
                spawn_task(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    expecting_remaining_bytes.store(true, Ordering::Release);
                    resource_thread
                        .send(CoreResourceMsg::SetResponseBackpressure(
                            request_id,
                            u64::MAX,
                        ))
                        .unwrap();
                });
            },
            FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
                assert_eq!(bytes_received, 12);
                assert!(result.is_ok());
                return;
            },
            _ => {},
        }
    }
}

#[test]
fn ordinary_content_fetch_requires_a_live_client_before_contacting_the_server() {
    use net_traits::CookieSource;
    use net_traits::pub_domains::Site;
    use net_traits::request::{
        CacheMode, CredentialsMode, InsecureRequestsPolicy, NetworkClientContext,
        NetworkWorkerToken, Origin, RequestClient,
    };

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let (written, observed) = crossbeam_channel::unbounded();
    let (redirect_seen, pause) = crossbeam_channel::bounded(1);
    let (resume, revoked) = crossbeam_channel::bounded(1);
    let (server, base) = net::test_util::make_server_with_listener(listener, move |req, res| {
        let phase = req.uri().query().unwrap().to_owned();
        let cookie = req
            .headers()
            .get(http::header::COOKIE)
            .map(|value| value.to_str().unwrap().to_owned());
        let header = |name: http::HeaderName| {
            req.headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_owned())
        };
        written
            .send((
                phase.clone(),
                cookie,
                header(http::header::ORIGIN),
                header(http::header::REFERER),
            ))
            .unwrap();
        if phase == "redirect" {
            redirect_seen.send(()).unwrap();
            revoked.recv_timeout(Duration::from_secs(15)).unwrap();
            *res.status_mut() = http::StatusCode::FOUND;
            res.headers_mut()
                .insert(http::header::LOCATION, "/observe?next".parse().unwrap());
        }
        res.headers_mut().insert(
            http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
            "*".parse().unwrap(),
        );
        res.headers_mut().insert(
            http::header::SET_COOKIE,
            format!("received={phase}; Path=/status; SameSite=Strict")
                .parse()
                .unwrap(),
        );
    });
    let profile = TempDir::new().unwrap();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let delayed = Arc::new(std::sync::Mutex::new(None));
    let await_permission = delayed.clone();
    let (permission_seen, pending_permission) = crossbeam_channel::bounded(1);
    let (allow, permission_resumed) = crossbeam_channel::bounded(1);
    let (net, _private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        permission_for_test_listener(move |query| {
            if *await_permission.lock().unwrap() == Some(query.request) {
                permission_seen.send(()).unwrap();
                permission_resumed
                    .recv_timeout(Duration::from_secs(15))
                    .unwrap();
            }
        }),
        profile.path().into(),
        profile.path().into(),
        CACertificates::Default,
        false,
        Arc::new(ProtocolRegistry::default()),
    );
    let base = base.url();
    let origin = base.origin();
    let site = Site::from_origin(&origin);
    let owner = NetworkWorkerToken::issue();
    net.browser.set_cookie_for_url_sync(
        base.clone(),
        cookie::Cookie::parse("session=fixture; Path=/observe; HttpOnly; SameSite=Strict").unwrap(),
        CookieSource::HTTP,
    );
    let client = RequestClient {
        network_worker_token: Some(owner),
        network_document_token: None,
        network_worker_context_token: None,
        network_creator_worker_token: None,
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(origin.clone()),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: true,
        network_partition_key: Some(site.clone()),
    };
    let opaque_origin = servo_url::ImmutableOrigin::new_opaque();
    let mut opaque_worker = client.clone();
    opaque_worker.origin = Origin::Origin(opaque_origin.clone());
    let context_token = NetworkWorkerToken::issue();
    let mut client = client;
    client.network_worker_context_token = Some(context_token);
    let mut opaque_worker = opaque_worker;
    opaque_worker.network_worker_context_token = Some(context_token);
    for (phase, provided, expected) in [
        ("missing", None, None),
        ("abandoned", Some(client.clone()), None),
        ("active", Some(client.clone()), Some("active")),
        ("opaque", Some(opaque_worker), Some("active")),
        ("permission", Some(client.clone()), Some("active")),
        ("redirect", Some(client.clone()), Some("active")),
        ("revoked", Some(client), Some("active")),
    ] {
        let (ready, received) = generic_channel::channel().unwrap();
        let received = (phase != "abandoned").then_some(received);
        let context = (phase != "missing" && phase != "revoked").then(|| NetworkClientContext {
            origin: origin.clone(),
            top_level_site: site.clone(),
            cross_site: false,
        });
        net.browser
            .core_thread
            .send(CoreResourceMsg::SetNetworkWorkerContext(
                owner,
                context.clone(),
                Some(ready),
            ))
            .unwrap();
        if let Some(received) = received {
            received.recv().unwrap();
        } else {
            // Wait for the network thread to finish processing the abandoned registration.
            let _ = net.browser.cache_entries();
        }
        if matches!(phase, "active" | "opaque" | "permission" | "redirect") {
            let manager_context = context.as_ref().unwrap();
            let client_origin = if phase == "opaque" {
                &opaque_origin
            } else {
                &origin
            };
            register_worker_context(
                &net,
                owner,
                context_token,
                manager_context,
                client_origin,
                &site,
            );
        }
        let url = base.join(&format!("/observe?{phase}")).unwrap();
        let mut request = RequestBuilder::new(
            Some(servo_base::id::TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::new(url, None),
            Referrer::NoReferrer,
        )
        .origin(origin.clone())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .cache_mode(CacheMode::NoStore);
        if phase == "opaque" {
            request.mode = net_traits::request::RequestMode::CorsMode;
            request.origin = provided.as_ref().unwrap().origin.clone();
            request.referrer = Referrer::ReferrerUrl(base.clone());
        }
        if phase == "permission" {
            *delayed.lock().unwrap() = Some(request.id);
        }
        request.client = provided;
        let (notify, events) = GenericCallback::new_blocking().unwrap();
        let events = events.route_preserving_errors();
        net.content
            .core_thread
            .send(Fetch(
                Box::new(request),
                FetchChannels::ResponseMsg(notify, None),
            ))
            .unwrap();
        if matches!(phase, "redirect" | "permission") {
            let pending = if phase == "redirect" {
                &pause
            } else {
                &pending_permission
            };
            pending.recv_timeout(Duration::from_secs(15)).unwrap();
            let (ready, received) = generic_channel::channel().unwrap();
            net.browser
                .core_thread
                .send(CoreResourceMsg::SetNetworkWorkerContext(
                    owner,
                    None,
                    Some(ready),
                ))
                .unwrap();
            received.recv().unwrap();
            let proceed = if phase == "redirect" { &resume } else { &allow };
            proceed.send(()).unwrap();
        }
        let success = matches!(phase, "active" | "opaque");
        let mut received_headers = false;
        loop {
            match events
                .recv_timeout(Duration::from_secs(20))
                .unwrap()
                .unwrap()
            {
                FetchResponseMsg::ProcessResponse(_, result) => {
                    assert_eq!(result.is_ok(), success, "{phase}");
                    received_headers = true;
                },
                FetchResponseMsg::ProcessResponseChunk(..) => assert!(success),
                FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
                    assert!(received_headers);
                    assert_eq!(result.is_ok(), success, "{phase}");
                    break;
                },
                _ => {},
            }
        }
        if success || phase == "redirect" {
            let (seen, cookie, wire_origin, referrer) =
                observed.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(seen, phase);
            if phase == "opaque" {
                assert!(cookie.is_none());
                assert_eq!(wire_origin.as_deref(), Some("null"));
                assert!(referrer.is_none());
            } else {
                assert_eq!(cookie.as_deref(), Some("session=fixture"));
            }
        }
        assert!(observed.is_empty(), "{phase}");
        let stored = net
            .browser
            .cookies_for_url(base.join("/status").unwrap(), CookieSource::HTTP);
        assert_eq!(
            stored
                .iter()
                .find(|cookie| cookie.name() == "received")
                .map(|cookie| cookie.value()),
            expected
        );
    }
    server.close();
    let (done, reply) = generic_channel::oneshot().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::Exit(done))
        .unwrap();
    reply.recv().unwrap();
}

#[test]
fn tls_response_and_request_use_only_the_workers_current_cookie_partition() {
    use net_traits::pub_domains::Site;
    use net_traits::request::{
        CacheMode, CredentialsMode, InsecureRequestsPolicy, NetworkClientContext,
        NetworkWorkerToken, Origin, RequestClient,
    };

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let (capture, wire) = crossbeam_channel::unbounded();
    let (server, base) =
        net::test_util::make_ssl_server_with_listener(listener, move |req, res| {
            capture
                .send(
                    req.headers()
                        .get(http::header::COOKIE)
                        .map(|v| v.to_str().unwrap().to_owned()),
                )
                .unwrap();
            if let Some(value) = req.uri().query() {
                res.headers_mut().append(
                    http::header::SET_COOKIE,
                    format!("id={value}; Secure; HttpOnly; SameSite=None; Partitioned; Path=/")
                        .parse()
                        .unwrap(),
                );
            }
        });
    let mut url = base.url();
    url.as_mut_url().set_scheme("https").unwrap();
    let origin = url.origin();
    let profile = TempDir::new().unwrap();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (net, _) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        permission_for_test_listener(|_| {}),
        profile.path().into(),
        profile.path().into(),
        CACertificates::Default,
        true,
        Arc::new(ProtocolRegistry::default()),
    );
    let first = Site::from_origin(
        &servo_url::ServoUrl::parse("https://first.test")
            .unwrap()
            .origin(),
    );
    let second = Site::from_origin(
        &servo_url::ServoUrl::parse("https://second.test")
            .unwrap()
            .origin(),
    );
    let workers = [
        (
            NetworkWorkerToken::issue(),
            NetworkWorkerToken::issue(),
            first,
        ),
        (
            NetworkWorkerToken::issue(),
            NetworkWorkerToken::issue(),
            second,
        ),
    ];
    for (token, context_token, site) in &workers {
        let (ready, done) = generic_channel::channel().unwrap();
        let manager_context = NetworkClientContext {
            origin: origin.clone(),
            top_level_site: site.clone(),
            cross_site: true,
        };
        net.browser
            .core_thread
            .send(CoreResourceMsg::SetNetworkWorkerContext(
                *token,
                Some(manager_context.clone()),
                Some(ready),
            ))
            .unwrap();
        done.recv().unwrap();
        register_worker_context(
            &net,
            *token,
            *context_token,
            &manager_context,
            &origin,
            site,
        );
    }
    for (which, query, expected) in [
        (0, Some("one"), None),
        (1, Some("two"), None),
        (0, None, Some("id=one")),
        (1, None, Some("id=two")),
    ] {
        let (token, context_token, site) = &workers[which];
        let mut target = url.clone();
        target.as_mut_url().set_query(query);
        let client = RequestClient {
            network_worker_token: Some(*token),
            network_document_token: None,
            network_worker_context_token: Some(*context_token),
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: true,
            network_partition_key: Some(site.clone()),
        };
        let request = RequestBuilder::new(
            Some(servo_base::id::TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::new(target, None),
            Referrer::NoReferrer,
        )
        .client(client)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .credentials_mode(CredentialsMode::Include)
        .cache_mode(CacheMode::NoStore);
        let (notify, events) = GenericCallback::new_blocking().unwrap();
        let events = events.route_preserving_errors();
        net.content
            .core_thread
            .send(Fetch(
                Box::new(request),
                FetchChannels::ResponseMsg(notify, None),
            ))
            .unwrap();
        loop {
            if let FetchResponseMsg::ProcessResponseEOF(_, result, _) = events
                .recv_timeout(Duration::from_secs(20))
                .unwrap()
                .unwrap()
            {
                result.unwrap();
                break;
            }
        }
        assert_eq!(
            wire.recv_timeout(Duration::from_secs(5))
                .unwrap()
                .as_deref(),
            expected
        );
    }
    assert!(
        net.browser
            .cookies_for_url(url, net_traits::CookieSource::HTTP)
            .is_empty()
    );
    server.close();
    let (done, received) = generic_channel::oneshot().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::Exit(done))
        .unwrap();
    received.recv().unwrap();
}

#[test]
fn websocket_handshake_uses_client_origin_and_one_host_with_port() {
    check_websocket_cookies(false, false);
}

#[test]
fn websocket_handshake_observes_the_registered_cross_site_ancestor() {
    check_websocket_cookies(true, false);
}

#[test]
fn websocket_cookies_follow_the_worker_manager_after_its_document_is_revoked() {
    check_websocket_cookies(false, true);
    check_websocket_cookies(true, true);
}

fn check_websocket_cookies(cross_site: bool, worker: bool) {
    use std::net::TcpListener;

    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{
        CredentialsMode, InsecureRequestsPolicy, Origin, RequestClient, RequestMode,
    };
    use net_traits::{
        CookieAsyncResponse, CookieData, CookieSource, CookieStoreContext, WebSocketDomAction,
        WebSocketNetworkEvent,
    };
    use servo_url::ServoUrl;
    use tungstenite::handshake::server::{
        Callback, ErrorResponse, Request as Handshake, Response as Reply,
    };

    struct CheckHeaders {
        host: String,
        cross_site: bool,
    }

    impl Callback for CheckHeaders {
        fn on_request(
            self,
            request: &Handshake,
            mut response: Reply,
        ) -> Result<Reply, ErrorResponse> {
            let headers = request.headers();
            assert_eq!(headers["origin"], "http://127.0.0.1:8080");
            assert_eq!(headers["host"], self.host);
            for name in [
                "host",
                "origin",
                "connection",
                "upgrade",
                "sec-websocket-key",
                "sec-websocket-version",
            ] {
                assert_eq!(headers.get_all(name).iter().count(), 1, "{name}");
            }
            assert_eq!(headers["sec-websocket-protocol"], "chat,Chat");
            if self.cross_site {
                assert!(!headers.contains_key(http::header::COOKIE));
            } else {
                assert_eq!(headers.get_all(http::header::COOKIE).iter().count(), 1);
                assert_eq!(headers[http::header::COOKIE], "initial=from-jar");
            }
            for value in ["handshake=one; Path=/", "handshake=two; Path=/"] {
                response
                    .headers_mut()
                    .append(http::header::SET_COOKIE, value.parse().unwrap());
            }
            response
                .headers_mut()
                .insert("sec-websocket-protocol", "chat".parse().unwrap());
            Ok(response)
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let url = ServoUrl::parse(&format!("ws://{host}/updates")).unwrap();
    let origin = ServoUrl::parse("http://127.0.0.1:8080").unwrap().origin();
    let http_url = ServoUrl::parse(&format!("http://{host}/updates")).unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let _socket = tungstenite::accept_hdr(stream, CheckHeaders { host, cross_site }).unwrap();
    });
    let profile = TempDir::new().unwrap();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (net, _private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        permission_for_test_listener(|_| {}),
        profile.path().into(),
        profile.path().into(),
        CACertificates::Default,
        false,
        Arc::new(ProtocolRegistry::default()),
    );
    let token = net_traits::request::NetworkDocumentToken::issue();
    let site = net_traits::pub_domains::Site::from_origin(&origin);
    let context = net_traits::request::NetworkClientContext {
        origin: origin.clone(),
        top_level_site: site.clone(),
        cross_site,
    };
    let worker_token = worker.then(net_traits::request::NetworkWorkerToken::issue);
    let worker_context_token = worker.then(net_traits::request::NetworkWorkerToken::issue);
    net.browser
        .core_thread
        .send(CoreResourceMsg::SetNetworkDocumentContext(
            token,
            Some(net_traits::request::NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: servo_base::id::TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: context.clone(),
                policy_container: Default::default(),
                insecure_requests_policy: net_traits::request::InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: false,
                is_nested_browsing_context: false,
                referrer_source: None,
            }),
            None,
        ))
        .unwrap();
    if let Some(worker_token) = worker_token {
        let manager_context = context.clone();
        net.browser
            .core_thread
            .send(CoreResourceMsg::SetNetworkWorkerContext(
                worker_token,
                Some(context),
                None,
            ))
            .unwrap();
        net.browser
            .core_thread
            .send(CoreResourceMsg::RevokeDocumentResources(token))
            .unwrap();
        register_worker_context(
            &net,
            worker_token,
            worker_context_token.unwrap(),
            &manager_context,
            &origin,
            &site,
        );
    }
    net.browser.set_cookie_for_url_sync(
        http_url.clone(),
        cookie::Cookie::new("initial", "from-jar"),
        CookieSource::HTTP,
    );
    let (changes_tx, changes_rx) = crossbeam_channel::unbounded();
    let listener = GenericCallback::new(move |reply| {
        if let Ok(CookieAsyncResponse {
            data: CookieData::Change(updates),
        }) = reply
        {
            for update in updates {
                let _ = changes_tx.send((update.name, update.value));
            }
        }
    })
    .unwrap();
    let (registered, confirmed) = generic_channel::channel().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::NewCookieListener(
            CookieStoreContext {
                top_level_site: site.clone(),
                creation_url: http_url.clone(),
                change_url: http_url.clone(),
                document: Some(net_traits::request::NetworkDocumentToken::issue()),
                cross_site: false,
            },
            listener,
            registered,
        ))
        .unwrap();
    let _subscription = confirmed.recv().unwrap();
    let request = RequestBuilder::new(
        Some(servo_base::id::TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .client(RequestClient {
        network_worker_token: worker_token,
        network_document_token: (!worker).then_some(token),
        network_worker_context_token: worker_context_token,
        network_creator_worker_token: None,
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(origin),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: false,
        network_partition_key: Some(site),
    })
    .mode(RequestMode::WebSocket {
        protocols: vec!["chat".into(), "Chat".into()],
        original_url: url.clone(),
    })
    // Only Net supplies the opening HTTP URL and its response tainting.
    .url_list(vec![UrlWithBlobClaim::new(url, None)])
    .response_tainting(net_traits::request::ResponseTainting::Opaque)
    .credentials_mode(CredentialsMode::Include)
    .policy_container(Default::default());
    let (events, received) = crossbeam_channel::unbounded();
    let event_sender = profile_traits::generic_callback::GenericCallback::new(move |event| {
        let _ = events.send(event.unwrap());
    })
    .unwrap();
    let (action, action_receiver) = generic_channel::lazy_callback::<WebSocketDomAction>();
    net.content
        .core_thread
        .send(Fetch(
            Box::new(request),
            FetchChannels::WebSocket {
                event_sender,
                action_receiver,
            },
        ))
        .unwrap();
    assert!(
        matches!(received.recv_timeout(Duration::from_secs(30)).unwrap(), WebSocketNetworkEvent::ConnectionEstablished { protocol_in_use: Some(protocol) } if protocol == "chat")
    );
    assert_eq!(
        net.browser
            .cookies_for_url(http_url, CookieSource::HTTP)
            .iter()
            .any(|c| c.name() == "handshake" && c.value() == "two"),
        !cross_site,
    );
    if cross_site {
        assert!(changes_rx.try_recv().is_err());
    } else {
        for expected in ["one", "two"] {
            let (name, value) = changes_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(name, "handshake");
            assert_eq!(value.as_deref(), Some(expected));
        }
    }
    drop(action);
    server.join().unwrap();
    let (finished, done) = generic_channel::oneshot().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::Exit(finished))
        .unwrap();
    done.recv().unwrap();
    assert!(matches!(
        changes_rx.recv_timeout(Duration::from_millis(500)),
        Err(crossbeam_channel::RecvTimeoutError::Timeout
            | crossbeam_channel::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn keepalive_content_fetch_with_cookies_survives_revocation_but_ordinary_fetch_is_cancelled() {
    use net_traits::CookieSource;
    use net_traits::pub_domains::Site;
    use net_traits::request::{
        CacheMode, CredentialsMode, InsecureRequestsPolicy, NetworkClientContext,
        NetworkWorkerToken, Origin, RequestClient, create_request_body_with_content,
    };

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let (observed, requests) = crossbeam_channel::unbounded();
    let (server, base) = net::test_util::make_server_with_listener(listener, move |req, _res| {
        let cookie = req
            .headers()
            .get(http::header::COOKIE)
            .map(|value| value.to_str().unwrap().to_owned());
        observed
            .send((req.uri().path().to_owned(), cookie))
            .unwrap();
    });
    let profile = TempDir::new().unwrap();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (permission_seen, pending_permission) = crossbeam_channel::bounded(1);
    let (allow, permission_resumed) = crossbeam_channel::bounded(1);
    let (net, _private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        permission_for_test_listener(move |_| {
            permission_seen.send(()).unwrap();
            permission_resumed
                .recv_timeout(Duration::from_secs(15))
                .unwrap();
        }),
        profile.path().into(),
        profile.path().into(),
        CACertificates::Default,
        false,
        Arc::new(ProtocolRegistry::default()),
    );
    let base = base.url();
    let origin = base.origin();
    let site = Site::from_origin(&origin);
    let owner = NetworkWorkerToken::issue();
    net.browser.set_cookie_for_url_sync(
        base.clone(),
        cookie::Cookie::parse("session=fixture; Path=/; SameSite=Strict").unwrap(),
        CookieSource::HTTP,
    );
    let client = RequestClient {
        network_worker_token: Some(owner),
        network_document_token: None,
        network_worker_context_token: None,
        network_creator_worker_token: None,
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(origin.clone()),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: true,
        network_partition_key: Some(site.clone()),
    };
    let context = NetworkClientContext {
        origin: origin.clone(),
        top_level_site: site.clone(),
        cross_site: false,
    };

    for (keep_alive, expected_success) in [(true, true), (false, false)] {
        let context_token = NetworkWorkerToken::issue();
        let mut client = client.clone();
        client.network_worker_context_token = Some(context_token);
        let (ready, registered) = generic_channel::channel::<()>().unwrap();
        net.browser
            .core_thread
            .send(CoreResourceMsg::SetNetworkWorkerContext(
                owner,
                Some(context.clone()),
                Some(ready),
            ))
            .unwrap();
        registered.recv().unwrap();
        register_worker_context(&net, owner, context_token, &context, &origin, &site);

        let path = if keep_alive {
            "/keepalive"
        } else {
            "/ordinary"
        };
        let url = base.join(path).unwrap();
        let mut builder = RequestBuilder::new(
            Some(servo_base::id::TEST_WEBVIEW_ID),
            net_traits::blob_url_store::UrlWithBlobClaim::new(url, None),
            Referrer::NoReferrer,
        )
        .origin(origin.clone())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .method(Method::POST)
        .credentials_mode(CredentialsMode::Include)
        .cache_mode(CacheMode::NoStore)
        .client(client.clone())
        .keep_alive(keep_alive);
        if keep_alive {
            builder = builder.body(Some(create_request_body_with_content("beacon".into())));
        }
        let (notify, events) = GenericCallback::new_blocking().unwrap();
        let events = events.route_preserving_errors();
        net.content
            .core_thread
            .send(Fetch(
                Box::new(builder),
                FetchChannels::ResponseMsg(notify, None),
            ))
            .unwrap();

        pending_permission
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        let (ready, revoked) = generic_channel::channel::<()>().unwrap();
        net.browser
            .core_thread
            .send(CoreResourceMsg::SetNetworkWorkerContext(
                owner,
                None,
                Some(ready),
            ))
            .unwrap();
        revoked.recv().unwrap();
        allow.send(()).unwrap();

        let mut eof = None;
        while eof.is_none() {
            match events
                .recv_timeout(Duration::from_secs(20))
                .unwrap()
                .unwrap()
            {
                FetchResponseMsg::ProcessResponseEOF(_, result, _) => eof = Some(result),
                FetchResponseMsg::ProcessResponseChunk(..) => {},
                _ => {},
            }
        }
        assert_eq!(eof.unwrap().is_ok(), expected_success, "{path}");
        if expected_success {
            let (observed_path, cookie) = requests.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(observed_path, path);
            assert_eq!(cookie.as_deref(), Some("session=fixture"));
        } else {
            assert!(
                requests.recv_timeout(Duration::from_millis(200)).is_err(),
                "a revoked non-keepalive request must not reach the server"
            );
        }
    }

    server.close();
    let (finished, done) = generic_channel::oneshot().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::Exit(finished))
        .unwrap();
    done.recv().unwrap();
}

#[test]
fn clear_private_session_discards_only_private_network_state() {
    net::test_util::ensure_async_runtime();
    let profile = TempDir::new().unwrap();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (public, private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        crate::create_generic_embedder_proxy(),
        profile.path().into(),
        profile.path().into(),
        CACertificates::Default,
        false,
        Arc::new(ProtocolRegistry::default()),
    );
    let public_url = servo_url::ServoUrl::parse("https://public.example/").unwrap();
    let private_url = servo_url::ServoUrl::parse("https://private.example/").unwrap();
    let source = net_traits::CookieSource::HTTP;
    public.browser.set_cookie_for_url_sync(
        public_url.clone(),
        cookie::Cookie::new("public", "kept"),
        source,
    );
    private.browser.set_cookie_for_url_sync(
        private_url.clone(),
        cookie::Cookie::new("private", "secret"),
        source,
    );
    assert_eq!(
        public
            .browser
            .cookies_for_url(public_url.clone(), source)
            .len(),
        1
    );
    assert_eq!(
        private
            .browser
            .cookies_for_url(private_url.clone(), source)
            .len(),
        1
    );

    let (sender, receiver) = generic_channel::channel::<()>().unwrap();
    private
        .browser
        .core_thread
        .send(CoreResourceMsg::ClearPrivateSession(Some(sender)))
        .unwrap();
    receiver.recv().unwrap();
    assert!(
        private
            .browser
            .cookies_for_url(private_url.clone(), source)
            .is_empty()
    );
    assert_eq!(
        public
            .browser
            .cookies_for_url(public_url.clone(), source)
            .len(),
        1
    );

    // The public port must not be able to reset the private profile.
    private.browser.set_cookie_for_url_sync(
        private_url.clone(),
        cookie::Cookie::new("private", "again"),
        source,
    );
    let (sender, receiver) = generic_channel::channel::<()>().unwrap();
    public
        .browser
        .core_thread
        .send(CoreResourceMsg::ClearPrivateSession(Some(sender)))
        .unwrap();
    assert!(
        receiver
            .try_recv_timeout(Duration::from_millis(200))
            .is_err()
    );
    assert_eq!(
        private.browser.cookies_for_url(private_url, source).len(),
        1
    );

    let (finished, done) = generic_channel::oneshot().unwrap();
    private
        .browser
        .core_thread
        .send(CoreResourceMsg::Exit(finished))
        .unwrap();
    done.recv().unwrap();
}

#[test]
fn dedicated_worker_process_channel_binds_token_and_rejects_foreign_tokens() {
    use net_traits::blob_url_store::{BlobBuf, UrlWithBlobClaim};
    use net_traits::filemanager_thread::{
        BlobClient, FileManagerThreadError, FileManagerThreadMsg, ReadFileProgress, RelativePos,
    };
    use net_traits::request::{
        CredentialsMode, DedicatedWorkerCreator, Destination, InsecureRequestsPolicy,
        NetworkDocumentToken, NetworkWorkerToken, Origin, ParserMetadata, Referrer, RequestBuilder,
        RequestClient, RequestMode,
    };
    use net_traits::{BlobTokenRevocationRequest, WebSocketDomAction, WebSocketNetworkEvent};
    use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_url::ServoUrl;

    let (_server, base_claim) = make_server(move |_, res| {
        *res.body_mut() = make_frame_body(vec![Bytes::from_static(b"ok")])
    });
    let base = base_claim.url();
    let origin = base.origin();
    let site = net_traits::pub_domains::Site::from_origin(&origin);
    let profile = TempDir::new().unwrap();
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (net, _private) = new_core_resource_channels(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        permission_for_test_listener(|_| {}),
        profile.path().into(),
        profile.path().into(),
        CACertificates::Default,
        false,
        Arc::new(ProtocolRegistry::default()),
    );
    let document_token = NetworkDocumentToken::issue();
    let (ready, document_ready) = generic_channel::channel().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::SetNetworkDocumentContext(
            document_token,
            Some(net_traits::request::NetworkDocumentContext {
                file_navigation: None,
                internal_document_url: None,
                allows_browser_internals: false,
                webview: TEST_WEBVIEW_ID,
                pipeline: TEST_PIPELINE_ID,
                client: net_traits::request::NetworkClientContext {
                    origin: origin.clone(),
                    top_level_site: site.clone(),
                    cross_site: false,
                },
                policy_container: Default::default(),
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                has_trustworthy_ancestor_origin: true,
                is_nested_browsing_context: false,
                referrer_source: Some(base.clone()),
            }),
            Some((net_traits::request::PageMetadataToken::issue(), ready)),
        ))
        .unwrap();
    assert!(
        document_ready
            .try_recv_timeout(Duration::from_secs(5))
            .is_ok()
    );

    let worker_url = base.join("/worker.js").unwrap();
    let worker_token = NetworkWorkerToken::issue();
    let (worker_sender, worker_receiver) = generic_channel::channel::<CoreResourceMsg>().unwrap();
    let (register_sender, register_receiver) = generic_channel::channel::<bool>().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token,
            creator: DedicatedWorkerCreator::Document(document_token),
            script_url: worker_url.clone(),
            receiver: worker_receiver,
            ready: register_sender,
        })
        .unwrap();
    assert_eq!(
        register_receiver
            .try_recv_timeout(Duration::from_secs(5))
            .ok(),
        Some(true)
    );

    let other_url = base.join("/other.js").unwrap();
    let other_token = NetworkWorkerToken::issue();
    let (other_sender, other_receiver) = generic_channel::channel::<CoreResourceMsg>().unwrap();
    let (other_register_sender, other_register_receiver) =
        generic_channel::channel::<bool>().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token: other_token,
            creator: DedicatedWorkerCreator::Document(document_token),
            script_url: other_url.clone(),
            receiver: other_receiver,
            ready: other_register_sender,
        })
        .unwrap();
    assert_eq!(
        other_register_receiver
            .try_recv_timeout(Duration::from_secs(5))
            .ok(),
        Some(true)
    );

    let make_client = |worker_token: Option<NetworkWorkerToken>,
                       document_token: Option<NetworkDocumentToken>| {
        RequestClient {
            network_worker_token: worker_token,
            network_document_token: document_token,
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: Origin::Origin(origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: true,
            network_partition_key: Some(site.clone()),
        }
    };
    let make_request = |client: RequestClient, destination: Destination, target: ServoUrl| {
        RequestBuilder::new(
            Some(TEST_WEBVIEW_ID),
            UrlWithBlobClaim::from_url_without_having_claimed_blob(target),
            Referrer::NoReferrer,
        )
        .origin(origin.clone())
        .client(client)
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .destination(destination)
        .mode(RequestMode::SameOrigin)
        .credentials_mode(CredentialsMode::CredentialsSameOrigin)
        .parser_metadata(ParserMetadata::NotParserInserted)
        .use_url_credentials(true)
    };
    let fetch_result = |sender: &net_traits::CoreResourceThread, request: RequestBuilder| {
        let (callback, events) = GenericCallback::new_blocking().unwrap();
        let events = events.route_preserving_errors();
        sender
            .send(Fetch(
                Box::new(request),
                FetchChannels::ResponseMsg(callback, None),
            ))
            .unwrap();
        let mut result = None;
        loop {
            match events
                .recv_timeout(Duration::from_secs(15))
                .unwrap()
                .unwrap()
            {
                FetchResponseMsg::ProcessResponse(_, response) => result = Some(response.is_ok()),
                FetchResponseMsg::ProcessResponseEOF(..) => break,
                _ => {},
            }
        }
        result.unwrap_or(false)
    };

    // A token registered for a worker process is rejected on the shared content
    // port, with or without a document token attached.
    assert!(!fetch_result(
        &net.content.core_thread,
        make_request(
            make_client(Some(worker_token), None),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));
    assert!(!fetch_result(
        &net.content.core_thread,
        make_request(
            make_client(Some(worker_token), Some(document_token)),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));

    // The worker channel rejects document tokens, manager contexts, missing
    // tokens, mismatched script URLs and another process's worker token.
    assert!(!fetch_result(
        &worker_sender,
        make_request(
            make_client(Some(worker_token), Some(document_token)),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));
    let mut manager_client = make_client(Some(worker_token), None);
    manager_client.network_worker_context_token = Some(NetworkWorkerToken::issue());
    assert!(!fetch_result(
        &worker_sender,
        make_request(manager_client, Destination::Worker, worker_url.clone()),
    ));
    assert!(!fetch_result(
        &worker_sender,
        make_request(
            make_client(None, None),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));
    assert!(!fetch_result(
        &worker_sender,
        make_request(
            make_client(Some(worker_token), None),
            Destination::Worker,
            other_url.clone(),
        ),
    ));
    assert!(!fetch_result(
        &worker_sender,
        make_request(
            make_client(Some(other_token), None),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));

    // Matching worker token, script URL and destination succeed; the follow-up
    // request uses the recorded browser-attested process policy without any
    // document or manager token.
    assert!(fetch_result(
        &worker_sender,
        make_request(
            make_client(Some(worker_token), None),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));
    assert!(fetch_result(
        &worker_sender,
        make_request(
            make_client(Some(worker_token), None),
            Destination::None,
            base.join("/after.js").unwrap(),
        ),
    ));

    // Process-bound worker Blob/FileManager messages are authorized on the
    // worker's own dedicated channel and can promote, claim and read bytes.
    let blob_id = uuid::Uuid::new_v4();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::PromoteMemory(
                blob_id,
                BlobBuf {
                    filename: None,
                    type_string: "text/plain".into(),
                    size: 5,
                    bytes: b"hello".to_vec(),
                },
                true,
                origin.clone(),
            ),
        ))
        .unwrap();
    let (token_tx, token_rx) = generic_channel::channel().unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::GetTokenForFile(blob_id, origin.clone(), token_tx),
        ))
        .unwrap();
    let token_reply = token_rx
        .try_recv_timeout(Duration::from_secs(15))
        .ok()
        .expect("worker blob claim reply timed out");
    let blob_token = token_reply
        .token
        .expect("process-bound worker must claim its blob URL");
    token_reply
        .revoke_sender
        .send(CoreResourceMsg::RevokeTokenForFile(
            BlobTokenRevocationRequest {
                blob_id,
                token: blob_token,
            },
        ))
        .unwrap();
    let (read_tx, read_rx) = profile_traits::generic_callback::GenericCallback::new_blocking(
        ProfilerChan(None),
    )
    .unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::ReadFile(read_tx, blob_id, origin.clone()),
        ))
        .unwrap();
    let read_rx = read_rx.into_inner();
    let mut bytes = Vec::new();
    loop {
        match read_rx
            .try_recv_timeout(Duration::from_secs(15))
            .ok()
            .expect("worker blob read timed out")
            .expect("process-bound worker blob read must succeed")
        {
            ReadFileProgress::Meta(blob_buf) => bytes.extend_from_slice(&blob_buf.bytes),
            ReadFileProgress::Partial(chunk) => bytes.extend_from_slice(&chunk),
            ReadFileProgress::EOF => break,
        }
    }
    assert_eq!(bytes, b"hello");

    // The remaining bounded blob operations (slice, activate, decrement and
    // revoke) are also accepted for the worker's own BlobClient.
    let (slice_tx, slice_rx) = generic_channel::channel().unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::AddSlicedURLEntry(
                blob_id,
                RelativePos::full_range(),
                slice_tx,
                origin.clone(),
            ),
        ))
        .unwrap();
    let slice_id = slice_rx
        .try_recv_timeout(Duration::from_secs(15))
        .ok()
        .expect("sliced blob reply timed out")
        .expect("process-bound worker slice must be allowed");
    let (activate_tx, activate_rx) = generic_channel::channel().unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::ActivateBlobURL(slice_id, activate_tx, origin.clone()),
        ))
        .unwrap();
    assert!(
        activate_rx
            .try_recv_timeout(Duration::from_secs(15))
            .ok()
            .expect("blob activation reply timed out")
            .is_ok()
    );
    let (dec_tx, dec_rx) = generic_channel::channel().unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::DecRef(slice_id, origin.clone(), dec_tx),
        ))
        .unwrap();
    assert!(
        dec_rx
            .try_recv_timeout(Duration::from_secs(15))
            .ok()
            .expect("blob decrement reply timed out")
            .is_ok()
    );
    let (revoke_tx, revoke_rx) = generic_channel::channel().unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::RevokeBlobURL(slice_id, origin.clone(), revoke_tx),
        ))
        .unwrap();
    assert!(
        revoke_rx
            .try_recv_timeout(Duration::from_secs(15))
            .ok()
            .expect("blob revoke reply timed out")
            .is_ok()
    );

    // A foreign BlobClient on the same worker channel is denied with a reply
    // instead of being silently dropped.
    let (denied_tx, denied_rx) = profile_traits::generic_callback::GenericCallback::new_blocking(
        ProfilerChan(None),
    )
    .unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(NetworkWorkerToken::issue()),
            FileManagerThreadMsg::ReadFile(denied_tx, blob_id, origin.clone()),
        ))
        .unwrap();
    let denied = denied_rx
        .into_inner()
        .try_recv_timeout(Duration::from_secs(15))
        .ok()
        .expect("denied worker blob read timed out");
    assert!(matches!(
        denied,
        Err(FileManagerThreadError::BlobURLStoreError(_))
    ));

    // A process-bound worker blob client cannot be used on the shared content
    // port either, and receives a denial reply there as well.
    let (content_tx, content_rx) = profile_traits::generic_callback::GenericCallback::new_blocking(
        ProfilerChan(None),
    )
    .unwrap();
    net.content
        .core_thread
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::ReadFile(content_tx, blob_id, origin.clone()),
        ))
        .unwrap();
    let content_denied = content_rx
        .into_inner()
        .try_recv_timeout(Duration::from_secs(15))
        .ok()
        .expect("denied content-port blob read timed out");
    assert!(matches!(
        content_denied,
        Err(FileManagerThreadError::BlobURLStoreError(_))
    ));

    // A matching WebSocket handshake from the process-bound worker channel
    // succeeds after its policy is recorded.
    let ws_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    ws_listener.set_nonblocking(true).unwrap();
    let ws_host = ws_listener.local_addr().unwrap().to_string();
    let ws_url = ServoUrl::parse(&format!("ws://{ws_host}/ws")).unwrap();
    let ws_server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let stream = loop {
            match ws_listener.accept() {
                Ok((stream, _)) => break Some(stream),
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock &&
                        std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                },
                Err(_) => break None,
            }
        };
        if let Some(stream) = stream {
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let _ = socket.send(tungstenite::Message::Text("ready".into()));
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let (successful_ws_tx, successful_ws_rx) = crossbeam_channel::unbounded();
    let successful_ws_sender =
        profile_traits::generic_callback::GenericCallback::new(move |event| {
            let _ = successful_ws_tx.send(event.unwrap());
        })
        .unwrap();
    let (_successful_ws_action, successful_ws_action_receiver) =
        generic_channel::lazy_callback::<WebSocketDomAction>();
    let successful_ws_request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::from_url_without_having_claimed_blob(ws_url.clone()),
        Referrer::NoReferrer,
    )
    .origin(origin.clone())
    .client(make_client(Some(worker_token), None))
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .mode(RequestMode::WebSocket {
        protocols: vec![],
        original_url: ws_url,
    });
    worker_sender
        .send(Fetch(
            Box::new(successful_ws_request),
            FetchChannels::WebSocket {
                event_sender: successful_ws_sender,
                action_receiver: successful_ws_action_receiver,
            },
        ))
        .unwrap();
    assert!(matches!(
        successful_ws_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap(),
        WebSocketNetworkEvent::ConnectionEstablished { .. }
    ));
    ws_server.join().unwrap();

    // Rejected WebSocket handshakes on the worker channel deliver a Fail event
    // so the DOM WebSocket can fail instead of staying in CONNECTING forever.
    let (ws_events_tx, ws_events_rx) = crossbeam_channel::unbounded();
    let ws_event_sender =
        profile_traits::generic_callback::GenericCallback::new(move |event| {
            let _ = ws_events_tx.send(event.unwrap());
        })
        .unwrap();
    let (_ws_action, ws_action_receiver) =
        generic_channel::lazy_callback::<WebSocketDomAction>();
    let ws_target = base.join("/ws").unwrap();
    let ws_request = RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::from_url_without_having_claimed_blob(ws_target),
        Referrer::NoReferrer,
    )
    .origin(origin.clone())
    .client(make_client(Some(worker_token), None))
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .mode(RequestMode::WebSocket {
        protocols: vec![],
        original_url: base.join("/mismatched-ws").unwrap(),
    });
    worker_sender
        .send(Fetch(
            Box::new(ws_request),
            FetchChannels::WebSocket {
                event_sender: ws_event_sender,
                action_receiver: ws_action_receiver,
            },
        ))
        .unwrap();
    assert!(matches!(
        ws_events_rx.recv_timeout(Duration::from_secs(15)).unwrap(),
        WebSocketNetworkEvent::Fail
    ));

    // A different worker process cannot use the token either.
    assert!(!fetch_result(
        &other_sender,
        make_request(
            make_client(Some(worker_token), None),
            Destination::Worker,
            worker_url.clone(),
        ),
    ));

    // The other worker's own token works only on its own channel, and explicit
    // browser-side revocation invalidates it.
    assert!(fetch_result(
        &other_sender,
        make_request(
            make_client(Some(other_token), None),
            Destination::Worker,
            other_url.clone(),
        ),
    ));
    assert!(fetch_result(
        &other_sender,
        make_request(
            make_client(Some(other_token), None),
            Destination::None,
            base.join("/other-after.js").unwrap(),
        ),
    ));
    net.browser
        .core_thread
        .send(CoreResourceMsg::RevokeDedicatedWorkerProcess(other_token))
        .unwrap();
    let _ = net.browser.cache_entries();
    assert!(!fetch_result(
        &other_sender,
        make_request(
            make_client(Some(other_token), None),
            Destination::None,
            base.join("/other-revoked.js").unwrap(),
        ),
    ));

    // Closing the worker's dedicated network channel revokes its registration:
    // the same worker token can be registered again only after the network
    // process processes the port-thread closure notification.
    let closed_token = NetworkWorkerToken::issue();
    let (closed_sender, closed_receiver) =
        generic_channel::channel::<CoreResourceMsg>().unwrap();
    let (closed_ready_sender, closed_ready_receiver) = generic_channel::channel::<bool>().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token: closed_token,
            creator: DedicatedWorkerCreator::Document(document_token),
            script_url: worker_url.clone(),
            receiver: closed_receiver,
            ready: closed_ready_sender,
        })
        .unwrap();
    assert_eq!(
        closed_ready_receiver
            .try_recv_timeout(Duration::from_secs(5))
            .ok(),
        Some(true)
    );
    drop(closed_sender);
    let mut re_registered_sender = None;
    for _ in 0..200 {
        let (sender, receiver) = generic_channel::channel::<CoreResourceMsg>().unwrap();
        let (ready_sender, ready_receiver) = generic_channel::channel::<bool>().unwrap();
        net.browser
            .core_thread
            .send(CoreResourceMsg::RegisterDedicatedWorkerProcess {
                worker_token: closed_token,
                creator: DedicatedWorkerCreator::Document(document_token),
                script_url: worker_url.clone(),
                receiver,
                ready: ready_sender,
            })
            .unwrap();
        if ready_receiver.try_recv_timeout(Duration::from_secs(1)).ok() == Some(true) {
            re_registered_sender = Some(sender);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        re_registered_sender.is_some(),
        "closed dedicated worker channel must revoke its registration"
    );

    // Revoking the creator document invalidates the worker process token.
    net.browser
        .core_thread
        .send(CoreResourceMsg::RevokeDocumentResources(document_token))
        .unwrap();
    let _ = net.browser.cache_entries();
    assert!(!fetch_result(
        &worker_sender,
        make_request(
            make_client(Some(worker_token), None),
            Destination::None,
            base.join("/revoked.js").unwrap(),
        ),
    ));
    let (token_tx, token_rx) = generic_channel::channel().unwrap();
    worker_sender
        .send(CoreResourceMsg::ClientFileManager(
            BlobClient::Worker(worker_token),
            FileManagerThreadMsg::GetTokenForFile(blob_id, origin.clone(), token_tx),
        ))
        .unwrap();
    assert!(
        token_rx
            .try_recv_timeout(Duration::from_secs(15))
            .ok()
            .expect("revoked worker token reply timed out")
            .token
            .is_none()
    );

    let (finished, done) = generic_channel::oneshot().unwrap();
    net.browser
        .core_thread
        .send(CoreResourceMsg::Exit(finished))
        .unwrap();
    done.recv().unwrap();
    drop((worker_sender, other_sender));
}
