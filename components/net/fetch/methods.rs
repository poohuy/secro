/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use content_security_policy as csp;
use embedder_traits::resources::{self, Resource};
use headers::{AccessControlExposeHeaders, ContentType, HeaderMapExt};
use http::header::{self, HeaderMap, HeaderName, RANGE};
use http::{HeaderValue, Method, StatusCode};
use log::{debug, trace, warn};
use mime::{self, Mime};
use net_traits::fetch::headers::{determine_nosniff, extract_mime_type_as_mime};
use net_traits::filemanager_thread::FileTokenCheck;
use net_traits::http_status::HttpStatus;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{
    CredentialsMode, Destination, Initiator, InsecureRequestsPolicy, InternalRequest, Origin,
    ParserMetadata, RedirectMode, Referrer, Request, RequestBody, RequestMode, ResponseTainting,
    UpgradeInsecureNavigations, is_cors_safelisted_method, is_worker_script_destination,
};
use net_traits::response::{Response, ResponseBody, ResponseType, TerminationReason};
use net_traits::{
    FetchTaskTarget, NetworkError, ReferrerPolicy, ResourceAttribute, ResourceFetchTiming,
    ResourceFetchTimingContainer, ResourceTimeValue, ResourceTimingType, WebSocketDomAction,
    WebSocketNetworkEvent, set_default_accept_language,
};
use parking_lot::Mutex;
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use servo_base::generic_channel::CallbackSetter;
use servo_url::{Host, ImmutableOrigin, ServoUrl};
use tokio::sync::futures::OwnedNotified;
use tokio::sync::mpsc::{UnboundedReceiver as TokioReceiver, UnboundedSender as TokioSender};
use tokio::sync::{Notify, watch};

use crate::connector::CACertificates;
#[cfg(feature = "devtools")]
use crate::devtools::{DevtoolsBodyBuffer, body_for_devtools};
use crate::devtools::{
    send_early_httprequest_to_devtools, send_response_to_devtools, send_security_info_to_devtools,
};
use crate::fetch::fetch_params::{FetchParams, InFlightKeepAliveBytes, SharedPreloadedResources};
use crate::filemanager_thread::FileManager;
use crate::http_loader::{
    BackpressureGuard, HttpState, determine_requests_referrer, http_fetch, set_default_accept,
};
use crate::protocols::{ProtocolRegistry, is_url_potentially_trustworthy};
use crate::request_interceptor::RequestInterceptor;
use crate::subresource_integrity::is_response_integrity_valid;

pub type Target<'a> = &'a mut (dyn FetchTaskTarget + Send);

#[derive(Clone)]
pub enum Data {
    Payload(bytes::Bytes, Option<BackpressureGuard>),
    ContentLength(usize),
    Done,
    Cancelled,
    Error(NetworkError),
}

pub struct WebSocketChannel {
    pub sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    pub receiver: Option<CallbackSetter<WebSocketDomAction>>,
}

impl WebSocketChannel {
    pub fn new(
        sender: ProfileGenericCallback<WebSocketNetworkEvent>,
        receiver: Option<CallbackSetter<WebSocketDomAction>>,
    ) -> Self {
        Self { sender, receiver }
    }
}

#[derive(Clone)]
pub struct FetchContext {
    pub state: Arc<HttpState>,
    pub user_agent: String,
    #[cfg(feature = "devtools")]
    pub devtools_chan: Option<crossbeam_channel::Sender<devtools_traits::DevtoolsControlMsg>>,
    pub filemanager: FileManager,
    pub file_token: FileTokenCheck,
    pub request_interceptor: RequestInterceptor,
    pub cancellation_listener: Arc<CancellationListener>,
    pub backpressure_listener: Option<BackpressureListener>,
    pub protocols: Arc<ProtocolRegistry>,
    pub websocket_chan: Option<Arc<Mutex<WebSocketChannel>>>,
    pub ca_certificates: CACertificates<'static>,
    pub ignore_certificate_errors: bool,
    pub preloaded_resources: SharedPreloadedResources,
    pub in_flight_keep_alive_records: InFlightKeepAliveBytes,
}

impl FetchContext {
    /// Identifies the committed internal document in this network profile, if still live.
    pub fn internal_document_url(&self, request: &Request) -> Option<ServoUrl> {
        self.preloaded_resources
            .lock()
            .unwrap()
            .internal_document_url(request)
            .cloned()
    }

    pub(crate) fn client_was_revoked(&self, request: &Request) -> bool {
        if request.has_valid_keepalive_authorization() {
            return false;
        }
        request.require_network_client
            && !self
                .preloaded_resources
                .lock()
                .unwrap()
                .has_live_client(request)
    }
}

pub type BackpressureListener = watch::Receiver<u64>;

#[derive(Default)]
pub struct CancellationListener {
    cancelled: AtomicBool,
    notify: Arc<Notify>,
}

impl CancellationListener {
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Returns a Tokio OwnedNotified which completes after cancellation.
    /// The OwnedNotified is guaranteed to complete immediately if this listener
    /// has already been cancelled.
    pub(crate) fn cancellation_notified(self: Arc<Self>) -> OwnedNotified {
        let future = self.notify.clone().notified_owned();
        // If this CancellationListener is already cancelled, immediately notify the
        // newly created OwnedNotified
        if self.cancelled() {
            self.notify.notify_waiters();
        }
        future
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }
}

/// Release the network component's sender when the whole fetch finishes, including redirects.
struct AutoRequestBodyStreamCloser(Option<RequestBody>);

impl Drop for AutoRequestBodyStreamCloser {
    fn drop(&mut self) {
        if let Some(body) = &self.0 {
            body.close_stream();
        }
    }
}

pub type DoneChannel = Option<(TokioSender<Data>, TokioReceiver<Data>)>;

/// The browser selects the final site's renderer while the network task awaits asynchronously.
async fn bind_navigation(
    target: Target<'_>,
    request: &Request,
    response: &Response,
    context: &FetchContext,
) -> bool {
    let Some(binding) = target.bind_navigation(request, response) else {
        return true;
    };
    tokio::select! {
        biased;
        _ = context.cancellation_listener.clone().cancellation_notified() => false,
        bound = binding => {
            if !bound {
                context.cancellation_listener.cancel();
            }
            bound
        },
    }
}

/// Only the receiving profile can attest to the origin and storage partition of a content client.
fn authorize_network_request(request: &mut Request, context: &FetchContext) -> bool {
    // Install browser-attested CSP, referrer and trust state before any scheme
    // specific checks so blob/data/file requests cannot bypass it either.
    let has_trusted_document = context
        .preloaded_resources
        .lock()
        .unwrap()
        .apply_trusted_document_state(request);
    if request.client.as_ref().is_some_and(|client| {
        client.network_document_token.is_some()
            || client.network_worker_token.is_some()
            || client.network_worker_context_token.is_some()
            || client.network_creator_worker_token.is_some()
    }) && !has_trusted_document
        && !request.has_valid_keepalive_authorization()
    {
        return false;
    }
    if context
        .protocols
        .get(request.current_url().scheme())
        .is_some_and(|handler| !handler.allows_request(request, context))
    {
        return false;
    }
    if request.current_url().scheme() == "blob" {
        if request.url_list.len() != 1 || context.client_was_revoked(request) {
            return false;
        }
        let url = request.current_url_with_blob_claim();
        if !url.has_consistent_claim() {
            return false;
        }
        return match url.token() {
            Some(claim) => context.filemanager.accepts_claim(
                &claim.file_id,
                &context.file_token,
                &claim.origin,
            ),
            None => {
                !request.require_network_client
                    && !matches!(context.file_token, FileTokenCheck::ShouldFail)
            },
        };
    }
    if request.current_url().scheme() == "file"
        && (request.require_network_client
            || request.file_navigation
            || request.url_list.len() != 1)
    {
        return context
            .preloaded_resources
            .lock()
            .unwrap()
            .file_scope(request)
            .is_some();
    }
    !request.require_network_client
        || !matches!(request.current_url().scheme(), "http" | "https")
        || request.has_valid_keepalive_authorization()
        || context
            .preloaded_resources
            .lock()
            .unwrap()
            .authorize_network_request(request)
}

