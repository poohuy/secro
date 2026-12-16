/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(missing_docs)]

//! A memory cache implementing the logic specified in <http://tools.ietf.org/html/rfc7234>
//! and <http://tools.ietf.org/html/rfc7232>.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc as StdArc, Weak};
use std::time::{Duration, SystemTime};

use headers::{
    CacheControl, ContentRange, ContentType, Date, Expires, HeaderMapExt, LastModified, Pragma,
    Vary,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use hyper_serde::Serde;
use log::{debug, error, info, trace};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::http_status::HttpStatus;
use net_traits::pub_domains::Site;
use net_traits::request::{CacheMode, Request, RequestId};
use net_traits::response::{Response, ResponseBody};
use net_traits::{CacheClearError, CacheEntryDescriptor, Metadata, ResourceFetchTiming};
use parking_lot::{Mutex as ParkingLotMutex, RwLock as ParkingLotRwLock};
use quick_cache::sync::{Cache, PlaceholderGuard};
use quick_cache::{DefaultHashBuilder, Lifecycle, UnitWeighter};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use servo_arc::Arc;
use servo_base::id::PipelineId;
use servo_config::pref;
use servo_url::ServoUrl;
use tokio::sync::mpsc::{UnboundedSender as TokioSender, unbounded_channel as unbounded};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock as TokioRwLock};

use crate::disk_cache::{DISK_KEY_PREFIX, DiskCache};
use crate::fetch::methods::{Data, DoneChannel};
use crate::http_loader::has_credentials;

/// A duration in seconds.
///
/// This is the same as std::time::Duration except that we do not care about nanosecond precision.
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    Deserialize,
    MallocSizeOf,
    Serialize,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
)]
struct ApproxDuration(u64);

impl ApproxDuration {
    const fn zero() -> Self {
        Self(0)
    }

    fn is_zero(&self) -> bool {
        self.0 == 0
    }

    fn saturating_sub(&self, rhs: ApproxDuration) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    fn from_secs(seconds: u64) -> Self {
        Self(seconds)
    }
}

impl From<Duration> for ApproxDuration {
    fn from(value: Duration) -> Self {
        Self(value.as_secs())
    }
}

impl std::ops::Div<u64> for ApproxDuration {
    type Output = Self;

    fn div(self, rhs: u64) -> Self::Output {
        Self(self.0 / rhs)
    }
}

/// The key used to differentiate requests in the cache.
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub struct CacheKey {
    url: ServoUrl,
    partition: CachePartition,
}

#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
enum CachePartition {
    Site(Site),
    Pipeline(PipelineId),
    Request(RequestId),
}

impl CacheKey {
    /// Create a cache-key from a request.
    pub fn new(request: &Request) -> CacheKey {
        let url = request.current_url();
        let partition = request
            .network_partition_key()
            .map(CachePartition::Site)
            .unwrap_or_else(|| {
                request.pipeline_id.map_or(
                    CachePartition::Request(request.id),
                    CachePartition::Pipeline,
                )
            });
        Self::for_url(url, partition)
    }

    fn for_url(mut url: ServoUrl, partition: CachePartition) -> Self {
        // Fragments are never part of the HTTP request target.
        if url.fragment().is_some() {
            url.set_fragment(None);
        }
        if has_credentials(&url) {
            let url = url.as_mut_url();
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        Self { url, partition }
    }

    pub(crate) fn disk_key(&self) -> Option<String> {
        let CachePartition::Site(Site::Tuple { scheme, host }) = &self.partition else {
            return None;
        };
        if self.url.as_str().len() > 8192 {
            return None;
        }
        // A scheme and a URL host cannot contain '|'. Older unpartitioned keys
        // never match the versioned format.
        Some(format!("{DISK_KEY_PREFIX}{scheme}|{host}|{}", self.url))
    }
}

/// A complete cached resource.
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CachedResource {
    request_headers: Serde<HeaderMap>,
    #[conditional_malloc_size_of]
    body: Arc<ParkingLotMutex<ResponseBody>>,
    #[conditional_malloc_size_of]
    aborted: Arc<AtomicBool>,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    awaiting_body: Arc<ParkingLotMutex<Vec<TokioSender<Data>>>>,
    metadata: CachedMetadata,
    location_url: Option<Result<ServoUrl, String>>,
    status: HttpStatus,
    url_list: Vec<ServoUrl>,
    expires: ApproxDuration,
    stale_while_revalidate: ApproxDuration,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    revalidating: StdArc<AtomicBool>,
    last_validated: SystemTime,
}

impl CachedResource {
    pub(crate) fn is_done(&self) -> bool {
        self.body.lock().is_done()
    }

    pub(crate) fn can_store_on_disk(&self) -> bool {
        if !self.is_done() || self.aborted.load(Ordering::Acquire) {
            return false;
        }
        // Only persist representations whose complete headers can go on disk.
        // Removing individual fields could change Vary matching or strip
        // security policy from the response returned after a restart.
        let response_headers = self.metadata.headers.read();
        // Header serialization groups repeated values before encoding them.
        // Limit this scratch space even during the postcard size preflight.
        let within_budget = |headers: &HeaderMap| {
            headers.len() <= 128
                && headers.iter().fold(0usize, |size, (name, value)| {
                    size.saturating_add(name.as_str().len())
                        .saturating_add(value.as_bytes().len())
                }) <= 64 * 1024
        };
        if !within_budget(&self.request_headers) || !within_budget(&response_headers) {
            return false;
        }
        self.request_headers.keys().all(|name| {
            matches!(
                name.as_str(),
                "accept"
                    | "accept-encoding"
                    | "accept-language"
                    | "cache-control"
                    | "connection"
                    | "host"
                    | "pragma"
                    | "range"
                    | "sec-fetch-dest"
                    | "sec-fetch-mode"
                    | "sec-fetch-site"
                    | "sec-fetch-user"
                    | "upgrade-insecure-requests"
                    | "user-agent"
            )
        }) && response_headers.keys().all(|name| {
            matches!(
                name.as_str(),
                "accept-ranges"
                    | "age"
                    | "cache-control"
                    | "content-encoding"
                    | "content-language"
                    | "content-length"
                    | "content-range"
                    | "content-type"
                    | "date"
                    | "etag"
                    | "expires"
                    | "last-modified"
                    | "vary"
            )
        })
    }

