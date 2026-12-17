/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use content_security_policy::{CspList, PolicyDisposition, PolicySource};
use http::HeaderMap;
use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::ReferrerPolicy;

/// When a policy container is associated with a request, it has an additional state of "Client". As
/// per the spec:
///
/// `"client" is changed to a policy container during fetching. It provides a convenient way for
/// standards to not have to set request’s policy container.`
///
/// This can be achieved with an `Option` however this struct is used with the intent to reduce
/// ambiguity when mapping our implementation to the spec.
///
/// <https://fetch.spec.whatwg.org/#concept-request-policy-container>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub enum RequestPolicyContainer {
    #[default]
    Client,
    PolicyContainer(#[conditional_malloc_size_of] Arc<PolicyContainer>),
}

impl RequestPolicyContainer {
    pub fn policy_container(&self) -> Option<&PolicyContainer> {
        match self {
            RequestPolicyContainer::Client => None,
            RequestPolicyContainer::PolicyContainer(policy_container) => Some(policy_container),
        }
    }
}

/// <https://html.spec.whatwg.org/multipage/#policy-containers>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct PolicyContainer {
    /// <https://html.spec.whatwg.org/multipage/#policy-container-csp-list>
    pub csp_list: Option<CspList>,
    /// <https://html.spec.whatwg.org/multipage/#policy-container-embedder-policy>
    pub embedder_policy: EmbedderPolicy,
    /// <https://html.spec.whatwg.org/multipage/#policy-container-referrer-policy>
    pub referrer_policy: ReferrerPolicy,
    /// Intersected `Permissions-Policy` header, iframe `allow` attribute and
    /// inherited parent policy for this document.
    #[serde(default = "PermissionsPolicy::deny_all")]
    pub permissions_policy: PermissionsPolicy,
}

impl PolicyContainer {
    /// A policy container that denies every policy-controlled feature while
    /// keeping the remaining policy state empty. Used when inherited policy
    /// state is missing in a nested or auxiliary browsing context.
    pub fn deny_all_permissions() -> Self {
        Self {
            permissions_policy: PermissionsPolicy::deny_all(),
            ..Default::default()
        }
    }

    pub fn set_csp_list(&mut self, csp_list: Option<CspList>) {
        self.csp_list = csp_list;
    }

    pub fn set_referrer_policy(&mut self, referrer_policy: ReferrerPolicy) {
        self.referrer_policy = referrer_policy;
    }

    pub fn get_referrer_policy(&self) -> ReferrerPolicy {
        // https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-empty-string
        if self.referrer_policy == ReferrerPolicy::EmptyString {
            return ReferrerPolicy::default();
        }

        self.referrer_policy
    }
}

/// Policy-controlled features tracked by Secro's Permissions-Policy implementation.
pub const PERMISSION_POLICY_FEATURES: &[&str] = &[
    "geolocation",
    "notifications",
    "push",
    "midi",
    "camera",
    "microphone",
    "speaker",
    "device-info",
    "background-sync",
    "bluetooth",
    "persistent-storage",
    "screen-wake-lock",
    "gamepad",
    "clipboard-read",
    "clipboard-write",
    "fullscreen",
];

/// The origins allowed to use one policy-controlled feature.
#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum PolicyAllowlist {
    /// `*` — every origin may use the feature.
    All,
    /// Only origins matching one of the serialized origin patterns may use it.
    Origins(Vec<String>),
}

impl PolicyAllowlist {
    fn allows(&self, origin: &ImmutableOrigin) -> bool {
        match self {
            Self::All => true,
            Self::Origins(patterns) => {
                let candidate = origin.ascii_serialization();
                patterns
                    .iter()
                    .any(|pattern| origin_matches_pattern(pattern, &candidate))
            },
        }
    }

    fn intersect(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, other) => other.clone(),
            (this, Self::All) => this.clone(),
            (Self::Origins(left), Self::Origins(right)) => {
                // Keep the narrower pattern for every overlapping pair. Keeping
                // the left pattern whenever either side covers the other would
                // let a broad wildcard survive an intersection with a narrow
                // origin.
                let mut result = Vec::new();
                for candidate in left {
                    for pattern in right {
                        if pattern_covers(pattern, candidate) {
                            result.push(candidate.clone());
                        } else if pattern_covers(candidate, pattern) {
                            result.push(pattern.clone());
                        }
                    }
                }
                result.sort();
                result.dedup();
                // Remove patterns already covered by another entry in the
                // result; the allowlist is a disjunction, so covered entries
                // are redundant.
                let result = result
                    .iter()
                    .filter(|candidate| {
                        !result.iter().any(|other| {
                            other != *candidate
                                && pattern_covers(other.as_str(), candidate.as_str())
                        })
                    })
                    .cloned()
                    .collect();
                Self::Origins(result)
            },
        }
    }

    fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::Origins(left), Self::Origins(right)) => {
                let mut result = left.clone();
                result.extend(right.iter().cloned());
                result.sort();
                result.dedup();
                Self::Origins(result)
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct FeatureAllowlist {
    pub feature: String,
    pub allowlist: PolicyAllowlist,
}

/// Intersected Permissions-Policy state for a Document.
///
/// Known features not present in a parsed policy inherit their default allowlist
/// (`self` when a Permissions-Policy header is present, or `*` when the header is
/// absent so iframe `allow` delegation still works). Unknown feature names are
/// denied. Malformed headers are fail-closed.
#[derive(Clone, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct PermissionsPolicy {
    deny_all: bool,
    features: Vec<FeatureAllowlist>,
}