/// [Fetch](https://fetch.spec.whatwg.org#concept-fetch)
pub async fn fetch(request: Request, target: Target<'_>, context: &FetchContext) -> Response {
    // Step 7. Let timingInfo be a new fetch timing info whose start time
    // and post-redirect start time are the coarsened shared current time
    // given crossOriginIsolatedCapability,
    // and render-blocking is set to request’s render-blocking.
    let timing_info: ResourceFetchTimingContainer =
        ResourceFetchTiming::new(request.timing_type()).into();

    timing_info.set_attributes(&[
        ResourceAttribute::FetchStart,
        ResourceAttribute::StartTime(ResourceTimeValue::FetchStart),
    ]);

    // Step 8. Let fetchParams be a new fetch params whose request is request,
    // timing info is timingInfo,
    // process request body chunk length is processRequestBodyChunkLength,
    // process request end-of-body is processRequestEndOfBody,
    // process early hints response is processEarlyHintsResponse,
    // process response is processResponse,
    // process response consume body is processResponseConsumeBody,
    // process response end-of-body is processResponseEndOfBody,
    // task destination is taskDestination,
    // and cross-origin isolated capability is crossOriginIsolatedCapability.
    let mut fetch_params = FetchParams::new(request, timing_info);
    let _body_stream = AutoRequestBodyStreamCloser(fetch_params.request.body.clone());
    let request = &mut fetch_params.request;

    // Step 4. Populate request from client given request.
    request.populate_request_from_client();
    if request.origin == Origin::Client || !authorize_network_request(request, context) {
        let response = Response::network_error(NetworkError::ResourceLoadError(
            "Request has no verified network origin".into(),
        ));
        if !bind_navigation(target, request, &response, context).await {
            return Response::network_error(NetworkError::LoadCancelled);
        }
        target.process_response(request, &response);
        target.process_response_eof(request, &response);
        return response;
    }

    // Keepalive requests may outlive their document. Pin the already verified
    // network context so revocation cannot cancel them mid-flight or strip
    // their cookies, while new requests still require a live client.
    if request.keep_alive {
        let authorized_client = context
            .preloaded_resources
            .lock()
            .unwrap()
            .network_client(request)
            .cloned();
        request.authorized_keepalive = true;
        request.authorized_keepalive_client = authorized_client;
    }

    // Step 5. If request’s client is non-null, then:
    // TODO
    // Step 5.1. Set taskDestination to request’s client’s global object.
    // TODO
    // Step 5.2. Set crossOriginIsolatedCapability to request’s client’s cross-origin isolated capability.
    // TODO

    // Step 10. If all of the following conditions are true:
    if
    // - request’s URL’s scheme is an HTTP(S) scheme
    matches!(request.current_url().scheme(), "http" | "https")
        // - request’s mode is "same-origin", "cors", or "no-cors"
        && matches!(request.mode, RequestMode::SameOrigin | RequestMode::CorsMode | RequestMode::NoCors)
        // - request’s method is `GET`
        && matches!(request.method, Method::GET)
        // - request’s unsafe-request flag is not set or request’s header list is empty
        && (!request.unsafe_request || request.headers.is_empty())
    {
        // - request’s client is not null, and request’s client’s global object is a Window object
        if let Some(client) = request.client.as_ref()
            && request.origin == client.origin
        {
            // Step 10.2. Let onPreloadedResponseAvailable be an algorithm that runs the
            // following step given a response response: set fetchParams’s preloaded response candidate to response.
            // Step 10.3. Let foundPreloadedResource be the result of invoking consume a preloaded resource
            // for request’s client, given request’s URL, request’s destination, request’s mode,
            // request’s credentials mode, request’s integrity metadata, and onPreloadedResponseAvailable.
            // Step 10.4. If foundPreloadedResource is true and fetchParams’s preloaded response candidate is null,
            // then set fetchParams’s preloaded response candidate to "pending".
            fetch_params.preload_response_candidate = context
                .preloaded_resources
                .lock()
                .unwrap()
                .take(request, client);
        }
    }

    // Step 11. If request’s header list does not contain `Accept`, then:
    set_default_accept(request);

    // Step 12. If request’s header list does not contain `Accept-Language`, then user agents should
    // append (`Accept-Language, an appropriate header value) to request’s header list.
    set_default_accept_language(&mut request.headers);

    // Step 15. If request’s internal priority is null, then use request’s priority, initiator,
    // destination, and render-blocking in an implementation-defined manner to set request’s
    // internal priority to an implementation-defined object.
    // TODO: figure out what a Priority object is.

    // HTTP reserves the keepalive budget when it has a request to send. FetchParams owns
    // the reservation until completion, including while a response body is streaming.
    main_fetch(&mut fetch_params, false, target, &mut None, context).await
}

pub(crate) fn convert_request_to_csp_request(request: &Request) -> Option<csp::Request> {
    // Layout serializes inline SVG to a data image. Only that non-network
    // representation may skip the author policy for the original inline element.
    if request.is_internal_request == InternalRequest::Yes
        && request.destination == Destination::Image
        && request.method == Method::GET
        && request.url_list.len() == 1
        && request
            .current_url()
            .as_str()
            .starts_with("data:image/svg+xml;base64,")
    {
        return None;
    }
    let origin = match &request.origin {
        Origin::Client => return None,
        Origin::Origin(origin) => origin,
    };

    let csp_request = csp::Request {
        url: request.url().into_url(),
        current_url: request.current_url().into_url(),
        origin: origin.clone().into_url_origin(),
        redirect_count: request.redirect_count,
        destination: request.destination,
        initiator: match request.initiator {
            Initiator::Download => csp::Initiator::Download,
            Initiator::ImageSet => csp::Initiator::ImageSet,
            Initiator::Manifest => csp::Initiator::Manifest,
            Initiator::Prefetch => csp::Initiator::Prefetch,
            _ => csp::Initiator::None,
        },
        nonce: request.cryptographic_nonce_metadata.clone(),
        integrity_metadata: request.integrity_metadata.clone(),
        parser_metadata: match request.parser_metadata {
            ParserMetadata::ParserInserted => csp::ParserMetadata::ParserInserted,
            ParserMetadata::NotParserInserted => csp::ParserMetadata::NotParserInserted,
            ParserMetadata::Default => csp::ParserMetadata::None,
        },
    };
    Some(csp_request)
}

/// <https://www.w3.org/TR/CSP/#should-block-request>
pub fn should_request_be_blocked_by_csp(
    csp_request: &csp::Request,
    policy_container: &PolicyContainer,
) -> (csp::CheckResult, Vec<csp::Violation>) {
    policy_container
        .csp_list
        .as_ref()
        .map(|c| c.should_request_be_blocked(csp_request))
        .unwrap_or((csp::CheckResult::Allowed, Vec::new()))
}

/// <https://www.w3.org/TR/CSP/#report-for-request>
pub fn report_violations_for_request_by_csp(
    csp_request: &csp::Request,
    policy_container: &PolicyContainer,
) -> Vec<csp::Violation> {
    policy_container
        .csp_list
        .as_ref()
        .map(|c| c.report_violations_for_request(csp_request))
        .unwrap_or_default()
}

