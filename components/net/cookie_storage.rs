/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Implementation of cookie storage as specified in
//! <http://tools.ietf.org/html/rfc6265>

use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::IpAddr;
use std::path::Path;
use std::time::SystemTime;

use cookie::Cookie;
use itertools::Itertools;
use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::{is_pub_domain, reg_suffix};
use net_traits::{
    CookieAsyncResponse, CookieChange, CookieData, CookiePartitionKey, CookieRegistrationKey,
    CookieSource, CookieStoreContext, CookieStoreToken, CookieSubscription,
    CookieSubscriptionOperation, SiteDescriptor,
};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericCallback;
use servo_url::ServoUrl;

use crate::cookie::{CookieAccess, ServoCookie};

#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
struct CookieBucket {
    domain: String,
    partition: Option<CookiePartitionKey>,
}

impl CookieBucket {
    fn for_cookie(cookie: &ServoCookie) -> Self {
        Self {
            domain: reg_host(cookie.cookie.domain().unwrap_or("")),
            partition: cookie.partition_key.clone(),
        }
    }
}

// Name and value bytes per registrable domain in each top-level partition.
const PARTITION_BYTES: usize = 10 * 1024;

fn name_value_bytes(cookie: &ServoCookie) -> usize {
    cookie.cookie.name().len() + cookie.cookie.value().len()
}

type CookieBuckets = HashMap<CookieBucket, Vec<ServoCookie>>;

// Keep the on-disk domain map readable by earlier builds. A partition is serialized with
// its cookie, so a legacy record without a key can never become a partitioned cookie.
fn serialize_buckets<S: serde::Serializer>(
    buckets: &CookieBuckets,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut domains: HashMap<&str, Vec<&ServoCookie>> = HashMap::new();
    for (bucket, cookies) in buckets {
        domains.entry(&bucket.domain).or_default().extend(cookies);
    }
    domains.serialize(serializer)
}

fn deserialize_buckets<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<CookieBuckets, D::Error> {
    let domains = HashMap::<String, Vec<ServoCookie>>::deserialize(deserializer)?;
    let mut buckets = CookieBuckets::new();
    for (domain, cookies) in domains {
        for cookie in cookies {
            let bucket = CookieBucket {
                domain: domain.clone(),
                partition: cookie.partition_key.clone(),
            };
            buckets.entry(bucket).or_default().push(cookie);
        }
    }
    Ok(buckets)
}

#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct CookieStorage {
    version: u32,
    #[serde(
        serialize_with = "serialize_buckets",
        deserialize_with = "deserialize_buckets"
    )]
    cookies_map: CookieBuckets,
    max_per_host: usize,
    #[serde(skip)]
    pub(crate) unreadable_profile: bool,
    #[serde(skip)]
    worker_subscriptions: HashMap<CookieRegistrationKey, WorkerCookieSubscriptions>,
    #[serde(skip)]
    listeners:
        HashMap<CookieStoreToken, (CookieStoreContext, GenericCallback<CookieAsyncResponse>)>,
}

#[derive(Clone, Debug, MallocSizeOf)]
struct WorkerCookieSubscriptions {
    entries: Vec<CookieSubscription>,
    events: GenericCallback<Vec<CookieChange>>,
}

enum CookieChangeType {
    Changed,
    Deleted,
}

struct ServoCookieChange {
    cookie: ServoCookie,
    type_: CookieChangeType,
}

#[derive(Debug)]
pub enum RemoveCookieError {
    Overlapping,
    NonHTTP,
}

impl CookieStorage {
    const PROFILE_BYTES: u64 = 16 * 1024 * 1024;

