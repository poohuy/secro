/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::hash_map::Entry;
use std::future;
use std::future::Future;
use std::pin::Pin;

use http::StatusCode;
use log::error;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::Request;
use net_traits::response::Response;
use net_traits::{DiscardFetch, NetworkError};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_url::ServoUrl;
use url::Position;

use crate::fetch::methods::{DoneChannel, FetchContext, fetch};

mod blob;
mod data;
pub(crate) mod file;

use blob::BlobProtocolHander;
use data::DataProtocolHander;
use file::FileProtocolHander;

type FutureResponse<'a> = Pin<Box<dyn Future<Output = Response> + Send + 'a>>;

// The set of schemes that can't be registered by the embedder.
static FORBIDDEN_SCHEMES: [&str; 7] = ["http", "https", "chrome", "about", "data", "blob", "file"];

pub trait ProtocolHandler: Send + Sync {
    /// A list of schema-less URLs that can be resolved against this handler's
    /// scheme. These URLs will be granted access to the `navigator.servo`
    /// interface to perform privileged operations that manipulate Servo internals.
    fn privileged_paths(&self) -> &'static [&'static str] {
        &[]
    }

    /// Additional internal documents that use packaged resources without privileged DOM APIs.
    fn unprivileged_document_paths(&self) -> &'static [&'static str] {
        &[]
    }

    /// Check protocol-specific access before Fetch considers preloads or embedder responses.
    fn allows_request(&self, _request: &Request, _context: &FetchContext) -> bool {
        true
    }

    /// Triggers the load of a resource for this protocol and returns a future
    /// that will produce a Response. Even if the protocol is not backed by a
    /// http endpoint, it is recommended to a least provide:
    /// - A relevant status code.
    /// - A Content Type.
    fn load<'a>(
        &'a self,
        request: &'a mut Request,
        done_chan: &mut DoneChannel,
        context: &FetchContext,
    ) -> FutureResponse<'a>;

    /// Specify if resources served by that protocol can be retrieved
    /// with `fetch()` without no-cors mode to allow the caller direct
    /// access to the resource content.
    fn is_fetchable(&self) -> bool {
        false
    }

    /// Specify if this custom protocol can be used in a [secure context]
    ///
    /// Note: this only works for bypassing mixed content checks right now
    ///
    /// [secure context]: https://developer.mozilla.org/en-US/docs/Web/Security/Secure_Contexts
    fn is_secure(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct ProtocolRegistry {
    pub(crate) handlers: FxHashMap<String, Box<dyn ProtocolHandler>>, // Maps scheme -> handler
    /// Schemes installed by Servo itself. They must never be treated as
    /// embedder-registered navigation schemes.
    internal_schemes: FxHashSet<String>,
}

#[derive(Clone, Copy, Debug)]
pub enum ProtocolRegisterError {
    ForbiddenScheme,
    InvalidScheme,
    SchemeAlreadyRegistered,
}

/// Normalizes and validates a URL scheme. Schemes are case-insensitive and
/// compared in their lower-case form throughout the registry. Valid schemes
/// follow RFC 3986 (`ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`).
fn normalized_scheme(scheme: &str) -> Result<String, ProtocolRegisterError> {
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return Err(ProtocolRegisterError::InvalidScheme);
    };
    if !first.is_ascii_alphabetic()
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return Err(ProtocolRegisterError::InvalidScheme);
    }
    Ok(scheme.to_ascii_lowercase())
}

impl ProtocolRegistry {
    pub fn with_internal_protocols() -> Self {
        let mut registry = Self::default();
        registry.register_internal("data", DataProtocolHander::default());
        registry.register_internal("blob", BlobProtocolHander::default());
        registry.register_internal("file", FileProtocolHander::default());
        registry
    }

    fn register_internal(&mut self, scheme: &str, handler: impl ProtocolHandler + 'static) {
        let scheme = scheme.to_ascii_lowercase();
        self.handlers.insert(scheme.clone(), Box::new(handler));
        self.internal_schemes.insert(scheme);
    }