fn should_response_be_blocked_by_csp(
    csp_request: &csp::Request,
    response: &Response,
    policy_container: &PolicyContainer,
) -> (csp::CheckResult, Vec<csp::Violation>) {
    if response.is_network_error() {
        return (csp::CheckResult::Allowed, Vec::new());
    }
    let csp_response = csp::Response {
        url: response
            .actual_response()
            .url()
            .cloned()
            // NOTE(pylbrecht): for WebSocket connections, the URL scheme is converted to http(s)
            // to integrate with fetch(). We need to convert it back to ws(s) to get valid CSP
            // checks.
            // https://github.com/w3c/webappsec-csp/issues/532
            .map(|mut url| {
                match csp_request.url.scheme() {
                    "ws" | "wss" => {
                        url.as_mut_url()
                            .set_scheme(csp_request.url.scheme())
                            .expect("failed to set URL scheme");
                    },
                    _ => {},
                };
                url
            })
            .expect("response must have a url")
            .into_url(),
        redirect_count: csp_request.redirect_count,
    };
    policy_container
        .csp_list
        .as_ref()
        .map(|c| c.should_response_to_request_be_blocked(csp_request, &csp_response))
        .unwrap_or((csp::CheckResult::Allowed, Vec::new()))
}

/// [Main fetch](https://fetch.spec.whatwg.org/#concept-main-fetch)
pub async fn main_fetch(
    fetch_params: &mut FetchParams,
    recursive_flag: bool,
    target: Target<'_>,
    done_chan: &mut DoneChannel,
    context: &FetchContext,
) -> Response {
    // Step 1: Let request be fetchParam's request.
    let request = &mut fetch_params.request;
    if recursive_flag && !authorize_network_request(request, context) {
        return Response::network_error(NetworkError::ResourceLoadError(
            "Request has no verified network origin".into(),
        ));
    }
    send_early_httprequest_to_devtools(request, context);
    // Step 2: Let response be null.
    let mut response = None;

    // Servo internal: return a crash error when a crash error page is needed
    if let Some(ref details) = request.crash {
        response = Some(Response::network_error(NetworkError::Crash(
            details.clone(),
        )));
    }

    // Step 3: If request’s local-URLs-only flag is set and request’s
    // current URL is not local, then set response to a network error.
    if request.local_urls_only
        && !matches!(
            request.current_url().scheme(),
            "about" | "blob" | "data" | "filesystem"
        )
    {
        response = Some(Response::network_error(NetworkError::UnsupportedScheme));
    }

    // The request should have a valid policy_container associated with it.
    // Step 4. Run report Content Security Policy violations for request.
    let csp_request = convert_request_to_csp_request(request);
    if let Some(csp_request) = csp_request.as_ref() {
        // Step 2.2.
        let violations = report_violations_for_request_by_csp(
            csp_request,
            request
                .policy_container
                .policy_container()
                .expect("Always has a valid policycontainer"),
        );

        if !violations.is_empty() {
            target.process_csp_violations(request, violations);
        }
    };

    // Step 5. Upgrade request to a potentially trustworthy URL, if appropriate.
    // Step 6. Upgrade a mixed content request to a potentially trustworthy URL, if appropriate.
    if should_upgrade_request_to_potentially_trustworthy(request, context)
        || should_upgrade_mixed_content_request(request, &context.protocols)
    {
        trace!(
            "upgrading request {:?} targeting {:?}",
            request.id, request.destination
        );
        if let Some(new_scheme) = match request.current_url().scheme() {
            "http" => Some("https"),
            "ws" => Some("wss"),
            _ => None,
        } {
            request
                .current_url_mut()
                .as_mut_url()
                .set_scheme(new_scheme)
                .unwrap();
        }
    } else {
        let insecure_requests_policy = request
            .client
            .as_ref()
            .map(|client| client.insecure_requests_policy);
        trace!(
            "not upgrading request {:?} targeting {:?} with {:?}",
            request.id, request.destination, insecure_requests_policy
        );
    }
    if let Some(csp_request) = csp_request.as_ref() {
        // Step 7. If should request be blocked due to a bad port, should fetching request be blocked
        // as mixed content, or should request be blocked by Content Security Policy returns blocked,
        // then set response to a network error.

        let (check_result, violations) = should_request_be_blocked_by_csp(
            csp_request,
            request
                .policy_container
                .policy_container()
                .expect("Always has a valid policy container"),
        );

        if !violations.is_empty() {
            target.process_csp_violations(request, violations);
        }

        if check_result == csp::CheckResult::Blocked {
            warn!("Request blocked by CSP");
            response = Some(Response::network_error(NetworkError::ContentSecurityPolicy))
        }
    };
    if should_request_be_blocked_due_to_a_bad_port(&request.current_url()) {
        response = Some(Response::network_error(NetworkError::InvalidPort));
    }
    if should_request_be_blocked_as_mixed_content(request, &context.protocols) {
        response = Some(Response::network_error(NetworkError::MixedContent));
    }

    // Step 8: If request’s referrer policy is the empty string, then set request’s referrer policy
    // to request’s policy container’s referrer policy.
    if request.referrer_policy == ReferrerPolicy::EmptyString {
        request.referrer_policy = request
            .policy_container
            .policy_container()
            .expect("Always has a valid policycontainer")
            .get_referrer_policy();
    }

    // Step 9, If request’s referrer is not "no-referrer", then set request’s referrer to the result
    // of invoking determine request’s referrer.
    let referrer_url = match mem::replace(&mut request.referrer, Referrer::NoReferrer) {
        Referrer::NoReferrer => None,
        Referrer::ReferrerUrl(referrer_source) | Referrer::Client(referrer_source) => {
            request.headers.remove(header::REFERER);
            determine_requests_referrer(
                request.referrer_policy,
                referrer_source,
                request.current_url(),
            )
        },
    };
    request.referrer = referrer_url.map_or(Referrer::NoReferrer, Referrer::ReferrerUrl);

    // Step 10.
    context
        .state
        .hsts_list
        .read()
        .apply_hsts_rules(request.current_url_mut());

    // Step 11. If recursive is false, then run the remaining steps in parallel.
    // Not applicable: see fetch_async.

    let current_url = request.current_url();
    let current_scheme = current_url.scheme();

    // Only offer requests that passed the browser's fetch policy to the embedder.
    if response.is_none() {
        response = tokio::select! {
            biased;
            _ = context.cancellation_listener.clone().cancellation_notified() => Some(Response::network_error(NetworkError::LoadCancelled)),
            result = context.request_interceptor.intercept_request(request, &fetch_params.timing_info) => result,
        };
    }

    let mut response = match response {
        Some(response) => response,
        // Step 12. If response is null, then set response to the result
        // of running the steps corresponding to the first matching statement:
        None => {
            let same_origin = if let Origin::Origin(ref origin) = request.origin {
                *origin == request.current_url_with_blob_claim().origin()
            } else {
                false
            };

            // fetchParams’s preloaded response candidate is non-null
            let preloaded = if let Some(receiver) = fetch_params.preload_response_candidate.take() {
                tokio::select! {
                    biased;
                    _ = context.cancellation_listener.clone().cancellation_notified() => Some(Response::network_error(NetworkError::LoadCancelled)),
                    result = receiver => result.ok(),
                }
            } else {
                None
            };
            if let Some(response) = preloaded {
                response.get_resource_timing().inner().preloaded = true;
                response
            }
            // request's current URL's origin is same origin with request's origin, and request's
            // response tainting is "basic"
            else if (same_origin && request.response_tainting == ResponseTainting::Basic) ||
                // request's current URL's scheme is "data"
                current_scheme == "data" ||
                // Note: Although it is not part of the specification, we make an exception here
                // for custom protocols that are explicitly marked as active for fetch.
                context.protocols.is_fetchable(current_scheme) ||
                // request's mode is "navigate" or "websocket"
                matches!(
                    request.mode,
                    RequestMode::WebSocket { .. }
                ) || (request.mode == RequestMode::Navigate && !request.require_network_client)
            {
                // Substep 1. Set request's response tainting to "basic".
                request.response_tainting = ResponseTainting::Basic;

                // Substep 2. Return the result of running scheme fetch given fetchParams.
                scheme_fetch(fetch_params, target, done_chan, context).await
            } else if request.mode == RequestMode::SameOrigin {
                Response::network_error(NetworkError::CrossOriginResponse)
            } else if request.mode == RequestMode::NoCors {
                // Substep 1. If request's redirect mode is not "follow", then return a network error.
                if request.redirect_mode != RedirectMode::Follow {
                    Response::network_error(NetworkError::RedirectError)
                } else {
                    // Substep 2. Set request's response tainting to "opaque".
                    request.response_tainting = ResponseTainting::Opaque;

                    // Substep 3. Return the result of running scheme fetch given fetchParams.
                    scheme_fetch(fetch_params, target, done_chan, context).await
                }
            } else if !matches!(current_scheme, "http" | "https") {
                Response::network_error(NetworkError::UnsupportedScheme)
            } else if request.use_cors_preflight
                || (request.unsafe_request
                    && (!is_cors_safelisted_method(&request.method)
                        || !fetch_params
                            .cors_headers
                            .unsafe_names(&request.headers)
                            .is_empty()))
            {
                // Substep 1. Set request’s response tainting to "cors".
                request.response_tainting = ResponseTainting::CorsTainting;

                // Substep 2. Let corsWithPreflightResponse be the result of running override fetch
                // given "http-fetch", fetchParams, and true.
                let cors_with_preflight_response =
                    http_fetch(fetch_params, true, true, false, target, done_chan, context).await;
                // Substep 3. If corsWithPreflightResponse is a network error, then clear cache entries using request.
                if cors_with_preflight_response.is_network_error() {
                    context
                        .state
                        .cors_cache
                        .write()
                        .clear_entries_for_request(&fetch_params.request);
                }
                // Substep 4. Return corsWithPreflightResponse.
                cors_with_preflight_response
            } else {
                // Substep 1. Set request’s response tainting to "cors".
                request.response_tainting = ResponseTainting::CorsTainting;

                // Substep 2. Return the result of running override fetch given "http-fetch" and fetchParams.
                http_fetch(fetch_params, true, false, false, target, done_chan, context).await
            }
        },
    };

    // Step 13. If recursive is true, then return response.
    if recursive_flag {
        return response;
    }
    // reborrow request to avoid double mutable borrow
    let request = &mut fetch_params.request;

    // Step 14. If response is not a network error and response is not a filtered response, then:
    if !response.is_network_error() && response.internal_response.is_none() {
        // Step 14.1 If request’s response tainting is "cors", then:
        if request.response_tainting == ResponseTainting::CorsTainting {
            // Step 14.1.1 Let headerNames be the result of extracting header list values given
            // `Access-Control-Expose-Headers` and response’s header list.
            let header_names: Option<Vec<HeaderName>> = response
                .headers
                .typed_get::<AccessControlExposeHeaders>()
                .map(|v| v.iter().collect());

            if let Some(ref list) = header_names {
                // Step 14.1.2. If request’s credentials mode is not "include" and headerNames
                // contains `*`, then set response’s CORS-exposed header-name list to all unique
                // header names in response’s header list.
                if request.credentials_mode != CredentialsMode::Include
                    && list.iter().any(|header| header == "*")
                {
                    response.cors_exposed_header_name_list = response
                        .headers
                        .iter()
                        .map(|(name, _)| name.as_str().to_owned())
                        .collect();
                } else {
                    // Step 14.1.3. Otherwise, if headerNames is non-null or failure, then set
                    // response’s CORS-exposed header-name list to headerNames.
                    response.cors_exposed_header_name_list =
                        list.iter().map(|h| h.as_str().to_owned()).collect();
                }
            }
        }

        // Step 14.2 Set response to the following filtered response with response as its internal response,
        // depending on request’s response tainting:
        let response_type = match request.response_tainting {
            ResponseTainting::Basic => ResponseType::Basic,
            ResponseTainting::CorsTainting => ResponseType::Cors,
            ResponseTainting::Opaque => ResponseType::Opaque,
        };
        response = response.to_filtered(response_type);
    }

    let internal_error = {
        // Tests for steps 17 and 18, before step 15 for borrowing concerns.
        let response_is_network_error = response.is_network_error();
        let should_replace_with_nosniff_error = !response_is_network_error
            && should_be_blocked_due_to_nosniff(request.destination, &response.headers);
        let should_replace_with_mime_type_error = !response_is_network_error
            && should_be_blocked_due_to_mime_type(request.destination, &response.headers);
        let should_replace_with_mixed_content = !response_is_network_error
            && should_response_be_blocked_as_mixed_content(request, &response, &context.protocols);
        let sandboxed_opener = !response_is_network_error
            && target.navigation_observer().is_some_and(|observer| {
                observer.blocks_sandboxed_opener_policy(request, &response)
            });
        let frame_blocked = if !response_is_network_error
            && let Some(observer) = target.navigation_observer()
        {
            let (allowed, reports) = net_traits::policy_container::check_frame_policy(
                    &response.actual_response().headers,
                    &request.current_url(),
                    &observer.ancestors,
                    observer.target_sandbox_flags.contains(csp::sandboxing_directive::SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG),
                );
            if !reports.is_empty() {
                target.process_csp_violations(request, reports);
            }
            !allowed
        } else {
            false
        };
        let should_replace_with_csp_error = csp_request.is_some_and(|csp_request| {
            let (check_result, violations) = should_response_be_blocked_by_csp(
                &csp_request,
                &response,
                request
                    .policy_container
                    .policy_container()
                    .expect("Always has a valid policy container"),
            );
            if !violations.is_empty() {
                target.process_csp_violations(request, violations);
            }
            check_result == csp::CheckResult::Blocked
        });

        // Step 15.
        let mut network_error_response = response
            .get_network_error()
            .cloned()
            .map(Response::network_error);

        // Step 15. Let internalResponse be response, if response is a network error;
        // otherwise response’s internal response.
        let response_is_opaque = response.response_type == ResponseType::Opaque;
        let internal_response = if let Some(error_response) = network_error_response.as_mut() {
            error_response
        } else {
            response.actual_response_mut()
        };

        // Step 16. If internalResponse’s URL list is empty, then set it to a clone of request’s URL list.
        if internal_response.url_list.is_empty() {
            internal_response.url_list = request
                .url_list
                .iter()
                .map(|locked_url| locked_url.url())
                .collect();
        }

        // Step 17. Set internalResponse’s redirect taint to request’s redirect-taint.
        internal_response.redirect_taint = request.redirect_taint_for_request();

        // TODO Step 18. If request is a navigation request, then set internalResponse’s navigation
        // timing allow values list to a clone of request’s navigation timing allow values list.

        // TODO Step 19. If request’s timing allow failed flag is unset, then set internalResponse’s
        // timing allow passed flag.

        // Step 20. If response is not a network error and any of the following returns blocked
        // * should internalResponse to request be blocked as mixed content
        // * should internalResponse to request be blocked by Content Security Policy
        // * should internalResponse to request be blocked due to its MIME type
        // * should internalResponse to request be blocked due to nosniff
        let mut blocked_error_response;

        let internal_response = if should_replace_with_nosniff_error {
            // Defer rebinding result
            blocked_error_response = Response::network_error(NetworkError::Nosniff);
            &blocked_error_response
        } else if should_replace_with_mime_type_error {
            // Defer rebinding result
            blocked_error_response =
                Response::network_error(NetworkError::MimeType("Blocked by MIME type".into()));
            &blocked_error_response
        } else if should_replace_with_mixed_content {
            blocked_error_response = Response::network_error(NetworkError::MixedContent);
            &blocked_error_response
        } else if should_replace_with_csp_error || frame_blocked || sandboxed_opener {
            blocked_error_response = Response::network_error(NetworkError::ContentSecurityPolicy);
            &blocked_error_response
        } else {
            internal_response
        };

        // Step 21. If response’s type is "opaque", internalResponse’s status is a range status,
        // internalResponse’s range-requested flag is set, and request’s header list does not
        // contain `Range`, then set response and internalResponse to a network error.
        // Also checking if internal response is a network error to prevent crash from attemtping to
        // read status of a network error if we blocked the request above.
        let internal_response = if !internal_response.is_network_error()
            && response_is_opaque
            && internal_response.status.is_a_range_status()
            && internal_response.range_requested
            && !request.headers.contains_key(RANGE)
        {
            // Defer rebinding result
            blocked_error_response =
                Response::network_error(NetworkError::PartialResponseToNonRangeRequestError);
            &blocked_error_response
        } else {
            internal_response
        };

        // Step 22. If response is not a network error and either request’s method is `HEAD` or `CONNECT`,
        // or internalResponse’s status is a null body status, set internalResponse’s body to null and
        // disregard any enqueuing toward it (if any).
        // NOTE: We check `internal_response` since we did not mutate `response` in the previous steps.
        let not_network_error = !response_is_network_error && !internal_response.is_network_error();
        if not_network_error
            && (is_null_body_status(&internal_response.status)
                || matches!(request.method, Method::HEAD | Method::CONNECT))
        {
            // when Fetch is used only asynchronously, we will need to make sure
            // that nothing tries to write to the body at this point
            let mut body = internal_response.body.lock();
            *body = ResponseBody::Empty;
        }

        internal_response.get_network_error().cloned()
    };

    // Execute deferred rebinding of response.
    if let Some(error) = internal_error {
        // Discard the original stream together with the rejected metadata.
        *done_chan = None;
        response = Response::network_error(error);
    }

    // Step 19. If response is not a network error and any of the following returns blocked
    if !response.is_network_error() && !request.integrity_metadata.is_empty() {
        // Keep bytes inside net until the complete response passes the integrity check.
        if done_chan.is_some() {
            wait_for_response(request, &mut response, None, done_chan, context).await;
            *done_chan = None;
        }
        if response.aborted.load(Ordering::Acquire) {
            response = Response::network_error(NetworkError::LoadCancelled);
        } else if let Some(error) = response.get_network_error().cloned() {
            response = Response::network_error(error);
        } else if !is_response_integrity_valid(&request.integrity_metadata, &response) {
            response = Response::network_error(NetworkError::SubresourceIntegrity);
        }
    }

    if !bind_navigation(target, request, &response, context).await {
        return Response::network_error(NetworkError::LoadCancelled);
    }

    // Record worker-script policy only for the final non-error response, after
    // all response-blocking filters (nosniff, MIME, mixed content, CSP) have
    // replaced blocked responses with network errors.
    if is_worker_script_destination(request.destination) {
        context
            .preloaded_resources
            .lock()
            .unwrap()
            .record_worker_script_response(request, &response);
    }

    // Step 20.
    if request.synchronous {
        // process_response is not supposed to be used
        // by sync fetch, but we overload it here for simplicity
        target.process_response(request, &response);
        wait_for_response(request, &mut response, Some(target), done_chan, context).await;
        // overloaded similarly to process_response
        target.process_response_eof(request, &response);
        return response;
    }

    // Step 21.
    if request.body.is_some() && matches!(current_scheme, "http" | "https") {
        // XXXManishearth: We actually should be calling process_request
        // in http_network_fetch. However, we can't yet follow the request
        // upload progress, so I'm keeping it here for now and pretending
        // the body got sent in one chunk
        target.process_request_body(request);
    }

    // Step 22.
    target.process_response(request, &response);
    // Send Response to Devtools
    send_response_to_devtools(request, context, &response, None);
    send_security_info_to_devtools(request, context, &response);

    // Step 23.
    wait_for_response(request, &mut response, Some(target), done_chan, context).await;

    // Step 24.
    target.process_response_eof(request, &response);
    // Send Response to Devtools
    // This is done after process_response_eof to ensure that the body is fully
    // processed before sending the response to Devtools.
    send_response_to_devtools(request, context, &response, None);

    // Steps 25-27.
    // TODO: remove this line when only asynchronous fetches are used
    response
}