    pub(crate) fn load(directory: &Path, max_per_host: usize) -> Self {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let loaded = options
            .open(directory.join("cookie_jar.json"))
            .and_then(|file| servo_base::read_bounded_json::<Self>(file, Self::PROFILE_BYTES));
        match loaded {
            Ok(mut jar) => {
                jar.restore_persistent_cookies(max_per_host);
                jar
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::new(max_per_host),
            Err(error) => {
                log::warn!(
                    "Cookie profile could not be read ({:?}); keeping the saved file",
                    error.kind()
                );
                Self {
                    unreadable_profile: true,
                    ..Self::new(max_per_host)
                }
            },
        }
    }

    /// Serialize a profile without persisting or removing live session cookies.
    /// The snapshot is built separately so callers can drop the write guard
    /// before the bounded JSON write and its durability barrier.
    pub(crate) fn persistent_snapshot(&self) -> Self {
        let now = SystemTime::now();
        let mut snapshot = Self::new(self.max_per_host);
        snapshot.version = self.version;
        snapshot.unreadable_profile = self.unreadable_profile;
        snapshot.cookies_map = self
            .cookies_map
            .iter()
            .filter_map(|(bucket, cookies)| {
                if !Self::valid_persistent_bucket(bucket) {
                    return None;
                }
                let kept: Vec<ServoCookie> = cookies
                    .iter()
                    .filter(|cookie| Self::is_persistent_cookie(cookie, now))
                    .cloned()
                    .collect();
                (!kept.is_empty()).then(|| (bucket.clone(), kept))
            })
            .collect();
        snapshot
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn persist(&self, directory: &Path) -> std::io::Result<()> {
        if self.unreadable_profile {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        self.persistent_snapshot().write_profile(directory)
    }

    pub(crate) fn write_profile(&self, directory: &Path) -> std::io::Result<()> {
        if self.unreadable_profile {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        servo_base::try_write_bounded_json_to_file(
            self,
            directory,
            "cookie_jar.json",
            Self::PROFILE_BYTES,
        )
    }

    pub fn new(max_cookies: usize) -> CookieStorage {
        CookieStorage {
            version: 1,
            cookies_map: HashMap::new(),
            max_per_host: max_cookies,
            unreadable_profile: false,
            listeners: HashMap::new(),
            worker_subscriptions: HashMap::new(),
        }
    }

    fn valid_persistent_bucket(bucket: &CookieBucket) -> bool {
        if let Some(key) = &bucket.partition {
            let net_traits::pub_domains::Site::Tuple { scheme, host } = &key.top_level_site else {
                return false;
            };
            if !matches!(scheme.as_str(), "http" | "https") ||
                !ServoUrl::parse(&format!("{scheme}://{host}/")).is_ok_and(|url| {
                    net_traits::pub_domains::Site::from_origin(&url.origin()) == key.top_level_site
                })
            {
                return false;
            }
        }
        true
    }

    fn is_persistent_cookie(cookie: &ServoCookie, now: SystemTime) -> bool {
        cookie.persistent &&
            cookie.expiry_time.is_some_and(|expiry| expiry > now) &&
            ServoCookie::valid_storage_attributes(&cookie.cookie) &&
            (cookie.cookie.partitioned() == Some(true)) == cookie.partition_key.is_some()
    }

    /// Apply the same session boundary to old profile files and to a clean shutdown.
    pub(crate) fn retain_persistent_cookies(&mut self) {
        let now = SystemTime::now();
        self.cookies_map.retain(|bucket, cookies| {
            if !Self::valid_persistent_bucket(bucket) {
                return false;
            }
            cookies.retain(|cookie| Self::is_persistent_cookie(cookie, now));
            !cookies.is_empty()
        });
    }

    /// Older profiles kept the original case of Domain and sometimes indexed it under
    /// a different suffix. Recompute the bucket and discard ambiguous old identities.
    pub(crate) fn restore_persistent_cookies(&mut self, max_per_host: usize) {
        self.retain_persistent_cookies();
        let mut seen = HashMap::new();
        let mut restored: Vec<Option<ServoCookie>> = Vec::new();
        for (bucket, cookies) in std::mem::take(&mut self.cookies_map) {
            for mut cookie in cookies {
                let (Some(domain), Some(path)) = (cookie.cookie.domain(), cookie.cookie.path())
                else {
                    continue;
                };
                if domain.is_empty() ||
                    !domain.is_ascii() ||
                    domain.starts_with('.') ||
                    !path.starts_with('/') ||
                    !ServoCookie::prefix_is_valid(&cookie.cookie, cookie.host_only, path == "/") ||
                    reg_host(domain) != bucket.domain
                {
                    continue;
                }
                let domain = domain.to_ascii_lowercase();
                if !cookie.host_only && is_pub_domain(&domain) {
                    continue;
                }
                let key = (
                    cookie.partition_key.clone(),
                    domain.clone(),
                    cookie.host_only,
                    path.to_owned(),
                    cookie.cookie.name().to_owned(),
                );
                match seen.entry(key) {
                    Entry::Occupied(slot) => restored[*slot.get()] = None,
                    Entry::Vacant(slot) => {
                        slot.insert(restored.len());
                        cookie.cookie.set_domain(domain);
                        restored.push(Some(cookie));
                    },
                }
            }
        }
        self.max_per_host = max_per_host;
        for cookie in restored.into_iter().flatten() {
            let bucket = CookieBucket::for_cookie(&cookie);
            self.cookies_map.entry(bucket).or_default().push(cookie);
        }
        for (bucket, cookies) in &mut self.cookies_map {
            let exceeds_bytes = bucket.partition.is_some() &&
                cookies.iter().map(name_value_bytes).sum::<usize>() > PARTITION_BYTES;
            if cookies.len() > max_per_host || exceeds_bytes {
                cookies.sort_by_key(|cookie| {
                    std::cmp::Reverse((cookie.cookie.secure() == Some(true), cookie.last_access))
                });
                if exceeds_bytes {
                    let mut remaining = PARTITION_BYTES;
                    cookies.retain(|cookie| {
                        let Some(next) = remaining.checked_sub(name_value_bytes(cookie)) else {
                            return false;
                        };
                        remaining = next;
                        true
                    });
                }
                cookies.truncate(max_per_host);
            }
        }
    }

    pub fn add_listener(
        &mut self,
        context: CookieStoreContext,
        callback: GenericCallback<CookieAsyncResponse>,
    ) -> CookieStoreToken {
        let token = CookieStoreToken::issue();
        self.listeners.insert(token, (context, callback));
        token
    }

    pub fn query_target(&self, token: CookieStoreToken) -> Option<(ServoUrl, CookieAccess)> {
        self.listeners.get(&token).map(|(context, _)| {
            (
                context.creation_url.clone(),
                CookieAccess::for_script(&context.top_level_site, context.cross_site),
            )
        })
    }

    pub fn remove_listener(&mut self, token: CookieStoreToken) {
        self.listeners.remove(&token);
    }

    pub fn revoke_document(&mut self, document: net_traits::request::NetworkDocumentToken) {
        self.listeners.retain(|_, (context, callback)| {
            if context.document == Some(document) {
                let _ = callback.send(CookieAsyncResponse {
                    data: CookieData::Closed,
                });
                return false;
            }
            true
        });
    }

    pub fn send_response(&mut self, token: CookieStoreToken, data: CookieData) {
        if let Some((_, callback)) = self.listeners.get(&token) &&
            callback.send(CookieAsyncResponse { data }).is_err()
        {
            self.listeners.remove(&token);
        }
    }

    pub(crate) fn forget_worker_subscriptions(&mut self, key: &CookieRegistrationKey) {
        self.worker_subscriptions.remove(key);
    }

    pub(crate) fn worker_subscriptions(
        &mut self,
        key: CookieRegistrationKey,
        operation: CookieSubscriptionOperation,
        events: GenericCallback<Vec<CookieChange>>,
    ) -> Result<Vec<CookieSubscription>, ()> {
        let (subscriptions, add) = match operation {
            CookieSubscriptionOperation::Get => {
                return Ok(self
                    .worker_subscriptions
                    .get(&key)
                    .map(|stored| stored.entries.clone())
                    .unwrap_or_default());
            },
            CookieSubscriptionOperation::Subscribe(items) => (items, true),
            CookieSubscriptionOperation::Unsubscribe(items) => (items, false),
        };
        if subscriptions.iter().any(|item| {
            item.url.origin() != key.scope.origin() ||
                !item.url.as_str().starts_with(key.scope.as_str())
        }) {
            return Err(());
        }
        for item in subscriptions {
            if add {
                let stored = self
                    .worker_subscriptions
                    .entry(key.clone())
                    .or_insert_with(|| WorkerCookieSubscriptions {
                        entries: Vec::new(),
                        events: events.clone(),
                    });
                if !stored.entries.contains(&item) {
                    stored.entries.push(item);
                }
            } else if let Entry::Occupied(mut stored) = self.worker_subscriptions.entry(key.clone())
            {
                stored.get_mut().entries.retain(|sub| sub != &item);
                if stored.get().entries.is_empty() {
                    stored.remove();
                }
            }
        }
        Ok(Vec::new())
    }

    /// <https://cookiestore.spec.whatwg.org/#process-cookie-changes>
    fn process_cookie_changes(&mut self, changes: &[ServoCookieChange]) {
        // 1. For every Window window, run the following steps:
        self.listeners.retain(|_, (context, callback)| {
            // 1.1. Let url be window’s relevant settings object’s creation URL.
            // 1.2. Let changes be the observable changes for url.
            // A worker receives functional events via its registration, even while idle.
            if context.document.is_none() {
                return true;
            }
            let changes = observable_changes(
                &context.change_url,
                &CookieAccess::for_script(&context.top_level_site, context.cross_site),
                changes,
                |_| true,
            );

            // 1.3. If changes is empty, then continue.
            if changes.is_empty() {
                return true;
            }

            // 1.4. Queue a global task on the DOM manipulation task source given window to fire a
            // change event named "change" with changes at window’s CookieStore.
            //
            // This is implemented in CookieListener::handle.
            callback
                .send(CookieAsyncResponse {
                    data: CookieData::Change(changes),
                })
                .is_ok()
        });

        self.worker_subscriptions.retain(|key, stored| {
            let access = CookieAccess::for_script(&key.top_level_site, key.cross_site);
            let matched = observable_changes(&key.scope, &access, changes, |cookie| {
                stored.entries.iter().any(|sub| {
                    sub.name
                        .as_deref()
                        .is_none_or(|name| cookie.cookie.name() == name) &&
                        cookie.appropriate_for_access(&sub.url, &access)
                })
            });
            matched.is_empty() || stored.events.send(matched).is_ok()
        });
    }

    // http://tools.ietf.org/html/rfc6265#section-5.3
    pub fn remove(
        &mut self,
        cookie: &ServoCookie,
        url: &ServoUrl,
        source: CookieSource,
    ) -> Result<Option<ServoCookie>, RemoveCookieError> {
        let Entry::Occupied(mut entry) = self.cookies_map.entry(CookieBucket::for_cookie(cookie))
        else {
            return Ok(None);
        };
        let cookies = entry.get_mut();

        // https://www.ietf.org/id/draft-ietf-httpbis-cookie-alone-01.txt Step 2
        if !cookie.cookie.secure().unwrap_or(false) && !url.is_secure_scheme() {
            let new_domain = cookie.cookie.domain().as_ref().unwrap().to_owned();
            let new_path = cookie.cookie.path().as_ref().unwrap().to_owned();

            let any_overlapping = cookies.iter().any(|c| {
                let existing_domain = c.cookie.domain().as_ref().unwrap().to_owned();
                let existing_path = c.cookie.path().as_ref().unwrap().to_owned();

                c.cookie.name() == cookie.cookie.name() &&
                    c.cookie.secure().unwrap_or(false) &&
                    (ServoCookie::domain_match(new_domain, existing_domain) ||
                        ServoCookie::domain_match(existing_domain, new_domain)) &&
                    ServoCookie::path_match(new_path, existing_path)
            });

            if any_overlapping {
                return Err(RemoveCookieError::Overlapping);
            }
        }

        // Step 11.1
        let position = cookies.iter().position(|c| {
            c.host_only == cookie.host_only &&
                c.cookie.domain() == cookie.cookie.domain() &&
                c.cookie.path() == cookie.cookie.path() &&
                c.cookie.name() == cookie.cookie.name()
        });

        if let Some(ind) = position {
            // Step 11.4
            // A refused script overwrite leaves the stored cookie and its order intact.
            if cookies[ind].cookie.http_only() == Some(true) && source == CookieSource::NonHTTP {
                return Err(RemoveCookieError::NonHTTP);
            }
            let removed = cookies.remove(ind);
            if cookies.is_empty() {
                entry.remove();
            }
            Ok(Some(removed))
        } else {
            Ok(None)
        }
    }

    pub fn delete_cookies_for_sites(&mut self, sites: &[String]) {
        for (bucket, cookies) in &mut self.cookies_map {
            let partition_host =
                bucket
                    .partition
                    .as_ref()
                    .and_then(|key| match &key.top_level_site {
                        net_traits::pub_domains::Site::Tuple { host, .. } => {
                            Some(reg_host(&host.to_string()))
                        },
                        net_traits::pub_domains::Site::Opaque(_) => None,
                    });
            if sites.contains(&bucket.domain) ||
                partition_host
                    .as_ref()
                    .is_some_and(|host| sites.contains(host))
            {
                for cookie in cookies {
                    cookie.set_expiry_time_in_past();
                }
            }
        }
    }

    pub fn clear_session_cookies(&mut self) {
        self.cookies_map
            .values_mut()
            .flat_map(|cookies| cookies.iter_mut())
            .filter(|cookie| !cookie.persistent)
            .for_each(|cookie| cookie.set_expiry_time_in_past());
    }

    pub fn clear_storage(&mut self, url: Option<&ServoUrl>) {
        if let Some(url) = url {
            let Some(host) = url.host_str() else { return };
            let domain = reg_host(host);
            let partitions: Vec<_> = self
                .cookies_map
                .keys()
                .filter(|bucket| bucket.domain == domain)
                .filter_map(|bucket| bucket.partition.clone())
                .collect();
            self.delete_cookies_for_url(url, None);
            for partition in partitions {
                self.delete_visible_cookies(
                    url,
                    None,
                    &CookieAccess::from(CookieSource::HTTP).with_partition(Some(partition)),
                );
            }
        } else {
            self.cookies_map.clear();
            // Explicitly clearing the entire jar also resets an unreadable profile.
            self.unreadable_profile = false;
        }
    }

    pub fn delete_cookies_for_url(&mut self, url: &ServoUrl, name: Option<&str>) {
        self.delete_visible_cookies(url, name, &CookieSource::HTTP.into());
    }

    pub(crate) fn delete_visible_cookies(
        &mut self,
        url: &ServoUrl,
        name: Option<&str>,
        access: &CookieAccess,
    ) {
        let Some(host) = url.host_str() else { return };
        let domain = reg_host(host);
        let mut changes = Vec::new();
        for partition in std::iter::once(None).chain(access.partition.iter().map(Some)) {
            let key = CookieBucket {
                domain: domain.clone(),
                partition: partition.cloned(),
            };
            if let Entry::Occupied(mut bucket) = self.cookies_map.entry(key) {
                let cookies = bucket.get_mut();
                changes.extend(
                    cookies
                        .extract_if(.., |cookie| {
                            name.is_none_or(|name| cookie.cookie.name() == name) &&
                                cookie.appropriate_for_access(url, access)
                        })
                        .map(|cookie| ServoCookieChange {
                            cookie,
                            type_: CookieChangeType::Deleted,
                        }),
                );
                if cookies.is_empty() {
                    bucket.remove();
                }
            }
        }
        self.process_cookie_changes(&changes);
    }

    // http://tools.ietf.org/html/rfc6265#section-5.3
    pub fn push(
        &mut self,
        mut cookie: ServoCookie,
        url: &ServoUrl,
        access: impl Into<CookieAccess>,
    ) -> bool {
        let access = access.into();
        // https://www.ietf.org/id/draft-ietf-httpbis-cookie-alone-01.txt Step 1
        if !access.permits(&cookie.cookie) ||
            !ServoCookie::valid_storage_attributes(&cookie.cookie) ||
            (cookie.cookie.partitioned() == Some(true)) != cookie.partition_key.is_some() ||
            (cookie.partition_key.is_some() && cookie.partition_key != access.partition) ||
            (access.partition_only && cookie.partition_key.is_none()) ||
            (cookie.cookie.secure().unwrap_or(false) && !url.is_secure_scheme())
        {
            return false;
        }

        let Ok(old_cookie) = self.remove(&cookie, url, access.source) else {
            // This new cookie is not allowed to overwrite an existing one.
            return false;
        };

        // Step 11
        if let Some(old_cookie) = &old_cookie {
            // Step 11.3
            cookie.creation_time = old_cookie.creation_time;
        }

        // An already-expired cookie is never stored. Setting one is how cookies are deleted, and the
        // existing cookie (if any) has already been removed above.
        if is_cookie_expired(&cookie) {
            // https://cookiestore.spec.whatwg.org/#cookie-change
            // > A newly-created cookie which is immediately evicted is considered deleted.
            // NOTE: We do not process a change if the immediately evicted cookie does not overwrite
            // an existing cookie, as that cookie would not be observable by the browser. This
            // mirrors the behaviour of other browsers and WPT expectations.
            if old_cookie.is_some() {
                self.process_cookie_changes(&[ServoCookieChange {
                    cookie,
                    type_: CookieChangeType::Deleted,
                }]);
            }
            return true;
        }

        // Step 12
        let mut changes = vec![];
        if self.max_per_host == 0 {
            return false;
        }
        let cookies = self
            .cookies_map
            .entry(CookieBucket::for_cookie(&cookie))
            .or_default();

        let partitioned = cookie.partition_key.is_some();
        let total_bytes = |jar: &[ServoCookie]| {
            if partitioned {
                name_value_bytes(&cookie) + jar.iter().map(name_value_bytes).sum::<usize>()
            } else {
                0
            }
        };
        if cookies.len() >= self.max_per_host || total_bytes(cookies) > PARTITION_BYTES {
            changes.extend(evict_expired_cookies(cookies));
            let mut bytes = total_bytes(cookies);
            while cookies.len() >= self.max_per_host || bytes > PARTITION_BYTES {
                let Some(evicted) =
                    evict_one_cookie(cookie.cookie.secure().unwrap_or(false), cookies)
                else {
                    return false;
                };
                bytes = bytes.saturating_sub(name_value_bytes(&evicted));
                changes.push(ServoCookieChange {
                    cookie: evicted,
                    type_: CookieChangeType::Deleted,
                });
            }
        }

        // https://cookiestore.spec.whatwg.org/#cookie-change
        // > A newly-created cookie which is not immediately evicted is considered changed.
        // NOTE: We do not process a change if the new cookie is identical to the existing one, as
        // that cookie would not be observable by the browser. This mirrors the behaviour of other
        // browsers and WPT expectations.
        let is_identical = old_cookie.is_some_and(|old_cookie| {
            old_cookie.cookie == cookie.cookie &&
                old_cookie.cookie.same_site() == cookie.cookie.same_site() &&
                old_cookie.expiry_time == cookie.expiry_time
        });
        if !is_identical {
            changes.push(ServoCookieChange {
                cookie: cookie.clone(),
                type_: CookieChangeType::Changed,
            });
        }

        cookies.push(cookie);

        // https://cookiestore.spec.whatwg.org/#ref-for-process-cookie-changes
        // > When any of the following conditions occur for a cookie store, perform the steps to
        // > process cookie changes.
        // > - A newly-created cookie is inserted into the cookie store.
        // > - A user agent evicts expired cookies from the cookie store.
        // > - A user agent removes excess cookies from the cookie store.
        self.process_cookie_changes(&changes);
        true
    }

    pub fn cookie_comparator(a: &ServoCookie, b: &ServoCookie) -> Ordering {
        let a_path_len = a.cookie.path().as_ref().map_or(0, |p| p.len());
        let b_path_len = b.cookie.path().as_ref().map_or(0, |p| p.len());
        match a_path_len.cmp(&b_path_len) {
            Ordering::Equal => a.creation_time.cmp(&b.creation_time),
            // Ensure that longer paths are sorted earlier than shorter paths
            Ordering::Greater => Ordering::Less,
            Ordering::Less => Ordering::Greater,
        }
    }

    pub fn remove_expired_cookies_for_url(&mut self, url: &ServoUrl) {
        self.remove_expired_from_bucket(CookieBucket {
            domain: reg_host(url.host_str().unwrap_or("")),
            partition: None,
        });
    }

    fn remove_expired_from_bucket(&mut self, bucket: CookieBucket) {
        if let Entry::Occupied(mut entry) = self.cookies_map.entry(bucket) {
            let cookies = entry.get_mut();
            let expired = evict_expired_cookies(cookies);
            if cookies.is_empty() {
                entry.remove_entry();
            }

            // https://cookiestore.spec.whatwg.org/#ref-for-process-cookie-changes
            // > When any of the following conditions occur for a cookie store, perform the steps to
            // > process cookie changes.
            // > - A user agent evicts expired cookies from the cookie store.
            self.process_cookie_changes(&expired);
        }
    }

    pub fn remove_all_expired_cookies(&mut self) {
        let expired: Vec<_> = self
            .cookies_map
            .values_mut()
            .flat_map(evict_expired_cookies)
            .collect();
        self.cookies_map.retain(|_, cookies| !cookies.is_empty());

        // https://cookiestore.spec.whatwg.org/#ref-for-process-cookie-changes
        // > When any of the following conditions occur for a cookie store, perform the steps to
        // > process cookie changes.
        // > - A user agent evicts expired cookies from the cookie store.
        self.process_cookie_changes(&expired);
    }

    // http://tools.ietf.org/html/rfc6265#section-5.4
    pub fn cookies_for_url(
        &mut self,
        url: &ServoUrl,
        access: impl Into<CookieAccess>,
    ) -> Option<String> {
        let access = access.into();
        // Let cookie-list be the set of cookies from the cookie store.
        let cookie_list = self.sorted_cookies_for_url(url, &access);

        let mut result = String::new();
        for cookie in cookie_list {
            // Serialize the cookie-list into a cookie-string by processing each cookie in the cookie-list in order:
            // If the cookies' name is not empty, output the cookie's name followed by the %x3D ("=") character.
            // If the cookies' value is not empty, output the cookie's value.
            // If there is an unprocessed cookie in the cookie-list, output the characters %x3B and %x20 ("; ").
            // Security: the above steps allow for "nameless" cookies which have proved to be a security footgun
            // especially with the new cookie name prefix proposals
            if !result.is_empty() {
                result.push_str("; ");
            }
            result.push_str(cookie.cookie.name());
            result.push('=');
            result.push_str(cookie.cookie.value());
        }

        match result.len() {
            0 => None,
            _ => Some(result),
        }
    }

    /// <https://cookiestore.spec.whatwg.org/#query-cookies>
    pub fn query_cookies(
        &mut self,
        url: &ServoUrl,
        name: Option<String>,
        cross_site: bool,
    ) -> Vec<Cookie<'static>> {
        self.query_visible_cookies(url, name, CookieAccess::script(cross_site))
    }

    pub(crate) fn query_visible_cookies(
        &mut self,
        url: &ServoUrl,
        name: Option<String>,
        access: CookieAccess,
    ) -> Vec<Cookie<'static>> {
        // 1. Retrieve cookie-list given request-uri and "non-HTTP" source
        let cookie_list = self.cookies_data_for_url(url, access);

        // 3. For each cookie in cookie-list, run these steps:
        // 3.2. If name is given, then run these steps:
        if let Some(name) = name {
            // Let cookieName be the result of running UTF-8 decode without BOM on cookie’s name.
            // If cookieName does not equal name, then continue.
            cookie_list.filter(|cookie| cookie.name() == name).collect()
        } else {
            cookie_list.collect()
        }

        // Note: we do not convert the list into CookieListItem's here, we do that in script to not not have to define
        // the binding types in net.

        // Return list
    }

    pub fn cookies_data_for_url<'a>(
        &'a mut self,
        url: &'a ServoUrl,
        access: impl Into<CookieAccess>,
    ) -> impl Iterator<Item = Cookie<'static>> + 'a {
        let access = access.into();
        let cookies = self.sorted_cookies_for_url(url, &access);
        cookies.into_iter().map(|cookie| cookie.cookie.clone())
    }

    /// Returns matching cookies in header order and updates their last-access
    /// time without cloning every cookie. Shared by the header writer and the
    /// owned accessors.
    fn sorted_cookies_for_url<'a>(
        &'a mut self,
        url: &ServoUrl,
        access: &CookieAccess,
    ) -> Vec<&'a ServoCookie> {
        let plain = CookieBucket {
            domain: reg_host(url.host_str().unwrap_or("")),
            partition: None,
        };
        let (ordinary, partitioned) = if access.partition.is_some() {
            let bucket = CookieBucket {
                domain: plain.domain.clone(),
                partition: access.partition.clone(),
            };
            self.remove_expired_from_bucket(bucket.clone());
            if access.partition_only {
                (None, self.cookies_map.get_mut(&bucket))
            } else {
                let [ordinary, partitioned] = self.cookies_map.get_disjoint_mut([&plain, &bucket]);
                (ordinary, partitioned)
            }
        } else if access.partition_only {
            (None, None)
        } else {
            (self.cookies_map.get_mut(&plain), None)
        };
        let mut cookies: Vec<&'a mut ServoCookie> = ordinary
            .into_iter()
            .chain(partitioned)
            .flatten()
            .filter(|c| c.appropriate_for_access(url, access))
            .collect();
        cookies.sort_by(|a, b| CookieStorage::cookie_comparator(a, b));
        cookies
            .into_iter()
            .map(|cookie| {
                // Update the last-access-time of each cookie in the cookie-list to the current date and time
                cookie.touch();
                &*cookie
            })
            .collect()
    }

    pub fn cookie_site_descriptors(&self) -> Vec<SiteDescriptor> {
        self.cookies_map
            .keys()
            .map(|bucket| &bucket.domain)
            .unique()
            .cloned()
            .map(SiteDescriptor::new)
            .collect()
    }
}

