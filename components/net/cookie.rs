/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Implementation of cookie creation and matching as specified by
//! <http://tools.ietf.org/html/rfc6265>

use std::borrow::ToOwned;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::SystemTime;

use cookie::{Cookie, SameSite};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::pub_domains::{Site, is_pub_domain, is_same_site};
use net_traits::request::{Destination, Origin, Request, RequestMode};
use net_traits::{CookiePartitionKey, CookieSource, ends_with_ignore_ascii_case};
use nom::branch::alt;
use nom::bytes::complete::{tag, tag_no_case, take, take_while_m_n};
use nom::combinator::{opt, recognize, value};
use nom::multi::{many0, many1, separated_list1};
use nom::sequence::{delimited, preceded, terminated};
use nom::{IResult, Parser};
use serde::{Deserialize, Serialize};
use servo_url::ServoUrl;
use time::{Date, Duration, Month, OffsetDateTime, Time};

use crate::fetch::fetch_params::SharedPreloadedResources;

const MAX_COOKIE_ATTRIBUTE_BYTES: usize = 1024;

/// A stored cookie that wraps the definition in cookie-rs. This is used to implement
/// various behaviours defined in the spec that rely on an associated request URL,
/// which cookie-rs and hyper's header parsing do not support.
#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
pub struct ServoCookie {
    #[serde(
        deserialize_with = "hyper_serde::deserialize",
        serialize_with = "hyper_serde::serialize"
    )]
    pub cookie: Cookie<'static>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) partition_key: Option<CookiePartitionKey>,
    pub host_only: bool,
    pub persistent: bool,
    pub creation_time: SystemTime,
    pub last_access: SystemTime,
    pub expiry_time: Option<SystemTime>,
}

/// RFC 6265bis excludes ASCII controls other than horizontal tab from Set-Cookie.
fn contains_cookie_control(value: &str) -> bool {
    value
        .bytes()
        .any(|byte| byte.is_ascii_control() && byte != b'\t')
}

#[derive(Clone, Debug, PartialEq)]
pub struct CookieAccess {
    pub(crate) source: CookieSource,
    same_site: SameSiteAccess,
    pub(crate) partition: Option<CookiePartitionKey>,
    /// Whether only partitioned cookies in `partition` may be accessed.
    /// Unpartitioned third-party cookies are never read or written.
    pub(crate) partition_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SameSiteAccess {
    Denied,
    All,
    LaxOrNone,
    NoneOnly,
}

#[derive(Clone, Copy)]
pub(crate) enum CookieOperation {
    Send,
    Store,
}

impl CookieAccess {
    pub fn script(cross_site: bool) -> Self {
        Self {
            source: CookieSource::NonHTTP,
            partition: None,
            partition_only: cross_site,
            same_site: if cross_site {
                SameSiteAccess::NoneOnly
            } else {
                SameSiteAccess::All
            },
        }
    }

    pub fn for_script(site: &Site, cross_site: bool) -> Self {
        Self::script(cross_site).with_partition(CookiePartitionKey::new(site, cross_site))
    }