async fn wait_for_response(
    request: &Request,
    response: &mut Response,
    target: Option<Target<'_>>,
    done_chan: &mut DoneChannel,
    _context: &FetchContext,
) {
    #[cfg(feature = "devtools")]
    let report_body = target.is_some() && _context.devtools_chan.is_some();
    let mut discard = net_traits::DiscardFetch;
    let target = target.unwrap_or(&mut discard);
    if let Some(ref mut ch) = *done_chan {
        #[cfg(feature = "devtools")]
        let mut devtools_body = report_body.then(DevtoolsBodyBuffer::default);
        loop {
            match ch.1.recv().await {
                Some(Data::ContentLength(length)) => {
                    target.process_response_length_hint(request, length);
                },
                Some(Data::Payload(bytes, backpressure_guard)) => {
                    if let Some(guard) = backpressure_guard
                        && target.accept_backpressure()
                    {
                        guard.disarm();
                    }
                    #[cfg(feature = "devtools")]
                    if let Some(body) = devtools_body.as_mut() {
                        body.append_chunk(&bytes);
                    }
                    target.process_response_chunk(request, bytes);
                },
                Some(Data::Error(network_error)) => {
                    if network_error == NetworkError::DecompressionError {
                        response.termination_reason = Some(TerminationReason::Fatal);
                    }
                    response.set_network_error(network_error);

                    break;
                },
                Some(Data::Done) => {
                    #[cfg(feature = "devtools")]
                    let devtools_response_body =
                        devtools_body.map(DevtoolsBodyBuffer::into_response_body);
                    #[cfg(feature = "devtools")]
                    if report_body {
                        send_response_to_devtools(
                            request,
                            _context,
                            response,
                            devtools_response_body,
                        );
                    }
                    break;
                },
                Some(Data::Cancelled) => {
                    response.aborted.store(true, Ordering::Release);
                    break;
                },

                None => {
                    response.set_network_error(NetworkError::ConnectionFailure);
                    break;
                },
            }
        }
    } else {
        match *response.actual_response().body.lock() {
            ResponseBody::Done(ref vec) if !vec.is_empty() => {
                // in case there was no channel to wait for, the body was
                // obtained synchronously via scheme_fetch for data/file/about/etc
                // We should still send the body across as a chunk
                for chunk in vec.chunks(64 * 1024) {
                    target.process_response_chunk(request, Bytes::copy_from_slice(chunk));
                }
                #[cfg(feature = "devtools")]
                if report_body {
                    // Now that we've replayed the entire cached body,
                    // notify the DevTools server with the full Response.
                    let (data, truncated, content_size) = body_for_devtools(vec);
                    send_response_to_devtools(
                        request,
                        _context,
                        response,
                        Some(devtools_traits::HttpResponseBody {
                            data: Bytes::from(data),
                            truncated,
                            content_size,
                        }),
                    );
                }
            },
            ResponseBody::Done(_) | ResponseBody::Empty => {},
            _ => unreachable!(),
        }
    }
}

