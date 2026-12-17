/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! [CORS preflight permissions](https://fetch.spec.whatwg.org/#cors-preflight-cache) for the network profile.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use http::Method;
use http::header::HeaderName;
use net_traits::pub_domains::Site;
use net_traits::request::{
    CredentialsMode, Origin, Request, is_cors_non_wildcard_request_header_name,
};
use net_traits::response::RedirectTaint;
use servo_url::{ImmutableOrigin, ServoUrl};

/// A server grant for one request header or method.
#[derive(Clone, Debug, Eq, PartialEq)]
enum HeaderOrMethod {
    HeaderData(HeaderName),
    MethodData(Method),
}

impl HeaderOrMethod {
    fn allows_wildcard_match(&self, item: &Self) -> bool {
        match (self, item) {
            (Self::MethodData(grant), Self::MethodData(_)) => grant.as_str() == "*",
            (Self::HeaderData(grant), Self::HeaderData(name)) => {
                grant.as_str() == "*" && !is_cors_non_wildcard_request_header_name(name)
            },
            _ => false,
        }
    }
}

const MAX_PREFLIGHT_ENTRIES: usize = 1024;
const MAX_PREFLIGHT_AGE: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Clone, Debug, Eq, PartialEq)]
struct PreflightScope {
    partition: Site,
    origin: ImmutableOrigin,
    // A redirect chain can serialize this same origin as "null". Keep its grants separate.
    redirect_tainted: bool,
    url: ServoUrl,
}

impl PreflightScope {
    fn for_request(request: &Request) -> Option<Self> {
        let Origin::Origin(origin) = &request.origin else {
            return None;
        };
        Some(Self {
            partition: request.network_partition_key()?,
            origin: origin.clone(),
            redirect_tainted: request.redirect_taint_for_request() != RedirectTaint::SameOrigin,
            url: request.current_url(),
        })
    }
}

/// <https://fetch.spec.whatwg.org/#cache-entry>
#[derive(Clone, Debug)]
struct CorsCacheEntry {
    scope: PreflightScope,
    max_age: Duration,
    credentials: bool,
    header_or_method: HeaderOrMethod,
    created: Instant,
}

/// CORS permissions are local to a network profile and to a known top-level site.
#[derive(Clone, Default)]
pub struct CorsCache(VecDeque<CorsCacheEntry>);

impl CorsCache {
    pub fn cleanup(&mut self) {
        let now = Instant::now();
        self.0
            .retain(|entry| now.duration_since(entry.created) < entry.max_age);
    }

    fn matches(&mut self, request: &Request, item: &HeaderOrMethod) -> bool {
        let Some(scope) = PreflightScope::for_request(request) else {
            return false;
        };
        let now = Instant::now();
        let with_credentials = request.credentials_mode == CredentialsMode::Include;
        // Check expiry inline instead of compacting the whole cache on every
        // lookup; stale entries are swept during updates and explicit cleanup.
        self.0.iter().any(|entry| {
            now.duration_since(entry.created) < entry.max_age
                && entry.scope == scope
                && (entry.credentials || !with_credentials)
                && (&entry.header_or_method == item
                    || !entry.credentials && entry.header_or_method.allows_wildcard_match(item))
        })
    }

    fn update(&mut self, request: &Request, item: HeaderOrMethod, max_age: Duration) -> bool {
        let Some(scope) = PreflightScope::for_request(request) else {
            return false;
        };
        let credentials = request.credentials_mode == CredentialsMode::Include;
        let max_age = max_age.min(MAX_PREFLIGHT_AGE);
        self.cleanup();
        // A response to a credentialless request cannot extend the lifetime of a credentialed grant.
        if let Some(entry) = self.0.iter_mut().find(|entry| {
            entry.scope == scope
                && entry.credentials == credentials
                && entry.header_or_method == item
        }) {
            entry.created = Instant::now();
            entry.max_age = max_age;
            return true;
        }
        if !max_age.is_zero() {
            if self.0.len() == MAX_PREFLIGHT_ENTRIES {
                self.0.pop_front();
            }
            self.0.push_back(CorsCacheEntry {
                scope,
                credentials,
                header_or_method: item,
                max_age,
                created: Instant::now(),
            });
        }
        false
    }

