/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]

use std::collections::hash_map::Entry;
use std::fmt::{self, Debug, Display};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use content_security_policy::{self as csp};
use cookie::Cookie;
use crossbeam_channel::{Receiver, Sender, unbounded};
use headers::{ContentType, HeaderMapExt, ReferrerPolicy as ReferrerPolicyHeader};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use hyper_serde::Serde;
use malloc_size_of::malloc_size_of_is_0;
use malloc_size_of_derive::MallocSizeOf;
use mime::Mime;
use parking_lot::RwLock;
use pixels::CorsStatus;
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use profile_traits::mem::ReportsChan;
use request::RequestId;
use rustc_hash::FxHashMap;
use rustls::{CipherSuite, NamedGroup, ProtocolVersion};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{
    self, CallbackSetter, GenericCallback, GenericOneshotSender, GenericReceiver, GenericSend,
    GenericSender, SendResult,
};
use servo_base::id::{PipelineId, ServiceWorkerRegistrationId};
use servo_url::{ImmutableOrigin, ServoUrl};
use uuid::Uuid;

use crate::response::RedirectTaint;

/// Identifies a pending asynchronous cookie operation initiated by the embedder.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct CookieOperationId(pub u64);

use crate::fetch::headers::determine_nosniff;
use crate::filemanager_thread::FileManagerThreadMsg;
use crate::http_status::HttpStatus;
use crate::mime_classifier::{ApacheBugFlag, MimeClassifier};
use crate::request::{Request, RequestBuilder};
use crate::response::Response;

pub mod blob_url_store;
pub mod fetch;
pub mod filemanager_thread;
pub mod http_status;
pub mod image_cache;
pub mod mime_classifier;
pub mod policy_container;
pub mod pub_domains;
pub mod quality;
pub mod request;
pub(crate) mod resource_fetch_timing;
pub mod response;
pub mod service_worker;
pub use resource_fetch_timing::{
    ConnectionTimingInfo, RedirectEndValue, RedirectStartValue, ResourceAttribute,
    ResourceFetchTiming, ResourceFetchTimingContainer, ResourceTimeValue, ResourceTimingType,
};

/// <https://fetch.spec.whatwg.org/#document-accept-header-value>
pub const DOCUMENT_ACCEPT_HEADER_VALUE: HeaderValue =
    HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8");

/// A loading context, for context-specific sniffing, as defined in
/// <https://mimesniff.spec.whatwg.org/#context-specific-sniffing>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum LoadContext {
    Browsing,
    Image,
    AudioVideo,
    Plugin,
    Style,
    Script,
    Font,
    TextTrack,
    CacheManifest,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CustomResponse {
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub headers: HeaderMap,
    #[serde(
        deserialize_with = "::hyper_serde::deserialize",
        serialize_with = "::hyper_serde::serialize"
    )]
    pub raw_status: (StatusCode, String),
    pub body: Vec<u8>,
}

impl CustomResponse {
    pub fn new(
        headers: HeaderMap,
        raw_status: (StatusCode, String),
        body: Vec<u8>,
    ) -> CustomResponse {
        CustomResponse {
            headers,
            raw_status,
            body,
        }
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CustomResponseMediator {
    pub response_chan: GenericCallback<Option<CustomResponse>>,
    pub load_url: ServoUrl,
}

/// [Policies](https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-states)
/// for providing a referrer header for a request
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum ReferrerPolicy {
    /// ""
    EmptyString,
    /// "no-referrer"
    NoReferrer,
    /// "no-referrer-when-downgrade"
    NoReferrerWhenDowngrade,
    /// "origin"
    Origin,
    /// "same-origin"
    SameOrigin,
    /// "origin-when-cross-origin"
    OriginWhenCrossOrigin,
    /// "unsafe-url"
    UnsafeUrl,
    /// "strict-origin"
    StrictOrigin,
    /// "strict-origin-when-cross-origin"
    #[default]
    StrictOriginWhenCrossOrigin,
}

impl ReferrerPolicy {
    /// <https://html.spec.whatwg.org/multipage/#meta-referrer>
    pub fn from_with_legacy(value: &str) -> Self {
        // Step 5. If value is one of the values given in the first column of the following table,
        // then set value to the value given in the second column:
        if value.eq_ignore_ascii_case("never") {
            ReferrerPolicy::NoReferrer
        } else if value.eq_ignore_ascii_case("default") {
            ReferrerPolicy::StrictOriginWhenCrossOrigin
        } else if value.eq_ignore_ascii_case("always") {
            ReferrerPolicy::UnsafeUrl
        } else if value.eq_ignore_ascii_case("origin-when-crossorigin") {
            ReferrerPolicy::OriginWhenCrossOrigin
        } else {
            ReferrerPolicy::from(value)
        }
    }

    /// <https://w3c.github.io/webappsec-referrer-policy/#parse-referrer-policy-from-header>
    pub fn parse_header_for_response(headers: &Option<Serde<HeaderMap>>) -> Self {
        // Step 4. Return policy.
        headers
            .as_ref()
            // Step 1. Let policy-tokens be the result of extracting header list values given `Referrer-Policy` and response’s header list.
            .and_then(|headers| headers.typed_get::<ReferrerPolicyHeader>())
            // Step 2-3.
            .into()
    }
}

impl From<&str> for ReferrerPolicy {
    /// <https://html.spec.whatwg.org/multipage/#referrer-policy-attribute>
    fn from(value: &str) -> Self {
        if value.eq_ignore_ascii_case("no-referrer") {
            ReferrerPolicy::NoReferrer
        } else if value.eq_ignore_ascii_case("no-referrer-when-downgrade") {
            ReferrerPolicy::NoReferrerWhenDowngrade
        } else if value.eq_ignore_ascii_case("origin") {
            ReferrerPolicy::Origin
        } else if value.eq_ignore_ascii_case("same-origin") {
            ReferrerPolicy::SameOrigin
        } else if value.eq_ignore_ascii_case("strict-origin") {
            ReferrerPolicy::StrictOrigin
        } else if value.eq_ignore_ascii_case("strict-origin-when-cross-origin") {
            ReferrerPolicy::StrictOriginWhenCrossOrigin
        } else if value.eq_ignore_ascii_case("origin-when-cross-origin") {
            ReferrerPolicy::OriginWhenCrossOrigin
        } else if value.eq_ignore_ascii_case("unsafe-url") {
            ReferrerPolicy::UnsafeUrl
        } else {
            ReferrerPolicy::EmptyString
        }
    }
}

impl Display for ReferrerPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let string = match self {
            ReferrerPolicy::EmptyString => "",
            ReferrerPolicy::NoReferrer => "no-referrer",
            ReferrerPolicy::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
            ReferrerPolicy::Origin => "origin",
            ReferrerPolicy::SameOrigin => "same-origin",
            ReferrerPolicy::OriginWhenCrossOrigin => "origin-when-cross-origin",
            ReferrerPolicy::UnsafeUrl => "unsafe-url",
            ReferrerPolicy::StrictOrigin => "strict-origin",
            ReferrerPolicy::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
        };
        write!(formatter, "{string}")
    }
}

/// <https://w3c.github.io/webappsec-referrer-policy/#parse-referrer-policy-from-header>
impl From<Option<ReferrerPolicyHeader>> for ReferrerPolicy {
    fn from(header: Option<ReferrerPolicyHeader>) -> Self {
        // Step 2. Let policy be the empty string.
        // Step 3. For each token in policy-tokens, if token is a referrer policy and token is not the empty string, then set policy to token.
        header.map_or(ReferrerPolicy::EmptyString, |policy| match policy {
            ReferrerPolicyHeader::NO_REFERRER => ReferrerPolicy::NoReferrer,
            ReferrerPolicyHeader::NO_REFERRER_WHEN_DOWNGRADE => {
                ReferrerPolicy::NoReferrerWhenDowngrade
            },
            ReferrerPolicyHeader::SAME_ORIGIN => ReferrerPolicy::SameOrigin,
            ReferrerPolicyHeader::ORIGIN => ReferrerPolicy::Origin,
            ReferrerPolicyHeader::ORIGIN_WHEN_CROSS_ORIGIN => ReferrerPolicy::OriginWhenCrossOrigin,
            ReferrerPolicyHeader::UNSAFE_URL => ReferrerPolicy::UnsafeUrl,
            ReferrerPolicyHeader::STRICT_ORIGIN => ReferrerPolicy::StrictOrigin,
            ReferrerPolicyHeader::STRICT_ORIGIN_WHEN_CROSS_ORIGIN => {
                ReferrerPolicy::StrictOriginWhenCrossOrigin
            },
        })
    }
}

impl From<ReferrerPolicy> for ReferrerPolicyHeader {
    fn from(referrer_policy: ReferrerPolicy) -> Self {
        match referrer_policy {
            ReferrerPolicy::NoReferrer => ReferrerPolicyHeader::NO_REFERRER,
            ReferrerPolicy::NoReferrerWhenDowngrade => {
                ReferrerPolicyHeader::NO_REFERRER_WHEN_DOWNGRADE
            },
            ReferrerPolicy::SameOrigin => ReferrerPolicyHeader::SAME_ORIGIN,
            ReferrerPolicy::Origin => ReferrerPolicyHeader::ORIGIN,
            ReferrerPolicy::OriginWhenCrossOrigin => ReferrerPolicyHeader::ORIGIN_WHEN_CROSS_ORIGIN,
            ReferrerPolicy::UnsafeUrl => ReferrerPolicyHeader::UNSAFE_URL,
            ReferrerPolicy::StrictOrigin => ReferrerPolicyHeader::STRICT_ORIGIN,
            ReferrerPolicy::EmptyString | ReferrerPolicy::StrictOriginWhenCrossOrigin => {
                ReferrerPolicyHeader::STRICT_ORIGIN_WHEN_CROSS_ORIGIN
            },
        }
    }
}

// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Debug, Deserialize, Serialize)]
pub enum FetchResponseMsg {
    // todo: should have fields for transmitted/total bytes
    ProcessRequestBody(RequestId),
    // todo: send more info about the response (or perhaps the entire Response)
    ProcessResponse(RequestId, Result<FetchMetadata, NetworkError>),
    ProcessResponseChunk(RequestId, Bytes),
    ProcessResponseEOF(RequestId, Result<(), NetworkError>, ResourceFetchTiming),
    ProcessCspViolations(RequestId, Vec<csp::Violation>),
    ProcessContentLength(RequestId, usize),
}

impl FetchResponseMsg {
    /// Wait for the next response or for the synchronous caller to shut down.
    pub fn recv_or_cancel<T>(
        responses: &generic_channel::RoutedReceiver<Self>,
        shutdown: &Receiver<T>,
        network: &CoreResourceThread,
        request_id: RequestId,
    ) -> Result<Self, NetworkError> {
        crossbeam_channel::select_biased! {
            recv(shutdown) -> _ => {
                let _ = network.send(CoreResourceMsg::Cancel(vec![request_id]));
                Err(NetworkError::LoadCancelled)
            },
            recv(responses) -> response => {
                response.ok().and_then(Result::ok).ok_or(NetworkError::ConnectionFailure)
            },
        }
    }

    pub fn request_id(&self) -> RequestId {
        match self {
            FetchResponseMsg::ProcessRequestBody(id)
            | FetchResponseMsg::ProcessResponse(id, ..)
            | FetchResponseMsg::ProcessResponseChunk(id, ..)
            | FetchResponseMsg::ProcessResponseEOF(id, ..)
            | FetchResponseMsg::ProcessCspViolations(id, ..)
            | FetchResponseMsg::ProcessContentLength(id, _) => *id,
        }
    }
}

/// Resolves once the browser has assigned a recipient for a navigation response.
pub type NavigationBinding<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;

pub trait FetchTaskTarget {
    fn bind_navigation(
        &mut self,
        _request: &Request,
        _response: &Response,
    ) -> Option<NavigationBinding<'_>> {
        None
    }

    fn navigation_observer(&self) -> Option<&NavigationObserver> {
        None
    }

    /// <https://fetch.spec.whatwg.org/#process-request-body>
    ///
    /// Fired when a chunk of the request body is transmitted
    fn process_request_body(&mut self, request: &Request);

    /// <https://fetch.spec.whatwg.org/#process-response>
    ///
    /// Fired when headers are received
    fn process_response(&mut self, request: &Request, response: &Response);

    /// Fired when a chunk of response content is received
    fn process_response_chunk(&mut self, request: &Request, chunk: bytes::Bytes);

    /// <https://fetch.spec.whatwg.org/#process-response-end-of-file>
    ///
    /// Fired when the response is fully fetched
    fn process_response_eof(&mut self, request: &Request, response: &Response);

    fn process_csp_violations(&mut self, request: &Request, violations: Vec<csp::Violation>);

    /// Tell the listener that have a hint of how long the content is. This will be sent at most once.
    fn process_response_length_hint(&mut self, request_id: &Request, length: usize);

    /// Servo internal. Called at most once per HTTP response when backpressure has been requested.
    /// Returning true here means that this target takes responsibility for requesting more bytes.
    /// Returning false will automatically request all bytes until a new limit is requested.
    ///
    /// Returning true and failing to request more bytes may result in a deadlock.
    fn accept_backpressure(&mut self) -> bool {
        false
    }
}

/// <https://fetch.spec.whatwg.org/#concept-filtered-response>
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExposedMetadata {
    pub final_url: ServoUrl,
    pub headers: Serde<HeaderMap>,
    pub status: HttpStatus,
    pub redirected: bool,
}