    pub(crate) fn http(
        request: &Request,
        operation: CookieOperation,
        documents: &SharedPreloadedResources,
    ) -> Self {
        let needs_authority = request.require_network_client ||
            request.client.as_ref().is_some_and(|client| {
                client.network_document_token.is_some() || client.network_worker_token.is_some()
            });
        let target_site = Site::from_origin(&request.current_url().origin());
        let mut partition = None;
        let cross_site_client = if needs_authority {
            let client = {
                let registry = documents.lock().unwrap();
                registry.network_client(request).cloned().or_else(|| {
                    request
                        .has_valid_keepalive_authorization()
                        .then(|| request.authorized_keepalive_client.clone())
                        .flatten()
                })
            };
            let Some(client) = client else {
                return Self {
                    source: CookieSource::HTTP,
                    same_site: SameSiteAccess::Denied,
                    partition: None,
                    partition_only: true,
                };
            };
            partition = CookiePartitionKey::new(
                &client.top_level_site,
                client.cross_site || client.top_level_site != target_site,
            );
            client.cross_site || !is_same_site(&client.origin, &request.url_list[0].origin())
        } else if request.mode != RequestMode::Navigate &&
            let Some(client) = &request.client
        {
            let first = request.url_list[0].origin();
            !matches!(&client.origin, Origin::Origin(origin) if is_same_site(origin, &first)) ||
                client
                    .network_partition_key
                    .as_ref()
                    .is_some_and(|site| site != &Site::from_origin(&first))
        } else {
            false
        };
        let crossed_site = cross_site_client ||
            request.crosses_cookie_site(request.navigation_cookie_site.as_ref());
        let top_level = request.mode == RequestMode::Navigate &&
            request.destination == Destination::Document &&
            request
                .client
                .as_ref()
                .is_none_or(|client| !client.is_nested_browsing_context);
        if !needs_authority && request.mode == RequestMode::Navigate {
            if top_level {
                partition = CookiePartitionKey::new(&target_site, false);
            } else if let Some(parent) = &request.navigation_cookie_partition {
                partition = CookiePartitionKey::new(
                    &parent.top_level_site,
                    parent.cross_site || parent.top_level_site != target_site,
                );
            }
        }
        let same_site = match (crossed_site, top_level, operation) {
            (false, _, _) | (_, true, CookieOperation::Store) => SameSiteAccess::All,
            (_, true, CookieOperation::Send) if request.method.is_safe() => {
                SameSiteAccess::LaxOrNone
            },
            _ => SameSiteAccess::NoneOnly,
        };
        // Third-party contexts may only use partitioned cookies (CHIPS).
        // Unpartitioned SameSite=None cookies are first-party/same-site only.
        let partition_only = crossed_site && !top_level;
        Self {
            source: CookieSource::HTTP,
            same_site,
            partition,
            partition_only,
        }
    }

    pub fn with_partition(mut self, partition: Option<CookiePartitionKey>) -> Self {
        self.partition = partition;
        self
    }

    pub(crate) fn permits(&self, cookie: &Cookie<'_>) -> bool {
        match self.same_site {
            SameSiteAccess::Denied => false,
            SameSiteAccess::All => true,
            SameSiteAccess::LaxOrNone => cookie.same_site() != Some(SameSite::Strict),
            SameSiteAccess::NoneOnly => cookie.same_site() == Some(SameSite::None),
        }
    }
}

impl From<CookieSource> for CookieAccess {
    fn from(source: CookieSource) -> Self {
        Self {
            source,
            same_site: SameSiteAccess::All,
            partition: None,
            partition_only: false,
        }
    }
}

impl From<&CookieAccess> for CookieAccess {
    fn from(access: &CookieAccess) -> Self {
        access.clone()
    }
}

impl ServoCookie {
    pub(crate) fn valid_storage_attributes(cookie: &Cookie<'_>) -> bool {
        // The 4096-octet limit applies to the name and value together, excluding attributes.
        cookie.name().len().saturating_add(cookie.value().len()) <= 4096 &&
            !contains_cookie_control(cookie.name()) &&
            !contains_cookie_control(cookie.value()) &&
            !cookie.path().is_some_and(contains_cookie_control) &&
            !cookie.domain().is_some_and(contains_cookie_control) &&
            (cookie.partitioned() != Some(true) || cookie.secure() == Some(true)) &&
            (cookie.same_site() != Some(SameSite::None) || cookie.secure() == Some(true))
    }

    pub fn from_cookie_string(
        cookie_str: &str,
        request: &ServoUrl,
        access: impl Into<CookieAccess>,
    ) -> Option<ServoCookie> {
        if contains_cookie_control(cookie_str) {
            return None;
        }
        let mut fields = cookie_str.split(';');
        let mut normalized = fields.next()?.to_owned();
        let mut expires = None;
        for attribute in fields {
            let (name, value) = attribute.split_once('=').unwrap_or((attribute, ""));
            let value = value.trim_matches([' ', '\t']);
            if value.len() > MAX_COOKIE_ATTRIBUTE_BYTES {
                continue;
            }
            if name
                .trim_matches([' ', '\t'])
                .eq_ignore_ascii_case("expires") &&
                let Some(date) = Self::parse_date(value)
            {
                expires = Some(date);
            }
            normalized.push(';');
            normalized.push_str(attribute);
        }
        let mut cookie = Cookie::parse(normalized).ok()?;
        // The cookie date grammar also accepts obsolete date formats.
        if let Some(expires) = expires {
            cookie.set_expires(expires);
        }
        ServoCookie::new_wrapped(cookie, request, access)
    }