fn create_blank_reply(url: ServoUrl, timing_type: ResourceTimingType) -> Response {
    let mut response = Response::new(url, ResourceFetchTiming::new(timing_type));
    response
        .headers
        .typed_insert(ContentType::from(mime::TEXT_HTML_UTF_8));
    *response.body.lock() = ResponseBody::Done(vec![]);
    response.status = HttpStatus::default();
    response
}

fn create_about_memory(url: ServoUrl, timing_type: ResourceTimingType) -> Response {
    let mut response = Response::new(url, ResourceFetchTiming::new(timing_type));
    response
        .headers
        .typed_insert(ContentType::from(mime::TEXT_HTML_UTF_8));
    *response.body.lock() =
        ResponseBody::Done(resources::read_bytes(Resource::AboutMemoryHTML).into_vec());
    response.status = HttpStatus::default();
    response
}

/// [Scheme fetch](https://fetch.spec.whatwg.org#scheme-fetch)
async fn scheme_fetch(
    fetch_params: &mut FetchParams,
    target: Target<'_>,
    done_chan: &mut DoneChannel,
    context: &FetchContext,
) -> Response {
    // Step 1: If fetchParams is canceled, then return the appropriate network error for fetchParams.

    // Step 2: Let request be fetchParams’s request.
    let request = &mut fetch_params.request;
    let url_and_blob_lock = request.current_url_with_blob_claim();

    let scheme = url_and_blob_lock.scheme();
    match scheme {
        "about" if url_and_blob_lock.path() == "blank" => {
            create_blank_reply(url_and_blob_lock.url(), request.timing_type())
        },
        "about" if url_and_blob_lock.path() == "memory" => {
            create_about_memory(url_and_blob_lock.url(), request.timing_type())
        },

        "http" | "https" => {
            http_fetch(
                fetch_params,
                false,
                false,
                false,
                target,
                done_chan,
                context,
            )
            .await
        },

        _ => match context.protocols.get(scheme) {
            Some(handler) => handler.load(request, done_chan, context).await,
            None => Response::network_error(NetworkError::UnsupportedScheme),
        },
    }
}