impl From<Metadata> for ExposedMetadata {
    fn from(value: Metadata) -> Self {
        ExposedMetadata {
            final_url: value.final_url,
            headers: value.headers.unwrap_or_else(|| Serde(HeaderMap::new())),
            status: value.status,
            redirected: value.redirected,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum FilteredMetadata {
    Basic(ExposedMetadata),
    Cors(ExposedMetadata),
    Opaque,
    OpaqueRedirect(ServoUrl),
}

impl From<FetchMetadata> for Metadata {
    fn from(value: FetchMetadata) -> Self {
        match value {
            FetchMetadata::Unfiltered(metadata) => metadata,
            FetchMetadata::Filtered {
                filtered: _,
                unsafe_,
            } => unsafe_,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum FetchMetadata {
    Unfiltered(Metadata),
    Filtered {
        filtered: FilteredMetadata,
        unsafe_: Metadata,
    },
}

impl FetchMetadata {
    pub fn metadata(&self) -> &Metadata {
        match self {
            Self::Unfiltered(metadata) => metadata,
            Self::Filtered { unsafe_, .. } => unsafe_,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#cors-cross-origin>
    pub fn cors_status(&self) -> CorsStatus {
        if let Self::Filtered { filtered, .. } = self {
            match filtered {
                FilteredMetadata::Basic(_) | FilteredMetadata::Cors(_) => CorsStatus::Safe,
                FilteredMetadata::Opaque | FilteredMetadata::OpaqueRedirect(_) => {
                    CorsStatus::Unsafe
                },
            }
        } else {
            CorsStatus::Safe
        }
    }
}

/// Browser-owned destination for the response and frame policy inputs for this navigation.
#[derive(Debug, Deserialize, Serialize)]
pub struct NavigationObserver {
    pub sender: GenericSender<NavigationResponse>,
    pub handoff: Option<NavigationHandoff>,
    pub ancestors: Vec<servo_url::ImmutableOrigin>,
    pub target_sandbox_flags: csp::sandboxing_directive::SandboxingFlagSet,
}

impl NavigationObserver {
    /// HTML navigation rejects an enforced opener policy on a sandboxed top-level response.
    pub fn blocks_sandboxed_opener_policy(&self, request: &Request, response: &Response) -> bool {
        if request
            .client
            .as_ref()
            .is_some_and(|client| client.is_nested_browsing_context)
        {
            return false;
        }
        let url = request.current_url();
        let headers = &response.actual_response().headers;
        if !headers.contains_key("cross-origin-opener-policy")
            || OpenerPolicy::from_headers(Some(headers), &url) == OpenerPolicy::UnsafeNone
        {
            return false;
        }
        !self.target_sandbox_flags.is_empty()
            || !policy_container::response_sandboxing_flags(
                policy_container::parse_csp_list_from_metadata(Some(headers)).as_ref(),
            )
            .is_empty()
    }
}

/// Only the browser holds the selector. Framing reports can precede final response headers.
#[derive(Debug, Deserialize, Serialize)]
pub struct NavigationHandoff {
    pub select: GenericCallback<NavigationReady>,
    #[serde(skip)]
    early_violations: Vec<csp::Violation>,
}

impl NavigationHandoff {
    pub fn new(select: GenericCallback<NavigationReady>) -> Self {
        Self {
            select,
            early_violations: vec![],
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NavigationReady {
    pub opener_policy: NavigationOpenerPolicy,
    pub url: ServoUrl,
    pub isolate: bool,
    pub bind: GenericCallback<GenericCallback<FetchResponseMsg>>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct NavigationOpenerPolicy {
    pub redirects: Vec<(ImmutableOrigin, OpenerPolicy)>,
    pub final_policy: OpenerPolicy,
}

impl NavigationOpenerPolicy {
    pub fn requires_switch<'a>(
        &'a self,
        mut policy: OpenerPolicy,
        mut origin: Option<&'a ImmutableOrigin>,
        destination: Option<&ImmutableOrigin>,
        initial_blank: bool,
    ) -> bool {
        for (next_origin, next_policy) in &self.redirects {
            if policy.requires_switch(*next_policy, origin == Some(next_origin), initial_blank) {
                return true;
            }
            policy = *next_policy;
            origin = Some(next_origin);
        }
        policy.requires_switch(
            self.final_policy,
            origin.is_some() && origin == destination,
            initial_blank,
        )
    }
}

/// Enforced opener policy obtained from the trusted navigation response.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum OpenerPolicy {
    #[default]
    UnsafeNone,
    SameOrigin,
    SameOriginPlusCoep,
    SameOriginAllowPopups,
    NoopenerAllowPopups,
}

impl OpenerPolicy {
    pub fn from_headers(headers: Option<&HeaderMap>, url: &ServoUrl) -> Self {
        if !url.is_potentially_trustworthy() {
            return Self::UnsafeNone;
        }
        let token = |field: &'static str| {
            let mut values = headers?.get_all(field).iter();
            let value = values.next()?;
            if values.next().is_some() {
                return None;
            }
            match sfv::Parser::new(value.as_bytes())
                .parse::<sfv::Item>()
                .ok()?
                .bare_item
            {
                sfv::BareItem::Token(token) => Some(token),
                _ => None,
            }
        };
        match token("cross-origin-opener-policy")
            .as_ref()
            .map(|value| value.as_str())
        {
            Some("same-origin") => {
                match token("cross-origin-embedder-policy")
                    .as_ref()
                    .map(|value| value.as_str())
                {
                    Some("require-corp" | "credentialless") => Self::SameOriginPlusCoep,
                    _ => Self::SameOrigin,
                }
            },
            Some("same-origin-allow-popups") => Self::SameOriginAllowPopups,
            Some("noopener-allow-popups") => Self::NoopenerAllowPopups,
            _ => Self::UnsafeNone,
        }
    }

    /// HTML's check if COOP values require a browsing context group switch.
    pub fn requires_switch(self, next: Self, same_origin: bool, initial_blank: bool) -> bool {
        if initial_blank {
            if next == Self::NoopenerAllowPopups {
                return true;
            }
            if matches!(
                self,
                Self::SameOriginAllowPopups | Self::NoopenerAllowPopups
            ) && next == Self::UnsafeNone
            {
                return false;
            }
        }
        self != next || (self != Self::UnsafeNone && !same_origin)
    }
}

#[test]
fn enforced_opener_policy_header_and_group_matching() {
    use OpenerPolicy::*;
    let https = ServoUrl::parse("https://example.org").unwrap();
    let http = ServoUrl::parse("http://example.org").unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "cross-origin-opener-policy-report-only",
        "same-origin".parse().unwrap(),
    );
    assert_eq!(
        OpenerPolicy::from_headers(Some(&headers), &https),
        UnsafeNone
    );
    for (field, expected) in [
        ("same-origin; report-to=reports", SameOrigin),
        ("same-origin-allow-popups", SameOriginAllowPopups),
        ("noopener-allow-popups", NoopenerAllowPopups),
        ("unknown", UnsafeNone),
        ("\"same-origin\"", UnsafeNone),
        ("same-origin, unsafe-none", UnsafeNone),
    ] {
        headers.insert("cross-origin-opener-policy", field.parse().unwrap());
        assert_eq!(OpenerPolicy::from_headers(Some(&headers), &https), expected);
    }
    headers.insert("cross-origin-opener-policy", "same-origin".parse().unwrap());
    headers.insert(
        "cross-origin-embedder-policy",
        "require-corp".parse().unwrap(),
    );
    assert_eq!(
        OpenerPolicy::from_headers(Some(&headers), &https),
        SameOriginPlusCoep
    );
    assert_eq!(
        OpenerPolicy::from_headers(Some(&headers), &http),
        UnsafeNone
    );
    headers.append("cross-origin-opener-policy", "same-origin".parse().unwrap());
    assert_eq!(
        OpenerPolicy::from_headers(Some(&headers), &https),
        UnsafeNone
    );
    assert!(!UnsafeNone.requires_switch(UnsafeNone, false, false));
    assert!(!SameOrigin.requires_switch(SameOrigin, true, false));
    assert!(SameOrigin.requires_switch(SameOrigin, false, false));
    assert!(SameOrigin.requires_switch(SameOriginPlusCoep, true, false));
    assert!(!SameOriginAllowPopups.requires_switch(UnsafeNone, false, true));
    assert!(SameOriginAllowPopups.requires_switch(UnsafeNone, false, false));
    assert!(NoopenerAllowPopups.requires_switch(NoopenerAllowPopups, true, true));
}

/// Camera and microphone policy for the top-level response that committed.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct CapturePolicy {
    pub camera: bool,
    pub microphone: bool,
}

impl CapturePolicy {
    fn from_headers(headers: Option<&HeaderMap>, url: &ServoUrl) -> Self {
        let mut policy = Self {
            camera: true,
            microphone: true,
        };
        let Some(headers) = headers else {
            return policy;
        };
        for field in headers.get_all("permissions-policy") {
            let Ok(dictionary) = sfv::Parser::new(field.as_bytes()).parse::<sfv::Dictionary>()
            else {
                return Self::default();
            };
            let allows = |key: &str| match dictionary.get(key) {
                None => true,
                Some(sfv::ListEntry::Item(item)) => capture_policy_item(&item.bare_item, url),
                Some(sfv::ListEntry::InnerList(list)) => list
                    .items
                    .iter()
                    .any(|item| capture_policy_item(&item.bare_item, url)),
            };
            policy.camera &= allows("camera");
            policy.microphone &= allows("microphone");
        }
        policy
    }

    pub fn allows(self, inputs: embedder_traits::CaptureInputs) -> bool {
        match inputs {
            embedder_traits::CaptureInputs::Audio => self.microphone,
            embedder_traits::CaptureInputs::Video => self.camera,
            embedder_traits::CaptureInputs::AudioVideo => self.camera && self.microphone,
        }
    }
}

fn capture_policy_item(item: &sfv::BareItem, url: &ServoUrl) -> bool {
    match item {
        sfv::BareItem::Token(token) => matches!(token.as_str(), "self" | "*"),
        sfv::BareItem::String(value) => {
            let Ok(allowed) = url::Url::parse(value.as_str()) else {
                return false;
            };
            if allowed.path() != "/"
                || allowed.query().is_some()
                || allowed.fragment().is_some()
                || !allowed.username().is_empty()
                || allowed.password().is_some()
                || allowed.scheme() != url.scheme()
                || allowed.port_or_known_default() != url.as_url().port_or_known_default()
            {
                return false;
            }
            if let Some(suffix) = allowed.host_str().and_then(|host| host.strip_prefix("*.")) {
                url.as_url()
                    .domain()
                    .and_then(|host| host.strip_suffix(suffix))
                    .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)
            } else {
                allowed.origin() == url.as_url().origin()
            }
        },
        _ => false,
    }
}

#[test]
fn capture_permissions_follow_the_committed_response() {
    use embedder_traits::CaptureInputs;
    let origin = ServoUrl::parse("https://room.example.test/page").unwrap();
    for (value, camera, microphone) in [
        ("camera=(), microphone=(self)", false, true),
        ("camera=*, microphone=()", true, false),
        (
            r#"camera=("https://room.example.test"), microphone=("https://other.example.test")"#,
            true,
            false,
        ),
        (
            r#"camera=("https://*.example.test"), microphone=("http://room.example.test")"#,
            true,
            false,
        ),
        ("geolocation=()", true, true),
        ("camera=( ", false, false),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert("permissions-policy", value.parse().unwrap());
        let policy = CapturePolicy::from_headers(Some(&headers), &origin);
        assert_eq!(policy.allows(CaptureInputs::Video), camera);
        assert_eq!(policy.allows(CaptureInputs::Audio), microphone);
        assert_eq!(
            policy.allows(CaptureInputs::AudioVideo),
            camera && microphone
        );
    }
}

/// Final response observed on the browser-initiated navigation fetch.
#[derive(Debug, Deserialize, Serialize)]
pub struct NavigationResponse {
    pub cross_site_for_cookies: bool,
    #[serde(default)]
    pub redirected: bool,
    pub url: ServoUrl,
    pub origin_sandboxed: bool,
    #[serde(default)]
    pub capture_policy: CapturePolicy,
    #[serde(default = "policy_container::PermissionsPolicy::deny_all")]
    pub permissions_policy: policy_container::PermissionsPolicy,
    /// Browser-parsed response CSP list for the committed document.
    #[serde(default)]
    pub csp_list: Option<content_security_policy::CspList>,
    /// Browser-parsed response Referrer-Policy for the committed document.
    #[serde(default)]
    pub referrer_policy: ReferrerPolicy,
}

impl NavigationResponse {
    pub fn from_metadata(request: &Request, metadata: &FetchMetadata) -> Option<Self> {
        let meta = metadata.metadata();
        if request.mode != request::RequestMode::Navigate
            || request.current_url() != meta.final_url
            || (!matches!(meta.final_url.scheme(), "http" | "https")
                && (request.url() != meta.final_url || !meta.status.is_success()))
            || !meta.status.in_range(200..=599)
            || meta.status.in_range(204..=205)
            || matches!(
                metadata,
                FetchMetadata::Filtered {
                    filtered: FilteredMetadata::Opaque | FilteredMetadata::OpaqueRedirect(_),
                    ..
                }
            )
        {
            return None;
        }
        let flags = policy_container::response_sandboxing_flags(
            policy_container::parse_csp_list_from_metadata(meta.headers.as_deref()).as_ref(),
        );
        Some(Self {
            url: meta.final_url.clone(),
            cross_site_for_cookies: request.crosses_cookie_site(request.navigation_cookie_site.as_ref()),
            redirected: request.url_list.len() > 1 || meta.redirected,
            capture_policy: CapturePolicy::from_headers(meta.headers.as_deref(), &meta.final_url),
            permissions_policy: policy_container::PermissionsPolicy::from_headers(
                meta.headers.as_deref(),
                &meta.final_url,
            ),
            csp_list: policy_container::parse_csp_list_from_metadata(meta.headers.as_deref()),
            referrer_policy: ReferrerPolicy::parse_header_for_response(&meta.headers),
            origin_sandboxed: flags.contains(csp::sandboxing_directive::SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG),
        })
    }
}

pub struct ChannelFetchTaskTarget {
    pub sender: GenericCallback<FetchResponseMsg>,
    pub navigation_result: Option<NavigationObserver>,
    pub expect_backpressure: bool,
}

impl FetchTaskTarget for ChannelFetchTaskTarget {
    fn navigation_observer(&self) -> Option<&NavigationObserver> {
        self.navigation_result.as_ref()
    }

    fn bind_navigation(
        &mut self,
        request: &Request,
        response: &Response,
    ) -> Option<NavigationBinding<'_>> {
        let handoff = self.navigation_result.as_mut()?.handoff.take()?;
        let id = request.id;
        // Route all HTTP statuses, including non-document responses, by the final URL.
        // A synthetic or inconsistent response never shares a site's existing event loop.
        let (url, isolate) = response.metadata().as_ref().map_or_else(
            |_| (request.current_url(), true),
            |metadata| {
                let meta = metadata.metadata();
                let flags = policy_container::response_sandboxing_flags(
                    policy_container::parse_csp_list_from_metadata(meta.headers.as_deref()).as_ref(),
                );
                let isolate = matches!(
                    metadata,
                    FetchMetadata::Filtered {
                        filtered: FilteredMetadata::Opaque | FilteredMetadata::OpaqueRedirect(_),
                        ..
                    }
                ) || meta.final_url != request.current_url()
                    || !(matches!(meta.final_url.scheme(), "http" | "https")
                        || (meta.final_url.scheme() == "blob" && request.url_list.len() == 1
                            && meta.status.is_success() && request.current_url_with_blob_claim().token()
                                .is_some_and(|claim| claim.origin.is_tuple() && claim.origin == meta.final_url.origin())))
                    || flags.contains(csp::sandboxing_directive::SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG);
                (meta.final_url.clone(), isolate)
            },
        );
        let opener_policy = response
            .metadata()
            .ok()
            .and_then(|metadata| {
                let meta = metadata.metadata();
                (meta.status.in_range(200..=599)
                    && !meta.status.in_range(204..=205)
                    && meta.final_url == request.current_url())
                .then(|| OpenerPolicy::from_headers(meta.headers.as_deref(), &meta.final_url))
            })
            .unwrap_or_default();
        let opener_policy = NavigationOpenerPolicy {
            redirects: request.opener_redirects.clone(),
            final_policy: opener_policy,
        };
        Some(Box::pin(async move {
            let (reply, receiver) = tokio::sync::oneshot::channel();
            let mut reply = Some(reply);
            let Ok(bind) = GenericCallback::new(move |destination| {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(destination);
                }
            }) else {
                return false;
            };
            if handoff
                .select
                .send(NavigationReady {
                    opener_policy,
                    url,
                    isolate,
                    bind,
                })
                .is_err()
            {
                return false;
            }
            let Ok(Ok(sender)) = receiver.await else {
                return false;
            };
            self.sender = sender;
            if !handoff.early_violations.is_empty() {
                let _ = self.sender.send(FetchResponseMsg::ProcessCspViolations(
                    id,
                    handoff.early_violations,
                ));
            }
            true
        }))
    }

    fn process_request_body(&mut self, request: &Request) {
        let _ = self
            .sender
            .send(FetchResponseMsg::ProcessRequestBody(request.id));
    }

    fn process_response(&mut self, request: &Request, response: &Response) {
        let metadata = response.metadata();
        // Publish the independent observation before the renderer can commit the document.
        if let Some(observer) = self.navigation_result.take()
            && let Ok(metadata) = &metadata
            && let Some(result) = NavigationResponse::from_metadata(request, metadata)
        {
            let _ = observer.sender.send(result);
        }
        let _ = self
            .sender
            .send(FetchResponseMsg::ProcessResponse(request.id, metadata));
    }

    fn process_response_chunk(&mut self, request: &Request, chunk: bytes::Bytes) {
        let _ = self
            .sender
            .send(FetchResponseMsg::ProcessResponseChunk(request.id, chunk));
    }

    fn process_response_eof(&mut self, request: &Request, response: &Response) {
        let result = response
            .get_network_error()
            .map_or_else(|| Ok(()), |network_error| Err(network_error.clone()));
        let timing = response.get_resource_timing().inner().clone();

        let _ = self.sender.send(FetchResponseMsg::ProcessResponseEOF(
            request.id, result, timing,
        ));
    }

    fn process_csp_violations(&mut self, request: &Request, violations: Vec<csp::Violation>) {
        if let Some(handoff) = self
            .navigation_result
            .as_mut()
            .and_then(|observer| observer.handoff.as_mut())
        {
            handoff.early_violations.extend(violations);
            return;
        }
        let _ = self.sender.send(FetchResponseMsg::ProcessCspViolations(
            request.id, violations,
        ));
    }

    fn process_response_length_hint(&mut self, request: &Request, length: usize) {
        let _ = self
            .sender
            .send(FetchResponseMsg::ProcessContentLength(request.id, length));
    }

    fn accept_backpressure(&mut self) -> bool {
        self.expect_backpressure
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsSecurityState {
    /// The connection used to fetch this resource was not secure.
    #[default]
    Insecure,
    /// This resource was transferred over a connection that used weak encryption.
    Weak,
    /// A security error prevented the resource from being loaded.
    Broken,
    /// The connection used to fetch this resource was secure.
    Secure,
}

impl Display for TlsSecurityState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            TlsSecurityState::Insecure => "insecure",
            TlsSecurityState::Weak => "weak",
            TlsSecurityState::Broken => "broken",
            TlsSecurityState::Secure => "secure",
        };
        f.write_str(text)
    }
}

mod tls_code {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<T: Clone + Into<u16>, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(value.clone().into())
    }

    pub(super) fn deserialize<'de, T: From<u16>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        u16::deserialize(deserializer).map(T::from)
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ServoProtocolVersion(#[serde(with = "tls_code")] pub ProtocolVersion);

impl malloc_size_of::MallocSizeOf for ServoProtocolVersion {
    fn size_of(&self, _: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        0
    }
}

impl std::fmt::Debug for ServoProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            ProtocolVersion::SSLv2 => write!(f, "SSL 2.0"),
            ProtocolVersion::SSLv3 => write!(f, "SSL 3.0"),
            ProtocolVersion::TLSv1_0 => write!(f, "TLS 1.0"),
            ProtocolVersion::TLSv1_1 => write!(f, "TLS 1.1"),
            ProtocolVersion::TLSv1_2 => write!(f, "TLS 1.2"),
            ProtocolVersion::TLSv1_3 => write!(f, "TLS 1.3"),
            ProtocolVersion::DTLSv1_0 => write!(f, "DTLS 1.0"),
            ProtocolVersion::DTLSv1_2 => write!(f, "DTLS 1.2"),
            ProtocolVersion::DTLSv1_3 => write!(f, "DTLS 1.3"),
            ProtocolVersion::Unknown(value) => write!(f, "Unknown ({value})"),
            _ => write!(f, "Not yet implemented"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ServoCipherSuite(#[serde(with = "tls_code")] pub CipherSuite);

impl malloc_size_of::MallocSizeOf for ServoCipherSuite {
    fn size_of(&self, _: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        0
    }
}

impl std::fmt::Debug for ServoCipherSuite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct ServoNamedGroup(#[serde(with = "tls_code")] pub NamedGroup);

impl malloc_size_of::MallocSizeOf for ServoNamedGroup {
    fn size_of(&self, _: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        0
    }
}

impl std::fmt::Debug for ServoNamedGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct TlsSecurityInfo {
    // "insecure", "weak", "broken", "secure".
    #[serde(default)]
    pub state: TlsSecurityState,
    // Reasons explaining why the negotiated parameters are considered weak.
    pub weakness_reasons: Vec<String>,
    // Negotiated TLS protocol version (e.g. "TLS 1.3").
    pub protocol_version: Option<ServoProtocolVersion>,
    // Negotiated cipher suite identifier.
    pub cipher_suite: Option<ServoCipherSuite>,
    // Negotiated key exchange group.
    pub kea_group_name: Option<ServoNamedGroup>,
    // Signature scheme used for certificate verification.
    pub signature_scheme_name: Option<String>,
    // Negotiated ALPN protocol (e.g. "h2" for HTTP/2, "http/1.1" for HTTP/1.1).
    pub alpn_protocol: Option<String>,
    // Server certificate chain encoded as DER bytes, leaf first.
    pub certificate_chain_der: Vec<Vec<u8>>,
    // Certificate Transparency status, if provided.
    pub certificate_transparency: Option<String>,
    // HTTP Strict Transport Security flag.
    pub hsts: bool,
    // HTTP Public Key Pinning flag (always false, kept for parity).
    pub hpkp: bool,
    // Encrypted Client Hello usage flag.
    pub used_ech: bool,
    // Delegated credentials usage flag.
    pub used_delegated_credentials: bool,
    // OCSP stapling usage flag.
    pub used_ocsp: bool,
    // Private DNS usage flag.
    pub used_private_dns: bool,
}

impl FetchTaskTarget for ProfileGenericCallback<WebSocketNetworkEvent> {
    fn process_request_body(&mut self, _: &Request) {}
    fn process_response(&mut self, _: &Request, response: &Response) {
        if response.is_network_error() {
            let _ = self.send(WebSocketNetworkEvent::Fail);
        }
    }
    fn process_response_chunk(&mut self, _: &Request, _: bytes::Bytes) {}
    fn process_response_eof(&mut self, _: &Request, _: &Response) {}
    fn process_csp_violations(&mut self, _: &Request, violations: Vec<csp::Violation>) {
        let _ = self.send(WebSocketNetworkEvent::ReportCSPViolations(violations));
    }
    fn process_response_length_hint(&mut self, _: &Request, _: usize) {}
}

/// A fetch task that discards all data it's sent,
/// useful when speculatively prefetching data that we don't need right
/// now, but might need in the future.
pub struct DiscardFetch;

impl FetchTaskTarget for DiscardFetch {
    fn process_request_body(&mut self, _: &Request) {}
    fn process_response(&mut self, _: &Request, _: &Response) {}
    fn process_response_chunk(&mut self, _: &Request, _: bytes::Bytes) {}
    fn process_response_eof(&mut self, _: &Request, _: &Response) {}
    fn process_csp_violations(&mut self, _: &Request, _: Vec<csp::Violation>) {}
    fn process_response_length_hint(&mut self, _: &Request, _: usize) {}
}

/// Handle to an async runtime,
/// only used to shut it down for now.
pub trait AsyncRuntime: Send {
    fn shutdown(&mut self);
}

/// Handle to a resource thread
pub type CoreResourceThread = GenericSender<CoreResourceMsg>;

// FIXME: Originally we will construct an Arc<ResourceThread> from ResourceThread
// in script_thread to avoid some performance pitfall. Now we decide to deal with
// the "Arc" hack implicitly in future.
// See discussion: http://logs.glob.uno/?c=mozilla%23servo&s=16+May+2016&e=16+May+2016#c430412
// See also: https://github.com/servo/servo/blob/735480/components/script/script_thread.rs#L313
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ResourceThreads {
    pub core_thread: CoreResourceThread,
    #[serde(default)]
    pub worker_token: Option<request::NetworkWorkerToken>,
}

/// The network thread assigns privileges to the receiving port. Only the content
/// endpoint may be passed to documents and workers.
#[derive(Clone)]
pub struct BrowserResourceThreads {
    pub browser: ResourceThreads,
    pub content: ResourceThreads,
}

/// The browser could not confirm that its HTTP cache was cleared.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum CacheClearError {
    ResourceThreadUnavailable,
    DiskCache,
}

impl Display for CacheClearError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ResourceThreadUnavailable => "network resource thread unavailable",
            Self::DiskCache => "could not clear the HTTP disk cache",
        })
    }
}

impl std::error::Error for CacheClearError {}

/// A site-data operation could not be confirmed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SiteDataError {
    Unavailable,
    TimedOut,
    Storage,
}

/// Maximum time to wait for a site-data backend to acknowledge an operation.
pub const SITE_DATA_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl Display for SiteDataError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "site-data component unavailable",
            Self::TimedOut => "site-data operation timed out",
            Self::Storage => "could not access profile storage",
        })
    }
}