    /// Steps 6-22 from <https://www.ietf.org/archive/id/draft-ietf-httpbis-rfc6265bis-15.html#name-storage-model>
    pub fn new_wrapped(
        mut cookie: Cookie<'static>,
        request: &ServoUrl,
        access: impl Into<CookieAccess>,
    ) -> Option<ServoCookie> {
        // Typed callers supply already separated attributes.
        if cookie
            .path()
            .is_some_and(|value| value.len() > MAX_COOKIE_ATTRIBUTE_BYTES)
        {
            cookie.unset_path();
        }
        if cookie
            .domain()
            .is_some_and(|value| value.len() > MAX_COOKIE_ATTRIBUTE_BYTES)
        {
            cookie.unset_domain();
        }
        if !Self::valid_storage_attributes(&cookie) {
            return None;
        }
        let access = access.into();
        let source = access.source;
        let partition_key = if cookie.partitioned() == Some(true) {
            Some(access.partition?)
        } else {
            None
        };
        let url_host = request.host_str()?;
        let persistent;
        let expiry_time;

        // Step 6. If the cookie-attribute-list contains an attribute with an attribute-name of "Max-Age":
        if let Some(max_age) = cookie.max_age() {
            // 1. Set the cookie's persistent-flag to true.
            persistent = true;

            // The user agent MUST limit the maximum value of the Max-Age attribute.
            // The limit SHOULD NOT be greater than 400 days (34560000 seconds) in the future.
            let clamped_max_age = max_age.clamp(Duration::ZERO, Duration::seconds(34_560_000));

            // 2. Set the cookie's expiry-time to attribute-value of the last
            // attribute in the cookie-attribute-list with an attribute-name of "Max-Age".
            expiry_time = Some(SystemTime::now() + clamped_max_age);
            cookie.set_max_age(clamped_max_age);
            // cookie-rs doesn't seem to mirror the max-age value to expiry and vice versa so we do explicitly
            cookie.set_expires(Some(OffsetDateTime::now_utc() + clamped_max_age));
        }
        // Otherwise, if the cookie-attribute-list contains an attribute with an attribute-name of "Expires":
        else if let Some(date_time) = cookie.expires_datetime() {
            // 1. Set the cookie's persistent-flag to true.
            persistent = true;

            // The user agent MUST limit the maximum value of the Expires attribute.
            // The limit SHOULD NOT be greater than 400 days (34560000 seconds) in the future.
            let clamped_date_time =
                date_time.min(OffsetDateTime::now_utc() + Duration::seconds(34_560_000));

            // 2. Set the cookie's expiry-time to attribute-value of the last attribute in the
            // cookie-attribute-list with an attribute-name of "Expires".
            expiry_time = Some(clamped_date_time.into());
            cookie.set_expires(Some(clamped_date_time));
            // cookie-rs doesn't seem to mirror the max-age value to expiry and vice versa so we do explicitly
            cookie.set_max_age(Some(clamped_date_time - OffsetDateTime::now_utc()));
        }
        //  Otherwise:
        else {
            // 1. Set the cookie's persistent-flag to false.
            persistent = false;

            // 2. Set the cookie's expiry-time to the latest representable date.
            expiry_time = None;
        }

        // Step 7. If the cookie-attribute-list contains an attribute with an attribute-name of "Domain":
        // cookie-rs strips a single leading dot. The suffix list and the storage key
        // both need the same canonical ASCII domain as the URL.
        let domain = cookie.domain().unwrap_or_default();
        if !domain.is_ascii() || domain.starts_with('.') {
            return None;
        }
        let mut domain = domain.to_ascii_lowercase();

        // Step 9. If the user agent is configured to reject "public suffixes" and the domain-attribute
        // is a public suffix:
        if is_pub_domain(&domain) {
            // 1. If the domain-attribute is identical to the canonicalized request-host:
            if domain == url_host {
                // 1. Let the domain-attribute be the empty string.
                domain = String::new();
            }
            //  Otherwise:
            else {
                // 1.Abort these steps and ignore the cookie entirely.
                return None;
            }
        }

        // Step 10. If the domain-attribute is non-empty:
        let host_only;
        if !domain.is_empty() {
            // 1. If the canonicalized request-host does not domain-match the domain-attribute:
            if !ServoCookie::domain_match(url_host, &domain) {
                // 1. Abort these steps and ignore the cookie entirely.
                return None;
            } else {
                // 1. Set the cookie's host-only-flag to false.
                host_only = false;

                // 2. Set the cookie's domain to the domain-attribute.
                cookie.set_domain(domain);
            }
        }
        // Otherwise:
        else {
            // 1. Set the cookie's host-only-flag to true.
            host_only = true;

            // 2. Set the cookie's domain to the canonicalized request-host.
            cookie.set_domain(url_host.to_owned());
        };

        // Step 11. If the cookie-attribute-list contains an attribute with an attribute-name of "Path",
        // set the cookie's path to attribute-value of the last attribute in the cookie-attribute-list
        // with both an attribute-name of "Path" and an attribute-value whose length is no more than 1024 octets.
        // Otherwise, set the cookie's path to the default-path of the request-uri.
        let explicit_root_path = cookie.path() == Some("/");
        let path = cookie
            .path()
            .filter(|path| path.starts_with('/'))
            .unwrap_or_else(|| Self::default_path(request.path()))
            .to_owned();
        cookie.set_path(path);

        // Step 12. If the cookie-attribute-list contains an attribute with an attribute-name of "Secure",
        // set the cookie's secure-only-flag to true. Otherwise, set the cookie's secure-only-flag to false.
        let secure_only = cookie.secure().unwrap_or(false);

        // Step 13. If the request-uri does not denote a "secure" connection (as defined by the user agent),
        // and the cookie's secure-only-flag is true, then abort these steps and ignore the cookie entirely.
        if secure_only && !request.is_secure_scheme() {
            return None;
        }

        // Step 14. If the cookie-attribute-list contains an attribute with an attribute-name of "HttpOnly",
        // set the cookie's http-only-flag to true. Otherwise, set the cookie's http-only-flag to false.
        let http_only = cookie.http_only().unwrap_or(false);

        // Step 15. If the cookie was received from a "non-HTTP" API and the cookie's
        // http-only-flag is true, abort these steps and ignore the cookie entirely.
        if http_only && source == CookieSource::NonHTTP {
            return None;
        }

        if !Self::prefix_is_valid(&cookie, host_only, explicit_root_path) {
            return None;
        }

        Some(ServoCookie {
            cookie,
            partition_key,
            host_only,
            persistent,
            creation_time: SystemTime::now(),
            last_access: SystemTime::now(),
            expiry_time,
        })
    }