    /// Whether this [`CachedResource`] can be used to answer the given `Request`. This
    /// is true if:
    ///
    /// 1. The resource is not for an aborted load.
    /// 2. The fields named in the `Vary` header match those of the `Request`.
    /// 3. It is not a partial (206) response or the request has a `Range` header. When the request
    ///    has a `Range` header the caller is expected to decide which part of the resource to use.
    fn can_be_used_to_answer(&self, request: &Request) -> bool {
        if self.aborted.load(Ordering::Acquire) {
            return false;
        }
        if !self.vary_header_matches(&request.headers) {
            return false;
        }
        if request.headers.contains_key(header::RANGE) {
            return true;
        }

        // From <https://httpwg.org/specs/rfc9111.html#incomplete.responses>
        // > A cache MAY complete a stored incomplete response by making a subsequent range
        // > request (Section 14.2 of [HTTP]) and combining the successful response with the
        // > stored response, as defined in Section 3.4. A cache MUST NOT use an incomplete
        // > response to answer requests unless the response has been made complete, or the
        // > request is partial and specifies a range wholly within the incomplete response.
        // > A cache MUST NOT send a partial response to a client without explicitly marking
        // > it using the 206 (Partial Content) status code.
        //
        // TODO: Combining partial content to fulfill a non-Range request
        // See <https://httpwg.org/specs/rfc9111.html#combining.responses>.
        self.status
            .try_code()
            .is_some_and(|code| code != StatusCode::PARTIAL_CONTENT)
    }

    /// Whether the given request headers match the cached resource's request headers
    /// on every field named in the `Vary` header according to the rules specified in
    /// <https://httpwg.org/specs/rfc9111.html#caching.negotiated.responses>.
    ///
    /// > When a cache receives a request that can be satisfied by a stored response and
    /// > that stored response contains a Vary header field (Section 12.5.5 of [HTTP]), the
    /// > cache MUST NOT use that stored response without revalidation unless all the
    /// > presented request header fields nominated by that Vary field value match those
    /// > fields in the original request (i.e., the request that caused the cached response
    /// > to be stored).
    fn vary_header_matches(&self, request_headers: &HeaderMap) -> bool {
        let cached_headers = self.metadata.headers.read();
        if response_forbids_storage(&cached_headers) {
            return false;
        }
        let Some(vary_value) = cached_headers.typed_get::<Vary>() else {
            return !cached_headers.contains_key(header::VARY);
        };

        !vary_value.is_any()
            && vary_value.iter_strs().all(|field| {
                HeaderName::from_bytes(field.as_bytes()).is_ok_and(|field| {
                    request_headers
                        .get_all(&field)
                        .iter()
                        .eq(self.request_headers.get_all(&field).iter())
                })
            })
    }
}

/// Metadata about a loaded resource, such as is obtained from HTTP headers.
#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
struct CachedMetadata {
    /// Headers
    #[conditional_malloc_size_of]
    pub headers: Arc<ParkingLotRwLock<Serde<HeaderMap>>>,
    /// Final URL after redirects.
    pub final_url: ServoUrl,
    /// MIME type / subtype.
    pub content_type: Option<Serde<ContentType>>,
    /// Character set.
    pub charset: Option<String>,
    /// HTTP Status
    pub status: HttpStatus,
}

/// Whether a cached response is fresh or requires validation before or after use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationStatus {
    /// The response is fresh and can be used without any revalidation.
    Valid,
    /// A request or response directive requires validation before reuse.
    RequiresValidation,
    /// The response is stale.
    Stale {
        /// Whether the stale response can be served immediately, leaving the
        /// caller responsible for revalidating it in the background.
        revalidate_in_background: bool,
    },
}

/// Wrapper around a cached response, including information on re-validation needs
pub(crate) struct CachedResponse {
    /// The response constructed from the cached resource
    pub response: Response,
    /// Whether the stored response is fresh or stale
    pub validation_status: ValidationStatus,
    /// Single-flight guard for the background revalidation.
    pub revalidation_guard: StdArc<AtomicBool>,
}

pub(crate) type CacheEntry = std::sync::Arc<TokioRwLock<Vec<CachedResource>>>;
type QuickCache =
    Cache<CacheKey, CacheEntry, UnitWeighter, DefaultHashBuilder, MemoryCacheLifecycle>;
type QuickCachePlaceholderGuard<'a> = PlaceholderGuard<
    'a,
    CacheKey,
    CacheEntry,
    UnitWeighter,
    DefaultHashBuilder,
    MemoryCacheLifecycle,
>;

/// Is this state assigned to the private or public side.
#[derive(Debug)]
pub enum HttpCacheAssignment {
    /// Public Cache State, possibly stored to disk at the given path.
    Public(PathBuf),
    /// Private Cache State, not stored to disk.
    Private,
}

/// A simple memory cache.
/// Elements will be evicted based on the cache heuristic. We weight elements
/// by the number of entries per given url. We evict currently a whole url.
/// The cache makes extensive use of `Arc::unwrap_or_clone or` and `Arc::into_inner`
/// to modify the cached entries. This is ok because `CachedResource` are cheap to clone
pub struct HttpCache {
    /// cached responses.
    entries: QuickCache,
    in_flight_writes: InFlightCacheWrites,
    disk_cache: Option<std::sync::Arc<DiskCache>>,
}

type InFlightCacheWrites = ParkingLotMutex<FxHashMap<CacheKey, Weak<AtomicBool>>>;

pub(crate) struct CacheWriteGuard<'a> {
    pending: &'a InFlightCacheWrites,
    key: CacheKey,
    valid: StdArc<AtomicBool>,
}

impl CacheWriteGuard<'_> {
    pub(crate) fn is_valid(&self) -> bool {
        self.valid.load(Ordering::Acquire)
    }
}

impl Drop for CacheWriteGuard<'_> {
    fn drop(&mut self) {
        let mut pending = self.pending.lock();
        if StdArc::strong_count(&self.valid) == 1
            && pending
                .get(&self.key)
                .is_some_and(|current| current.as_ptr() == StdArc::as_ptr(&self.valid))
        {
            pending.remove(&self.key);
        }
    }
}

impl std::fmt::Debug for HttpCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.entries.iter()).finish()
    }
}