impl std::error::Error for SiteDataError {}

impl From<generic_channel::TryReceiveError> for SiteDataError {
    fn from(error: generic_channel::TryReceiveError) -> Self {
        match error {
            generic_channel::TryReceiveError::Empty => Self::TimedOut,
            generic_channel::TryReceiveError::ReceiveError(_) => Self::Unavailable,
        }
    }
}

impl From<std::sync::mpsc::RecvTimeoutError> for SiteDataError {
    fn from(error: std::sync::mpsc::RecvTimeoutError) -> Self {
        match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => Self::TimedOut,
            std::sync::mpsc::RecvTimeoutError::Disconnected => Self::Unavailable,
        }
    }
}

impl ResourceThreads {
    pub fn new(core_thread: CoreResourceThread) -> ResourceThreads {
        ResourceThreads {
            core_thread,
            worker_token: None,
        }
    }

    pub fn cache_entries(&self) -> Vec<CacheEntryDescriptor> {
        let (sender, receiver) = generic_channel::channel().unwrap();
        let _ = self
            .core_thread
            .send(CoreResourceMsg::GetCacheEntries(sender));
        receiver.recv().unwrap()
    }

    pub fn clear_cache(&self) -> Result<(), CacheClearError> {
        // The resource thread handles this synchronously, without sending requests
        // back to the thread waiting on the result.
        let (sender, receiver) =
            generic_channel::channel().ok_or(CacheClearError::ResourceThreadUnavailable)?;
        self.core_thread
            .send(CoreResourceMsg::ClearCache(Some(sender)))
            .map_err(|_| CacheClearError::ResourceThreadUnavailable)?;
        receiver
            .recv()
            .map_err(|_| CacheClearError::ResourceThreadUnavailable)?
    }

