/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use net_traits::ResourceTimingType;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::{
    InsecureRequestsPolicy, Origin, Referrer, RequestBuilder, RequestClient,
};

use super::*;

fn request(url: &str, top_level_url: &str) -> Request {
    let url = ServoUrl::parse(url).unwrap();
    let site = Site::from_origin(&ServoUrl::parse(top_level_url).unwrap().origin());
    RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .client(RequestClient {
        network_worker_token: None,
        network_document_token: None,
        network_worker_context_token: None,
        network_creator_worker_token: None,
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(url.origin()),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: true,
        network_partition_key: Some(site),
    })
    .build()
}

fn key(url: &str) -> CacheKey {
    CacheKey::new(&request(url, "https://example.test"))
}

#[cfg(feature = "tracing")]
#[tokio::test]
async fn lookup_trace_omits_resource_and_partition() {
    let directory = tempfile::tempdir().unwrap();
    let trace_path = directory.path().join("trace.log");
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
        .with_writer(std::fs::File::create(&trace_path).unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let key = CacheKey::new(&request(
        "https://resource-marker.test/path-marker?query-marker",
        "https://partition-marker.test",
    ));
    assert!(disk.get(&key, |_| ()).await.is_none());
    drop(cache.get_or_guard(key).await);
    let trace = std::fs::read_to_string(trace_path).unwrap();
    assert!(trace.contains("get_or_guard") && trace.contains("disk_cache"));
    for marker in [
        "resource-marker",
        "path-marker",
        "query-marker",
        "partition-marker",
    ] {
        assert!(!trace.contains(marker));
    }
}

fn entry() -> CacheEntry {
    let url = ServoUrl::parse("https://example.test/resource").unwrap();
    let response = Response::new(
        url.clone(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    *response.body.lock() = ResponseBody::Done(b"cached".to_vec());
    StdArc::new(TokioRwLock::new(vec![CachedResource {
        request_headers: Serde(HeaderMap::new()),
        body: response.body.clone(),
        aborted: response.aborted.clone(),
        awaiting_body: Arc::default(),
        metadata: CachedMetadata {
            headers: Arc::new(ParkingLotRwLock::new(Serde(HeaderMap::new()))),
            final_url: url.clone(),
            content_type: None,
            charset: None,
            status: response.status.clone(),
        },
        location_url: None,
        status: response.status,
        url_list: vec![url],
        expires: ApproxDuration::from_secs(60),
        stale_while_revalidate: ApproxDuration::zero(),
        revalidating: StdArc::default(),
        last_validated: SystemTime::now(),
    }]))
}

#[test]
fn clear_discards_queued_writes_and_allows_new_writes() {
    let directory = tempfile::tempdir().unwrap();
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let key = key("https://example.test/old");
    let first = disk.queue_write(key.clone(), disk.generation()).unwrap();
    runtime.block_on(first.store(entry()));
    let queued = disk.queue_write(key.clone(), disk.generation()).unwrap();

    disk.clear(|| {}).unwrap();
    runtime.block_on(async {
        queued.store(entry()).await;
        assert!(disk.get(&key, |_| ()).await.is_none());

        disk.queue_write(key.clone(), disk.generation())
            .unwrap()
            .store(entry())
            .await;
        assert!(disk.get(&key, |_| ()).await.is_some());
    });
}

#[tokio::test]
async fn related_invalidation_removes_disk_entries_and_discards_stale_writes() {
    let directory = tempfile::tempdir().unwrap();
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let cache = HttpCache {
        entries: Cache::with(
            4,
            4,
            UnitWeighter,
            DefaultHashBuilder::default(),
            MemoryCacheLifecycle::new(Some(disk.clone())),
        ),
        in_flight_writes: Default::default(),
        disk_cache: Some(disk.clone()),
    };
    let url = ServoUrl::parse("https://example.test/update").unwrap();
    let target = key("https://example.test/target");
    let other_origin = key("https://other.test/target");
    let request = request(url.as_str(), "https://example.test");
    let mut response = Response::new(
        url,
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response
        .headers
        .insert(header::LOCATION, "/target".parse().unwrap());
    response.headers.insert(
        header::CONTENT_LOCATION,
        other_origin.url.as_str().parse().unwrap(),
    );

    for key in [&target, &other_origin] {
        disk.queue_write(key.clone(), disk.generation())
            .unwrap()
            .store(entry())
            .await;
    }
    let queued = disk.queue_write(target.clone(), disk.generation()).unwrap();

    cache
        .invalidate_related_urls(&request, &response, &CacheKey::new(&request))
        .await;
    queued.store(entry()).await;

    assert!(matches!(
        cache.get_or_guard(target).await,
        CachedResourcesOrGuard::Guard(_)
    ));
    assert!(matches!(
        cache.get_or_guard(other_origin).await,
        CachedResourcesOrGuard::Value(_)
    ));
}

#[tokio::test]
async fn disk_budget_bounds_large_responses_keys_and_many_small_entries() {
    let dir = tempfile::tempdir().unwrap();
    const BUDGET: u64 = 192 * 1024;
    let disk = DiskCache::new_with_budget(dir.path().to_owned(), BUDGET).unwrap();
    let oversized = key("https://example.test/oversized");
    let large = entry();
    *large.read().await[0].body.lock() = ResponseBody::Done(vec![0; BUDGET as usize + 1]);
    disk.queue_write(oversized.clone(), disk.generation())
        .unwrap()
        .store(large)
        .await;
    assert!(disk.get(&oversized, |_| ()).await.is_none());
    assert!(
        key(&format!("https://example.test/{}", "q".repeat(8192)))
            .disk_key()
            .is_none()
    );
    let resource = |index| key(&format!("https://example.test/{index}/{}", "x".repeat(800)));
    for index in 0..128 {
        disk.queue_write(resource(index), disk.generation())
            .unwrap()
            .store(entry())
            .await;
    }
    assert!(disk.get(&resource(0), |_| ()).await.is_none());
    assert!(disk.get(&resource(127), |_| ()).await.is_some());
    let main = std::fs::metadata(dir.path().join("cache.sqlite3"))
        .unwrap()
        .len();
    assert!(main > 0 && main <= BUDGET / 3);
    let total: u64 = dir
        .path()
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();
    assert!(total <= BUDGET);
}

#[tokio::test]
async fn failed_invalidation_cannot_repopulate_the_cache_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let stale = key("https://example.test/old");
    let fresh = key("https://example.test/new");
    let disk = DiskCache::new(path.to_owned()).unwrap();
    assert!(DiskCache::new(path.to_owned()).is_none());
    disk.queue_write(stale.clone(), disk.generation())
        .unwrap()
        .store(entry())
        .await;
    let db = rusqlite::Connection::open(path.join("cache.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_removal BEFORE DELETE ON disk_cache
         BEGIN SELECT RAISE(ABORT, 'temporary I/O failure'); END;",
    )
    .unwrap();
    disk.invalidate(&stale, || {}).await;
    drop(disk);
    assert!(DiskCache::new(path.to_owned()).is_none());
    db.execute_batch("DROP TRIGGER fail_removal").unwrap();
    let recovered = DiskCache::new(path.to_owned()).unwrap();
    assert!(recovered.get(&stale, |_| ()).await.is_none());
    recovered
        .queue_write(fresh.clone(), recovered.generation())
        .unwrap()
        .store(entry())
        .await;
    drop(recovered);
    let clean = DiskCache::new(path.to_owned()).unwrap();
    assert!(clean.get(&fresh, |_| ()).await.is_some());
}

#[tokio::test]
async fn older_write_cannot_repopulate_a_consumed_newer_entry() {
    let directory = tempfile::tempdir().unwrap();
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let key = key("https://example.test/target");
    let older = disk.queue_write(key.clone(), disk.generation()).unwrap();
    let newer = disk.queue_write(key.clone(), disk.generation()).unwrap();

    newer.store(entry()).await;
    assert!(disk.get(&key, |_| ()).await.is_some());
    older.store(entry()).await;
    assert!(disk.get(&key, |_| ()).await.is_none());
}

#[tokio::test]
async fn memory_and_disk_isolate_the_same_resource_by_top_level_site() {
    let directory = tempfile::tempdir().unwrap();
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let mut cache = HttpCache::new(HttpCacheAssignment::Private);
    cache.disk_cache = Some(disk.clone());
    let resource = "https://cdn.test/shared";
    let first = CacheKey::new(&request(resource, "https://one.test"));
    let second = CacheKey::new(&request(resource, "https://two.test"));

    cache.entries.insert(first.clone(), entry());
    assert!(matches!(
        cache.get_or_guard(second.clone()).await,
        CachedResourcesOrGuard::Guard(_)
    ));

    disk.queue_write(first.clone(), disk.generation())
        .unwrap()
        .store(entry())
        .await;
    assert!(disk.get(&second, |_| ()).await.is_none());
    assert!(disk.get(&first, |_| ()).await.is_some());
}

#[tokio::test]
async fn invalidation_removes_a_response_even_when_stale_reuse_was_allowed() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let request = request("https://example.test/target", "https://example.test");
    let key = CacheKey::new(&request);
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response.headers.insert(
        header::CACHE_CONTROL,
        "max-age=0, stale-while-revalidate=60".parse().unwrap(),
    );
    cache.store(&request, &response).await;
    assert!(matches!(
        cache.get_or_guard(key.clone()).await,
        CachedResourcesOrGuard::Value(_)
    ));

    let pending = cache.track_write(key.clone());
    let unrelated = cache.track_write(self::key("https://example.test/unrelated"));
    cache.invalidate_entry(&key).await;
    assert!(!pending.is_valid());
    assert!(unrelated.is_valid());
    assert!(cache.track_write(key.clone()).is_valid());
    assert!(matches!(
        cache.get_or_guard(key).await,
        CachedResourcesOrGuard::Guard(_)
    ));
}

#[tokio::test]
async fn test_refreshing_resource_sets_done_chan_the_appropriate_value() {
    let response_bodies = vec![
        ResponseBody::Receiving(vec![]),
        ResponseBody::Empty,
        ResponseBody::Done(vec![]),
    ];
    let url = ServoUrl::parse("https://servo.org").unwrap();
    let request = request(url.as_str(), "https://servo.org");
    let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
    let mut response = Response::new(url.clone(), timing);
    // Expires header makes the response cacheable.
    response
        .headers
        .insert(header::EXPIRES, "-10".parse().unwrap());
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    for body in response_bodies {
        *response.body.lock() = body.clone();
        // First, store the 'normal' response.
        let mut resource = {
            let guard = cache.get_or_guard(CacheKey::new(&request)).await;
            guard.insert(&request, &response);
            cache.get_or_guard(CacheKey::new(&request)).await
        };
        // Second, mutate the response into a 304 response, and refresh the stored one.
        response.status = StatusCode::NOT_MODIFIED.into();
        let guard = resource.try_as_mut().unwrap();
        let selected = guard.last().unwrap().revalidating.clone();
        let (send, recv) = unbounded();
        let mut done_chan = Some((send, recv));
        let refreshed_response =
            refresh(&request, response.clone(), &mut done_chan, guard, &selected);
        // Ensure a resource was found, and refreshed.
        assert!(refreshed_response.is_some());
        match body {
            ResponseBody::Receiving(_) => assert!(done_chan.is_some()),
            ResponseBody::Empty | ResponseBody::Done(_) => assert!(done_chan.is_none()),
        }
    }
}

#[test]
fn cache_age_limits_and_response_directives_take_precedence() {
    let mut request = request("https://example.test/resource", "https://example.test");
    let last_validated = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
    let now = last_validated + Duration::from_secs(20);
    let mut stored = HeaderMap::new();
    stored.insert(header::AGE, "40".parse().unwrap());
    let cases = [
        ("max-age=60", "max-age=100", 80, ValidationStatus::Valid),
        (
            "max-age=59",
            "max-age=100",
            80,
            ValidationStatus::RequiresValidation,
        ),
        (
            "max-stale=300",
            "max-age=0, must-revalidate",
            0,
            ValidationStatus::RequiresValidation,
        ),
        (
            "max-stale=300",
            "No-Cache=\"ETag, Last-Modified\", stale-while-revalidate=300",
            0,
            ValidationStatus::RequiresValidation,
        ),
        (
            "max-age=100, min-fresh=10",
            "max-age=0",
            21,
            ValidationStatus::RequiresValidation,
        ),
    ];
    for (request_control, response_control, expires, expected) in cases {
        request
            .headers
            .insert(header::CACHE_CONTROL, request_control.parse().unwrap());
        stored.insert(header::CACHE_CONTROL, response_control.parse().unwrap());
        assert_eq!(
            validation_status(
                &request,
                &stored,
                ApproxDuration::from_secs(expires),
                ApproxDuration::from_secs(300),
                last_validated,
                now,
            )
            .map(|(status, _)| status),
            Some(expected),
            "{request_control} / {response_control}",
        );
    }
}

#[tokio::test]
async fn late_304_cannot_refresh_a_replacement_response() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let request = request("https://example.test/target", "https://example.test");
    let key = CacheKey::new(&request);
    let new_response = || {
        Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        )
    };
    let mut old = new_response();
    *old.body.lock() = ResponseBody::Done(b"old".to_vec());
    old.headers.insert(header::ETAG, "\"old\"".parse().unwrap());
    cache.store(&request, &old).await;
    let selected = {
        let mut guard = cache.get_or_guard(key.clone()).await;
        guard
            .try_as_mut()
            .unwrap()
            .last()
            .unwrap()
            .revalidating
            .clone()
    };

    let mut replacement = new_response();
    *replacement.body.lock() = ResponseBody::Done(b"new".to_vec());
    replacement
        .headers
        .insert(header::ETAG, "\"new\"".parse().unwrap());
    cache.store(&request, &replacement).await;
    let mut not_modified = new_response();
    not_modified.status = StatusCode::NOT_MODIFIED.into();
    not_modified
        .headers
        .insert(header::ETAG, "\"old\"".parse().unwrap());

    let mut guard = cache.get_or_guard(key).await;
    let resources = guard.try_as_mut().unwrap();
    assert!(
        refresh(
            &request,
            not_modified.clone(),
            &mut None,
            resources,
            &selected
        )
        .is_none()
    );
    let current = resources.last().unwrap().revalidating.clone();
    assert!(refresh(&request, not_modified, &mut None, resources, &current).is_none());
    assert_eq!(
        resources.last().unwrap().metadata.headers.read()[header::ETAG],
        "\"new\""
    );
}

#[tokio::test]
async fn vary_compares_repeated_values_and_emits_current_age() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let mut request = request("https://example.test/variant", "https://example.test");
    let field = HeaderName::from_static("x-variant");
    request
        .headers
        .append(&field, HeaderValue::from_static("first"));
    request
        .headers
        .append(&field, HeaderValue::from_static("second"));
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response
        .headers
        .insert(header::VARY, HeaderValue::from_static("X-Variant"));
    response
        .headers
        .insert(header::AGE, HeaderValue::from_static("10"));
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=900"),
    );
    cache.store(&request, &response).await;

    let key = CacheKey::new(&request);
    let mut guard = cache.get_or_guard(key).await;
    let stored = guard.try_as_mut().unwrap();
    stored[0].last_validated = SystemTime::now() - Duration::from_secs(60);
    let cached = construct_response(&request, &mut None, stored).unwrap();
    let age = cached.response.headers[header::AGE]
        .to_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(age >= 70);
    assert_eq!(stored[0].metadata.headers.read()[header::AGE], "10");

    request.headers.remove(&field);
    request
        .headers
        .append(&field, HeaderValue::from_static("first"));
    request
        .headers
        .append(&field, HeaderValue::from_static("different"));
    assert!(construct_response(&request, &mut None, stored).is_none());
}