impl MallocSizeOf for HttpCache {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.entries
            .iter()
            .map(|(_key, entry)| entry.blocking_read().size_of(ops))
            .sum::<usize>()
            + self
                .disk_cache
                .as_ref()
                .map(|data| data.size_of(ops))
                .unwrap_or(0)
    }
}

impl HttpCache {
    /// Create a new HttpCache with [`HttpCacheAssignment`]
    pub fn new(assignment: HttpCacheAssignment) -> Self {
        let size = pref!(network_http_cache_size)
            .try_into()
            .expect("http_cache_size needs to fit into u64");

        let disk_cache = if pref!(network_http_disk_cache_enabled)
            && let HttpCacheAssignment::Public(cache_directory) = assignment
        {
            DiskCache::new(cache_directory)
        } else {
            None
        };

        let memory_cache = Cache::with(
            size,
            size as u64,
            UnitWeighter,
            DefaultHashBuilder::default(),
            MemoryCacheLifecycle::new(disk_cache.clone()),
        );

        Self {
            entries: memory_cache,
            in_flight_writes: Default::default(),
            disk_cache,
        }
    }

    #[expect(clippy::len_without_is_empty)]
    /// The number of entries in the memory cache. This does not say anything about the disk cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Saves removes all elements from the memory cache and stores them in the disk cache.
    pub async fn drain_to_disk(&self) {
        if let Some(disk_cache) = &self.disk_cache {
            log::info!("Storing http cache to disk");
            let generation = disk_cache.generation();
            let writes: Vec<_> = self
                .entries
                .drain()
                .filter_map(|(key, entry)| Some((disk_cache.queue_write(key, generation)?, entry)))
                .collect();
            disk_cache.store_batch(writes).await;
        }
    }
}

#[derive(Clone)]
/// The lifecycle hooks of the HttpCache.
/// Responsible for moving data to the disk.
pub struct MemoryCacheLifecycle {
    pub(crate) disk_cache: Option<StdArc<DiskCache>>,
}

impl MemoryCacheLifecycle {
    pub(crate) fn new(disk_cache: Option<StdArc<DiskCache>>) -> Self {
        Self { disk_cache }
    }
}

impl Lifecycle<CacheKey, CacheEntry> for MemoryCacheLifecycle {
    type RequestState = ();

    // Cached Resources that are not complete could get evicted which means they cannot fill their body.
    // We allow unfinished resources to stay in the cache.
    fn is_pinned(&self, key: &CacheKey, val: &CacheEntry) -> bool {
        let pinned = val
            .try_read()
            .map(|cached_resources| cached_resources.iter().any(|resource| !resource.is_done()))
            .unwrap_or(true);
        trace!("Key {key:?} is pinned");
        pinned
    }

    fn on_evict(&self, _state: &mut Self::RequestState, key: CacheKey, value: CacheEntry) {
        info!("Evicting {key:?} from memory cache");
        if let Some(disk_cache) = &self.disk_cache
            && let Some(write) = disk_cache.queue_write(key, disk_cache.generation())
        {
            tokio::spawn(write.store(value));
        }
    }
}

/// Determine if a response is cacheable by default <https://tools.ietf.org/html/rfc7231#section-6.1>
fn is_cacheable_by_default(status_code: StatusCode) -> bool {
    matches!(
        status_code.as_u16(),
        200 | 203 | 204 | 206 | 300 | 301 | 404 | 405 | 410 | 414 | 501
    )
}

/// Determine if a given response is cacheable.
/// Based on <https://tools.ietf.org/html/rfc7234#section-3>
fn response_is_cacheable(metadata: &Metadata) -> bool {
    // This kind of response does not have a body. It just freshens existing cached resources.
    if metadata.status == StatusCode::NOT_MODIFIED {
        return false;
    }

    // Resources with `Vary: '*'` can never be returned as cache results, so
    // do not store them in the cache.
    let headers = metadata.headers.as_ref().unwrap();
    if response_forbids_storage(headers)
        || (headers.contains_key(header::VARY)
            && headers.typed_get::<Vary>().is_none_or(|vary| vary.is_any()))
    {
        return false;
    }

    // TODO: if we determine that this cache should be considered shared:
    // 1. check for absence of private response directive <https://tools.ietf.org/html/rfc7234#section-5.2.2.6>
    // 2. check for absence of the Authorization header field.
    let mut is_cacheable = false;
    if headers.contains_key(header::EXPIRES)
        || headers.contains_key(header::LAST_MODIFIED)
        || headers.contains_key(header::ETAG)
    {
        is_cacheable = true;
    }
    if let Some(directive) = headers.typed_get::<CacheControl>()
        && (directive.public() || directive.max_age().is_some() || directive.no_cache())
    {
        // If cache-control is understood, we can use it and ignore pragma.
        return true;
    }
    if let Some(pragma) = headers.typed_get::<Pragma>()
        && pragma.is_no_cache()
    {
        return false;
    }

    is_cacheable
}

/// Calculating Age
/// <https://tools.ietf.org/html/rfc7234#section-4.2.3>
fn response_age_header(headers: &HeaderMap) -> ApproxDuration {
    // TODO: follow the spec more closely (Date headers, request/response lag, ...)
    headers
        .get(header::AGE)
        .and_then(|age_header| age_header.to_str().ok())
        .and_then(|age_string| age_string.parse::<u64>().ok())
        .map(ApproxDuration::from_secs)
        .unwrap_or_default()
}

fn response_max_age(headers: &HeaderMap) -> Option<u64> {
    cache_directive_seconds(headers, "max-age").min()
}