fn is_null_body_status(status: &HttpStatus) -> bool {
    matches!(
        status.try_code(),
        Some(StatusCode::SWITCHING_PROTOCOLS)
            | Some(StatusCode::NO_CONTENT)
            | Some(StatusCode::RESET_CONTENT)
            | Some(StatusCode::NOT_MODIFIED)
    )
}

/// <https://fetch.spec.whatwg.org/#should-response-to-request-be-blocked-due-to-nosniff?>
pub fn should_be_blocked_due_to_nosniff(
    destination: Destination,
    response_headers: &HeaderMap,
) -> bool {
    // Step 1
    if !determine_nosniff(response_headers) {
        return false;
    }

    // Step 2
    // Note: an invalid MIME type will produce a `None`.
    let mime_type = extract_mime_type_as_mime(response_headers);

    /// <https://html.spec.whatwg.org/multipage/#scriptingLanguages>
    #[inline]
    fn is_javascript_mime_type(mime_type: &Mime) -> bool {
        let javascript_mime_types: [Mime; 16] = [
            "application/ecmascript".parse().unwrap(),
            "application/javascript".parse().unwrap(),
            "application/x-ecmascript".parse().unwrap(),
            "application/x-javascript".parse().unwrap(),
            "text/ecmascript".parse().unwrap(),
            "text/javascript".parse().unwrap(),
            "text/javascript1.0".parse().unwrap(),
            "text/javascript1.1".parse().unwrap(),
            "text/javascript1.2".parse().unwrap(),
            "text/javascript1.3".parse().unwrap(),
            "text/javascript1.4".parse().unwrap(),
            "text/javascript1.5".parse().unwrap(),
            "text/jscript".parse().unwrap(),
            "text/livescript".parse().unwrap(),
            "text/x-ecmascript".parse().unwrap(),
            "text/x-javascript".parse().unwrap(),
        ];

        javascript_mime_types
            .iter()
            .any(|mime| mime.type_() == mime_type.type_() && mime.subtype() == mime_type.subtype())
    }

    match mime_type {
        // Step 4
        Some(ref mime_type) if destination.is_script_like() => !is_javascript_mime_type(mime_type),
        // Step 5
        Some(ref mime_type) if destination == Destination::Style => {
            mime_type.type_() != mime::TEXT || mime_type.subtype() != mime::CSS
        },

        None if destination == Destination::Style || destination.is_script_like() => true,
        // Step 6
        _ => false,
    }
}

/// <https://fetch.spec.whatwg.org/#should-response-to-request-be-blocked-due-to-mime-type?>
fn should_be_blocked_due_to_mime_type(
    destination: Destination,
    response_headers: &HeaderMap,
) -> bool {
    // Step 1: Let mimeType be the result of extracting a MIME type from response’s header list.
    let mime_type: mime::Mime = match extract_mime_type_as_mime(response_headers) {
        Some(mime_type) => mime_type,
        // Step 2: If mimeType is failure, then return allowed.
        None => return false,
    };

    // Step 3: Let destination be request’s destination.
    // Step 4: If destination is script-like and one of the following is true, then return blocked:
    //    - mimeType’s essence starts with "audio/", "image/", or "video/".
    //    - mimeType’s essence is "text/csv".
    // Step 5: Return allowed.
    destination.is_script_like()
        && match mime_type.type_() {
            mime::AUDIO | mime::VIDEO | mime::IMAGE => true,
            mime::TEXT if mime_type.subtype() == mime::CSV => true,
            _ => false,
        }
}

/// <https://fetch.spec.whatwg.org/#block-bad-port>
pub fn should_request_be_blocked_due_to_a_bad_port(url: &ServoUrl) -> bool {
    // Step 1. Let url be request’s current URL.
    // NOTE: We receive the request url as an argument

    // Step 2. If url’s scheme is an HTTP(S) scheme and url’s port is a bad port, then return blocked.
    let is_http_scheme = matches!(url.scheme(), "http" | "https");
    let is_bad_port = url.port().is_some_and(is_bad_port);
    if is_http_scheme && is_bad_port {
        return true;
    }

    // Step 3. Return allowed.
    false
}

fn request_url_is_potentially_trustworthy(
    request: &Request,
    protocol_registry: &ProtocolRegistry,
) -> bool {
    let url = request.current_url();
    if is_url_potentially_trustworthy(protocol_registry, &url) {
        return true;
    }
    // A blob URL created by a secure data: worker has an opaque origin that
    // cannot be serialized as trustworthy in the blob URL itself. Its
    // browser-issued blob claim carries the worker origin, including the
    // secure-context data-worker flag, so consult it before blocking the
    // fetch as mixed content.
    if url.scheme() != "blob" || request.url_list.len() != 1 {
        return false;
    }
    let claim = request.current_url_with_blob_claim();
    claim.has_consistent_claim() &&
        claim.token().is_some_and(|token| {
            token.origin.is_potentially_trustworthy() ||
                token.origin.is_for_data_worker_from_secure_context()
        })
}