#[tokio::test]
async fn refresh_preserves_headers_describing_the_stored_body() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let request = request("https://example.test/target", "https://example.test");
    let make_response = || {
        Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        )
    };
    let mut original = make_response();
    *original.body.lock() = ResponseBody::Done(b"body".to_vec());
    original
        .headers
        .insert(header::ETAG, HeaderValue::from_static("\"original\""));
    original
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from_static("4"));
    original
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    original
        .headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    cache.store(&request, &original).await;

    let mut validated = make_response();
    validated.status = StatusCode::NOT_MODIFIED.into();
    validated
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    validated
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("br"));
    validated
        .headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
    validated.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=300"),
    );
    let mut guard = cache.get_or_guard(CacheKey::new(&request)).await;
    let stored = guard.try_as_mut().unwrap();
    let token = stored[0].revalidating.clone();
    let refreshed = refresh(&request, validated, &mut None, stored, &token).unwrap();
    for headers in [&refreshed.headers, &*stored[0].metadata.headers.read()] {
        assert_eq!(headers[header::CONTENT_LENGTH], "4");
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain");
        assert_eq!(headers[header::CACHE_CONTROL], "max-age=300");
    }
    assert_eq!(*refreshed.body.lock(), ResponseBody::Done(b"body".to_vec()));
}