impl PermissionsPolicy {
    pub fn deny_all() -> Self {
        Self {
            deny_all: true,
            features: Vec::new(),
        }
    }

    /// Disable a single feature while keeping the rest of the policy intact.
    pub fn deny_feature(&mut self, feature: &str) {
        let feature = feature.to_ascii_lowercase();
        if !PERMISSION_POLICY_FEATURES.contains(&feature.as_str()) {
            return;
        }
        if let Some(entry) = self.features.iter_mut().find(|entry| entry.feature == feature) {
            entry.allowlist = PolicyAllowlist::Origins(Vec::new());
        } else {
            self.features.push(FeatureAllowlist {
                feature,
                allowlist: PolicyAllowlist::Origins(Vec::new()),
            });
        }
    }

    pub fn allows(&self, feature: &str, origin: &ImmutableOrigin) -> bool {
        if self.deny_all || !PERMISSION_POLICY_FEATURES.contains(&feature) {
            return false;
        }
        match self.features.iter().find(|entry| entry.feature == feature) {
            Some(entry) => entry.allowlist.allows(origin),
            None => true,
        }
    }

    fn allowlist_for(&self, feature: &str) -> PolicyAllowlist {
        self.features
            .iter()
            .find(|entry| entry.feature == feature)
            .map(|entry| entry.allowlist.clone())
            .unwrap_or(PolicyAllowlist::All)
    }

    fn add_feature(&mut self, feature: String, allowlist: PolicyAllowlist) {
        if let Some(entry) = self.features.iter_mut().find(|entry| entry.feature == feature) {
            entry.allowlist = entry.allowlist.intersect(&allowlist);
        } else {
            self.features.push(FeatureAllowlist { feature, allowlist });
        }
    }

    /// Parse `Permissions-Policy` response headers relative to the response URL.
    pub fn from_headers(headers: Option<&HeaderMap>, url: &ServoUrl) -> Self {
        let Some(headers) = headers else {
            return Self::default();
        };
        let origin = url.origin();
        let document_origin = origin.ascii_serialization().into_owned();
        let mut policy = Self::default();
        let mut saw_policy_field = false;
        for field in headers.get_all("permissions-policy") {
            saw_policy_field = true;
            let Some(members) = split_dictionary_members(field.as_bytes()) else {
                return Self::deny_all();
            };
            let blank_field = field.as_bytes().iter().all(u8::is_ascii_whitespace);
            for member in members {
                let member = member.trim_ascii();
                if member.is_empty() {
                    if blank_field {
                        continue;
                    }
                    return Self::deny_all();
                }
                // Parse each top-level dictionary member separately so duplicate
                // keys within one field line intersect instead of last-wins.
                let Ok(dictionary) = sfv::Parser::new(member).parse::<sfv::Dictionary>() else {
                    return Self::deny_all();
                };
                if dictionary.len() != 1 {
                    return Self::deny_all();
                }
                for (key, entry) in &dictionary {
                    let feature = key.as_str().to_ascii_lowercase();
                    if !PERMISSION_POLICY_FEATURES.contains(&feature.as_str()) {
                        continue;
                    }
                    let allowlist = match entry {
                        sfv::ListEntry::Item(item) => {
                            allowlist_from_bare_item(&item.bare_item, &document_origin)
                        },
                        sfv::ListEntry::InnerList(list) => {
                            let mut allowlist = PolicyAllowlist::Origins(Vec::new());
                            for item in &list.items {
                                allowlist = allowlist.union(&allowlist_from_bare_item(
                                    &item.bare_item,
                                    &document_origin,
                                ));
                            }
                            allowlist
                        },
                    };
                    policy.add_feature(feature, allowlist);
                }
            }
        }
        if saw_policy_field {
            // A present Permissions-Policy header uses each feature's default
            // allowlist (`self`) for features it does not mention.
            for feature in PERMISSION_POLICY_FEATURES {
                if !policy.features.iter().any(|entry| entry.feature == *feature) {
                    policy.features.push(FeatureAllowlist {
                        feature: (*feature).to_owned(),
                        allowlist: PolicyAllowlist::Origins(vec![document_origin.clone()]),
                    });
                }
            }
        }
        policy
    }