/// <https://w3c.github.io/webappsec-mixed-content/#should-block-fetch>
pub fn should_request_be_blocked_as_mixed_content(
    request: &Request,
    protocol_registry: &ProtocolRegistry,
) -> bool {
    // Step 1. Return allowed if one or more of the following conditions are met:
    // 1.1. Does settings prohibit mixed security contexts?
    // returns "Does Not Restrict Mixed Security Contexts" when applied to request’s client.
    if do_settings_prohibit_mixed_security_contexts(request)
        == MixedSecurityProhibited::NotProhibited
    {
        return false;
    }

    // 1.2. request’s URL is a potentially trustworthy URL.
    if request_url_is_potentially_trustworthy(request, protocol_registry) {
        return false;
    }

    // 1.3. The user agent has been instructed to allow mixed content.

    // 1.4. request’s destination is "document", and request’s target browsing context has
    // no parent browsing context.
    //
    // Only top-level document navigations are exempt. A nested browsing
    // context's navigation uses the `Document` destination as well, and must
    // still be blocked/upgraded as mixed content based on the browser-attested
    // nesting flag in the request client.
    if request.destination == Destination::Document
        && !request
            .client
            .as_ref()
            .is_some_and(|client| client.is_nested_browsing_context)
    {
        return false;
    }

    true
}

/// <https://w3c.github.io/webappsec-mixed-content/#should-block-response>
pub fn should_response_be_blocked_as_mixed_content(
    request: &Request,
    response: &Response,
    protocol_registry: &ProtocolRegistry,
) -> bool {
    // Step 1. Return allowed if one or more of the following conditions are met:
    // 1.1. Does settings prohibit mixed security contexts? returns Does Not Restrict Mixed Content
    // when applied to request’s client.
    if do_settings_prohibit_mixed_security_contexts(request)
        == MixedSecurityProhibited::NotProhibited
    {
        return false;
    }

    // 1.2. response’s url is a potentially trustworthy URL.
    let response_url = response.actual_response().url();
    if response_url
        .is_some_and(|response_url| is_url_potentially_trustworthy(protocol_registry, response_url))
    {
        return false;
    }
    if response_url.is_some_and(|response_url| {
        response_url.scheme() == "blob" && *response_url == request.current_url()
    }) && request_url_is_potentially_trustworthy(request, protocol_registry)
    {
        return false;
    }

    // 1.3. TODO: The user agent has been instructed to allow mixed content.

    // 1.4. request’s destination is "document", and request’s target browsing context
    // has no parent browsing context.
    if request.destination == Destination::Document
        && !request
            .client
            .as_ref()
            .is_some_and(|client| client.is_nested_browsing_context)
    {
        return false;
    }

    true
}

/// <https://fetch.spec.whatwg.org/#bad-port>
fn is_bad_port(port: u16) -> bool {
    static BAD_PORTS: [u16; 83] = [
        0, 1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95,
        101, 102, 103, 104, 109, 110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179,
        389, 427, 465, 512, 513, 514, 515, 526, 530, 531, 532, 540, 548, 554, 556, 563, 587, 601,
        636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566,
        6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
    ];

    BAD_PORTS.binary_search(&port).is_ok()
}

// TODO : Investigate and need to revisit again
pub fn is_form_submission_request(request: &Request) -> bool {
    let content_type = request.headers.typed_get::<ContentType>();
    content_type.is_some_and(|ct| {
        let mime: Mime = ct.into();
        mime.type_() == mime::APPLICATION && mime.subtype() == mime::WWW_FORM_URLENCODED
    })
}

/// <https://w3c.github.io/webappsec-upgrade-insecure-requests/#upgrade-request>
fn should_upgrade_request_to_potentially_trustworthy(
    request: &mut Request,
    context: &FetchContext,
) -> bool {
    fn should_upgrade_navigation_request(request: &Request) -> bool {
        // Step 2.1 If request is a form submission, skip the remaining substeps, and continue upgrading request.
        if is_form_submission_request(request) {
            return true;
        }

        // Step 2.2 If request’s client's target browsing context is a nested browsing context,
        // skip the remaining substeps and continue upgrading request.
        if request
            .client
            .as_ref()
            .is_some_and(|client| client.is_nested_browsing_context)
        {
            return true;
        }

        // Step 2.3  Let tuple be a tuple of request’s URL's host and port.
        let tuple = match request.url().origin() {
            ImmutableOrigin::Opaque(_) => None,
            ImmutableOrigin::Tuple(_, host, port) => Some(UpgradeInsecureNavigations {
                host: host.to_string(),
                port,
            }),
        };

        // Step 2.4 If tuple is contained in client's upgrade insecure navigations set,
        // then skip the remaining substeps, and continue upgrading request.
        if let Some(tuple) = tuple
            && request
                .client
                .as_ref()
                .is_some_and(|client| client.upgrade_insecure_navigations_set.contains(&tuple))
        {
            return true;
        }

        // Step 2.5 Return without further modifying request
        false
    }

    // Step 1. If request is a navigation request,
    if request.is_navigation_request() {
        // Append a header named Upgrade-Insecure-Requests with a value of 1 to
        // request’s header list if any of the following criteria are met:
        // * request’s URL is not a potentially trustworthy URL
        // * request’s URL's host is not a preloadable HSTS host
        if !is_url_potentially_trustworthy(&context.protocols, &request.current_url())
            || request
                .current_url()
                .host_str()
                .is_none_or(|host| context.state.hsts_list.read().is_host_secure(host))
        {
            debug!("Appending the Upgrade-Insecure-Requests header to request’s header list");
            request
                .headers
                .insert("Upgrade-Insecure-Requests", HeaderValue::from_static("1"));
        }

        if !should_upgrade_navigation_request(request) {
            return false;
        }
    }

    // Step 3. Let upgrade state be the result of executing
    // §4.2 Should insecure requests be upgraded for client? upon request's client.
    // Step 4. If upgrade state is "Do Not Upgrade", return without modifying request.
    request
        .client
        .as_ref()
        .is_some_and(|client| client.insecure_requests_policy == InsecureRequestsPolicy::Upgrade)
}

#[derive(Debug, PartialEq)]
pub enum MixedSecurityProhibited {
    Prohibited,
    NotProhibited,
}

/// <https://w3c.github.io/webappsec-mixed-content/#categorize-settings-object>
fn do_settings_prohibit_mixed_security_contexts(request: &Request) -> MixedSecurityProhibited {
    let Some(ref client) = request.client else {
        return MixedSecurityProhibited::NotProhibited;
    };

    let Origin::Origin(ref origin) = client.origin else {
        unreachable!("Settings' origin is never a \"client\"");
    };

    // Step 1. If settings’ origin is a potentially trustworthy origin,
    // then return "Prohibits Mixed Security Contexts".
    // NOTE: Workers created from a data: url are secure if they were created from secure contexts
    if origin.is_potentially_trustworthy() || origin.is_for_data_worker_from_secure_context() {
        return MixedSecurityProhibited::Prohibited;
    }

    // Step 2.2. For each navigable navigable in document’s ancestor navigables:
    // Step 2.2.1. If navigable’s active document's origin is a potentially trustworthy origin,
    // then return "Prohibits Mixed Security Contexts".
    if client.has_trustworthy_ancestor_origin {
        return MixedSecurityProhibited::Prohibited;
    }

    MixedSecurityProhibited::NotProhibited
}

/// <https://w3c.github.io/webappsec-mixed-content/#upgrade-algorithm>
fn should_upgrade_mixed_content_request(
    request: &Request,
    protocol_registry: &ProtocolRegistry,
) -> bool {
    let url = request.url();
    // Step 1.1 : request’s URL is a potentially trustworthy URL.
    if is_url_potentially_trustworthy(protocol_registry, &url) {
        return false;
    }

    // Step 1.2 : request’s URL’s host is an IP address.
    match url.host() {
        Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => return false,
        _ => (),
    }

    // Step 1.3
    if do_settings_prohibit_mixed_security_contexts(request)
        == MixedSecurityProhibited::NotProhibited
    {
        return false;
    }

    // Step 1.4 : request’s destination is not "image", "audio", or "video".
    if !matches!(
        request.destination,
        Destination::Audio | Destination::Image | Destination::Video
    ) {
        return false;
    }

    // Step 1.5 : request’s destination is "image" and request’s initiator is "imageset".
    if request.destination == Destination::Image && request.initiator == Initiator::ImageSet {
        return false;
    }

    true
}