    pub fn cookies(&self) -> Vec<SiteDescriptor> {
        self.try_cookies().unwrap_or_else(|error| {
            log::warn!("Could not list cookies: {error}");
            Vec::new()
        })
    }

    pub fn try_cookies(&self) -> Result<Vec<SiteDescriptor>, SiteDataError> {
        self.cookie_reply(CoreResourceMsg::ListCookies)?
    }

    pub fn clear_cookies_for_sites(&self, sites: &[&str]) -> Result<(), SiteDataError> {
        let sites = sites.iter().map(|site| site.to_string()).collect();
        self.cookie_reply(|reply| CoreResourceMsg::DeleteCookiesForSites(sites, reply))?
    }

    pub fn clear_cookies(&self) -> Result<(), SiteDataError> {
        self.cookie_reply(|reply| CoreResourceMsg::DeleteCookies(None, Some(reply)))?
    }

    fn cookie_reply<T: Serialize + for<'de> Deserialize<'de>>(
        &self,
        message: impl FnOnce(GenericSender<T>) -> CoreResourceMsg,
    ) -> Result<T, SiteDataError> {
        let (sender, receiver) = generic_channel::channel().ok_or(SiteDataError::Unavailable)?;
        self.core_thread
            .send(message(sender))
            .map_err(|_| SiteDataError::Unavailable)?;
        receiver
            .try_recv_timeout(SITE_DATA_TIMEOUT)
            .map_err(Into::into)
    }

    pub fn cookies_for_url(&self, url: ServoUrl, source: CookieSource) -> Vec<Cookie<'static>> {
        match self.cookie_reply(|reply| CoreResourceMsg::GetCookiesForUrl(url, reply, source)) {
            Ok(cookies) => cookies.into_iter().map(Serde::into_inner).collect(),
            Err(error) => {
                log::warn!("Could not read cookies: {error}");
                Vec::new()
            },
        }
    }

    pub fn clear_session_cookies(&self) {
        if let Err(error) = self.cookie_reply(CoreResourceMsg::DeleteSessionCookies) {
            log::warn!("Could not confirm session-cookie removal: {error}");
        }
    }

    pub fn set_cookie_for_url(&self, url: ServoUrl, cookie: Cookie<'static>, source: CookieSource) {
        let _ = self.core_thread.send(CoreResourceMsg::SetCookieForUrl(
            url,
            Serde(cookie),
            source,
            None,
        ));
    }

    pub fn set_cookie_for_url_sync(
        &self,
        url: ServoUrl,
        cookie: Cookie<'static>,
        source: CookieSource,
    ) {
        if let Err(error) = self.cookie_reply(|reply| {
            CoreResourceMsg::SetCookieForUrl(url, Serde(cookie), source, Some(reply))
        }) {
            log::warn!("Could not confirm cookie update: {error}");
        }
    }

    pub fn cookies_for_url_async(
        &self,
        id: CookieOperationId,
        url: ServoUrl,
        source: CookieSource,
    ) -> Result<(), SiteDataError> {
        self.core_thread
            .send(CoreResourceMsg::EmbedderGetCookiesForUrl(id, url, source))
            .map_err(|_| SiteDataError::Unavailable)
    }

    pub fn set_cookie_for_url_async(
        &self,
        id: CookieOperationId,
        url: ServoUrl,
        cookie: Cookie<'static>,
        source: CookieSource,
    ) -> Result<(), SiteDataError> {
        self.core_thread
            .send(CoreResourceMsg::EmbedderSetCookieForUrl(
                id,
                url,
                Serde(cookie),
                source,
            ))
            .map_err(|_| SiteDataError::Unavailable)
    }

    pub fn clear_cookies_async(&self, id: CookieOperationId) -> Result<(), SiteDataError> {
        self.core_thread
            .send(CoreResourceMsg::EmbedderClearCookies(id))
            .map_err(|_| SiteDataError::Unavailable)
    }

    pub fn clear_session_cookies_async(&self, id: CookieOperationId) -> Result<(), SiteDataError> {
        self.core_thread
            .send(CoreResourceMsg::EmbedderClearSessionCookies(id))
            .map_err(|_| SiteDataError::Unavailable)
    }

    pub fn store_cache_to_disk(&self, sender: GenericSender<()>) {
        let _ = self
            .core_thread
            .send(CoreResourceMsg::StoreCacheToDisk(sender));
    }
}

impl GenericSend<CoreResourceMsg> for ResourceThreads {
    fn send(&self, msg: CoreResourceMsg) -> SendResult {
        self.core_thread.send(msg)
    }

    fn sender(&self) -> GenericSender<CoreResourceMsg> {
        self.core_thread.clone()
    }
}

// Ignore the sub-fields
malloc_size_of_is_0!(ResourceThreads);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum IncludeSubdomains {
    Included,
    NotIncluded,
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum MessageData {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Deserialize, Serialize, MallocSizeOf)]
pub enum WebSocketDomAction {
    /// Abort connection establishment, even if the network has already connected.
    Abort,
    SendMessage(MessageData),
    Close(Option<u16>, Option<String>),
}

#[derive(Debug, Deserialize, Serialize)]
pub enum WebSocketNetworkEvent {
    ReportCSPViolations(Vec<csp::Violation>),
    ConnectionEstablished { protocol_in_use: Option<String> },
    MessageReceived(MessageData),
    Close(Option<u16>, String),
    Fail,
}

#[derive(Debug, Deserialize, Serialize)]
/// IPC channels to communicate with the script thread about network or DOM events.
pub enum FetchChannels {
    ResponseMsg(
        GenericCallback<FetchResponseMsg>,
        Option<NavigationObserver>,
    ),
    WebSocket {
        event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
        action_receiver: CallbackSetter<WebSocketDomAction>,
    },
    /// If the fetch is just being done to populate the cache,
    /// not because the data is needed now.
    Prefetch,
}

/// The top-level schemeful site and cross-site ancestor bit of a CHIPS cookie.
#[derive(Clone, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct CookiePartitionKey {
    pub top_level_site: pub_domains::Site,
    pub cross_site: bool,
}

impl CookiePartitionKey {
    pub fn new(top_level_site: &pub_domains::Site, cross_site: bool) -> Option<Self> {
        matches!(top_level_site, pub_domains::Site::Tuple { scheme, .. } if matches!(scheme.as_str(), "http" | "https"))
            .then(|| Self { top_level_site: top_level_site.clone(), cross_site })
    }
}

/// Authority for the asynchronous Cookie Store. Only the browser may register
/// these URLs. Script operations carry the returned capability instead of a URL.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CookieStoreContext {
    pub top_level_site: pub_domains::Site,
    pub creation_url: ServoUrl,
    pub change_url: ServoUrl,
    pub document: Option<request::NetworkDocumentToken>,
    pub cross_site: bool,
}

/// Identifies one registration in the storage partition selected by the browser.
#[derive(Clone, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct CookieRegistrationKey {
    pub scope: ServoUrl,
    pub top_level_site: pub_domains::Site,
    pub cross_site: bool,
    pub registration: ServiceWorkerRegistrationId,
}

#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct CookieSubscription {
    pub name: Option<String>,
    pub url: ServoUrl,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum CookieSubscriptionOperation {
    Get,
    Subscribe(Vec<CookieSubscription>),
    Unsubscribe(Vec<CookieSubscription>),
}

pub type CookieSubscriptionReply = GenericCallback<Result<Vec<CookieSubscription>, ()>>;

#[derive(Clone, Copy, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct CookieStoreToken(Uuid);

impl CookieStoreToken {
    pub fn issue() -> Self {
        Self(Uuid::new_v4())
    }
}