#[tokio::test]
async fn reopening_discards_old_disk_keys_and_preserves_current_variants() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let mut request = request("https://example.test/variant", "https://example.test");
    let field = header::ACCEPT_LANGUAGE;
    request
        .headers
        .append(&field, HeaderValue::from_static("first"));
    request
        .headers
        .append(&field, HeaderValue::from_static("second"));
    let key = CacheKey::new(&request);
    let disk = DiskCache::new(path.clone()).unwrap();
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    *response.body.lock() = ResponseBody::Done(b"variant".to_vec());
    response
        .headers
        .insert(header::VARY, HeaderValue::from_static("accept-language"));
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=900"),
    );
    cache.store(&request, &response).await;
    let stored = cache.entries.get(&key).unwrap();
    disk.queue_write(key.clone(), disk.generation())
        .unwrap()
        .store(stored)
        .await;
    drop(disk);

    let db = rusqlite::Connection::open(path.join("cache.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO disk_cache VALUES ('v9|https|example.test|https://example.test/old', X'01', 1, 0)",
        [],
    ).unwrap();
    drop(db);
    let reopened = DiskCache::new(path.clone()).unwrap();
    let other_site = self::request("https://example.test/variant", "https://another.example");
    assert!(
        reopened
            .get(&CacheKey::new(&other_site), |_| ())
            .await
            .is_none()
    );
    let restored = reopened.get(&key, |entry| entry).await.unwrap();
    let restored = restored.read().await;
    assert_eq!(
        *restored[0].body.lock(),
        ResponseBody::Done(b"variant".to_vec())
    );
    assert!(restored[0].vary_header_matches(&request.headers));
    request.headers.remove(&field);
    request
        .headers
        .append(&field, HeaderValue::from_static("first"));
    request
        .headers
        .append(&field, HeaderValue::from_static("different"));
    assert!(!restored[0].vary_header_matches(&request.headers));

    let db = rusqlite::Connection::open(path.join("cache.sqlite3")).unwrap();
    let old_rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM disk_cache WHERE key GLOB 'v9|*'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_rows, 0);
}