#[cfg(test)]
mod policy_request_tests {
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::RequestBuilder;

    use super::*;

    #[test]
    fn inline_svg_layout_image_is_the_only_internal_csp_exception() {
        let origin = ServoUrl::parse("https://shop.example/").unwrap().origin();
        for (url, kind, method, exempt) in [
            (
                "data:image/svg+xml;base64,PHN2Zy8+",
                Destination::Image,
                Method::GET,
                true,
            ),
            (
                "data:image/svg+xml;base64,PHN2Zy8+",
                Destination::Document,
                Method::GET,
                false,
            ),
            (
                "data:image/svg+xml;base64,PHN2Zy8+",
                Destination::Image,
                Method::POST,
                false,
            ),
            (
                "https://shop.example/image.svg",
                Destination::Image,
                Method::GET,
                false,
            ),
        ] {
            let request = RequestBuilder::new(
                None,
                UrlWithBlobClaim::for_url(ServoUrl::parse(url).unwrap()).unwrap(),
                Referrer::NoReferrer,
            )
            .origin(origin.clone())
            .destination(kind)
            .method(method)
            .is_internal_request(InternalRequest::Yes)
            .build();
            assert_eq!(convert_request_to_csp_request(&request).is_none(), exempt);
        }
    }

    #[test]
    fn mixed_content_blocks_nested_document_navigation_but_not_top_level() {
        use net_traits::request::{
            InsecureRequestsPolicy, Origin as RequestOrigin, Referrer, RequestClient, RequestMode,
        };
        use net_traits::{ResourceFetchTiming, ResourceTimingType};

        fn mixed_request(
            initiator: &str,
            target: &str,
            destination: Destination,
            nested: bool,
            trustworthy_ancestor: bool,
        ) -> Request {
            let initiator = ServoUrl::parse(initiator).unwrap();
            let target = ServoUrl::parse(target).unwrap();
            let site = net_traits::pub_domains::Site::from_origin(&initiator.origin());
            let client = RequestClient {
                network_worker_token: None,
                network_document_token: None,
                network_worker_context_token: None,
                network_creator_worker_token: None,
                preloaded_resources: Default::default(),
                policy_container: Default::default(),
                origin: RequestOrigin::Origin(initiator.origin()),
                is_nested_browsing_context: nested,
                insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
                upgrade_insecure_navigations_set: Default::default(),
                has_trustworthy_ancestor_origin: trustworthy_ancestor,
                network_partition_key: Some(site),
            };
            RequestBuilder::new(
                None,
                UrlWithBlobClaim::from_url_without_having_claimed_blob(target),
                Referrer::NoReferrer,
            )
            .mode(RequestMode::Navigate)
            .destination(destination)
            .client(client)
            .build()
        }

        let protocols = ProtocolRegistry::default();
        let top_level = mixed_request(
            "https://secure.test/",
            "http://mixed.test/frame",
            Destination::Document,
            false,
            false,
        );
        assert!(
            !should_request_be_blocked_as_mixed_content(&top_level, &protocols),
            "top-level document navigation to HTTP is exempt from mixed content blocking"
        );
        let nested = mixed_request(
            "https://secure.test/",
            "http://mixed.test/frame",
            Destination::Document,
            true,
            false,
        );
        assert!(
            should_request_be_blocked_as_mixed_content(&nested, &protocols),
            "nested document navigation to HTTP is active mixed content"
        );
        let ancestor_secure = mixed_request(
            "http://frame.test/",
            "http://mixed.test/frame",
            Destination::Document,
            true,
            true,
        );
        assert!(
            should_request_be_blocked_as_mixed_content(&ancestor_secure, &protocols),
            "an HTTP subframe inside a trustworthy ancestor must block mixed content"
        );
        let secure_nested = mixed_request(
            "https://secure.test/",
            "https://mixed.test/frame",
            Destination::Document,
            true,
            false,
        );
        assert!(!should_request_be_blocked_as_mixed_content(
            &secure_nested,
            &protocols
        ));

        let http_response = Response::new(
            ServoUrl::parse("http://mixed.test/frame").unwrap(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        assert!(!should_response_be_blocked_as_mixed_content(
            &top_level,
            &http_response,
            &protocols
        ));
        assert!(should_response_be_blocked_as_mixed_content(
            &nested,
            &http_response,
            &protocols
        ));
        assert!(should_response_be_blocked_as_mixed_content(
            &ancestor_secure,
            &http_response,
            &protocols
        ));
        let https_response = Response::new(
            ServoUrl::parse("https://mixed.test/frame").unwrap(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        assert!(!should_response_be_blocked_as_mixed_content(
            &secure_nested,
            &https_response,
            &protocols
        ));
    }

    #[test]
    fn secure_data_worker_blob_claim_is_potentially_trustworthy() {
        use net_traits::blob_url_store::{
            BlobToken, BlobTokenCommunicator, TokenSerializationGuard,
        };
        use net_traits::request::{
            InsecureRequestsPolicy, Origin as RequestOrigin, Referrer, RequestClient,
        };
        use net_traits::{ResourceFetchTiming, ResourceTimingType};
        use servo_url::ImmutableOrigin;
        use uuid::Uuid;

        let protocols = ProtocolRegistry::default();
        let creator = ServoUrl::parse("https://secure.test/page").unwrap();
        let request_origin = creator.origin();
        let site = net_traits::pub_domains::Site::from_origin(&request_origin);
        let client = RequestClient {
            network_worker_token: None,
            network_document_token: None,
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: Default::default(),
            origin: RequestOrigin::Origin(request_origin.clone()),
            is_nested_browsing_context: false,
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: false,
            network_partition_key: Some(site),
        };
        let make_blob_request = |claim_origin: ImmutableOrigin| {
            let file_id = Uuid::new_v4();
            let blob_url = ServoUrl::parse(&format!("blob:null/{file_id}")).unwrap();
            let token = BlobToken {
                token: Uuid::new_v4(),
                file_id,
                disowned: false,
                origin: claim_origin,
                communicator: BlobTokenCommunicator::stub_for_testing(),
            };
            let request = RequestBuilder::new(
                None,
                UrlWithBlobClaim::new(blob_url.clone(), Some(TokenSerializationGuard::new(token))),
                Referrer::NoReferrer,
            )
            .origin(request_origin.clone())
            .client(client.clone())
            .destination(Destination::None)
            .build();
            (request, blob_url)
        };

        let (secure_request, secure_url) =
            make_blob_request(ImmutableOrigin::new_opaque_data_url_worker());
        assert!(!should_request_be_blocked_as_mixed_content(
            &secure_request,
            &protocols
        ));
        let secure_response = Response::new(
            secure_url,
            ResourceFetchTiming::new(ResourceTimingType::Resource),
        );
        assert!(!should_response_be_blocked_as_mixed_content(
            &secure_request,
            &secure_response,
            &protocols
        ));

        let (insecure_request, insecure_url) = make_blob_request(ImmutableOrigin::new_opaque());
        assert!(should_request_be_blocked_as_mixed_content(
            &insecure_request,
            &protocols
        ));
        let insecure_response = Response::new(
            insecure_url,
            ResourceFetchTiming::new(ResourceTimingType::Resource),
        );
        assert!(should_response_be_blocked_as_mixed_content(
            &insecure_request,
            &insecure_response,
            &protocols
        ));
    }
}