    /// Intersect this policy with the inherited policy from a parent document.
    pub fn intersect(&self, other: &Self) -> Self {
        if self.deny_all || other.deny_all {
            return Self::deny_all();
        }
        let mut result = Self::default();
        for entry in &self.features {
            result.add_feature(entry.feature.clone(), entry.allowlist.clone());
        }
        for entry in &other.features {
            result.add_feature(entry.feature.clone(), entry.allowlist.clone());
        }
        result
    }

    /// Apply the iframe `allow` attribute (defaulting to `'self'` for every
    /// feature that the attribute does not mention).
    pub fn apply_iframe_allow(
        &self,
        allow: Option<&str>,
        container_origin: &ImmutableOrigin,
        child_origin: &ImmutableOrigin,
    ) -> Self {
        if self.deny_all {
            return self.clone();
        }
        let container = container_origin.ascii_serialization().into_owned();
        let child = child_origin.ascii_serialization().into_owned();
        let mut declared: Vec<(String, PolicyAllowlist)> = Vec::new();
        if let Some(allow) = allow {
            for declaration in allow.split(';') {
                let mut tokens = declaration.split_whitespace();
                let Some(feature) = tokens.next() else {
                    continue;
                };
                let feature = feature.to_ascii_lowercase();
                if !PERMISSION_POLICY_FEATURES.contains(&feature.as_str()) {
                    continue;
                }
                let mut allowlist = PolicyAllowlist::Origins(Vec::new());
                let mut any = false;
                let mut none = false;
                for token in tokens {
                    let token = token.trim_matches(['\'', '"']);
                    if token.eq_ignore_ascii_case("none") {
                        none = true;
                    } else if token.eq_ignore_ascii_case("self") {
                        allowlist = allowlist.union(&PolicyAllowlist::Origins(vec![container.clone()]));
                        any = true;
                    } else if token.eq_ignore_ascii_case("src") {
                        allowlist = allowlist.union(&PolicyAllowlist::Origins(vec![child.clone()]));
                        any = true;
                    } else if token == "*" {
                        allowlist = PolicyAllowlist::All;
                        any = true;
                    } else if let Some(pattern) = parse_origin_pattern(token) {
                        allowlist = allowlist.union(&PolicyAllowlist::Origins(vec![pattern]));
                        any = true;
                    } else {
                        // Unparseable token: fail closed for this declaration.
                        none = true;
                    }
                }
                if none {
                    allowlist = PolicyAllowlist::Origins(Vec::new());
                } else if !any {
                    allowlist = PolicyAllowlist::Origins(vec![child.clone()]);
                }
                if let Some(existing) = declared.iter_mut().find(|(name, _)| *name == feature) {
                    existing.1 = existing.1.intersect(&allowlist);
                } else {
                    declared.push((feature, allowlist));
                }
            }
        }
        let mut result = Self::default();
        for feature in PERMISSION_POLICY_FEATURES {
            let base = self.allowlist_for(feature);
            let attr = declared
                .iter()
                .find(|(name, _)| name == feature)
                .map(|(_, allowlist)| allowlist.clone())
                .unwrap_or_else(|| PolicyAllowlist::Origins(vec![container.clone()]));
            result.features.push(FeatureAllowlist {
                feature: (*feature).to_string(),
                allowlist: base.intersect(&attr),
            });
        }
        result
    }
}

/// Build a child browsing context's policy container from its parent document.
///
/// The parent's policy is narrowed by the iframe `allow` attribute and legacy
/// `allowfullscreen` attribute for the child document's destination origin.
/// Both renderer and browser-side validation use this helper so they cannot
/// diverge on delegation semantics.
pub fn create_child_policy_container(
    parent: &PolicyContainer,
    allow: Option<&str>,
    allowfullscreen: bool,
    container_origin: &ImmutableOrigin,
    child_origin: &ImmutableOrigin,
) -> PolicyContainer {
    let mut allow = allow.unwrap_or_default().to_owned();
    if allowfullscreen {
        allow.push_str("; fullscreen");
    }
    let declares_fullscreen = allow.split(';').any(|declaration| {
        declaration
            .split_whitespace()
            .next()
            .is_some_and(|feature| feature.eq_ignore_ascii_case("fullscreen"))
    });

    let mut policy = parent.clone();
    let mut permissions_policy = parent.permissions_policy.apply_iframe_allow(
        Some(allow.as_str()),
        container_origin,
        child_origin,
    );
    // Legacy `allowfullscreen` and explicit `allow="fullscreen"` are the
    // only delegation paths for subframes.
    if !declares_fullscreen {
        permissions_policy.deny_feature("fullscreen");
    }
    policy.permissions_policy = permissions_policy;
    policy
}