#[test]
fn expires_staleness_includes_time_before_the_response_entered_the_cache() {
    let mut request = request("https://example.test/target", "https://example.test");
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100_000);
    let mut headers = HeaderMap::new();
    headers.typed_insert(Expires::from(now - Duration::from_secs(3_600)));
    let status = |request: &Request, headers: &HeaderMap| {
        validation_status(
            request,
            headers,
            ApproxDuration::zero(),
            ApproxDuration::from_secs(60),
            now,
            now,
        )
        .unwrap()
        .0
    };
    assert_eq!(
        status(&request, &headers),
        ValidationStatus::Stale {
            revalidate_in_background: false
        }
    );
    request.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-stale=60"),
    );
    assert_eq!(
        status(&request, &headers),
        ValidationStatus::Stale {
            revalidate_in_background: false
        }
    );

    headers.typed_insert(Expires::from(now - Duration::from_secs(10)));
    assert_eq!(status(&request, &headers), ValidationStatus::Valid);
    request.headers.remove(header::CACHE_CONTROL);
    assert_eq!(
        status(&request, &headers),
        ValidationStatus::Stale {
            revalidate_in_background: true
        }
    );

    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=600"),
    );
    let (status, _) = validation_status(
        &request,
        &headers,
        ApproxDuration::from_secs(600),
        ApproxDuration::from_secs(60),
        now,
        now,
    )
    .unwrap();
    assert_eq!(status, ValidationStatus::Valid);
}