/// Determine the expiry date from relevant headers,
/// or uses a heuristic if none are present.
fn get_response_expiry(response: &Response) -> ApproxDuration {
    // Calculating Freshness Lifetime <https://tools.ietf.org/html/rfc7234#section-4.2.1>
    let age = response_age_header(&response.headers);
    let now = SystemTime::now();
    if let Some(max_age) = response_max_age(&response.headers) {
        return ApproxDuration::from_secs(max_age).saturating_sub(age);
    }
    match response.headers.typed_get::<Expires>() {
        Some(expiry) => {
            // `duration_since` fails if `now` is later than `expiry_time` in which case,
            // this whole thing return `Duration::ZERO`.
            let expiry_time: SystemTime = expiry.into();
            return expiry_time
                .duration_since(now)
                .map(|duration| duration.into())
                .unwrap_or(ApproxDuration::zero());
        },
        // Malformed Expires header, shouldn't be used to construct a valid response.
        None if response.headers.contains_key(header::EXPIRES) => return ApproxDuration::zero(),
        _ => {},
    }
    // Calculating Heuristic Freshness
    // <https://tools.ietf.org/html/rfc7234#section-4.2.2>
    if let Some(ref code) = response.status.try_code() {
        // <https://tools.ietf.org/html/rfc7234#section-5.5.4>
        // Since presently we do not generate a Warning header field with a 113 warn-code,
        // 24 hours minus response age is the max for heuristic calculation.
        let max_heuristic = ApproxDuration::from_secs(24 * 60 * 60).saturating_sub(age);
        let heuristic_freshness = if let Some(last_modified) =
            // If the response has a Last-Modified header field,
            // caches are encouraged to use a heuristic expiration value
            // that is no more than some fraction of the interval since that time.
            response.headers.typed_get::<LastModified>()
        {
            // `time_since_last_modified` will be `Duration::ZERO` if `last_modified` is
            // after `now`.
            let last_modified: SystemTime = last_modified.into();
            let time_since_last_modified: ApproxDuration =
                now.duration_since(last_modified).unwrap_or_default().into();

            // A typical setting of this fraction might be 10%.
            let raw_heuristic_calc = time_since_last_modified / 10;
            if raw_heuristic_calc < max_heuristic {
                raw_heuristic_calc
            } else {
                max_heuristic
            }
        } else {
            // Compatible with other browsers.
            ApproxDuration::zero()
        };
        if is_cacheable_by_default(*code) {
            // Status codes that are cacheable by default can use heuristics to determine freshness.
            return heuristic_freshness;
        }
        // Other status codes can only use heuristic freshness if the public cache directive is present.
        if let Some(ref directives) = response.headers.typed_get::<CacheControl>()
            && directives.public()
        {
            return heuristic_freshness;
        }
    }
    // Requires validation upon first use as default.
    ApproxDuration::zero()
}

/// The `headers` crate's `CacheControl` does not understand `stale-while-revalidate` directive,
/// so we need to parse the raw `Cache-Control` header values.
/// <https://datatracker.ietf.org/doc/html/rfc5861#section-3>
fn get_stale_while_revalidate(headers: &HeaderMap) -> ApproxDuration {
    cache_directive_seconds(headers, "stale-while-revalidate")
        .min()
        .map(ApproxDuration::from_secs)
        .unwrap_or_default()
}

/// Iterate over Cache-Control directives without splitting quoted arguments.
fn cache_control_directives(headers: &HeaderMap) -> impl Iterator<Item = (&str, Option<&str>)> {
    headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| {
            let mut quoted = false;
            let mut escaped = false;
            value.split(move |character| {
                if escaped {
                    escaped = false;
                    return false;
                }
                match character {
                    '\\' if quoted => escaped = true,
                    '"' => quoted = !quoted,
                    ',' if !quoted => return true,
                    _ => {},
                }
                false
            })
        })
        .map(|directive| {
            let (name, value) = directive.split_once('=').unzip();
            (name.unwrap_or(directive).trim(), value.map(str::trim))
        })
}

fn has_cache_directive(headers: &HeaderMap, name: &str) -> bool {
    cache_control_directives(headers).any(|(directive, _)| directive.eq_ignore_ascii_case(name))
}

pub(crate) fn response_forbids_storage(headers: &HeaderMap) -> bool {
    has_cache_directive(headers, "no-store")
}

pub(crate) fn request_forbids_storage(request: &Request) -> bool {
    request.cache_mode == CacheMode::NoStore || has_cache_directive(&request.headers, "no-store")
}

fn has_origin_authentication(request: &Request) -> bool {
    has_credentials(&request.current_url()) || request.headers.contains_key(header::AUTHORIZATION)
}

fn cache_directive_seconds<'a>(
    headers: &'a HeaderMap,
    name: &'a str,
) -> impl Iterator<Item = u64> + 'a {
    cache_control_directives(headers)
        .filter(move |(directive, _)| directive.eq_ignore_ascii_case(name))
        .filter_map(move |(_, value)| match value {
            Some(value) => value.trim_matches('"').parse().ok(),
            None if name == "max-stale" => Some(u64::MAX),
            None => None,
        })
}

/// Evaluate request limits against the current age and remaining freshness.
fn validation_status(
    request: &Request,
    cached_headers: &HeaderMap,
    expires: ApproxDuration,
    stale_while_revalidate: ApproxDuration,
    last_validated: SystemTime,
    now: SystemTime,
) -> Option<(ValidationStatus, ApproxDuration)> {
    let elapsed: ApproxDuration = now.duration_since(last_validated).ok()?.into();
    let apparent_age = cached_headers
        .typed_get::<Date>()
        .and_then(|date| now.duration_since(SystemTime::from(date)).ok())
        .map(ApproxDuration::from)
        .unwrap_or_default();
    let age = apparent_age.max(ApproxDuration(
        response_age_header(cached_headers)
            .0
            .saturating_add(elapsed.0),
    ));
    let mut remaining = expires.saturating_sub(elapsed).0;
    let mut stale_for = elapsed.saturating_sub(expires).0;
    if let Some(limit) = response_max_age(cached_headers) {
        remaining = remaining.min(limit.saturating_sub(age.0));
        stale_for = stale_for.max(age.0.saturating_sub(limit));
    } else if let Some(expiry) = cached_headers.typed_get::<Expires>() {
        let expiry = SystemTime::from(expiry);
        if let Ok(overdue) = now.duration_since(expiry) {
            remaining = 0;
            stale_for = stale_for.max(overdue.as_secs());
        }
    }
    let expired = remaining == 0;
    let max_age = cache_directive_seconds(&request.headers, "max-age").min();
    let min_fresh = cache_directive_seconds(&request.headers, "min-fresh").max();
    let requires_validation = request.cache_mode == CacheMode::NoCache
        || has_cache_directive(&request.headers, "no-cache")
        || has_cache_directive(cached_headers, "no-cache")
        || (expired && has_cache_directive(cached_headers, "must-revalidate"))
        || max_age.is_some_and(|limit| limit == 0 || age.0 > limit)
        || min_fresh.is_some_and(|minimum| remaining < minimum);

    if requires_validation {
        return Some((ValidationStatus::RequiresValidation, age));
    }
    if !expired
        || cache_directive_seconds(&request.headers, "max-stale")
            .min()
            .is_some_and(|limit| stale_for <= limit)
    {
        return Some((ValidationStatus::Valid, age));
    }
    Some((
        ValidationStatus::Stale {
            revalidate_in_background: !stale_while_revalidate.is_zero()
                && stale_for <= stale_while_revalidate.0,
        },
        age,
    ))
}