    /// Do not allow users to enter an arbitrary protocol as this can lead to slowdowns.
    pub fn register(
        &mut self,
        scheme: &str,
        handler: impl ProtocolHandler + 'static,
    ) -> Result<(), ProtocolRegisterError> {
        let scheme = normalized_scheme(scheme)?;
        if FORBIDDEN_SCHEMES.contains(&scheme.as_str()) {
            error!("Protocol handler for '{scheme}' is not allowed to be registered.");
            return Err(ProtocolRegisterError::ForbiddenScheme);
        }

        if let Entry::Vacant(entry) = self.handlers.entry(scheme.clone()) {
            entry.insert(Box::new(handler));
            Ok(())
        } else {
            error!("Protocol handler for '{scheme}' is already registered.");
            Err(ProtocolRegisterError::SchemeAlreadyRegistered)
        }
    }

    pub fn register_page_content_handler(
        &mut self,
        scheme: String,
        url: String,
    ) -> Result<(), ProtocolRegisterError> {
        let scheme = normalized_scheme(&scheme)?;
        self.register(
            &scheme.clone(),
            WebPageContentProtocolHandler { url, scheme },
        )
    }

    pub fn get(&self, scheme: &str) -> Option<&dyn ProtocolHandler> {
        self.handlers
            .get(scheme)
            .or_else(|| self.handlers.get(&scheme.to_ascii_lowercase()))
            .map(|handler| handler.as_ref())
    }

    /// Names of embedder-registered protocol schemes, excluding internal
    /// Servo protocols (`data`, `blob`, `file`, and any future internal
    /// scheme installed via [`Self::with_internal_protocols`]).
    pub fn registered_schemes(&self) -> Vec<String> {
        self.handlers
            .keys()
            .filter(|scheme| !self.internal_schemes.contains(*scheme))
            .cloned()
            .collect()
    }

    pub fn merge(&mut self, other: ProtocolRegistry) {
        let ProtocolRegistry {
            mut handlers,
            internal_schemes,
        } = other;
        for (scheme, handler) in handlers.drain() {
            let Ok(scheme) = normalized_scheme(&scheme) else {
                error!("Protocol handler for '{scheme}' has an invalid scheme name.");
                continue;
            };
            if internal_schemes.contains(&scheme) {
                if self.internal_schemes.contains(&scheme) {
                    continue;
                }
                // Internal handlers always win over an embedder registration
                // with the same scheme name.
                self.handlers.insert(scheme.clone(), handler);
                self.internal_schemes.insert(scheme);
                continue;
            }
            if FORBIDDEN_SCHEMES.contains(&scheme.as_str()) {
                error!("Protocol handler for '{scheme}' is not allowed to be registered.");
                continue;
            }
            if let Entry::Vacant(entry) = self.handlers.entry(scheme) {
                entry.insert(handler);
            }
        }
    }

    pub fn is_fetchable(&self, scheme: &str) -> bool {
        self.get(scheme)
            .is_some_and(|handler| handler.is_fetchable())
    }

    pub fn is_secure(&self, scheme: &str) -> bool {
        self.get(scheme).is_some_and(|handler| handler.is_secure())
    }

    pub fn privileged_urls(&self) -> Vec<ServoUrl> {
        self.document_urls(|handler| handler.privileged_paths())
    }

    pub fn unprivileged_document_urls(&self) -> Vec<ServoUrl> {
        self.document_urls(|handler| handler.unprivileged_document_paths())
    }

    fn document_urls(
        &self,
        paths_for: impl Fn(&dyn ProtocolHandler) -> &'static [&'static str],
    ) -> Vec<ServoUrl> {
        self.handlers
            .iter()
            .flat_map(|(scheme, handler)| {
                let paths = paths_for(handler.as_ref());
                paths
                    .iter()
                    .filter_map(move |path| ServoUrl::parse(&format!("{scheme}:{path}")).ok())
            })
            .collect()
    }
}

struct WebPageContentProtocolHandler {
    url: String,
    scheme: String,
}