#[tokio::test]
async fn ranges_from_complete_and_partial_cache_entries_have_accurate_headers() {
    for partial in [false, true] {
        let cache = HttpCache::new(HttpCacheAssignment::Private);
        let mut request = request("https://example.test/target", "https://example.test");
        let mut original = Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        original.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=600"),
        );
        original
            .headers
            .insert("content-digest", HeaderValue::from_static("sha-256=:AAAA:"));
        original
            .headers
            .insert("repr-digest", HeaderValue::from_static("sha-256=:BBBB:"));
        let bytes = if partial {
            original.status = StatusCode::PARTIAL_CONTENT.into();
            original.headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_static("bytes 2-6/10"),
            );
            b"23456".as_slice()
        } else {
            b"0123456789".as_slice()
        };
        original.headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from(bytes.len() as u64),
        );
        *original.body.lock() = ResponseBody::Done(bytes.to_vec());
        cache.store(&request, &original).await;

        let mut guard = cache.get_or_guard(CacheKey::new(&request)).await;
        let resources = guard.try_as_mut().unwrap();
        request
            .headers
            .insert(header::RANGE, HeaderValue::from_static("bytes=3-5"));
        let cached = construct_response(&request, &mut None, resources).unwrap();
        assert_eq!(cached.response.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            cached.response.headers[header::CONTENT_RANGE],
            "bytes 3-5/10"
        );
        assert_eq!(cached.response.headers[header::CONTENT_LENGTH], "3");
        assert!(!cached.response.headers.contains_key("content-digest"));
        assert_eq!(cached.response.headers["repr-digest"], "sha-256=:BBBB:");
        assert_eq!(
            *cached.response.body.lock(),
            ResponseBody::Done(b"345".to_vec())
        );

        let mut validated = Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        validated.status = StatusCode::NOT_MODIFIED.into();
        let refreshed = refresh(
            &request,
            validated,
            &mut None,
            resources,
            &cached.revalidation_guard,
        )
        .unwrap();
        assert_eq!(refreshed.headers[header::CONTENT_RANGE], "bytes 3-5/10");
        assert_eq!(refreshed.headers[header::CONTENT_LENGTH], "3");
        assert!(!refreshed.headers.contains_key("content-digest"));
        assert_eq!(
            resources[0].metadata.headers.read()["content-digest"],
            "sha-256=:AAAA:"
        );
        assert_eq!(
            resources[0].metadata.headers.read()[header::CONTENT_LENGTH],
            bytes.len().to_string().as_str()
        );

        request
            .headers
            .insert(header::RANGE, HeaderValue::from_static("bytes=-3"));
        let cached = construct_response(&request, &mut None, resources);
        if partial {
            assert!(cached.is_none());
        } else {
            let suffix = cached.unwrap().response;
            assert_eq!(suffix.headers[header::CONTENT_RANGE], "bytes 7-9/10");
            assert_eq!(*suffix.body.lock(), ResponseBody::Done(b"789".to_vec()));
        }
        request
            .headers
            .insert(header::RANGE, HeaderValue::from_static("bytes=1-2,4-5"));
        assert!(construct_response(&request, &mut None, resources).is_none());
    }
}