/// Create a CachedResponse from a request and a CachedResource.
fn create_cached_response(
    request: &Request,
    cached_resource: &CachedResource,
    cached_headers: &HeaderMap,
    done_chan: &mut DoneChannel,
) -> Option<CachedResponse> {
    debug!("creating a cached response");
    let body = cached_resource.body.lock();
    if cached_resource.aborted.load(Ordering::Acquire) {
        return None;
    }
    let (validation_status, age) = validation_status(
        request,
        cached_headers,
        cached_resource.expires,
        cached_resource.stale_while_revalidate,
        cached_resource.last_validated,
        SystemTime::now(),
    )?;
    let resource_timing = ResourceFetchTiming::new(request.timing_type());
    let mut response = Response::new(cached_resource.metadata.final_url.clone(), resource_timing);
    response.headers = cached_headers.clone();
    response
        .headers
        .insert(header::AGE, HeaderValue::from(age.0.min(1 << 31)));
    response.body = cached_resource.body.clone();
    if let ResponseBody::Receiving(_) = *body {
        debug!("existing body is in progress");
        let (done_sender, done_receiver) = unbounded();
        *done_chan = Some((done_sender.clone(), done_receiver));
        cached_resource.awaiting_body.lock().push(done_sender);
    }
    drop(body);
    response
        .location_url
        .clone_from(&cached_resource.location_url);
    response.status.clone_from(&cached_resource.status);
    response.url_list.clone_from(&cached_resource.url_list);
    response.referrer = request.referrer.to_url().cloned();
    response.referrer_policy = request.referrer_policy;
    response.aborted = cached_resource.aborted.clone();

    let cached_response = CachedResponse {
        response,
        validation_status,
        revalidation_guard: cached_resource.revalidating.clone(),
    };
    Some(cached_response)
}

/// Create a new resource, based on the bytes requested, and an existing resource,
/// with a status-code of 206.
fn create_resource_with_bytes_from_resource(
    bytes: &[u8],
    resource: &CachedResource,
) -> CachedResource {
    CachedResource {
        request_headers: resource.request_headers.clone(),
        body: Arc::new(ParkingLotMutex::new(ResponseBody::Done(bytes.to_owned()))),
        aborted: Arc::new(AtomicBool::new(false)),
        awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
        metadata: resource.metadata.clone(),
        location_url: resource.location_url.clone(),
        status: StatusCode::PARTIAL_CONTENT.into(),
        url_list: resource.url_list.clone(),
        expires: resource.expires,
        stale_while_revalidate: resource.stale_while_revalidate,
        revalidating: resource.revalidating.clone(),
        last_validated: resource.last_validated,
    }
}

/// A single HTTP byte range. Other kinds of requests go to the network.
#[derive(Clone, Copy)]
enum RequestedRange {
    Offset { first: u64, last: Option<u64> },
    Suffix(u64),
}

impl RequestedRange {
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let values = headers.get_all(header::RANGE);
        let mut values = values.iter();
        let value = values.next()?.to_str().ok()?.trim();
        let (unit, bounds) = value.split_once('=')?;
        if !unit.eq_ignore_ascii_case("bytes") || values.next().is_some() {
            return None;
        }
        let (first, last) = bounds.split_once('-')?;
        if !first
            .bytes()
            .chain(last.bytes())
            .all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        if first.is_empty() {
            return Some(Self::Suffix(last.parse().ok()?));
        }
        Some(Self::Offset {
            first: first.parse().ok()?,
            last: if last.is_empty() {
                None
            } else {
                Some(last.parse().ok()?)
            },
        })
    }

    fn resolve(self, total: u64) -> Option<Range<u64>> {
        let (start, end) = match self {
            Self::Offset { first, last } => (
                first,
                last.map_or(total, |last| last.saturating_add(1).min(total)),
            ),
            Self::Suffix(count) => (total.saturating_sub(count), total),
        };
        (start < end).then_some(start..end)
    }
}

fn handle_range_request(
    request: &Request,
    candidates: &[&CachedResource],
    range: RequestedRange,
    done_chan: &mut DoneChannel,
) -> Option<CachedResponse> {
    for resource in candidates.iter().rev().copied() {
        let Some(status @ (StatusCode::OK | StatusCode::PARTIAL_CONTENT)) =
            resource.status.try_code()
        else {
            continue;
        };
        let headers = resource.metadata.headers.read();

        // The decoder can change the byte offsets of an encoded representation.
        if headers.contains_key(header::CONTENT_ENCODING) {
            continue;
        }

        let body = resource.body.lock();
        let ResponseBody::Done(bytes) = &*body else {
            continue;
        };
        let body_len = bytes.len() as u64;
        let (stored_start, total) = if status == StatusCode::OK {
            (0, body_len)
        } else {
            let Some(content_range) = headers.typed_get::<ContentRange>() else {
                continue;
            };
            let (Some((start, end)), Some(total)) =
                (content_range.bytes_range(), content_range.bytes_len())
            else {
                continue;
            };
            if start > end || end >= total || end - start + 1 != body_len {
                continue;
            }
            (start, total)
        };

        let Some(requested) = range.resolve(total) else {
            continue;
        };
        let Some(start) = requested.start.checked_sub(stored_start) else {
            continue;
        };
        let end = requested.end - stored_start;
        let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
            continue;
        };
        let Some(bytes) = bytes.get(start..end) else {
            continue;
        };

        let mut range_headers = headers.clone().into_inner();
        range_headers.typed_insert(ContentRange::bytes(requested, total).ok()?);
        range_headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from(bytes.len() as u64),
        );
        range_headers.remove(header::TRANSFER_ENCODING);
        range_headers.remove(header::TRAILER);
        range_headers.remove("content-digest");

        let partial = create_resource_with_bytes_from_resource(bytes, resource);
        if let Some(cached) = create_cached_response(request, &partial, &range_headers, done_chan) {
            return Some(cached);
        }
    }
    None
}