/// Split a structured-field dictionary into top-level members while respecting
/// quoted strings and inner-list parentheses. Malformed syntax fails closed.
fn split_dictionary_members(field: &[u8]) -> Option<Vec<&[u8]>> {
    let mut members = Vec::new();
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut depth = 0usize;
    for (index, byte) in field.iter().copied().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'(' => depth = depth.checked_add(1)?,
            b')' => depth = depth.checked_sub(1)?,
            b',' if depth == 0 => {
                members.push(&field[start..index]);
                start = index + 1;
            },
            _ => {},
        }
    }
    if in_string || depth != 0 {
        return None;
    }
    members.push(&field[start..]);
    Some(members)
}

fn allowlist_from_bare_item(item: &sfv::BareItem, document_origin: &str) -> PolicyAllowlist {
    match item {
        sfv::BareItem::Token(token) if token.as_str() == "self" => {
            PolicyAllowlist::Origins(vec![document_origin.to_string()])
        },
        sfv::BareItem::Token(token) if token.as_str() == "*" => PolicyAllowlist::All,
        sfv::BareItem::String(value) => match parse_origin_pattern(value.as_str()) {
            Some(pattern) => PolicyAllowlist::Origins(vec![pattern]),
            None => PolicyAllowlist::Origins(Vec::new()),
        },
        _ => PolicyAllowlist::Origins(Vec::new()),
    }
}

fn parse_origin_pattern(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.scheme(), "http" | "https")
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// Splits an origin into scheme, host and optional port.
///
/// Callers pass origins that were already normalized by `parse_origin_pattern`
/// or `Url::origin().ascii_serialization()`.
fn split_originish(value: &str) -> Option<(&str, &str, Option<&str>)> {
    let (scheme, rest) = value.split_once("://")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.starts_with('[') {
        let end = rest.find(']')?;
        let host = &rest[..=end];
        let tail = &rest[end + 1..];
        let port = match tail {
            "" => None,
            _ => Some(tail.strip_prefix(':')?),
        };
        Some((scheme, host, port))
    } else if let Some((host, port)) = rest.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) {
            Some((scheme, host, Some(port)))
        } else {
            Some((scheme, rest, None))
        }
    } else {
        Some((scheme, rest, None))
    }
}

fn origin_matches_pattern(pattern: &str, candidate: &str) -> bool {
    let Some((pattern_scheme, pattern_host, pattern_port)) = split_originish(pattern) else {
        return false;
    };
    let Some((candidate_scheme, candidate_host, candidate_port)) = split_originish(candidate) else {
        return false;
    };
    if !pattern_scheme.eq_ignore_ascii_case(candidate_scheme)
        || pattern_port != candidate_port
    {
        return false;
    }
    if let Some(suffix) = pattern_host.strip_prefix("*.") {
        candidate_host.len() > suffix.len()
            && candidate_host.ends_with(suffix)
            && candidate_host.as_bytes()[candidate_host.len() - suffix.len() - 1] == b'.'
    } else {
        pattern_host.eq_ignore_ascii_case(candidate_host)
    }
}

fn pattern_covers(broad: &str, narrow: &str) -> bool {
    if broad == narrow {
        return true;
    }
    let (Some((broad_scheme, broad_host, broad_port)), Some((narrow_scheme, narrow_host, narrow_port))) =
        (split_originish(broad), split_originish(narrow))
    else {
        return false;
    };
    if !broad_scheme.eq_ignore_ascii_case(narrow_scheme) || broad_port != narrow_port {
        return false;
    }
    let Some(suffix) = broad_host.strip_prefix("*.") else {
        return false;
    };
    let narrow_host = narrow_host.strip_prefix("*.").unwrap_or(narrow_host);
    narrow_host.len() > suffix.len()
        && narrow_host.ends_with(suffix)
        && narrow_host.as_bytes()[narrow_host.len() - suffix.len() - 1] == b'.'
}

/// <https://html.spec.whatwg.org/multipage/#embedder-policy>
#[derive(Clone, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct EmbedderPolicy {
    /// <https://html.spec.whatwg.org/multipage/#embedder-policy-value-2>
    pub value: EmbedderPolicyValue,
}

/// <https://html.spec.whatwg.org/multipage/#embedder-policy-value>
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum EmbedderPolicyValue {
    /// "unsafe-none"
    #[default]
    UnsafeNone,
    /// "require-corp"
    RequireCorp,
    // TODO "credentialless"
}