#[tokio::test]
async fn range_selection_uses_the_newest_suitable_origin_date() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let mut request = request("https://example.test/ranges", "https://example.test");
    let make_response = || {
        Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        )
    };
    let now = SystemTime::now();
    let mut partial = make_response();
    partial.status = StatusCode::PARTIAL_CONTENT.into();
    partial.headers.typed_insert(Date::from(now));
    partial.headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 2-6/10"),
    );
    partial.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=900"),
    );
    *partial.body.lock() = ResponseBody::Done(b"abcde".to_vec());
    cache.store(&request, &partial).await;

    // This response was inserted later, but the server dates it earlier.
    let mut complete = make_response();
    complete
        .headers
        .typed_insert(Date::from(now - Duration::from_secs(60)));
    complete
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
    *complete.body.lock() = ResponseBody::Done(b"0123456789".to_vec());
    cache.store(&request, &complete).await;

    let mut guard = cache.get_or_guard(CacheKey::new(&request)).await;
    let resources = guard.try_as_mut().unwrap();
    request
        .headers
        .insert(header::RANGE, HeaderValue::from_static("bytes=3-5"));
    let response = construct_response(&request, &mut None, resources).unwrap();
    assert_eq!(response.validation_status, ValidationStatus::Valid);
    assert_eq!(
        *response.response.body.lock(),
        ResponseBody::Done(b"bcd".to_vec())
    );

    request
        .headers
        .insert(header::RANGE, HeaderValue::from_static("bytes=0-1"));
    let response = construct_response(&request, &mut None, resources).unwrap();
    assert_eq!(
        *response.response.body.lock(),
        ResponseBody::Done(b"01".to_vec())
    );
}