impl ProtocolHandler for WebPageContentProtocolHandler {
    /// <https://html.spec.whatwg.org/multipage/#protocol-handler-invocation>
    fn load<'a>(
        &'a self,
        request: &'a mut Request,
        _done_chan: &mut DoneChannel,
        context: &FetchContext,
    ) -> FutureResponse<'a> {
        let mut url = request.current_url();
        // Step 1. Assert: inputURL's scheme is normalizedScheme.
        if url.scheme() != self.scheme {
            return Box::pin(future::ready(Response::network_error(
                NetworkError::ProtocolHandlerSubstitutionError,
            )));
        }
        // Step 2. Set the username given inputURL and the empty string.
        //
        // Ignore errors if no username can be set, which depending on the
        // URL in the scheme handler might be bogus. For example, with a
        // `mailto:` handler, it doesn't have a base. See the
        // documentation at [`url::Url::set_username`]
        let _ = url.set_username("");

        // Step 3. Set the password given inputURL and the empty string.
        //
        // Ignore errors if no password can be set, which depending on the
        // URL in the scheme handler might be bogus. For example, with a
        // `mailto:` handler, it doesn't have a base. See the
        // documentation at [`url::Url::set_password`]
        let _ = url.set_password(None);

        // Step 4. Let inputURLString be the serialization of inputURL.
        // Step 5. Let encodedURL be the result of running UTF-8 percent-encode on inputURLString using the component percent-encode set.
        //
        // Url is already UTF-8, so encoding isn't required
        let encoded_url = &url[Position::AfterScheme..][1..];
        // Step 6. Let handlerURLString be normalizedURLString.
        // Step 7. Replace the first instance of "%s" in handlerURLString with encodedURL.
        let handler_url_string = self.url.replacen("%s", encoded_url, 1);
        // Step 8. Let resultURL be the result of parsing handlerURLString.
        let Ok(result_url) = ServoUrl::parse(&handler_url_string) else {
            return Box::pin(future::ready(Response::network_error(
                NetworkError::ProtocolHandlerSubstitutionError,
            )));
        };
        // Ensure we did a proper substitution with a HTTP result
        if !matches!(result_url.scheme(), "http" | "https") {
            return Box::pin(future::ready(Response::network_error(
                NetworkError::ProtocolHandlerSubstitutionError,
            )));
        }
        // Step 9. Navigate an appropriate navigable to resultURL.
        request
            .url_list
            .push(UrlWithBlobClaim::new(result_url, None));
        let request2 = request.clone();
        let context2 = context.clone();
        Box::pin(async move { fetch(request2, &mut DiscardFetch, &context2).await })
    }
}

/// Test if the URL is potentially trustworthy or the custom protocol is registered as secure
pub fn is_url_potentially_trustworthy(
    protocol_registry: &ProtocolRegistry,
    url: &ServoUrl,
) -> bool {
    url.is_potentially_trustworthy() || protocol_registry.is_secure(url.scheme())
}

pub fn range_not_satisfiable_error(response: &mut Response, size: u64) {
    use headers::HeaderMapExt;
    response
        .headers
        .typed_insert(headers::ContentRange::unsatisfied_bytes(size));
    response.headers.typed_insert(headers::ContentLength(0));
    response.status = StatusCode::RANGE_NOT_SATISFIABLE.into();
}

/// Translate a single HTTP byte range to an exclusive range within the resource.
pub(crate) fn file_byte_range(
    header: Option<&http::HeaderValue>,
    size: u64,
) -> Option<std::ops::Range<u64>> {
    let Some(header) = header else {
        return Some(0..size);
    };
    let (unit, spec) = header.to_str().ok()?.trim().split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") || size == 0 {
        return None;
    }
    let (first, last) = spec.split_once('-')?;
    let number = |value: &str| {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse::<u64>().ok()
    };
    if first.is_empty() {
        let suffix = number(last)?;
        return (suffix != 0).then(|| size.saturating_sub(suffix)..size);
    }
    let start = number(first)?;
    let end = if last.is_empty() {
        size
    } else {
        number(last)?.saturating_add(1).min(size)
    };
    (start < end).then_some(start..end)
}

pub fn partial_content(response: &mut Response) {
    response.status = StatusCode::PARTIAL_CONTENT.into();
}

#[cfg(test)]
struct TestProtocolHandler;

#[cfg(test)]
impl ProtocolHandler for TestProtocolHandler {
    fn load<'a>(
        &'a self,
        _request: &'a mut Request,
        _done_chan: &mut DoneChannel,
        _context: &FetchContext,
    ) -> FutureResponse<'a> {
        Box::pin(future::ready(Response::network_error(
            NetworkError::ResourceLoadError("test handler".to_owned()),
        )))
    }
}