/// <https://www.w3.org/TR/CSP/#parse-response-csp>
pub fn parse_csp_list_from_metadata(headers: Option<&HeaderMap>) -> Option<CspList> {
    let headers = headers?;
    let mut list: Option<CspList> = None;
    for (name, disposition) in [
        ("content-security-policy", PolicyDisposition::Enforce),
        (
            "content-security-policy-report-only",
            PolicyDisposition::Report,
        ),
    ] {
        for value in headers.get_all(name) {
            if let Ok(value) = value.to_str() {
                let policy = CspList::parse(value, PolicySource::Header, disposition);
                list.get_or_insert_with(|| CspList(vec![])).append(policy);
            }
        }
    }
    list
}

/// <https://html.spec.whatwg.org/multipage/browsers.html#csp-derived-sandboxing-flags>
pub fn response_sandboxing_flags(list: Option<&CspList>) -> SandboxingFlagSet {
    list.and_then(|list| {
        list.0.iter().rev().find_map(|policy| {
            policy
                .directive_set
                .iter()
                .find(|directive| directive.name == "sandbox")
                .and_then(|directive| directive.get_sandboxing_flag_set_for_document(policy))
        })
    })
    .unwrap_or_default()
}

/// Evaluate frame restrictions against the browser's snapshot of the embedding documents.
pub fn check_frame_policy(
    headers: &HeaderMap,
    url: &servo_url::ServoUrl,
    ancestors: &[servo_url::ImmutableOrigin],
    target_sandboxed: bool,
) -> (bool, Vec<content_security_policy::Violation>) {
    use crate::fetch::headers::get_decode_and_split_header_name;
    if ancestors.is_empty() {
        return (true, vec![]);
    }
    let list = parse_csp_list_from_metadata(Some(headers));
    let (mut allowed, violations) = list.as_ref().map_or((true, vec![]), |list| {
        check_frame_ancestors(list, &url.clone().into_url(), ancestors)
    });
    let overrides_xfo = list.as_ref().is_some_and(|list| {
        list.0.iter().any(|policy| {
            policy.disposition == PolicyDisposition::Enforce &&
                policy.contains_a_directive_whose_name_is("frame-ancestors")
        })
    });
    if !overrides_xfo &&
        let Some(values) = get_decode_and_split_header_name("x-frame-options", headers)
    {
        let values: rustc_hash::FxHashSet<_> =
            values.iter().map(|s| s.to_ascii_lowercase()).collect();
        if values.contains("deny") ||
            values.len() > 1 && (values.contains("allowall") || values.contains("sameorigin"))
        {
            allowed = false;
        } else if values.contains("sameorigin") {
            let sandboxed = target_sandboxed ||
                response_sandboxing_flags(list.as_ref())
                    .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG);
            let origin = url.origin();
            allowed = !sandboxed && ancestors.iter().all(|ancestor| *ancestor == origin);
        }
    }
    (allowed, violations)
}

pub fn check_frame_ancestors(
    list: &CspList,
    url: &url::Url,
    ancestors: &[servo_url::ImmutableOrigin],
) -> (bool, Vec<content_security_policy::Violation>) {
    use content_security_policy::{CheckResult, Response, Violation, ViolationResource};
    if !list
        .0
        .iter()
        .any(|p| p.contains_a_directive_whose_name_is("frame-ancestors"))
    {
        return (true, vec![]);
    }
    let urls: Option<Vec<_>> = ancestors
        .iter()
        .map(|origin| url::Url::parse(&origin.ascii_serialization()).ok())
        .collect();
    if let Some(urls) = urls {
        let response = Response {
            url: url.clone(),
            redirect_count: 0,
        };
        let (result, violations) = list
            .should_navigation_response_to_navigation_request_be_blocked(
                &response,
                &url.origin(),
                &urls,
            );
        return (result == CheckResult::Allowed, violations);
    }
    // Opaque and unavailable ancestors have no tuple URL that can match a source.
    let mut allowed = true;
    let mut violations = vec![];
    for policy in &list.0 {
        if let Some(directive) = policy
            .directive_set
            .iter()
            .find(|d| d.name == "frame-ancestors")
        {
            allowed &= policy.disposition != PolicyDisposition::Enforce;
            violations.push(Violation {
                resource: ViolationResource::Url(url.clone()),
                directive: directive.clone(),
                policy: policy.clone(),
            });
        }
    }
    (allowed, violations)
}

#[cfg(test)]
mod permissions_policy_tests {
    use super::*;

    fn origin(value: &str) -> ImmutableOrigin {
        ServoUrl::parse(value).unwrap().origin()
    }