    /// Validate prefix guarantees both when receiving a cookie and when opening a profile.
    pub(crate) fn prefix_is_valid(
        cookie: &Cookie<'_>,
        host_only: bool,
        explicit_root_path: bool,
    ) -> bool {
        let begins = |value: &str, prefix: &str| {
            value
                .get(..prefix.len())
                .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
        };
        let name = cookie.name();
        if name.is_empty() {
            return ["__Secure-", "__Host-", "__Http-"]
                .iter()
                .all(|prefix| !begins(cookie.value(), prefix));
        }
        let host_prefix = begins(name, "__Host-");
        let http_prefix = begins(name, "__Http-") || begins(name, "__Host-Http-");
        if (host_prefix || http_prefix || begins(name, "__Secure-")) &&
            cookie.secure() != Some(true)
        {
            return false;
        }
        (!http_prefix || cookie.http_only() == Some(true)) &&
            (!host_prefix || (host_only && explicit_root_path))
    }

    pub fn touch(&mut self) {
        self.last_access = SystemTime::now();
    }

    pub fn set_expiry_time_in_past(&mut self) {
        self.expiry_time = Some(SystemTime::UNIX_EPOCH)
    }

    /// <http://tools.ietf.org/html/rfc6265#section-5.1.4>
    pub fn default_path(request_path: &str) -> &str {
        // Step 2
        if !request_path.starts_with('/') {
            return "/";
        }

        // Step 3
        let rightmost_slash_idx = request_path.rfind('/').unwrap();
        if rightmost_slash_idx == 0 {
            // There's only one slash; it's the first character
            return "/";
        }

        // Step 4
        &request_path[..rightmost_slash_idx]
    }