#[tokio::test]
async fn private_cache_does_not_apply_shared_cache_lifetime() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let request = request("https://example.test/target", "https://example.test");
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("s-maxage=3600"),
    );
    response
        .headers
        .typed_insert(Expires::from(SystemTime::now() - Duration::from_secs(60)));
    cache.store(&request, &response).await;
    let mut guard = cache.get_or_guard(CacheKey::new(&request)).await;
    let response = construct_response(&request, &mut None, guard.try_as_mut().unwrap()).unwrap();
    assert_eq!(
        response.validation_status,
        ValidationStatus::Stale {
            revalidate_in_background: false
        },
    );
}

#[tokio::test]
async fn ordinary_cache_reads_use_origin_date_when_responses_finish_out_of_order() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let request = request("https://example.test/target", "https://example.test");
    let now = SystemTime::now();
    for (status, date, body) in [
        (StatusCode::OK, now, b"current".as_slice()),
        (
            StatusCode::NOT_FOUND,
            now - Duration::from_secs(60),
            b"old".as_slice(),
        ),
    ] {
        let mut response = Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        response.status = status.into();
        response.headers.typed_insert(Date::from(date));
        response.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=900"),
        );
        *response.body.lock() = ResponseBody::Done(body.to_vec());
        cache.store(&request, &response).await;
    }
    let mut guard = cache.get_or_guard(CacheKey::new(&request)).await;
    let response = construct_response(&request, &mut None, guard.try_as_mut().unwrap()).unwrap();
    assert_eq!(response.response.status, StatusCode::OK);
    assert_eq!(
        *response.response.body.lock(),
        ResponseBody::Done(b"current".to_vec())
    );
}

#[tokio::test]
async fn cache_lookup_and_invalidation_ignore_fragments_but_keep_queries_and_sites() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let site = "https://example.test";
    let original = request("https://example.test/item?type=one#first", site);
    let same = request("https://example.test/item?type=one#other", site);
    let different = request("https://example.test/item?type=two#first", site);
    let other_site = request(
        "https://example.test/item?type=one",
        "https://different.test",
    );
    let original_key = CacheKey::new(&original);
    let same_key = CacheKey::new(&same);
    assert_eq!(original_key, same_key);
    assert_eq!(original_key.disk_key(), same_key.disk_key());
    assert_ne!(same_key, CacheKey::new(&different));
    assert_ne!(same_key, CacheKey::new(&other_site));

    let mut response = Response::new(
        original.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=900"),
    );
    for request in [&original, &different, &other_site] {
        cache.store(request, &response).await;
    }
    assert!(cache.construct_response(&same, &mut None).await.is_some());

    let mutation = request("https://example.test/update#submit", site);
    response.headers.insert(
        header::LOCATION,
        HeaderValue::from_static("/item?type=one#updated"),
    );
    cache
        .invalidate_related_urls(&mutation, &response, &CacheKey::new(&mutation))
        .await;

    assert!(
        cache
            .construct_response(&original, &mut None)
            .await
            .is_none()
    );
    assert!(
        cache
            .construct_response(&different, &mut None)
            .await
            .is_some()
    );
    assert!(
        cache
            .construct_response(&other_site, &mut None)
            .await
            .is_some()
    );
}

