/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use content_security_policy::{CspList, PolicyDisposition, PolicySource};
use http::HeaderMap;
use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};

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
}

impl PolicyContainer {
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

/// <https://html.spec.whatwg.org/multipage/#embedder-policy>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct EmbedderPolicy {
    /// <https://html.spec.whatwg.org/multipage/#embedder-policy-value-2>
    pub value: EmbedderPolicyValue,
}

/// <https://html.spec.whatwg.org/multipage/#embedder-policy-value>
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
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