    pub fn match_header(&mut self, request: &Request, header: &HeaderName) -> bool {
        self.matches(request, &HeaderOrMethod::HeaderData(header.clone()))
    }

    pub fn match_header_and_update(
        &mut self,
        request: &Request,
        header: &HeaderName,
        max_age: Duration,
    ) -> bool {
        self.update(request, HeaderOrMethod::HeaderData(header.clone()), max_age)
    }

    pub fn match_method(&mut self, request: &Request, method: &Method) -> bool {
        self.matches(request, &HeaderOrMethod::MethodData(method.clone()))
    }

    pub fn match_method_and_update(
        &mut self,
        request: &Request,
        method: &Method,
        max_age: Duration,
    ) -> bool {
        self.update(request, HeaderOrMethod::MethodData(method.clone()), max_age)
    }

    /// <https://fetch.spec.whatwg.org/#concept-cache-clear>
    pub(crate) fn clear_entries_for_request(&mut self, request: &Request) {
        if let Some(scope) = PreflightScope::for_request(request) {
            self.0.retain(|entry| entry.scope != scope);
        }
    }
}

#[cfg(test)]
mod tests {
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{InsecureRequestsPolicy, Referrer, RequestBuilder, RequestClient};

    use super::*;

    fn request(top_level_url: &str) -> Request {
        let url = ServoUrl::parse("https://api.example.test/resource").unwrap();
        let initiator = ServoUrl::parse("https://app.example.test")
            .unwrap()
            .origin();
        let top_level_origin = ServoUrl::parse(top_level_url).unwrap().origin();
        RequestBuilder::new(None, UrlWithBlobClaim::new(url, None), Referrer::NoReferrer)
            .origin(initiator.clone())
            .client(RequestClient {
                network_worker_token: None,
                network_document_token: None,
                network_worker_context_token: None,
                network_creator_worker_token: None,
                preloaded_resources: Default::default(),
                policy_container: Default::default(),
                origin: Origin::Origin(initiator),
                is_nested_browsing_context: true,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                upgrade_insecure_navigations_set: Default::default(),
                has_trustworthy_ancestor_origin: true,
                network_partition_key: Some(Site::from_origin(&top_level_origin)),
            })
            .build()
    }

    #[test]
    fn navigation_redirects_change_only_the_top_level_request_partition() {
        let mut navigation = request("https://embedder.example/");
        navigation.mode = net_traits::request::RequestMode::Navigate;
        let embedding_site = navigation.network_partition_key();
        let final_url = ServoUrl::parse("https://destination.example/landing").unwrap();
        *navigation.current_url_mut() = final_url.clone();
        assert_eq!(navigation.network_partition_key(), embedding_site);
        navigation
            .client
            .as_mut()
            .unwrap()
            .is_nested_browsing_context = false;
        assert_eq!(
            navigation.network_partition_key(),
            Some(Site::from_origin(&final_url.origin()))
        );
        *navigation.current_url_mut() = ServoUrl::parse("http://destination.example/").unwrap();
        assert_ne!(
            navigation.network_partition_key(),
            Some(Site::from_origin(&final_url.origin()))
        );
        navigation.client = None;
        assert!(navigation.network_partition_key().is_none());
    }

    #[test]
    fn clearing_preflight_entries_stays_in_the_requests_partition() {
        let first = request("https://first.test");
        let second = request("https://second.test");
        let max_age = Duration::from_secs(60);
        let header_name = HeaderName::from_static("x-example");
        let mut cache = CorsCache::default();

        cache.match_method_and_update(&first, &Method::PUT, max_age);
        cache.match_header_and_update(&first, &header_name, max_age);
        assert!(!cache.match_method(&second, &Method::PUT));
        assert!(!cache.match_header(&second, &header_name));
        cache.match_method_and_update(&second, &Method::PUT, max_age);
        cache.match_header_and_update(&second, &header_name, max_age);

        cache.clear_entries_for_request(&first);
        assert!(!cache.match_method(&first, &Method::PUT));
        assert!(!cache.match_header(&first, &header_name));
        assert!(cache.match_method(&second, &Method::PUT));
        assert!(cache.match_header(&second, &header_name));
    }