/// Constructing Responses from Caches.
/// <https://tools.ietf.org/html/rfc7234#section-4>
pub(crate) fn construct_response(
    request: &Request,
    done_chan: &mut DoneChannel,
    cache_result: &[CachedResource],
) -> Option<CachedResponse> {
    if !request.method.is_safe()
        || !pref!(network_http_cache_enabled)
        || has_origin_authentication(request)
    {
        return None;
    }

    // TODO: generate warning headers as appropriate <https://tools.ietf.org/html/rfc7234#section-5.5>
    debug!("trying to construct a cache response");
    if request.method != Method::GET {
        // Only Get requests are cached, avoid a url based match for others.
        debug!("non-GET method, not caching");
        return None;
    }

    // Support for range requests needs the complete ordered candidate list.
    if request.headers.contains_key(header::RANGE) {
        let range = RequestedRange::from_headers(&request.headers)?;
        let mut candidates: Vec<_> = cache_result
            .iter()
            .filter(|resource| resource.can_be_used_to_answer(request))
            .collect();
        if candidates.len() > 1 {
            candidates.sort_by_cached_key(|resource| candidate_order_key(resource));
        }
        return handle_range_request(request, candidates.as_slice(), range, done_chan);
    }

    // Select the most recent suitable response by its origin date, regardless
    // of the order in which competing requests completed locally. A single
    // pass avoids allocating and sorting a candidate list for ordinary hits.
    let best_index = cache_result
        .iter()
        .enumerate()
        .filter(|(_, resource)| resource.can_be_used_to_answer(request))
        .max_by_key(|(_, resource)| candidate_order_key(resource))
        .map(|(index, _)| index);
    if let Some(index) = best_index {
        let cached_resource = &cache_result[index];
        let cached_headers = cached_resource.metadata.headers.read();
        if let Some(cached_response) =
            create_cached_response(request, cached_resource, &cached_headers, done_chan)
        {
            return Some(cached_response);
        }
    }

    // A candidate that passed the cheap usability check can still be rejected
    // when constructing the response. Preserve the previous fallback order for
    // that exceptional case.
    let mut candidates: Vec<_> = cache_result
        .iter()
        .enumerate()
        .filter(|(index, resource)| {
            Some(*index) != best_index && resource.can_be_used_to_answer(request)
        })
        .map(|(_, resource)| resource)
        .collect();
    if candidates.len() > 1 {
        candidates.sort_by_cached_key(|resource| candidate_order_key(resource));
    }
    while let Some(cached_resource) = candidates.pop() {
        let cached_headers = cached_resource.metadata.headers.read();
        let cached_response =
            create_cached_response(request, cached_resource, &cached_headers, done_chan);
        if let Some(cached_response) = cached_response {
            return Some(cached_response);
        }
    }
    debug!("couldn't find an appropriate response, not caching");
    // The cache wasn't able to construct anything.
    None
}

fn candidate_order_key(resource: &CachedResource) -> (SystemTime, SystemTime) {
    let headers = resource.metadata.headers.read();
    let date = headers.typed_get::<Date>().map(SystemTime::from);
    (
        date.unwrap_or(resource.last_validated),
        resource.last_validated,
    )
}

/// Freshening Stored Responses upon Validation.
/// <https://httpwg.org/specs/rfc9111.html#freshening.responses>
pub(crate) fn refresh(
    request: &Request,
    mut response: Response,
    done_chan: &mut DoneChannel,
    cached_resources: &mut [CachedResource],
    validated_resource: &StdArc<AtomicBool>,
) -> Option<Response> {
    assert_eq!(response.status, StatusCode::NOT_MODIFIED);
    if request_forbids_storage(request) || response_forbids_storage(&response.headers) {
        return None;
    }

    let cached_resource_index = cached_resources.iter().position(|resource| {
        StdArc::ptr_eq(&resource.revalidating, validated_resource)
            && !resource.aborted.load(Ordering::Acquire)
    })?;
    let cached_resource = &cached_resources[cached_resource_index];
    if let Some(validator) = response.headers.get(header::ETAG) {
        let headers = cached_resource.metadata.headers.read();
        let stored = headers.get(header::ETAG)?.as_bytes();
        let validator = validator.as_bytes();
        let matches = match validator.strip_prefix(b"W/") {
            Some(weak) => weak == stored.strip_prefix(b"W/").unwrap_or(stored),
            None => validator == stored,
        };
        if !matches {
            return None;
        }
    }

    let range_request = request.headers.contains_key(header::RANGE);
    let mut constructed_response = if range_request {
        let range = RequestedRange::from_headers(&request.headers)?;
        handle_range_request(request, &[cached_resource], range, done_chan)
            .map(|cached_response| cached_response.response)
    } else {
        // done_chan will have been set to Some(..) by http_network_fetch.
        // If the body is not receiving data, set the done_chan back to None.
        // Otherwise, create a new dedicated channel to update the consumer.
        // The response constructed here will replace the 304 one from the network.
        let cached_resource = &mut cached_resources[cached_resource_index];
        let body = cached_resource.body.lock();
        if cached_resource.aborted.load(Ordering::Acquire) {
            return None;
        }
        if matches!(*body, ResponseBody::Receiving(_)) {
            let (done_sender, done_receiver) = unbounded();
            *done_chan = Some((done_sender.clone(), done_receiver));
            cached_resource.awaiting_body.lock().push(done_sender);
        } else {
            *done_chan = None;
        }
        drop(body);
        // Received a response with 304 status code, in response to a request that matches a cached resource.
        // 1. update the headers of the cached resource.
        // 2. return a response, constructed from the cached resource.
        let resource_timing = ResourceFetchTiming::new(request.timing_type());
        let mut constructed_response =
            Response::new(cached_resource.metadata.final_url.clone(), resource_timing);

        constructed_response.body = cached_resource.body.clone();

        constructed_response
            .status
            .clone_from(&cached_resource.status);
        constructed_response.referrer = request.referrer.to_url().cloned();
        constructed_response.referrer_policy = request.referrer_policy;
        constructed_response
            .status
            .clone_from(&cached_resource.status);
        constructed_response
            .url_list
            .clone_from(&cached_resource.url_list);
        Some(constructed_response)
    };

    // These fields describe the bytes retained in the cache, not the 304
    // message. In particular a 304 may carry a different or empty length.
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::CONTENT_RANGE,
        header::CONTENT_TYPE,
        header::TRANSFER_ENCODING,
        header::TRAILER,
        HeaderName::from_static("content-digest"),
    ] {
        response.headers.remove(name);
    }
    // Update cached Resource with response and constructed response.
    if let Some(constructed_response) = constructed_response.as_mut() {
        let cached_resource = &mut cached_resources[cached_resource_index];

        // Keep the header lock scope minimal and compute the derived fields after
        // releasing it.
        let mut outgoing = {
            let mut stored_headers = cached_resource.metadata.headers.write();
            stored_headers.remove(header::AGE);
            stored_headers.extend(response.headers);
            stored_headers.clone().into_inner()
        };
        if range_request {
            for name in [header::CONTENT_LENGTH, header::CONTENT_RANGE] {
                if let Some(value) = constructed_response.headers.get(&name) {
                    outgoing.insert(name, value.clone());
                }
            }
            outgoing.remove(header::TRANSFER_ENCODING);
            outgoing.remove(header::TRAILER);
            outgoing.remove("content-digest");
        }
        constructed_response.headers = outgoing;
        cached_resource.expires = get_response_expiry(constructed_response);
        cached_resource.stale_while_revalidate =
            get_stale_while_revalidate(&constructed_response.headers);
        cached_resource.last_validated = SystemTime::now();
    }

    constructed_response
}