    /// <http://tools.ietf.org/html/rfc6265#section-5.1.4>
    pub fn path_match(request_path: &str, cookie_path: &str) -> bool {
        // A request-path path-matches a given cookie-path if at least one of
        // the following conditions holds:

        // The cookie-path and the request-path are identical.
        request_path == cookie_path ||
            (request_path.starts_with(cookie_path) &&
                (
                    // The cookie-path is a prefix of the request-path, and the last
                    // character of the cookie-path is %x2F ("/").
                    cookie_path.ends_with('/') ||
            // The cookie-path is a prefix of the request-path, and the first
            // character of the request-path that is not included in the cookie-
            // path is a %x2F ("/") character.
            request_path[cookie_path.len()..].starts_with('/')
                ))
    }

    /// <http://tools.ietf.org/html/rfc6265#section-5.1.3>
    pub fn domain_match(string: &str, domain_string: &str) -> bool {
        string.eq_ignore_ascii_case(domain_string) ||
            (ends_with_ignore_ascii_case(string, domain_string) &&
                string.as_bytes()[string.len() - domain_string.len() - 1] == b'.' &&
                string.parse::<Ipv4Addr>().is_err() &&
                string.parse::<Ipv6Addr>().is_err())
    }

    /// <http://tools.ietf.org/html/rfc6265#section-5.4> step 1
    pub fn appropriate_for_url(&self, url: &ServoUrl, access: impl Into<CookieAccess>) -> bool {
        self.appropriate_for_access(url, &access.into())
    }

    pub(crate) fn appropriate_for_access(&self, url: &ServoUrl, access: &CookieAccess) -> bool {
        if access.partition_only && self.partition_key.is_none() {
            return false;
        }
        if self.partition_key.is_some() && self.partition_key != access.partition {
            return false;
        }
        let (Some(host), Some(cookie_domain)) = (url.host_str(), self.cookie.domain()) else {
            return false;
        };
        if self.host_only {
            if host != cookie_domain {
                return false;
            }
        } else if !ServoCookie::domain_match(host, cookie_domain) {
            return false;
        }

        // The retrieval's URI's path path-matches the cookie's path.
        if let Some(cookie_path) = self.cookie.path() &&
            !ServoCookie::path_match(url.path(), cookie_path)
        {
            return false;
        }

        // If the cookie's secure-only-flag is true, then the retrieval's URI must denote a "secure" connection
        if self.cookie.secure().unwrap_or(false) && !url.is_secure_scheme() {
            return false;
        }

        // If the cookie's http-only-flag is true, then exclude the cookie if the retrieval's type is "non-HTTP"
        if self.cookie.http_only().unwrap_or(false) && access.source == CookieSource::NonHTTP {
            return false;
        }
        access.permits(&self.cookie)
    }