/// <https://cookiestore.spec.whatwg.org/#observable-changes>
fn observable_changes(
    url: &ServoUrl,
    access: &CookieAccess,
    changes: &[ServoCookieChange],
    matches_subscription: impl Fn(&ServoCookie) -> bool,
) -> Vec<CookieChange> {
    // > The observable changes for url are the set of cookie changes to cookies in a cookie store
    // > which meet the requirements in step 1 of Cookies § Retrieval Algorithm’s steps to compute
    // > the "cookie-string from a given cookie store" with url as request-uri, for a "non-HTTP" API.
    changes
        .iter()
        .filter(|change| {
            change.cookie.appropriate_for_access(url, access) &&
                matches_subscription(&change.cookie)
        })
        .map(|change| CookieChange {
            name: change.cookie.cookie.name().to_owned(),
            value: matches!(change.type_, CookieChangeType::Changed)
                .then(|| change.cookie.cookie.value().to_owned()),
        })
        .collect()
}

fn reg_host(url: &str) -> String {
    let host_for_ip_parse = url
        .strip_prefix('[')
        .and_then(|url| url.strip_suffix(']'))
        .unwrap_or(url);
    if let Ok(address) = host_for_ip_parse.parse::<IpAddr>() {
        debug_assert!(address.to_string() == address.to_string().to_lowercase());
        return address.to_string();
    }

    reg_suffix(url).to_lowercase()
}