fn resolve_location_url(
    request: &Request,
    response: &Response,
    header_name: header::HeaderName,
) -> Option<ServoUrl> {
    let request_url = request.current_url();
    response
        .headers
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| request_url.join(location).ok())
        .filter(|location| location.origin() == request_url.origin())
}

impl HttpCache {
    /// Wake-up consumers of cached resources
    /// whose response body was still receiving data when the resource was constructed,
    /// and whose response has now either been completed or cancelled.
    pub(crate) async fn update_awaiting_consumers(
        &self,
        key: &CacheKey,
        body: &Arc<ParkingLotMutex<ResponseBody>>,
        completion: &Data,
    ) {
        let Some(resources) = self.entries.get(key) else {
            return;
        };
        let resources = resources.read().await;
        for resource in resources
            .iter()
            .filter(|resource| std::ptr::eq(&*resource.body, &**body))
        {
            for sender in resource.awaiting_body.lock().drain(..) {
                let _ = sender.send(completion.clone());
            }
        }
    }

    /// Returns descriptors for cache entries currently stored in this cache.
    pub(crate) fn cache_entry_descriptors(&self) -> Vec<CacheEntryDescriptor> {
        self.entries
            .iter()
            .map(|(key, _)| CacheEntryDescriptor::new(key.url.to_string()))
            .collect()
    }

    pub(crate) fn track_write(&self, key: CacheKey) -> CacheWriteGuard<'_> {
        let mut pending = self.in_flight_writes.lock();
        let pending_write = pending.entry(key.clone()).or_default();
        let valid = pending_write.upgrade().unwrap_or_else(|| {
            let valid = StdArc::new(AtomicBool::new(true));
            *pending_write = StdArc::downgrade(&valid);
            valid
        });
        CacheWriteGuard {
            pending: &self.in_flight_writes,
            key,
            valid,
        }
    }

    /// Clear the contents of this cache.
    pub(crate) fn clear(&self) -> Result<(), CacheClearError> {
        let clear_memory = || {
            let mut pending = self.in_flight_writes.lock();
            for (_, write) in pending.drain() {
                if let Some(write) = write.upgrade() {
                    write.store(false, Ordering::Release);
                }
            }
            self.entries.clear();
        };
        if let Some(disk_cache) = &self.disk_cache {
            disk_cache.clear(clear_memory).map_err(|err| {
                error!("Could not clear disk cache: {err}");
                CacheClearError::DiskCache
            })?;
        } else {
            clear_memory();
        }
        Ok(())
    }

    /// Insert a response for `request` into the cache (used by tests that need direct access).
    pub async fn store(&self, request: &Request, response: &Response) {
        let guard = self.get_or_guard(CacheKey::new(request)).await;
        guard.insert(request, response);
    }

    /// Try to construct a cached response for `request`.
    pub async fn construct_response(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<Response> {
        let entry = self.entries.get(&CacheKey::new(request))?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.response)
    }

    /// Like [`construct_response`](Self::construct_response), but additionally
    /// reports the [`ValidationStatus`] of the constructed response.
    #[cfg(feature = "test-util")]
    pub async fn construct_response_freshness(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<ValidationStatus> {
        let entry = self.entries.get(&CacheKey::new(request))?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.validation_status)
    }

    /// Invalidate cache entries referenced by Location/Content-Location headers.
    pub(crate) async fn invalidate_related_urls(
        &self,
        request: &Request,
        response: &Response,
        skip_key: &CacheKey,
    ) {
        for header_name in &[header::LOCATION, header::CONTENT_LOCATION] {
            if let Some(location_url) = resolve_location_url(request, response, header_name.clone())
            {
                let location_key = CacheKey::for_url(location_url, skip_key.partition.clone());
                if &location_key != skip_key {
                    self.invalidate_entry(&location_key).await;
                }
            }
        }
    }

    pub(crate) async fn invalidate_entry(&self, key: &CacheKey) {
        let remove_from_memory = || {
            let mut pending = self.in_flight_writes.lock();
            if let Some(write) = pending.remove(key).and_then(|write| write.upgrade()) {
                write.store(false, Ordering::Release);
            }
            self.entries.remove(key);
        };
        if let Some(disk_cache) = &self.disk_cache {
            disk_cache.invalidate(key, remove_from_memory).await;
        } else {
            remove_from_memory();
        }
    }

    /// If the value exist in the cache, return it. If the value does not exist, return a guard you can use to insert values in the cache.
    /// If the guard is alive, all other accesses to this function will block.
    #[servo_tracing::instrument(skip(self, entry_key))]
    pub async fn get_or_guard(&self, entry_key: CacheKey) -> CachedResourcesOrGuard<'_> {
        let guard_or_value = self.entries.get_value_or_guard_async(&entry_key).await;
        if let Ok(value) = guard_or_value {
            return CachedResourcesOrGuard::Value(value.write_owned().await);
        }
        let guard = guard_or_value.unwrap_err();

        if let Some(disk_cache) = &self.disk_cache {
            let mut guard = Some(guard);
            let restored = disk_cache
                .get(&entry_key, |response| {
                    guard
                        .take()
                        .expect("cache placeholder")
                        .insert(response.clone())
                        .ok()
                        .map(|()| response)
                })
                .await
                .flatten();
            if let Some(response) = restored {
                CachedResourcesOrGuard::Value(response.write_owned().await)
            } else if let Some(guard) = guard {
                CachedResourcesOrGuard::Guard(guard)
            } else {
                // A clear invalidated the placeholder while this lookup waited.
                match self.entries.get_value_or_guard_async(&entry_key).await {
                    Ok(value) => CachedResourcesOrGuard::Value(value.write_owned().await),
                    Err(guard) => CachedResourcesOrGuard::Guard(guard),
                }
            }
        } else {
            CachedResourcesOrGuard::Guard(guard)
        }
    }

    /// Like [`Self::get_or_guard`], but cache hits return a shared read guard so
    /// concurrent hits for the same entry can be served in parallel. A miss still
    /// returns a placeholder guard that blocks other accesses until it is dropped.
    pub async fn get_or_guard_shared(&self, entry_key: CacheKey) -> CachedResourcesOrGuard<'_> {
        let guard_or_value = self.entries.get_value_or_guard_async(&entry_key).await;
        if let Ok(value) = guard_or_value {
            return CachedResourcesOrGuard::Shared(value.read_owned().await);
        }
        let guard = guard_or_value.unwrap_err();

        if let Some(disk_cache) = &self.disk_cache {
            let mut guard = Some(guard);
            let restored = disk_cache
                .get(&entry_key, |response| {
                    guard
                        .take()
                        .expect("cache placeholder")
                        .insert(response.clone())
                        .ok()
                        .map(|()| response)
                })
                .await
                .flatten();
            if let Some(response) = restored {
                CachedResourcesOrGuard::Shared(response.read_owned().await)
            } else if let Some(guard) = guard {
                CachedResourcesOrGuard::Guard(guard)
            } else {
                // A clear invalidated the placeholder while this lookup waited.
                match self.entries.get_value_or_guard_async(&entry_key).await {
                    Ok(value) => CachedResourcesOrGuard::Shared(value.read_owned().await),
                    Err(guard) => CachedResourcesOrGuard::Guard(guard),
                }
            }
        } else {
            CachedResourcesOrGuard::Guard(guard)
        }
    }
}