    #[test]
    fn response_headers_narrow_features_and_deny_malformed_headers() {
        let url = ServoUrl::parse("https://parent.example/page").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            r#"geolocation=(), camera=(self "https://child.example")"#
                .parse()
                .unwrap(),
        );
        let policy = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!policy.allows("geolocation", &origin("https://parent.example/")));
        assert!(policy.allows("camera", &origin("https://parent.example/")));
        assert!(policy.allows("camera", &origin("https://child.example/")));
        assert!(!policy.allows("camera", &origin("https://other.example/")));
        // A present header uses the feature default allowlist (`self`) when a
        // feature is omitted.
        assert!(policy.allows("microphone", &origin("https://parent.example")));
        assert!(!policy.allows("microphone", &origin("https://other.example/")));
        assert!(!policy.allows("unknown-feature", &origin("https://parent.example")));

        headers.append("permissions-policy", "camera=( ".parse().unwrap());
        let malformed = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!malformed.allows("microphone", &origin("https://parent.example/")));
        assert!(!malformed.allows("geolocation", &origin("https://parent.example/")));
    }

    #[test]
    fn iframe_allow_intersects_parent_policy_and_defaults_to_self() {
        let parent = origin("https://parent.example");
        let child = origin("https://child.example");
        let default_parent = PermissionsPolicy::default();

        let blocked = default_parent.apply_iframe_allow(None, &parent, &child);
        assert!(!blocked.allows("geolocation", &child));
        assert!(blocked.allows("geolocation", &parent));
        let same_origin = default_parent.apply_iframe_allow(None, &parent, &parent);
        assert!(same_origin.allows("geolocation", &parent));

        let delegated = default_parent.apply_iframe_allow(
            Some("geolocation https://child.example"),
            &parent,
            &child,
        );
        assert!(delegated.allows("geolocation", &child));
        assert!(!delegated.allows("geolocation", &parent));
        assert!(!delegated.allows("camera", &child));

        let mut headers = HeaderMap::new();
        headers.insert("permissions-policy", "geolocation=(self)".parse().unwrap());
        let parent_header = PermissionsPolicy::from_headers(
            Some(&headers),
            &ServoUrl::parse("https://parent.example/").unwrap(),
        );
        let denied = parent_header.apply_iframe_allow(
            Some("geolocation https://child.example"),
            &parent,
            &child,
        );
        // The parent policy only allows `self`, so the allow attribute cannot
        // delegate the feature to the cross-origin child.
        assert!(!denied.allows("geolocation", &child));
        assert!(!denied.allows("geolocation", &parent));

        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            "geolocation=(self \"https://child.example\")".parse().unwrap(),
        );
        let delegating = PermissionsPolicy::from_headers(
            Some(&headers),
            &ServoUrl::parse("https://parent.example/").unwrap(),
        )
        .apply_iframe_allow(Some("geolocation https://child.example"), &parent, &child);
        assert!(delegating.allows("geolocation", &child));
        assert!(!delegating.allows("geolocation", &parent));
    }

    #[test]
    fn ipv6_origins_match_and_do_not_panic() {
        assert_eq!(
            super::split_originish("http://[::1]:8080"),
            Some(("http", "[::1]", Some("8080")))
        );
        assert_eq!(
            super::split_originish("http://[::1]"),
            Some(("http", "[::1]", None))
        );
        let ipv6 = ServoUrl::parse("http://[::1]/").unwrap();
        let ipv6_port = ServoUrl::parse("http://[::1]:8080/").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            "geolocation=(self \"http://[::1]:8080\")"
                .parse()
                .unwrap(),
        );
        let policy = PermissionsPolicy::from_headers(Some(&headers), &ipv6);
        assert!(policy.allows("geolocation", &ipv6.origin()));
        assert!(policy.allows("geolocation", &ipv6_port.origin()));
        assert!(!policy.allows("geolocation", &origin("http://[::2]/")));

        let child_ipv6 = ServoUrl::parse("http://[::2]/").unwrap();
        let delegated = PermissionsPolicy::default().apply_iframe_allow(
            Some("geolocation http://[::2]"),
            &ipv6.origin(),
            &child_ipv6.origin(),
        );
        assert!(delegated.allows("geolocation", &child_ipv6.origin()));
        assert!(!delegated.allows("geolocation", &ipv6.origin()));
    }

    #[test]
    fn wildcard_intersections_keep_the_narrower_allowlist() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            "geolocation=(\"https://*.example.com\")".parse().unwrap(),
        );
        let parent_policy = PermissionsPolicy::from_headers(
            Some(&headers),
            &ServoUrl::parse("https://parent.example/").unwrap(),
        );
        assert!(parent_policy.allows("geolocation", &origin("https://sub.example.com")));
        assert!(!parent_policy.allows("geolocation", &origin("https://example.com")));

        let child = origin("https://sub.example.com");
        let policy = parent_policy.apply_iframe_allow(
            Some("geolocation https://sub.example.com"),
            &origin("https://parent.example"),
            &child,
        );
        assert!(policy.allows("geolocation", &child));
        assert!(!policy.allows("geolocation", &origin("https://evil.example.com")));
    }

    #[test]
    fn absent_header_keeps_delegation_default_and_unknown_features_are_denied() {
        let url = ServoUrl::parse("https://parent.example/page").unwrap();
        let no_header = PermissionsPolicy::from_headers(None, &url);
        assert!(no_header.allows("geolocation", &origin("https://other.example")));
        assert!(!no_header.allows("unknown-feature", &origin("https://parent.example")));

        let mut headers = HeaderMap::new();
        headers.insert("permissions-policy", "geolocation=()".parse().unwrap());
        let present_header = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!present_header.allows("geolocation", &origin("https://parent.example")));
        assert!(present_header.allows("camera", &origin("https://parent.example")));
        assert!(!present_header.allows("camera", &origin("https://other.example")));
    }

    #[test]
    fn missing_serialized_permissions_policy_fails_closed() {
        let mut value = serde_json::to_value(PolicyContainer::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("permissions_policy");
        let container: PolicyContainer = serde_json::from_value(value).unwrap();
        assert!(!container
            .permissions_policy
            .allows("geolocation", &origin("https://parent.example")));
    }

    #[test]
    fn duplicate_iframe_allow_declarations_intersect() {
        let parent = origin("https://parent.example");
        let child = origin("https://child.example");
        let policy = PermissionsPolicy::default().apply_iframe_allow(
            Some("geolocation *; geolocation 'none'"),
            &parent,
            &child,
        );
        assert!(!policy.allows("geolocation", &child));

        let policy = PermissionsPolicy::default().apply_iframe_allow(
            Some("geolocation *; geolocation https://child.example"),
            &parent,
            &child,
        );
        assert!(policy.allows("geolocation", &child));
        assert!(!policy.allows("geolocation", &origin("https://other.example")));
    }

    #[test]
    fn duplicate_header_fields_intersect_and_deny_feature_is_narrow() {
        let url = ServoUrl::parse("https://parent.example/").unwrap();
        let mut headers = HeaderMap::new();
        headers.append("permissions-policy", "geolocation=*".parse().unwrap());
        headers.append("permissions-policy", "geolocation=()".parse().unwrap());
        let policy = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!policy.allows("geolocation", &origin("https://parent.example")));
        assert!(policy.allows("camera", &origin("https://parent.example")));

        let mut policy = PermissionsPolicy::default();
        policy.deny_feature("FullScreen");
        assert!(!policy.allows("fullscreen", &origin("https://parent.example")));
        assert!(policy.allows("camera", &origin("https://other.example")));

        // Duplicate keys in one field line must intersect instead of last-wins.
        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            "geolocation=(), geolocation=*".parse().unwrap(),
        );
        let intra_field = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!intra_field.allows("geolocation", &origin("https://parent.example")));

        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            "camera=(), camera=(self \"https://child.example\"), microphone=(self)"
                .parse()
                .unwrap(),
        );
        let repeated = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!repeated.allows("camera", &origin("https://child.example")));
        assert!(repeated.allows("microphone", &origin("https://parent.example")));

        // A comma inside a quoted string is not a dictionary separator.
        let mut headers = HeaderMap::new();
        headers.insert(
            "permissions-policy",
            "camera=(\"https://child.example,ignored\")".parse().unwrap(),
        );
        let quoted = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(!quoted.allows("camera", &origin("https://child.example")));
        assert!(quoted.allows("microphone", &origin("https://parent.example")));
        assert!(!quoted.allows("microphone", &origin("https://other.example")));

        // An empty header field still uses the present-header `self` default.
        let mut headers = HeaderMap::new();
        headers.insert("permissions-policy", "".parse().unwrap());
        let blank = PermissionsPolicy::from_headers(Some(&headers), &url);
        assert!(blank.allows("camera", &origin("https://parent.example")));
        assert!(!blank.allows("camera", &origin("https://other.example")));

        let denied = PermissionsPolicy::deny_all();
        let parent = origin("https://parent.example");
        let child = origin("https://child.example");
        assert!(
            !PermissionsPolicy::default()
                .intersect(&denied)
                .allows("geolocation", &parent)
        );
        assert!(
            !denied
                .apply_iframe_allow(Some("geolocation *"), &parent, &child)
                .allows("geolocation", &child)
        );

        // Invalid tokens in an iframe allow declaration fail closed.
        let invalid_allow = PermissionsPolicy::default().apply_iframe_allow(
            Some("geolocation self https://bad.example/path"),
            &parent,
            &child,
        );
        assert!(!invalid_allow.allows("geolocation", &parent));
        assert!(!invalid_allow.allows("geolocation", &child));
    }

    #[test]
    fn wildcard_intersections_drop_covered_patterns_and_handle_all() {
        let narrow = PolicyAllowlist::Origins(vec!["https://*.sub.example.com".to_owned()]);
        let intersected = PolicyAllowlist::Origins(vec![
            "https://*.example.com".to_owned(),
            "https://*.sub.example.com".to_owned(),
        ])
        .intersect(&narrow);
        let PolicyAllowlist::Origins(patterns) = intersected else {
            panic!("intersection must stay an origin allowlist");
        };
        assert_eq!(patterns, vec!["https://*.sub.example.com".to_owned()]);

        // A wildcard covered by another entry in the result is redundant.
        let intersected = PolicyAllowlist::Origins(vec!["https://*.example.com".to_owned()])
            .intersect(&PolicyAllowlist::Origins(vec![
                "https://*.example.com".to_owned(),
                "https://*.sub.example.com".to_owned(),
            ]));
        let PolicyAllowlist::Origins(patterns) = intersected else {
            panic!("intersection must stay an origin allowlist");
        };
        assert_eq!(patterns, vec!["https://*.example.com".to_owned()]);

        assert!(matches!(
            PolicyAllowlist::All.intersect(&narrow),
            PolicyAllowlist::Origins(patterns)
                if patterns == vec!["https://*.sub.example.com".to_owned()]
        ));
        assert!(matches!(
            narrow.intersect(&PolicyAllowlist::All),
            PolicyAllowlist::Origins(patterns)
                if patterns == vec!["https://*.sub.example.com".to_owned()]
        ));

        // Disjoint wildcard families fail closed.
        let intersected = PolicyAllowlist::Origins(vec!["https://*.a.example".to_owned()])
            .intersect(&PolicyAllowlist::Origins(vec!["https://*.b.example".to_owned()]));
        assert!(matches!(
            intersected,
            PolicyAllowlist::Origins(patterns) if patterns.is_empty()
        ));
    }
}