fn is_cookie_expired(cookie: &ServoCookie) -> bool {
    matches!(cookie.expiry_time, Some(date_time) if date_time <= SystemTime::now())
}

fn evict_one_cookie(is_secure_cookie: bool, cookies: &mut Vec<ServoCookie>) -> Option<ServoCookie> {
    // Remove non-secure cookie with oldest access time
    if let Some((index, _)) = get_oldest_accessed(false, cookies) {
        return Some(cookies.remove(index));
    }

    // All secure cookies were found
    if !is_secure_cookie {
        return None;
    }
    let (index, _) = get_oldest_accessed(true, cookies)?;
    Some(cookies.remove(index))
}

fn evict_expired_cookies(cookies: &mut Vec<ServoCookie>) -> Vec<ServoCookieChange> {
    cookies
        .extract_if(.., |c| is_cookie_expired(c))
        // https://cookiestore.spec.whatwg.org/#cookie-change
        // > A cookie which is otherwise evicted or removed is considered deleted.
        .map(|cookie| ServoCookieChange {
            cookie,
            type_: CookieChangeType::Deleted,
        })
        .collect()
}

fn get_oldest_accessed(
    is_secure_cookie: bool,
    cookies: &mut [ServoCookie],
) -> Option<(usize, SystemTime)> {
    let mut oldest_accessed = None;
    for (i, c) in cookies.iter().enumerate() {
        if (c.cookie.secure().unwrap_or(false) == is_secure_cookie) &&
            oldest_accessed
                .as_ref()
                .is_none_or(|(_, current_oldest_time)| c.last_access < *current_oldest_time)
        {
            oldest_accessed = Some((i, c.last_access));
        }
    }
    oldest_accessed
}