    /// <https://www.ietf.org/archive/id/draft-ietf-httpbis-rfc6265bis-20.html#name-dates>
    pub fn parse_date(string: &str) -> Option<OffsetDateTime> {
        let string_in_bytes = string.as_bytes();

        // Helper closures
        let parse_ascii_u8 =
            |bytes: &[u8]| -> Option<u8> { std::str::from_utf8(bytes).ok()?.parse::<u8>().ok() };
        let parse_ascii_i32 =
            |bytes: &[u8]| -> Option<i32> { std::str::from_utf8(bytes).ok()?.parse::<i32>().ok() };

        // Step 1. Using the grammar below, divide the cookie-date into date-tokens.
        // *OCTET
        let any_octets = |input| Ok(("".as_bytes(), input));
        // delimiter = %x09 / %x20-2F / %x3B-40 / %x5B-60 / %x7B-7E
        let delimiter: fn(&[u8]) -> IResult<&[u8], u8> = |input| {
            let (input, bytes) = take(1usize)(input)?;
            if matches!(bytes[0], 0x09 | 0x20..=0x2F | 0x3B..=0x40 | 0x5B..=0x60 | 0x7B..=0x7E) {
                Ok((input, bytes[0]))
            } else {
                Err(nom::Err::Error(nom::error::Error::new(
                    input,
                    nom::error::ErrorKind::Verify,
                )))
            }
        };
        // non-delimiter = %x00-08 / %x0A-1F / DIGIT / ":" / ALPHA / %x7F-FF
        let non_delimiter: fn(&[u8]) -> IResult<&[u8], u8> = |input| {
            let (input, bytes) = take(1usize)(input)?;
            if matches!(bytes[0],
                0x00..=0x08 | 0x0A..=0x1F | b'0'..=b'9' | b':' | b'A'..=b'Z' | b'a'..=b'z' | 0x7F..=0xFF)
            {
                Ok((input, bytes[0]))
            } else {
                Err(nom::Err::Error(nom::error::Error::new(
                    input,
                    nom::error::ErrorKind::Verify,
                )))
            }
        };
        // non-digit = %x00-2F / %x3A-FF
        let non_digit: fn(&[u8]) -> IResult<&[u8], u8> = |input| {
            let (input, bytes) = take(1usize)(input)?;
            if matches!(bytes[0], 0x00..=0x2F | 0x3A..=0xFF) {
                Ok((input, bytes[0]))
            } else {
                Err(nom::Err::Error(nom::error::Error::new(
                    input,
                    nom::error::ErrorKind::Verify,
                )))
            }
        };
        // time-field = 1*2DIGIT
        let time_field =
            |input| take_while_m_n(1, 2, |byte: u8| byte.is_ascii_digit()).parse(input);
        // hms-time = time-field ":" time-field ":" time-field
        let hms_time = |input| {
            (
                time_field,
                preceded(tag(":"), time_field),
                preceded(tag(":"), time_field),
            )
                .parse(input)
        };
        // time = hms-time [ non-digit *OCTET ]
        let time = |input| terminated(hms_time, opt((non_digit, any_octets))).parse(input);
        // year = 2*4DIGIT [ non-digit *OCTET ]
        let year = |input| {
            terminated(
                take_while_m_n(2, 4, |byte: u8| byte.is_ascii_digit()),
                opt((non_digit, any_octets)),
            )
            .parse(input)
        };
        // month = ( "jan" / "feb" / "mar" / "apr" /
        //           "may" / "jun" / "jul" / "aug" /
        //           "sep" / "oct" / "nov" / "dec" ) *OCTET
        let month = |input| {
            terminated(
                alt((
                    value(Month::January, tag_no_case("jan")),
                    value(Month::February, tag_no_case("feb")),
                    value(Month::March, tag_no_case("mar")),
                    value(Month::April, tag_no_case("apr")),
                    value(Month::May, tag_no_case("may")),
                    value(Month::June, tag_no_case("jun")),
                    value(Month::July, tag_no_case("jul")),
                    value(Month::August, tag_no_case("aug")),
                    value(Month::September, tag_no_case("sep")),
                    value(Month::October, tag_no_case("oct")),
                    value(Month::November, tag_no_case("nov")),
                    value(Month::December, tag_no_case("dec")),
                )),
                any_octets,
            )
            .parse(input)
        };
        // day-of-month = 1*2DIGIT [ non-digit *OCTET ]
        let day_of_month = |input| {
            terminated(
                take_while_m_n(1, 2, |byte: u8| byte.is_ascii_digit()),
                opt((non_digit, any_octets)),
            )
            .parse(input)
        };
        // date-token = 1*non-delimiter
        let date_token = |input| recognize(many1(non_delimiter)).parse(input);
        // date-token-list = date-token *( 1*delimiter date-token )
        let date_token_list = |input| separated_list1(delimiter, date_token).parse(input);
        // cookie-date = *delimiter date-token-list *delimiter
        let cookie_date =
            |input| delimited(many0(delimiter), date_token_list, many0(delimiter)).parse(input);

        // Step 2. Process each date-token sequentially in the order the date-tokens appear in the cookie-date:
        let mut time_value: Option<(u8, u8, u8)> = None; // Also represents found-time flag.
        let mut day_of_month_value: Option<u8> = None; // Also represents found-day-of-month flag.
        let mut month_value: Option<Month> = None; // Also represents found-month flag.
        let mut year_value: Option<i32> = None; // Also represents found-year flag.

        let (_, date_tokens) = cookie_date(string_in_bytes).ok()?;
        for date_token in date_tokens {
            // Step 2.1. If the found-time flag is not set and the token matches the time production,
            if time_value.is_none() &&
                let Ok((_, result)) = time(date_token)
            {
                // set the found-time flag and set the hour-value, minute-value, and
                // second-value to the numbers denoted by the digits in the date-token,
                // respectively.
                if let (Some(hour), Some(minute), Some(second)) = (
                    parse_ascii_u8(result.0),
                    parse_ascii_u8(result.1),
                    parse_ascii_u8(result.2),
                ) {
                    time_value = Some((hour, minute, second));
                }
                // Skip the remaining sub-steps and continue to the next date-token.
                continue;
            }

            // Step 2.2. If the found-day-of-month flag is not set and the date-token matches the
            // day-of-month production,
            if day_of_month_value.is_none() &&
                let Ok((_, result)) = day_of_month(date_token)
            {
                // set the found-day-of-month flag and set the day-of-month-value to the number
                // denoted by the date-token.
                day_of_month_value = parse_ascii_u8(result);
                // Skip the remaining sub-steps and continue to the next date-token.
                continue;
            }

            // Step 2.3. If the found-month flag is not set and the date-token matches the month production,
            if month_value.is_none() &&
                let Ok((_, result)) = month(date_token)
            {
                // set the found-month flag and set the month-value to the month denoted by the date-token.
                month_value = Some(result);
                // Skip the remaining sub-steps and continue to the next date-token.
                continue;
            }

            // Step 2.4. If the found-year flag is not set and the date-token matches the year production,
            if year_value.is_none() &&
                let Ok((_, result)) = year(date_token)
            {
                // set the found-year flag and set the year-value to the number denoted by the date-token.
                year_value = parse_ascii_i32(result);
                // Skip the remaining sub-steps and continue to the next date-token.
                continue;
            }
        }

        // Step 3. If the year-value is greater than or equal to 70 and less than or equal to 99,
        // increment the year-value by 1900.
        if let Some(value) = year_value &&
            (70..=99).contains(&value)
        {
            year_value = Some(value + 1900);
        }

        // Step 4. If the year-value is greater than or equal to 0 and less than or equal to 69,
        // increment the year-value by 2000.
        if let Some(value) = year_value &&
            (0..=69).contains(&value)
        {
            year_value = Some(value + 2000);
        }

        // Step 5. Abort these steps and fail to parse the cookie-date if:
        // * at least one of the found-day-of-month, found-month, found-year, or found-time flags is not set,
        if day_of_month_value.is_none() ||
            month_value.is_none() ||
            year_value.is_none() ||
            time_value.is_none()
        {
            return None;
        }
        // * the day-of-month-value is less than 1 or greater than 31,
        if let Some(value) = day_of_month_value &&
            !(1..=31).contains(&value)
        {
            return None;
        }
        // * the year-value is less than 1601,
        if let Some(value) = year_value &&
            value < 1601
        {
            return None;
        }
        // * the hour-value is greater than 23,
        // * the minute-value is greater than 59, or
        // * the second-value is greater than 59.
        if let Some((hour_value, minute_value, second_value)) = time_value &&
            (hour_value > 23 || minute_value > 59 || second_value > 59)
        {
            return None;
        }

        // Step 6. Let the parsed-cookie-date be the date whose day-of-month, month, year, hour,
        // minute, and second (in UTC) are the day-of-month-value, the month-value, the year-value,
        // the hour-value, the minute-value, and the second-value, respectively. If no such date
        // exists, abort these steps and fail to parse the cookie-date.
        let parsed_cookie_date = OffsetDateTime::new_utc(
            Date::from_calendar_date(
                year_value.unwrap(),
                month_value.unwrap(),
                day_of_month_value.unwrap(),
            )
            .ok()?,
            Time::from_hms(
                time_value.unwrap().0,
                time_value.unwrap().1,
                time_value.unwrap().2,
            )
            .ok()?,
        );

        // Step 7. Return the parsed-cookie-date as the result of this algorithm.
        Some(parsed_cookie_date)
    }

    /// Returns true if the slice only contains bytes that are safe to use in cookie strings.
    /// Rejects 0x7f, and values < 0x1f except 0x09
    /// <https://www.ietf.org/archive/id/draft-ietf-httpbis-rfc6265bis-15.html#section-5.6-6>
    pub fn is_valid_name_or_value(bytes: &[u8]) -> bool {
        !bytes
            .iter()
            .any(|c| *c == 0x7f || (*c <= 0x1f && *c != 0x09))
    }
}
