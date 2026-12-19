/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use rustc_hash::FxHashMap;
use servo_base::id::PipelineId;
use servo_url::ImmutableOrigin;
use tokio::sync::oneshot::Sender;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct SitePermission {
    pub peers: Vec<std::net::SocketAddr>,
    pub pipeline: PipelineId,
    pub source: ImmutableOrigin,
    pub destination: ImmutableOrigin,
    pub proxy_dns: bool,
}

struct Pending {
    key: SitePermission,
    token: Arc<()>,
    replies: Vec<Sender<bool>>,
}

/// Owned by one WebView. Dropping this state cancels every unanswered request.
#[derive(Default)]
pub(crate) struct LocalNetworkPermissions {
    decisions: FxHashMap<SitePermission, bool>,
    pending: Vec<Pending>,
}

impl LocalNetworkPermissions {
    pub(crate) fn owner(&self, token: &Arc<()>) -> Option<&SitePermission> {
        Some(
            &self
                .pending
                .iter()
                .find(|p| Arc::ptr_eq(token, &p.token))?
                .key,
        )
    }

    pub(crate) fn request(&mut self, key: SitePermission, reply: Sender<bool>) -> Option<Arc<()>> {
        if reply.is_closed() {
            return None;
        }
        if let Some(allowed) = self.decisions.get(&key) {
            let _ = reply.send(*allowed);
            return None;
        }
        self.pending.retain_mut(|p| {
            p.replies.retain(|r| !r.is_closed());
            !p.replies.is_empty()
        });
        if let Some(pending) = self.pending.iter_mut().find(|p| p.key == key) {
            if pending.replies.len() < 64 {
                pending.replies.push(reply);
            }
            return None;
        }
        if self.pending.len() >= 8 {
            return None;
        }
        let token = Arc::new(());
        self.pending.push(Pending {
            key,
            token: token.clone(),
            replies: vec![reply],
        });
        Some(token)
    }

    pub(crate) fn resolve(&mut self, token: &Arc<()>, allow: bool) {
        let Some(i) = self
            .pending
            .iter()
            .position(|p| Arc::ptr_eq(token, &p.token))
        else {
            return;
        };
        let pending = self.pending.swap_remove(i);
        let mut delivered = false;
        for reply in pending.replies {
            delivered |= reply.send(allow).is_ok();
        }
        if delivered && self.decisions.len() < 64 {
            self.decisions.insert(pending.key, allow);
        }
    }
}

#[test]
fn only_the_document_that_received_the_token_can_claim_its_origin() {
    use net_traits::request::{
        LocalNetworkAccess, NetworkDocumentToken, RequestId,
    };
    use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_url::ServoUrl;
    let token = NetworkDocumentToken::issue();
    let origin = ServoUrl::parse("https://shop.example")
        .expect("valid test URL")
        .origin();
    let another = ServoUrl::parse("https://other.example")
        .expect("valid test URL")
        .origin();
    let mut request = LocalNetworkAccess {
        request: RequestId::default(),
        webview: TEST_WEBVIEW_ID,
        pipeline: TEST_PIPELINE_ID,
        document_token: Some(token),
        network_worker_token: None,
        initiator: Some(origin.clone()),
        destination: another.clone(),
        private_profile: false,
        proxy_dns: false,
        first_hop: true,
        peers: vec![],
    };
    assert!(request.matches_document(Some(token), &origin));
    assert!(!request.matches_document(Some(token), &another));
    assert!(!request.matches_document(Some(NetworkDocumentToken::issue()), &origin));
    request.document_token = None;
    assert!(!request.matches_document(None, &origin));
}

#[test]
fn process_dedicated_worker_requires_its_worker_token_and_origin() {
    use net_traits::request::{LocalNetworkAccess, NetworkWorkerToken, RequestId};
    use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_url::ServoUrl;

    let origin = ServoUrl::parse("https://shop.example")
        .expect("valid test URL")
        .origin();
    let another = ServoUrl::parse("https://other.example")
        .expect("valid test URL")
        .origin();
    let worker_token = NetworkWorkerToken::issue();
    let mut request = LocalNetworkAccess {
        request: RequestId::default(),
        webview: TEST_WEBVIEW_ID,
        pipeline: TEST_PIPELINE_ID,
        document_token: None,
        network_worker_token: Some(worker_token),
        initiator: Some(origin.clone()),
        destination: another.clone(),
        private_profile: false,
        proxy_dns: false,
        first_hop: true,
        peers: vec![],
    };
    assert!(request.matches_process_dedicated_worker(worker_token, &origin));
    assert!(!request.matches_process_dedicated_worker(NetworkWorkerToken::issue(), &origin));
    assert!(!request.matches_process_dedicated_worker(worker_token, &another));
    request.document_token = Some(net_traits::request::NetworkDocumentToken::issue());
    assert!(!request.matches_process_dedicated_worker(worker_token, &origin));
    request.document_token = None;
    request.network_worker_token = None;
    assert!(!request.matches_process_dedicated_worker(worker_token, &origin));
}

#[test]
fn certificate_retry_requires_the_original_first_hop_and_all_approved_peers() {
    use net_traits::CertificateNavigationRetry;
    use net_traits::request::{LocalNetworkAccess, RequestId};
    use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
    use servo_url::ServoUrl;

    let url = ServoUrl::parse("https://shop.example:8443/cart").expect("valid test URL");
    let retry = CertificateNavigationRetry {
        followed_redirect: false,
        url: url.clone(),
        local_peers: vec![
            "127.0.0.1:8443".parse().expect("test IPv4 peer"),
            "[::1]:8443".parse().expect("test IPv6 peer"),
        ],
    };
    let mut request = LocalNetworkAccess {
        request: RequestId::default(),
        webview: TEST_WEBVIEW_ID,
        pipeline: TEST_PIPELINE_ID,
        document_token: None,
        network_worker_token: None,
        initiator: None,
        destination: url.origin(),
        private_profile: false,
        proxy_dns: false,
        first_hop: true,
        peers: retry.local_peers.clone(),
    };
    assert!(retry.permits_local_retry(&request));
    request.first_hop = false;
    assert!(!retry.permits_local_retry(&request));
    request.first_hop = true;
    request.proxy_dns = true;
    assert!(!retry.permits_local_retry(&request));
    request.proxy_dns = false;
    request.destination = ServoUrl::parse("https://shop.example:8444/cart")
        .expect("different test port")
        .origin();
    assert!(!retry.permits_local_retry(&request));
    request.destination = url.origin();
    request.peers.pop();
    assert!(!retry.permits_local_retry(&request));
    request.peers.clear();
    let public_retry = CertificateNavigationRetry {
        followed_redirect: false,
        url,
        local_peers: vec![],
    };
    assert!(!public_retry.permits_local_retry(&request));
}