/// Returns an writeable entry into the cache or a guard for insertint an entry
/// The guard will block other queries to the cache entry in both cases.
pub enum CachedResourcesOrGuard<'a> {
    /// The value of the resource in the cache, with write access.
    Value(OwnedRwLockWriteGuard<Vec<CachedResource>>),
    /// The value of the resource in the cache, read-only.
    Shared(OwnedRwLockReadGuard<Vec<CachedResource>>),
    /// A guard that blocks requests to the cache entry this guard is for.
    Guard(QuickCachePlaceholderGuard<'a>),
}

impl<'a> CachedResourcesOrGuard<'a> {
    /// Insert into the cache according to http spec. Returns whether the
    /// response was written into the cache entry.
    pub fn insert(self, request: &Request, response: &Response) -> bool {
        if !pref!(network_http_cache_enabled)
            || request_forbids_storage(request)
            || has_origin_authentication(request)
        {
            return false;
        }

        if request.method != Method::GET {
            // Only Get requests are cached.
            return false;
        }
        let Ok(metadata): Result<Metadata, _> = response.metadata().map(Into::into) else {
            return false;
        };
        if !response_is_cacheable(&metadata) {
            return false;
        }
        let expiry = get_response_expiry(response);
        let stale_while_revalidate = get_stale_while_revalidate(&response.headers);
        let cacheable_metadata = CachedMetadata {
            headers: Arc::new(ParkingLotRwLock::new(Serde(response.headers.clone()))),
            final_url: metadata.final_url,
            content_type: metadata.content_type,
            charset: metadata.charset,
            status: metadata.status,
        };
        let entry_resource = CachedResource {
            request_headers: Serde(request.headers.clone()),
            body: response.body.clone(),
            aborted: response.aborted.clone(),
            awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
            metadata: cacheable_metadata,
            location_url: response.location_url.clone(),
            status: response.status.clone(),
            url_list: response.url_list.clone(),
            expires: expiry,
            stale_while_revalidate,
            revalidating: StdArc::new(AtomicBool::new(false)),
            last_validated: SystemTime::now(),
        };

        match self {
            CachedResourcesOrGuard::Value(mut cached_resources) => {
                // Ensure that any existing complete response is replaced by the new
                // complete response if the two responses match according to the fields
                // named in the `Vary` header.
                if response.status == StatusCode::OK {
                    cached_resources.retain(|cached_resource| {
                        cached_resource.status != StatusCode::OK
                            || !cached_resource.is_done()
                            || !cached_resource.vary_header_matches(&request.headers)
                    });
                }

                cached_resources.push(entry_resource);
                true
            },
            CachedResourcesOrGuard::Guard(placeholder_guard) => {
                if placeholder_guard
                    .insert(std::sync::Arc::new(TokioRwLock::new(vec![entry_resource])))
                    .is_err()
                {
                    error!("Could not insert into cache");
                    false
                } else {
                    true
                }
            },
            CachedResourcesOrGuard::Shared(_) => {
                error!("Attempted to insert into the cache through a read-only guard");
                false
            },
        }
    }

    /// If the guard is a writable value, return it as a mut reference. Read-only
    /// (`Shared`) and placeholder (`Guard`) guards return `None`.
    pub fn try_as_mut(&mut self) -> Option<&mut Vec<CachedResource>> {
        match self {
            CachedResourcesOrGuard::Value(owned_rw_lock_write_guard) => {
                Some(owned_rw_lock_write_guard.as_mut())
            },
            CachedResourcesOrGuard::Guard(_) | CachedResourcesOrGuard::Shared(_) => None,
        }
    }
}

#[cfg(test)]
#[path = "tests/disk_cache_lifecycle.rs"]
mod disk_cache_lifecycle;