#[cfg(test)]
mod subscription_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use net_traits::pub_domains::Site;
    use servo_base::id::{Index, PipelineNamespaceId, ServiceWorkerRegistrationId};

    use super::*;

    #[test]
    fn unreadable_profiles_survive_until_an_explicit_full_clear() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cookie_jar.json");
        for oversized in [false, true] {
            std::fs::write(&path, b"invalid fixture").unwrap();
            if oversized {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(CookieStorage::PROFILE_BYTES + 1)
                    .unwrap();
            }
            let before = std::fs::metadata(&path).unwrap().len();
            let mut jar = CookieStorage::load(directory.path(), 150);
            jar.delete_cookies_for_sites(&["example.org".into()]);
            assert!(jar.persist(directory.path()).is_err());
            assert_eq!(std::fs::metadata(&path).unwrap().len(), before);
            jar.clear_storage(None);
            jar.persist(directory.path()).unwrap();
            assert!(!CookieStorage::load(directory.path(), 150).unreadable_profile);
        }
    }

    #[test]
    fn partitioned_cookie_identity_quota_and_profile_roundtrip() {
        let url = ServoUrl::parse("https://storage.example/item").unwrap();
        let top_site = |u: &str| Site::from_origin(&ServoUrl::parse(u).unwrap().origin());
        let top = top_site("https://shop.example");
        let a = CookieAccess::for_script(&top, true);
        let same_site = CookieAccess::for_script(&top, false);
        let b = CookieAccess::for_script(&top_site("https://news.test"), true);
        let http_top = CookieAccess::for_script(&top_site("http://shop.example"), true);
        let plain = CookieAccess::from(CookieSource::HTTP);
        let mut jar = CookieStorage::new(4);
        let store = |jar: &mut CookieStorage, access: &CookieAccess, input: &str| {
            let cookie = ServoCookie::from_cookie_string(input, &url, access).unwrap();
            assert!(jar.push(cookie, &url, access));
        };
        let values = |jar: &mut CookieStorage, access: &CookieAccess| {
            jar.cookies_data_for_url(&url, access)
                .filter(|cookie| cookie.name() == "id")
                .map(|cookie| cookie.value().to_owned())
                .sorted()
                .collect::<Vec<_>>()
        };
        for (access, value) in [
            (&a, "a"),
            (&b, "b"),
            (&same_site, "first-party"),
            (&http_top, "http-top"),
        ] {
            store(
                &mut jar,
                access,
                &format!("id={value}; Secure; SameSite=None; Partitioned; Max-Age=600"),
            );
        }
        store(
            &mut jar,
            &plain,
            "id=plain; Secure; SameSite=None; Max-Age=600",
        );
        assert!(ServoCookie::from_cookie_string("bad=v; Partitioned", &url, &a).is_none());
        assert!(
            ServoCookie::from_cookie_string("bad=v; Secure; Partitioned", &url, &plain).is_none()
        );
        // Third-party contexts only see partitioned cookies; unpartitioned
        // cookies remain accessible in first-party or same-site contexts.
        assert_eq!(values(&mut jar, &a), ["a"]);
        assert_eq!(values(&mut jar, &b), ["b"]);
        assert_eq!(values(&mut jar, &same_site), ["first-party", "plain"]);
        assert_eq!(values(&mut jar, &http_top), ["http-top"]);
        assert_eq!(values(&mut jar, &plain), ["plain"]);
        let profile = tempfile::tempdir().unwrap();
        servo_base::try_write_json_to_file(&jar, profile.path(), "cookies.json").unwrap();
        let mut restored: CookieStorage =
            servo_base::read_json_from_file(profile.path(), "cookies.json")
                .unwrap_or_else(|_| panic!("read saved cookie profile"));
        restored.restore_persistent_cookies(4);
        assert_eq!(values(&mut restored, &a), ["a"]);
        assert_eq!(values(&mut restored, &b), ["b"]);
        assert_eq!(values(&mut restored, &same_site), ["first-party", "plain"]);
        store(
            &mut restored,
            &a,
            "id=gone; Secure; SameSite=None; Partitioned; Max-Age=0",
        );
        for i in 0..4 {
            store(
                &mut restored,
                &a,
                &format!(
                    "big{i}={}; Secure; SameSite=None; Partitioned",
                    "v".repeat(3500)
                ),
            );
        }
        assert_eq!(
            restored
                .cookies_data_for_url(&url, &a)
                .filter(|c| c.name().starts_with("big"))
                .count(),
            2
        );
        assert!(values(&mut restored, &a).is_empty());
        assert_eq!(values(&mut restored, &b), ["b"]);
        assert_eq!(values(&mut restored, &same_site), ["first-party", "plain"]);
        restored.delete_cookies_for_sites(&["shop.example".to_owned()]);
        restored.remove_all_expired_cookies();
        assert!(values(&mut restored, &a).is_empty());
        assert!(values(&mut restored, &http_top).is_empty());
        assert_eq!(values(&mut restored, &b), ["b"]);
        restored.clear_storage(Some(&url));
        assert!(values(&mut restored, &b).is_empty());
    }

    #[test]
    fn subscriptions_use_registration_partition_name_and_both_urls() {
        use CookieSubscriptionOperation::{Get, Subscribe, Unsubscribe};

        let mut jar = CookieStorage::new(32);
        let scope = ServoUrl::parse("https://shop.example.com/store/").unwrap();
        let key = CookieRegistrationKey {
            top_level_site: Site::from_origin(&scope.origin()),
            registration: ServiceWorkerRegistrationId {
                namespace_id: PipelineNamespaceId(1),
                index: Index::new(1).unwrap(),
            },
            cross_site: false,
            scope: scope.clone(),
        };
        let other = CookieRegistrationKey {
            top_level_site: Site::from_origin(
                &ServoUrl::parse("https://example.org/").unwrap().origin(),
            ),
            cross_site: true,
            ..key.clone()
        };
        let item = CookieSubscription {
            name: Some("watched".into()),
            url: scope.join("detail").unwrap(),
        };
        let wildcard = CookieSubscription {
            name: None,
            url: scope.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let events = GenericCallback::new(move |result: Result<Vec<CookieChange>, _>| {
            if let Ok(changes) = result {
                tx.send(
                    changes
                        .into_iter()
                        .map(|change| change.name)
                        .collect::<Vec<_>>(),
                )
                .unwrap();
            }
        })
        .unwrap();
        let update = |jar: &mut CookieStorage, key: &CookieRegistrationKey, op| {
            jar.worker_subscriptions(key.clone(), op, events.clone())
        };
        let set = |jar: &mut CookieStorage, value| {
            let cookie =
                ServoCookie::from_cookie_string(value, &scope, CookieSource::HTTP).unwrap();
            assert!(jar.push(cookie, &scope, CookieSource::HTTP));
        };
        update(&mut jar, &key, Subscribe(vec![item.clone(), item.clone()])).unwrap();
        assert_eq!(update(&mut jar, &key, Get), Ok(vec![item.clone()]));
        assert_eq!(update(&mut jar, &other, Get), Ok(Vec::new()));
        assert!(
            update(
                &mut jar,
                &key,
                Subscribe(vec![CookieSubscription {
                    url: scope.join("/outside").unwrap(),
                    name: None
                }])
            )
            .is_err()
        );
        let invalid = CookieSubscription {
            url: scope.join("/outside").unwrap(),
            name: None,
        };
        assert!(
            update(
                &mut jar,
                &key,
                Subscribe(vec![wildcard.clone(), invalid.clone()])
            )
            .is_err()
        );
        assert!(update(&mut jar, &key, Unsubscribe(vec![item.clone(), invalid])).is_err());
        assert_eq!(update(&mut jar, &key, Get), Ok(vec![item.clone()]));
        set(&mut jar, "unrelated=x; Path=/store/");
        set(&mut jar, "watched=hidden; Path=/store/detail");
        set(&mut jar, "watched=secret; Path=/; HttpOnly");
        set(&mut jar, "watched=visible; Path=/store/");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            ["watched"]
        );
        update(&mut jar, &key, Subscribe(vec![wildcard.clone()])).unwrap();
        set(&mut jar, "watched=updated; Path=/store/");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            ["watched"]
        );
        update(&mut jar, &key, Unsubscribe(vec![wildcard, item])).unwrap();
        set(&mut jar, "after=x; Path=/store/");
        assert_eq!(update(&mut jar, &key, Get), Ok(Vec::new()));
        assert!(rx.try_recv().is_err());
        update(
            &mut jar,
            &other,
            Subscribe(vec![CookieSubscription {
                name: None,
                url: scope.clone(),
            }]),
        )
        .unwrap();
        set(
            &mut jar,
            "strict=private; SameSite=Strict; Secure; Path=/store/",
        );
        set(&mut jar, "lax=private; SameSite=Lax; Secure; Path=/store/");
        set(&mut jar, "default=private; Secure; Path=/store/");
        set(
            &mut jar,
            "shared=public; SameSite=None; Secure; Path=/store/",
        );
        // A cross-site CookieStore listener must not observe unpartitioned
        // cookie changes; only partitioned cookies in its partition are visible.
        assert!(rx.try_recv().is_err());
        for (partition, name) in [(&key, "first-partition"), (&other, "subscribed-partition")] {
            let access = CookieAccess::for_script(&partition.top_level_site, partition.cross_site);
            let cookie = ServoCookie::from_cookie_string(
                &format!("{name}=v; Secure; SameSite=None; Partitioned; Path=/store/"),
                &scope,
                &access,
            )
            .unwrap();
            assert!(jar.push(cookie, &scope, &access));
        }
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            ["subscribed-partition"]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn third_party_access_never_reads_or_stores_unpartitioned_cookies() {
        let url = ServoUrl::parse("https://tracker.test/pixel").unwrap();
        let top = Site::from_origin(&ServoUrl::parse("https://shop.example").unwrap().origin());
        let plain = CookieAccess::from(CookieSource::HTTP);
        let third_party = CookieAccess::for_script(&top, true);
        let mut jar = CookieStorage::new(10);
        let first_party = ServoCookie::from_cookie_string(
            "first=1; Secure; SameSite=None",
            &url,
            &plain,
        )
        .unwrap();
        assert!(jar.push(first_party, &url, &plain));
        assert!(jar.cookies_for_url(&url, &third_party).is_none());

        let rejected = ServoCookie::from_cookie_string(
            "unpartitioned=1; Secure; SameSite=None",
            &url,
            &plain,
        )
        .unwrap();
        assert!(!jar.push(rejected, &url, &third_party));

        let partitioned = ServoCookie::from_cookie_string(
            "partitioned=1; Secure; SameSite=None; Partitioned",
            &url,
            &third_party,
        )
        .unwrap();
        assert!(jar.push(partitioned, &url, &third_party));
        assert_eq!(
            jar.cookies_for_url(&url, &third_party).as_deref(),
            Some("partitioned=1")
        );
        assert_eq!(
            jar.cookies_for_url(&url, &plain).as_deref(),
            Some("first=1")
        );

        // Same-site contexts still see unpartitioned cookies.
        let same_site = CookieAccess::for_script(&top, false);
        assert_eq!(
            jar.cookies_for_url(&url, &same_site).as_deref(),
            Some("first=1")
        );
    }
}