    #[test]
    fn refreshing_uncredentialed_preflight_does_not_extend_a_credentialed_grant() {
        let mut req = request("https://top.example/");
        let mut cache = CorsCache::default();
        req.credentials_mode = CredentialsMode::Include;
        cache.match_method_and_update(&req, &Method::PUT, Duration::from_secs(60));
        let old_time = cache.0[0].created - Duration::from_secs(20);
        cache.0[0].created = old_time;
        req.credentials_mode = CredentialsMode::Omit;
        assert!(!cache.match_method_and_update(&req, &Method::PUT, Duration::MAX));
        assert_eq!(cache.0[0].created, old_time);
        assert_eq!(cache.0[1].max_age, MAX_PREFLIGHT_AGE);
        cache.0[0].max_age = Duration::ZERO;
        assert!(cache.match_method(&req, &Method::PUT));
        req.credentials_mode = CredentialsMode::Include;
        assert!(!cache.match_method(&req, &Method::PUT));
        req.client = None;
        cache.match_method_and_update(&req, &Method::PUT, Duration::MAX);
        assert!(!cache.match_method(&req, &Method::PUT));
    }

    #[test]
    fn preflight_cache_bounds_the_number_of_live_permissions() {
        let req = request("https://top.example/");
        let mut cache = CorsCache::default();
        for i in 0..=MAX_PREFLIGHT_ENTRIES {
            let name = HeaderName::from_bytes(format!("x-header-{i}").as_bytes()).unwrap();
            cache.match_header_and_update(&req, &name, Duration::MAX);
        }
        assert_eq!(cache.0.len(), MAX_PREFLIGHT_ENTRIES);
        assert!(!cache.match_header(&req, &HeaderName::from_static("x-header-0")));
        assert!(cache.match_header(&req, &HeaderName::from_static("x-header-1")));
    }

    #[test]
    fn cached_wildcards_and_redirects_respect_the_request_authority() {
        let mut req = request("https://top.example");
        let mut cache = CorsCache::default();
        let wildcard = HeaderName::from_static("*");
        let custom = HeaderName::from_static("x-client");
        let authorization = http::header::AUTHORIZATION;
        let ttl = Duration::from_secs(30);
        req.credentials_mode = CredentialsMode::Include;
        cache.match_header_and_update(&req, &wildcard, ttl);
        cache.match_method_and_update(&req, &Method::from_bytes(b"*").unwrap(), ttl);
        assert!(!cache.match_header(&req, &custom));
        assert!(!cache.match_method(&req, &Method::PATCH));
        req.credentials_mode = CredentialsMode::Omit;
        // A literal "*" from a credentialed grant stays literal after switching modes.
        assert!(!cache.match_header(&req, &custom));
        assert!(!cache.match_method(&req, &Method::PATCH));
        cache.match_header_and_update(&req, &wildcard, ttl);
        cache.match_method_and_update(&req, &Method::from_bytes(b"*").unwrap(), ttl);
        assert!(cache.match_header(&req, &custom));
        assert!(cache.match_method(&req, &Method::PATCH));
        assert!(!cache.match_header(&req, &authorization));
        cache.match_header_and_update(&req, &authorization, ttl);
        assert!(cache.match_header(&req, &authorization));

        let mut redirected = req.clone();
        redirected.url_list.insert(
            0,
            UrlWithBlobClaim::new(ServoUrl::parse("https://other.example/").unwrap(), None),
        );
        assert!(!cache.match_header(&redirected, &authorization));
        cache.match_header_and_update(&redirected, &custom, ttl);
        cache.clear_entries_for_request(&req);
        assert!(!cache.match_header(&req, &authorization));
        assert!(cache.match_header(&redirected, &custom));
    }

    #[test]
    fn preflight_expiration_handles_zero_and_large_durations() {
        let request = request("https://first.test");
        let mut cache = CorsCache::default();

        cache.match_method_and_update(&request, &Method::PUT, Duration::ZERO);
        assert!(!cache.match_method(&request, &Method::PUT));
        cache.match_method_and_update(&request, &Method::PUT, Duration::MAX);
        assert!(cache.match_method(&request, &Method::PUT));
    }
}