#[cfg(test)]
mod navigation_tests {
    use servo_url::{ImmutableOrigin, ServoUrl};

    use super::*;

    #[test]
    fn last_enforced_sandbox_controls_origin_and_report_only_preserves_it() {
        let mut headers = HeaderMap::new();
        for (value, opaque) in [
            ("sandbox allow-same-origin", false),
            ("sandbox", true),
            ("sandbox allow-same-origin", false),
        ] {
            headers.append("content-security-policy", value.parse().unwrap());
            headers.append(
                "content-security-policy-report-only",
                "sandbox".parse().unwrap(),
            );
            let list = parse_csp_list_from_metadata(Some(&headers));
            assert_eq!(
                response_sandboxing_flags(list.as_ref())
                    .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG),
                opaque
            );
        }
    }

    #[test]
    fn framing_checks_all_ancestors_and_keeps_report_only_distinct() {
        let url = ServoUrl::parse("https://test.example/page").unwrap();
        let same = url.origin();
        let other = ServoUrl::parse("https://other.example/").unwrap().origin();
        let opaque = ImmutableOrigin::new_opaque();
        let mut headers = HeaderMap::new();
        headers.insert("x-frame-options", "sameorigin".parse().unwrap());
        assert!(check_frame_policy(&headers, &url, &[], true).0);
        assert!(check_frame_policy(&headers, &url, std::slice::from_ref(&same), false).0);
        assert!(!check_frame_policy(&headers, &url, &[same.clone(), other.clone()], false).0);
        assert!(!check_frame_policy(&headers, &url, std::slice::from_ref(&same), true).0);
        headers.insert(
            "content-security-policy-report-only",
            "frame-ancestors 'none'".parse().unwrap(),
        );
        let (allowed, reports) =
            check_frame_policy(&headers, &url, std::slice::from_ref(&same), false);
        assert!(allowed);
        assert_eq!(reports.len(), 1);
        headers.insert(
            "content-security-policy",
            "frame-ancestors https://other.example".parse().unwrap(),
        );
        assert!(check_frame_policy(&headers, &url, &[other], false).0);
        let (allowed, reports) = check_frame_policy(&headers, &url, &[opaque], false);
        assert!(!allowed);
        assert_eq!(reports.len(), 2);
        headers.remove("content-security-policy");
        headers.remove("x-frame-options");
        assert!(check_frame_policy(&headers, &url, &[ImmutableOrigin::new_opaque()], false).0);
    }
}