#[test]
fn internal_protocols_are_not_reported_as_embedder_schemes() {
    let internal = ProtocolRegistry::with_internal_protocols();
    assert!(internal.registered_schemes().is_empty());
    assert!(internal.get("data").is_some());
    assert!(internal.get("blob").is_some());
    assert!(internal.get("file").is_some());

    let mut embedder = ProtocolRegistry::default();
    embedder
        .register("test", TestProtocolHandler)
        .expect("test scheme should register");
    for scheme in ["data", "blob", "file", "DATA", "Blob", "File"] {
        assert!(matches!(
            embedder.register(scheme, TestProtocolHandler),
            Err(ProtocolRegisterError::ForbiddenScheme)
        ));
    }
    let mut merged = ProtocolRegistry::with_internal_protocols();
    merged.merge(embedder);
    assert_eq!(merged.registered_schemes(), vec!["test".to_owned()]);
    assert!(merged.get("test").is_some());
    assert!(merged.get("data").is_some());
    assert!(merged.internal_schemes.contains("data"));

    // Merging an internal registry into a registry that already contains a
    // non-internal handler with an internal scheme name must let the internal
    // handler win and must not report the scheme as embedder-registered.
    let mut preexisting = ProtocolRegistry::default();
    preexisting
        .handlers
        .insert("data".to_owned(), Box::new(TestProtocolHandler));
    preexisting
        .register("test", TestProtocolHandler)
        .expect("test scheme should register");
    preexisting.merge(ProtocolRegistry::with_internal_protocols());
    assert_eq!(preexisting.registered_schemes(), vec!["test".to_owned()]);
    assert!(preexisting.get("test").is_some());
    assert!(preexisting.get("data").is_some());
    assert!(preexisting.internal_schemes.contains("data"));
}

#[test]
fn protocol_registration_rejects_forbidden_and_duplicate_schemes() {
    let mut registry = ProtocolRegistry::default();
    for scheme in [
        "http", "https", "chrome", "about", "data", "blob", "file", "HTTP", "HTTPS", "DATA",
        "File", "BLOB", "About", "CHROME",
    ] {
        assert!(matches!(
            registry.register(scheme, TestProtocolHandler),
            Err(ProtocolRegisterError::ForbiddenScheme)
        ));
    }
    for scheme in ["", ":", "foo:", "bad scheme", "1abc", "a/b", "a_b", "тест"] {
        assert!(
            matches!(
                registry.register(scheme, TestProtocolHandler),
                Err(ProtocolRegisterError::InvalidScheme)
            ),
            "scheme {scheme:?} should be rejected as invalid"
        );
    }
    registry
        .register("TeSt", TestProtocolHandler)
        .expect("mixed-case registration should succeed");
    assert!(matches!(
        registry.register("test", TestProtocolHandler),
        Err(ProtocolRegisterError::SchemeAlreadyRegistered)
    ));
    assert!(matches!(
        registry.register("TEST", TestProtocolHandler),
        Err(ProtocolRegisterError::SchemeAlreadyRegistered)
    ));
    assert!(registry.get("test").is_some());
    assert!(registry.get("TEST").is_some());
    assert_eq!(registry.registered_schemes(), vec!["test".to_owned()]);
}

#[test]
fn file_and_blob_http_byte_ranges() {
    use http::HeaderValue;
    for (value, expected) in [
        ("bytes=0-0", Some(0..1)),
        ("bytes=7-", Some(7..10)),
        ("bytes=-4", Some(6..10)),
        ("bytes=-30", Some(0..10)),
        ("bytes=2-18446744073709551615", Some(2..10)),
        ("bytes=10-", None),
        ("bytes=9-8", None),
        ("bytes=-0", None),
        ("bytes=0-2,4-5", None),
        ("items=1-3", None),
        ("bytes=+2-3", None),
        ("bytes=-", None),
    ] {
        assert_eq!(
            file_byte_range(Some(&HeaderValue::from_static(value)), 10),
            expected,
            "{value}"
        );
    }
    assert_eq!(file_byte_range(None, 0), Some(0..0));
    assert_eq!(
        file_byte_range(Some(&HeaderValue::from_static("bytes=0-")), 0),
        None
    );
}