impl std::fmt::Debug for CookieStoreToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CookieStoreToken")
    }
}

#[derive(Deserialize, Serialize)]
pub enum CookieStoreOperation {
    Get(Option<String>),
    GetAll(Option<String>),
    Set(Serde<Cookie<'static>>),
}

impl std::fmt::Debug for CookieStoreOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Get(_) => "Get",
            Self::GetAll(_) => "GetAll",
            Self::Set(_) => "Set",
        })
    }
}

/// DOM cookie operations carry no caller-selected URL, source privilege or profile.
#[derive(Deserialize, Serialize)]
pub enum DocumentCookieRequest {
    Get(GenericSender<Option<String>>),
    Set(String, GenericSender<()>),
}

impl std::fmt::Debug for DocumentCookieRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Get(_) => f.write_str("Get"),
            Self::Set(..) => f.write_str("Set"),
        }
    }
}

/// Network-observed destination of a failed top-level TLS handshake.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CertificateNavigationRetry {
    pub followed_redirect: bool,
    pub url: ServoUrl,
    pub local_peers: Vec<std::net::SocketAddr>,
}

impl CertificateNavigationRetry {
    pub fn permits_local_retry(&self, access: &request::LocalNetworkAccess) -> bool {
        access.first_hop
            && !access.proxy_dns
            && !self.local_peers.is_empty()
            && access.destination == self.url.origin()
            && access.peers == self.local_peers
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub enum CoreResourceMsg {
    Fetch(Box<RequestBuilder>, FetchChannels),
    Cancel(Vec<RequestId>),
    ApproveCertificate(
        PipelineId,
        Uuid,
        GenericCallback<Option<CertificateNavigationRetry>>,
    ),
    /// Set the minimum number of bytes to be sent before response reading is suspended.
    /// This has no effect outside HTTP or if backpressure was never requested to begin with.
    /// See [`crate::request::BackpressureMode`] for more details.
    SetResponseBackpressure(RequestId, u64),
    /// Store a cookie for a given originating URL.
    /// If a sender is provided, the caller will block until the cookie is stored.
    SetCookieForUrl(
        ServoUrl,
        Serde<Cookie<'static>>,
        CookieSource,
        Option<GenericSender<()>>,
    ),
    CookieStore(CookieStoreToken, CookieStoreOperation),
    /// Script cookie access with the URL and ancestor context supplied by the browser.
    DocumentCookies {
        url: ServoUrl,
        partition: Option<CookiePartitionKey>,
        request: DocumentCookieRequest,
    },
    /// Retrieve the stored cookies as a header string for a given URL.
    GetCookieStringForUrl(ServoUrl, GenericSender<Option<String>>, CookieSource),
    /// Retrieve the stored cookies as a vector for the given URL.
    /// The response is sent via the provided sender.
    GetCookiesForUrl(
        ServoUrl,
        GenericSender<Vec<Serde<Cookie<'static>>>>,
        CookieSource,
    ),
    /// Retrieve cookies for a URL for embedder. The response is
    /// sent via [`NetToEmbedderMsg::EmbedderGetCookiesForUrlResponse`].
    EmbedderGetCookiesForUrl(CookieOperationId, ServoUrl, CookieSource),
    /// Set a cookie for a URL on behalf of the embedder. The response is
    /// sent via [`NetToEmbedderMsg::EmbedderSetCookieForUrlResponse`].
    EmbedderSetCookieForUrl(
        CookieOperationId,
        ServoUrl,
        Serde<Cookie<'static>>,
        CookieSource,
    ),
    /// Clear all cookies on behalf of the embedder. The response is sent via NetToEmbedderMsg.
    EmbedderClearCookies(CookieOperationId),
    /// Clear session cookies on behalf of the embedder. The response is sent via NetToEmbedderMsg.
    EmbedderClearSessionCookies(CookieOperationId),
    DeleteCookiesForSites(Vec<String>, GenericSender<Result<(), SiteDataError>>),
    /// This currently is used by unit tests and WebDriver only.
    /// When url is `None`, this clears cookies across all origins.
    DeleteCookies(
        Option<ServoUrl>,
        Option<GenericSender<Result<(), SiteDataError>>>,
    ),
    /// Delete all session cookies (cookies without an expiry or max-age).
    DeleteSessionCookies(GenericSender<()>),
    /// Browser-selected active document and profile for a WebDriver cookie operation.
    WebDriverCookies(
        ServoUrl,
        Option<CookiePartitionKey>,
        embedder_traits::WebDriverCookieCommand,
    ),
    NewCookieListener(
        CookieStoreContext,
        GenericCallback<CookieAsyncResponse>,
        GenericSender<CookieStoreToken>,
    ),
    RemoveCookieListener(CookieStoreToken),
    WorkerCookieSubscriptions(
        CookieRegistrationKey,
        CookieSubscriptionOperation,
        CookieSubscriptionReply,
        GenericCallback<Vec<CookieChange>>,
    ),
    ForgetWorkerCookieSubscriptions(CookieRegistrationKey),
    SetNetworkDocumentContext(
        request::NetworkDocumentToken,
        Option<request::NetworkDocumentContext>,
        Option<(
            request::PageMetadataToken,
            GenericSender<Option<request::DocumentGrant>>,
        )>,
    ),
    SetDocumentWorker(
        request::NetworkDocumentToken,
        Option<GenericCallback<service_worker::WorkerFetch>>,
    ),
    RevokeDocumentResources(request::NetworkDocumentToken),
    SetNetworkWorkerContext(
        request::NetworkWorkerToken,
        Option<request::NetworkClientContext>,
        Option<GenericSender<()>>,
    ),
    /// Browser-only registration of a per-worker policy context token bound to
    /// its worker-manager token, expected script URL, and optional creator
    /// document. Content processes cannot send this message.
    RegisterNetworkWorkerContext(
        request::NetworkWorkerToken,
        request::NetworkWorkerToken,
        ServoUrl,
        Option<request::NetworkDocumentToken>,
    ),
    /// Browser-only registration of a process-isolated dedicated worker. The
    /// browser-issued worker token is bound to the dedicated network channel
    /// owned by the worker content process, and to the browser-attested creator
    /// document or managed worker context. The network process rejects this
    /// token on every other channel and rejects requests on this channel that
    /// omit the token or carry document/manager tokens.
    RegisterDedicatedWorkerProcess {
        worker_token: request::NetworkWorkerToken,
        creator: request::DedicatedWorkerCreator,
        script_url: ServoUrl,
        receiver: GenericReceiver<CoreResourceMsg>,
        ready: GenericSender<bool>,
    },
    /// Network-process internal message forwarded from the dedicated network
    /// channel of a process-isolated dedicated worker. It is produced only by
    /// the network process itself from a registered worker channel and is
    /// rejected on every other port.
    DedicatedWorkerNetworkMessage(request::NetworkWorkerToken, Box<CoreResourceMsg>),
    /// Browser-only revocation of a process-isolated dedicated worker
    /// registration, clearing its process-bound token and policy contexts.
    RevokeDedicatedWorkerProcess(request::NetworkWorkerToken),
    /// Network-process internal notification that the dedicated network channel
    /// of a process-isolated dedicated worker closed. It is produced only by
    /// the network process's worker port thread and is rejected on every other
    /// port.
    DedicatedWorkerProcessClosed(request::NetworkWorkerToken),
    ListCookies(GenericSender<Result<Vec<SiteDescriptor>, SiteDataError>>),
    /// Gets a list of origin descriptors derived from entries in the cache
    GetCacheEntries(GenericSender<Vec<CacheEntryDescriptor>>),
    /// Reset all private-profile network state (cookies, HSTS, caches, pools,
    /// keepalive reservations and pending client contexts).
    ClearPrivateSession(Option<GenericSender<()>>),
    /// Clear the network cache.
    ClearCache(Option<GenericSender<Result<(), CacheClearError>>>),
    /// Message forwarded to file manager's handler
    ToFileManager(FileManagerThreadMsg),
    ClientFileManager(filemanager_thread::BlobClient, FileManagerThreadMsg),
    /// Break the load handler loop, send a reply when done cleaning up local resources
    /// and exit
    Exit(GenericOneshotSender<()>),
    CollectMemoryReport(ReportsChan),
    RevokeTokenForFile(BlobTokenRevocationRequest),
    RefreshTokenForFile(BlobTokenRefreshRequest),
    StoreCacheToDisk(GenericSender<()>),
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct BlobTokenRevocationRequest {
    pub blob_id: Uuid,
    pub token: Uuid,
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct BlobTokenRefreshRequest {
    pub blob_id: Uuid,
    pub token: Uuid,
    pub new_token_sender: GenericSender<Option<Uuid>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SiteDescriptor {
    pub name: String,
}

impl SiteDescriptor {
    pub fn new(name: String) -> Self {
        SiteDescriptor { name }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheEntryDescriptor {
    pub key: String,
}

impl CacheEntryDescriptor {
    pub fn new(key: String) -> Self {
        Self { key }
    }
}

enum ToFetchThreadMessage {
    Cancel {
        request_ids: Vec<RequestId>,
        forget: bool,
        core_resource_thread: CoreResourceThread,
    },
    StartFetch(
        /* request_builder */ RequestBuilder,
        /* callback  */ BoxedFetchCallback,
        /* core resource thread channel */ CoreResourceThread,
    ),
    FetchResponse(FetchResponseMsg),
    /// Stop the background thread.
    Exit,
}

pub type BoxedFetchCallback = Box<dyn FnMut(FetchResponseMsg) + Send + 'static>;

/// A thread to handle fetches in a Servo process. This thread is responsible for
/// listening for new fetch requests as well as updates on those operations and forwarding
/// them to crossbeam channels.
pub struct FetchThread {
    /// A list of active fetches. A fetch is no longer active once the
    /// [`FetchResponseMsg::ProcessResponseEOF`] is received.
    active_fetches: FxHashMap<RequestId, BoxedFetchCallback>,
    /// A crossbeam receiver attached to the router proxy which converts incoming fetch
    /// updates from IPC messages to crossbeam messages as well as another sender which
    /// handles requests from clients wanting to do fetches.
    receiver: Receiver<ToFetchThreadMessage>,
    /// An [`IpcSender`] that's sent with every fetch request and leads back to our
    /// router proxy.
    to_fetch_sender: GenericCallback<FetchResponseMsg>,
}

impl FetchThread {
    fn spawn() -> FetchThreadHandle {
        let (sender, receiver) = unbounded();

        let sender_clone = sender.clone();
        let to_fetch_sender = GenericCallback::new(move |message| {
            let message: FetchResponseMsg = message.unwrap();
            let _ = sender_clone.send(ToFetchThreadMessage::FetchResponse(message));
        })
        .expect("Couldn't create fetch callback");
        let join_handle = thread::Builder::new()
            .name("FetchThread".to_owned())
            .spawn(move || {
                let mut fetch_thread = FetchThread {
                    active_fetches: FxHashMap::default(),
                    receiver,
                    to_fetch_sender,
                };
                fetch_thread.run();
            })
            .expect("Thread spawning failed");
        FetchThreadHandle {
            sender,
            join_handle: RwLock::new(Some(join_handle)),
        }
    }

    fn run(&mut self) {
        loop {
            match self.receiver.recv() {
                Ok(ToFetchThreadMessage::StartFetch(
                    request_builder,
                    callback,
                    core_resource_thread,
                )) => {
                    let request_builder_id = request_builder.id;

                    let message = CoreResourceMsg::Fetch(
                        Box::new(request_builder),
                        FetchChannels::ResponseMsg(self.to_fetch_sender.clone(), None),
                    );

                    if core_resource_thread.send(message).is_err() {
                        // In this case the connection with the resource threads has been
                        // broken, so just assume that we are shutting down as any further
                        // messaging is likely to be unreliable.
                        break;
                    }

                    let preexisting_fetch =
                        self.active_fetches.insert(request_builder_id, callback);
                    // When we terminate a fetch group, all deferred fetches are processed.
                    // In case we were already processing a deferred fetch, we should not
                    // process the second call. This should be handled by [`DeferredFetchRecord::process`]
                    assert!(preexisting_fetch.is_none());
                },
                Ok(ToFetchThreadMessage::FetchResponse(fetch_response_msg)) => {
                    let request_id = fetch_response_msg.request_id();
                    let fetch_finished =
                        matches!(fetch_response_msg, FetchResponseMsg::ProcessResponseEOF(..));
                    let mut active_fetch = match self.active_fetches.entry(request_id) {
                        Entry::Occupied(occupied_entry) => occupied_entry,
                        Entry::Vacant(..) => {
                            // The callback might no longer be in the map if it was cancelled and forgotten
                            // (for instance, during a Document teardown).
                            continue;
                        },
                    };

                    active_fetch.get_mut()(fetch_response_msg);
                    if fetch_finished {
                        let _ = active_fetch.remove();
                    }
                },
                Ok(ToFetchThreadMessage::Cancel {
                    request_ids,
                    forget,
                    core_resource_thread,
                }) => {
                    if forget {
                        for request_id in &request_ids {
                            self.active_fetches.remove(request_id);
                        }
                    }

                    // Errors are ignored here, because Servo sends many cancellation requests when shutting down.
                    // At this point the networking task might be shut down completely, so just ignore errors
                    // during this time.
                    let _ = core_resource_thread.send(CoreResourceMsg::Cancel(request_ids));
                },
                Ok(ToFetchThreadMessage::Exit) | Err(_) => break,
            }
        }
    }

    fn fetch_async(
        core_resource_thread: &CoreResourceThread,
        request: RequestBuilder,
        callback: BoxedFetchCallback,
    ) {
        let _ = FETCH_THREAD.get_or_init(FetchThread::spawn).sender.send(
            ToFetchThreadMessage::StartFetch(request, callback, core_resource_thread.clone()),
        );
    }

    fn cancel_async_fetch(
        request_ids: Vec<RequestId>,
        core_resource_thread: &CoreResourceThread,
        forget: bool,
    ) {
        if let Some(fetch_thread) = FETCH_THREAD.get() {
            let _ = fetch_thread.sender.send(ToFetchThreadMessage::Cancel {
                request_ids,
                forget,
                core_resource_thread: core_resource_thread.clone(),
            });
        }
    }

    /// If the `FetchThread` is running, send the exit message and wait for it to exit.
    pub fn exit() {
        let Some(fetch_thread) = FETCH_THREAD.get() else {
            return;
        };
        let _ = fetch_thread.sender.send(ToFetchThreadMessage::Exit);
        if let Some(join_handle) = fetch_thread.join_handle.write().take() {
            join_handle
                .join()
                .expect("Failed to join on the FetchThread join handle.");
        }
    }
}

struct FetchThreadHandle {
    sender: Sender<ToFetchThreadMessage>,
    join_handle: RwLock<Option<JoinHandle<()>>>,
}

static FETCH_THREAD: OnceLock<FetchThreadHandle> = OnceLock::new();

/// Instruct the fetch thread to start a new asynchronous fetch request.
pub fn fetch_async(
    core_resource_thread: &CoreResourceThread,
    request: RequestBuilder,
    callback: BoxedFetchCallback,
) {
    FetchThread::fetch_async(core_resource_thread, request, callback);
}

/// Instruct the resource thread to cancel an existing request. Does nothing if the
/// request has already completed or has not been fetched yet.
pub fn cancel_async_fetch(request_ids: Vec<RequestId>, core_resource_thread: &CoreResourceThread) {
    FetchThread::cancel_async_fetch(request_ids, core_resource_thread, false /* forget */);
}

/// Instruct the resource thread to cancel an existing request. Does nothing if the
/// request has already completed or has not been fetched yet. This also "forgets"
/// the request, which means that no further callbacks will be called when canceled.
pub fn cancel_and_forget_async_fetch(
    request_ids: Vec<RequestId>,
    core_resource_thread: &CoreResourceThread,
) {
    FetchThread::cancel_async_fetch(request_ids, core_resource_thread, true /* forget */);
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct ResourceCorsData {
    /// CORS Preflight flag
    pub preflight: bool,
    /// Origin of CORS Request
    pub origin: ServoUrl,
}

/// Metadata about a loaded resource, such as is obtained from HTTP headers.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct Metadata {
    /// Final URL after redirects.
    pub final_url: ServoUrl,

    /// Location URL from the response headers.
    pub location_url: Option<Result<ServoUrl, String>>,

    /// MIME type / subtype.
    pub content_type: Option<Serde<ContentType>>,

    /// Character set.
    pub charset: Option<String>,

    /// Headers
    pub headers: Option<Serde<HeaderMap>>,

    /// HTTP Status
    pub status: HttpStatus,

    /// Referrer Url
    pub referrer: Option<ServoUrl>,

    /// Referrer Policy of the Request used to obtain Response
    pub referrer_policy: ReferrerPolicy,
    /// Performance information for navigation events
    pub timing: Option<ResourceFetchTiming>,
    /// True if the request comes from a redirection
    pub redirected: bool,
    /// Detailed TLS metadata associated with the response, if any.
    pub tls_security_info: Option<TlsSecurityInfo>,
    /// Redirect taint of response
    pub redirect_taint: RedirectTaint,
}

impl Metadata {
    /// Metadata with defaults for everything optional.
    pub fn default(url: ServoUrl) -> Self {
        Metadata {
            final_url: url,
            location_url: None,
            content_type: None,
            charset: None,
            headers: None,
            status: HttpStatus::default(),
            referrer: None,
            referrer_policy: ReferrerPolicy::EmptyString,
            timing: None,
            redirected: false,
            tls_security_info: None,
            redirect_taint: Default::default(),
        }
    }

    /// Extract the parts of a Mime that we care about.
    pub fn set_content_type(&mut self, content_type: Option<&Mime>) {
        if self.headers.is_none() {
            self.headers = Some(Serde(HeaderMap::new()));
        }

        if let Some(mime) = content_type {
            self.headers
                .as_mut()
                .unwrap()
                .typed_insert(ContentType::from(mime.clone()));
            if let Some(charset) = mime.get_param(mime::CHARSET) {
                self.charset = Some(charset.to_string());
            }
            self.content_type = Some(Serde(ContentType::from(mime.clone())));
        }
    }

    /// Set the referrer policy associated with the loaded resource.
    pub fn set_referrer_policy(&mut self, referrer_policy: ReferrerPolicy) {
        if referrer_policy == ReferrerPolicy::EmptyString {
            return;
        }

        if self.headers.is_none() {
            self.headers = Some(Serde(HeaderMap::new()));
        }

        self.referrer_policy = referrer_policy;

        self.headers
            .as_mut()
            .unwrap()
            .typed_insert::<ReferrerPolicyHeader>(referrer_policy.into());
    }

    /// <https://html.spec.whatwg.org/multipage/#content-type>
    pub fn resource_content_type_metadata(&self, load_context: LoadContext, data: &[u8]) -> Mime {
        // The Content-Type metadata of a resource must be obtained and interpreted in a manner consistent with the requirements of MIME Sniffing. [MIMESNIFF]
        let no_sniff = self
            .headers
            .as_deref()
            .is_some_and(determine_nosniff)
            .into();
        let mime = self
            .content_type
            .clone()
            .map(|content_type| content_type.into_inner().into());
        MimeClassifier::default().classify(
            load_context,
            no_sniff,
            ApacheBugFlag::from_content_type(mime.as_ref()),
            &mime,
            data,
        )
    }
}

/// The creator of a given cookie
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum CookieSource {
    /// An HTTP API
    HTTP,
    /// A non-HTTP API
    NonHTTP,
}

/// Only script-visible fields cross the network process boundary.
#[derive(Clone, Deserialize, MallocSizeOf, Serialize)]
pub struct CookieChange {
    pub name: String,
    /// Deleted cookies have no value in a change event.
    pub value: Option<String>,
}

impl std::fmt::Debug for CookieChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.value.is_some() {
            "CookieChange::Changed"
        } else {
            "CookieChange::Deleted"
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CookieData {
    Closed,
    Change(Vec<CookieChange>),
    Get(Option<Serde<Cookie<'static>>>),
    GetAll(Vec<Serde<Cookie<'static>>>),
    Set(Result<(), ()>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CookieAsyncResponse {
    pub data: CookieData,
}

/// Network errors that have to be exported out of the loaders
#[derive(Clone, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum NetworkError {
    LocalNetworkAccessDenied,
    LoadCancelled,
    /// SSL validation error, to be converted to Resource::BadCertHTML in the HTML parser.
    SslValidation(String, Vec<u8>, Option<Uuid>),
    /// Crash error, to be converted to Resource::Crash in the HTML parser.
    Crash(String),
    UnsupportedScheme,
    CorsGeneral,
    CrossOriginResponse,
    CorsCredentials,
    CorsAllowMethods,
    CorsAllowHeaders,
    CorsMethod,
    CorsAuthorization,
    CorsHeaders,
    ConnectionFailure,
    RedirectError,
    TooManyRedirects,
    TooManyInFlightKeepAliveRequests,
    InvalidMethod,
    ResourceLoadError(String),
    ContentSecurityPolicy,
    Nosniff,
    MimeType(String),
    SubresourceIntegrity,
    MixedContent,
    CacheError,
    InvalidPort,
    WebsocketConnectionFailure(String),
    LocalDirectoryError,
    PartialResponseToNonRangeRequestError,
    ProtocolHandlerSubstitutionError,
    BlobURLStoreError(String),
    HttpError(String),
    DecompressionError,
}

impl fmt::Debug for NetworkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetworkError::UnsupportedScheme => write!(f, "Unsupported scheme"),
            NetworkError::LocalNetworkAccessDenied => write!(f, "Local network access denied"),
            NetworkError::CorsGeneral => write!(f, "CORS check failed"),
            NetworkError::CrossOriginResponse => write!(f, "Cross-origin response"),
            NetworkError::CorsCredentials => write!(f, "Cross-origin credentials check failed"),
            NetworkError::CorsAllowMethods => write!(f, "CORS ACAM check failed"),
            NetworkError::CorsAllowHeaders => write!(f, "CORS ACAH check failed"),
            NetworkError::CorsMethod => write!(f, "CORS method check failed"),
            NetworkError::CorsAuthorization => write!(f, "CORS authorization check failed"),
            NetworkError::CorsHeaders => write!(f, "CORS headers check failed"),
            NetworkError::ConnectionFailure => write!(f, "Request failed"),
            NetworkError::RedirectError => write!(f, "Redirect failed"),
            NetworkError::TooManyRedirects => write!(f, "Too many redirects"),
            NetworkError::TooManyInFlightKeepAliveRequests => {
                write!(f, "Too many in flight keep-alive requests")
            },
            NetworkError::InvalidMethod => write!(f, "Unexpected method"),
            NetworkError::ResourceLoadError(s) => write!(f, "{}", s),
            NetworkError::ContentSecurityPolicy => write!(f, "Blocked by Content-Security-Policy"),
            NetworkError::Nosniff => write!(f, "Blocked by nosniff"),
            NetworkError::MimeType(s) => write!(f, "{}", s),
            NetworkError::SubresourceIntegrity => {
                write!(f, "Subresource integrity validation failed")
            },
            NetworkError::MixedContent => write!(f, "Blocked as mixed content"),
            NetworkError::CacheError => write!(f, "Couldn't find response in cache"),
            NetworkError::InvalidPort => write!(f, "Request attempted on bad port"),
            NetworkError::LocalDirectoryError => write!(f, "Local directory access failed"),
            NetworkError::LoadCancelled => write!(f, "Load cancelled"),
            NetworkError::SslValidation(s, _, _) => write!(f, "SSL validation error: {}", s),
            NetworkError::Crash(s) => write!(f, "Crash: {}", s),
            NetworkError::PartialResponseToNonRangeRequestError => write!(
                f,
                "Refusing to provide partial response from earlier ranged request to API that did not make a range request"
            ),
            NetworkError::ProtocolHandlerSubstitutionError => {
                write!(f, "Failed to parse substituted protocol handler url")
            },
            NetworkError::BlobURLStoreError(s) => write!(f, "Blob URL store error: {}", s),
            NetworkError::WebsocketConnectionFailure(s) => {
                write!(f, "Websocket connection failure: {}", s)
            },
            NetworkError::HttpError(s) => write!(f, "HTTP failure: {}", s),
            NetworkError::DecompressionError => write!(f, "Decompression error"),
        }
    }
}

impl NetworkError {
    pub fn is_permanent_failure(&self) -> bool {
        matches!(
            self,
            NetworkError::ContentSecurityPolicy
                | NetworkError::MixedContent
                | NetworkError::SubresourceIntegrity
                | NetworkError::Nosniff
                | NetworkError::InvalidPort
                | NetworkError::CorsGeneral
                | NetworkError::CrossOriginResponse
                | NetworkError::CorsCredentials
                | NetworkError::CorsAllowMethods
                | NetworkError::CorsAllowHeaders
                | NetworkError::CorsMethod
                | NetworkError::CorsAuthorization
                | NetworkError::CorsHeaders
                | NetworkError::LocalNetworkAccessDenied
                | NetworkError::UnsupportedScheme
        )
    }
}

/// Normalize `slice`, as defined by
/// [the Fetch Spec](https://fetch.spec.whatwg.org/#concept-header-value-normalize).
pub fn trim_http_whitespace(mut slice: &[u8]) -> &[u8] {
    const HTTP_WS_BYTES: &[u8] = b"\x09\x0A\x0D\x20";

    loop {
        match slice.split_first() {
            Some((first, remainder)) if HTTP_WS_BYTES.contains(first) => slice = remainder,
            _ => break,
        }
    }

    loop {
        match slice.split_last() {
            Some((last, remainder)) if HTTP_WS_BYTES.contains(last) => slice = remainder,
            _ => break,
        }
    }

    slice
}

/// Returns true if a given string has a given suffix with case-insensitive match.
pub fn ends_with_ignore_ascii_case(string: &str, suffix: &str) -> bool {
    string.len() >= suffix.len()
        && string.as_bytes()[string.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

/// Validate the same configured value for the network stack and the DOM.
pub fn browser_user_agent(value: &str) -> headers::UserAgent {
    value
        .parse()
        .unwrap_or_else(|_| headers::UserAgent::from_static("Mozilla/5.0"))
}

#[test]
fn invalid_user_agent_is_consistent_for_http_and_script() {
    assert_eq!(browser_user_agent("Secro/1.0").as_str(), "Secro/1.0");
    assert_eq!(browser_user_agent("bad\nvalue").as_str(), "Mozilla/5.0");
}

/// Returns the cached current system locale, or en-US by default.
pub fn get_current_locale() -> &'static (String, HeaderValue) {
    static CURRENT_LOCALE: OnceLock<(String, HeaderValue)> = OnceLock::new();

    CURRENT_LOCALE.get_or_init(|| {
        let locale_override = servo_config::pref!(intl_locale_override);
        let locale = if locale_override.is_empty() {
            sys_locale::get_locale().unwrap_or_else(|| "en-US".into())
        } else {
            locale_override
        };
        browser_locale(&locale)
    })
}

fn browser_locale(locale: &str) -> (String, HeaderValue) {
    let parsed = icu_locale_core::Locale::try_from_str(locale).ok();
    let tag = parsed.map(|locale| locale.to_string());
    if let Some(tag) = tag
        && let Ok(header) = HeaderValue::from_str(&tag)
    {
        (tag, header)
    } else {
        ("en-US".into(), HeaderValue::from_static("en-US"))
    }
}

#[test]
fn navigator_language_and_http_header_agree() {
    for (input, expected) in [
        ("en-gb", "en-GB"),
        ("sr-Latn-RS", "sr-Latn-RS"),
        ("en-US-u-hc-h12", "en-US-u-hc-h12"),
        ("", "en-US"),
        ("en,fr;q=0.9", "en-US"),
        ("en\nfr", "en-US"),
        ("🟢", "en-US"),
    ] {
        let (script, network) = browser_locale(input);
        assert_eq!(script, expected);
        assert_eq!(network.to_str().unwrap(), script);
    }
}

/// Step 12 of <https://fetch.spec.whatwg.org/#concept-fetch>
pub fn set_default_accept_language(headers: &mut HeaderMap) {
    // If request’s header list does not contain `Accept-Language`,
    // then user agents should append (`Accept-Language, an appropriate header value) to request’s header list.
    if headers.contains_key(header::ACCEPT_LANGUAGE) {
        return;
    }

    // To reduce fingerprinting we set only a single language.
    headers.insert(header::ACCEPT_LANGUAGE, get_current_locale().1.clone());
}

#[cfg(test)]
mod tls_serialization_tests {
    use super::*;

    #[test]
    fn tls_codes_preserve_numeric_wire_representation() {
        let mut input = serde_json::to_value(TlsSecurityInfo::default()).unwrap();
        input["protocol_version"] = 771.into();
        input["cipher_suite"] = 4865.into();
        input["kea_group_name"] = 29.into();
        let info: TlsSecurityInfo = serde_json::from_value(input).unwrap();
        assert_eq!(
            info.protocol_version,
            Some(ServoProtocolVersion(ProtocolVersion::TLSv1_2))
        );
        let output = serde_json::to_value(info).unwrap();
        assert_eq!(output["protocol_version"], 771);
        assert_eq!(output["cipher_suite"], 4865);
        assert_eq!(output["kea_group_name"], 29);
    }
}