#[tokio::test]
async fn urls_with_credentials_are_not_used_for_http_cache_reuse_or_storage() {
    let cache = HttpCache::new(HttpCacheAssignment::Private);
    let site = "https://example.test";
    let credentialed = request("https://name:secret@example.test/item", site);
    let ordinary = request("https://example.test/item", site);
    let key = CacheKey::new(&credentialed);
    assert_eq!(key, CacheKey::new(&ordinary));
    assert!(!key.disk_key().unwrap().contains("secret"));

    let mut response = Response::new(
        credentialed.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=900"),
    );
    cache.store(&credentialed, &response).await;
    assert!(
        cache
            .construct_response(&ordinary, &mut None)
            .await
            .is_none()
    );

    response = Response::new(
        ordinary.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=900"),
    );
    cache.store(&ordinary, &response).await;
    assert!(
        cache
            .construct_response(&ordinary, &mut None)
            .await
            .is_some()
    );
    assert!(
        cache
            .construct_response(&credentialed, &mut None)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn disk_cache_keeps_session_and_authentication_headers_in_memory() {
    let directory = tempfile::tempdir().unwrap();
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let cache = HttpCache::new(HttpCacheAssignment::Private);

    for (index, request_header, response_header) in [
        (0, Some(header::COOKIE), None),
        (1, None, Some(header::SET_COOKIE)),
        (2, Some(header::PROXY_AUTHORIZATION), None),
        (
            3,
            None,
            Some(HeaderName::from_static("authentication-info")),
        ),
        (4, None, None),
        (5, Some(HeaderName::from_static("x-application-key")), None),
        (6, None, Some(HeaderName::from_static("x-session-state"))),
        (7, Some(header::REFERER), None),
    ] {
        let mut request = request(
            &format!("https://example.test/item/{index}"),
            "https://example.test",
        );
        let mut response = Response::new(
            request.current_url(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        if let Some(header) = &request_header {
            request
                .headers
                .insert(header.clone(), HeaderValue::from_static("session=fixture"));
        }
        if let Some(header) = &response_header {
            response
                .headers
                .insert(header.clone(), HeaderValue::from_static("session=fixture"));
        }
        response.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=60"),
        );
        *response.body.lock() = ResponseBody::Done(b"body".to_vec());
        let key = CacheKey::new(&request);
        cache.store(&request, &response).await;
        let entry = cache
            .entries
            .get(&key)
            .expect("memory cache should retain the entry");
        disk.queue_write(key.clone(), disk.generation())
            .unwrap()
            .store(entry)
            .await;
        let restored = disk.get(&key, |_| ()).await;
        assert_eq!(
            restored.is_some(),
            request_header.is_none() && response_header.is_none()
        );
    }
}

#[tokio::test]
async fn shared_guards_allow_parallel_reads_and_restore_from_disk() {
    let directory = tempfile::tempdir().unwrap();
    let disk = DiskCache::new(directory.path().to_owned()).unwrap();
    let shared_key = key("https://example.test/shared-resource");
    disk.queue_write(shared_key.clone(), disk.generation())
        .unwrap()
        .store(entry())
        .await;

    let mut cache = HttpCache::new(HttpCacheAssignment::Private);
    cache.disk_cache = Some(disk);

    let mut first = cache.get_or_guard_shared(shared_key.clone()).await;
    assert!(matches!(&first, CachedResourcesOrGuard::Shared(_)));
    assert!(first.try_as_mut().is_none());

    // A second shared lookup must not block behind the first reader.
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        cache.get_or_guard_shared(shared_key.clone()),
    )
    .await
    .expect("second shared lookup blocked behind the first reader");
    assert!(matches!(&second, CachedResourcesOrGuard::Shared(_)));
    drop(second);

    let request = request("https://example.test/shared-resource", "https://example.test");
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    response.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=60"),
    );
    *response.body.lock() = ResponseBody::Done(b"body".to_vec());
    // Inserting through a read-only guard must be a no-op, not a panic.
    assert!(!first.insert(&request, &response));

    let missing = key("https://example.test/missing");
    let guard = cache.get_or_guard_shared(missing).await;
    assert!(matches!(&guard, CachedResourcesOrGuard::Guard(_)));
}
