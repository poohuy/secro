/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{
    CredentialsMode, Destination, InsecureRequestsPolicy, NetworkPartitionKey, NetworkWorkerToken,
    Origin, ParserMetadata, Referrer, RequestBuilder, RequestClient, RequestMode,
};
use net_traits::{CoreResourceMsg, FetchChannels, FetchResponseMsg, ResourceThreads};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericCallback, GenericSender, SendError};
use servo_base::id::{PipelineId, WebViewId, WorkerId};
use servo_config::opts::Opts;
use servo_config::prefs::Preferences;
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::process_manager::Process;
use crate::sandboxing::{UnprivilegedContent, spawn_multiprocess};

/// Progress of the process-isolated dedicated worker bootstrap.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DedicatedWorkerBootstrapStatus {
    /// The initial worker script fetch completed successfully and its response
    /// policy was recorded by the network process.
    ScriptLoaded,
    /// The initial worker script fetch failed or the bootstrap was rejected.
    Failed,
}

/// Serializable bootstrap context for a process-isolated dedicated worker.
///
/// The startup message intentionally carries only the worker's own network
/// token. Creator document and manager tokens are registered with the network
/// process by the browser and are never placed in the worker process.
#[derive(Deserialize, Serialize)]
pub struct DedicatedWorkerUnprivilegedContent {
    pub opts: Opts,
    pub prefs: Box<Preferences>,
    pub worker_url: ServoUrl,
    pub origin: ImmutableOrigin,
    pub network_partition_key: NetworkPartitionKey,
    pub policy_container: Arc<PolicyContainer>,
    pub insecure_requests_policy: InsecureRequestsPolicy,
    pub has_trustworthy_ancestor_origin: bool,
    pub is_nested_browsing_context: bool,
    pub is_module: bool,
    pub worker_name: String,
    pub webview_id: WebViewId,
    pub pipeline_id: PipelineId,
    pub worker_id: WorkerId,
    /// Browser-issued network token bound to this worker process's dedicated
    /// network channel.
    pub worker_token: NetworkWorkerToken,
    /// Dedicated network channel of this worker process. It is the only
    /// resource thread endpoint available in the worker process.
    pub resource_threads: ResourceThreads,
    /// Optional bootstrap progress receiver used by tests and future callers.
    pub bootstrap_status: Option<GenericSender<DedicatedWorkerBootstrapStatus>>,
}

impl DedicatedWorkerUnprivilegedContent {
    /// Start the worker process in its own content process.
    pub fn spawn_multiprocess(self) -> Result<Process, ipc_channel::IpcError> {
        spawn_multiprocess(UnprivilegedContent::DedicatedWorker(self))
    }

    /// Run the worker process bootstrap: fetch the worker script through the
    /// worker's dedicated network channel using only the browser-issued worker
    /// token, then report the result.
    pub fn start(self) {
        let status = self.fetch_worker_script();
        if let Some(sender) = &self.bootstrap_status {
            let _ = sender.send(status);
        }
    }

    fn fetch_worker_script(&self) -> DedicatedWorkerBootstrapStatus {
        let Some((response_sender, response_receiver)) =
            generic_channel::channel::<FetchResponseMsg>()
        else {
            return DedicatedWorkerBootstrapStatus::Failed;
        };
        let Ok(callback) =
            GenericCallback::new(move |result: Result<FetchResponseMsg, SendError>| {
                if let Ok(message) = result {
                    let _ = response_sender.send(message);
                }
            })
        else {
            return DedicatedWorkerBootstrapStatus::Failed;
        };

        let client = RequestClient {
            network_worker_token: Some(self.worker_token),
            network_document_token: None,
            network_worker_context_token: None,
            network_creator_worker_token: None,
            preloaded_resources: Default::default(),
            policy_container: self.policy_container.clone(),
            origin: Origin::Origin(self.origin.clone()),
            is_nested_browsing_context: self.is_nested_browsing_context,
            insecure_requests_policy: self.insecure_requests_policy,
            upgrade_insecure_navigations_set: Default::default(),
            has_trustworthy_ancestor_origin: self.has_trustworthy_ancestor_origin,
            network_partition_key: self.network_partition_key.clone(),
        };
        let url = UrlWithBlobClaim::from_url_without_having_claimed_blob(self.worker_url.clone());
        let request_builder = RequestBuilder::new(Some(self.webview_id), url, Referrer::NoReferrer)
            .client(client)
            .destination(Destination::Worker)
            .mode(RequestMode::SameOrigin)
            .credentials_mode(CredentialsMode::CredentialsSameOrigin)
            .parser_metadata(ParserMetadata::NotParserInserted)
            .use_url_credentials(true)
            .pipeline_id(Some(self.pipeline_id));

        if self
            .resource_threads
            .core_thread
            .send(CoreResourceMsg::Fetch(
                Box::new(request_builder),
                FetchChannels::ResponseMsg(callback, None),
            ))
            .is_err()
        {
            return DedicatedWorkerBootstrapStatus::Failed;
        }

        let mut script_loaded = false;
        loop {
            match response_receiver.recv() {
                Ok(FetchResponseMsg::ProcessResponse(_, Ok(metadata))) => {
                    script_loaded = metadata.metadata().status.is_success();
                },
                Ok(FetchResponseMsg::ProcessResponseEOF(_, Ok(()), _)) => {
                    return if script_loaded {
                        DedicatedWorkerBootstrapStatus::ScriptLoaded
                    } else {
                        DedicatedWorkerBootstrapStatus::Failed
                    };
                },
                Ok(_) => {},
                Err(_) => return DedicatedWorkerBootstrapStatus::Failed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use net_traits::request::InsecureRequestsPolicy;
    use servo_config::{opts, prefs};

    use super::*;

    #[test]
    fn worker_bootstrap_fetches_with_only_the_worker_token() -> Result<(), &'static str> {
        let worker_url = ServoUrl::parse("https://worker.test/worker.js").expect("worker url");
        let origin = worker_url.origin();
        let worker_token = NetworkWorkerToken::issue();
        let (core_thread, core_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("network channel")?;
        let (status_sender, status_receiver) =
            generic_channel::channel::<DedicatedWorkerBootstrapStatus>().ok_or("status channel")?;
        let content = DedicatedWorkerUnprivilegedContent {
            opts: opts::get().clone(),
            prefs: Box::new(prefs::get().clone()),
            worker_url: worker_url.clone(),
            origin: origin.clone(),
            network_partition_key: None,
            policy_container: Arc::new(PolicyContainer::default()),
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            has_trustworthy_ancestor_origin: false,
            is_nested_browsing_context: false,
            is_module: false,
            worker_name: "bootstrap".to_owned(),
            webview_id: servo_base::id::TEST_WEBVIEW_ID,
            pipeline_id: servo_base::id::TEST_PIPELINE_ID,
            worker_id: WorkerId::issue(),
            worker_token,
            resource_threads: ResourceThreads::new(core_thread),
            bootstrap_status: Some(status_sender),
        };

        let handle = std::thread::spawn(move || content.start());
        let message = core_receiver.recv().map_err(|_| "worker fetch message")?;
        let CoreResourceMsg::Fetch(request, FetchChannels::ResponseMsg(callback, None)) = message
        else {
            return Err("worker bootstrap must send a response Fetch");
        };
        let client = request.client.as_ref().ok_or("worker request client")?;
        assert_eq!(client.network_worker_token, Some(worker_token));
        assert!(client.network_document_token.is_none());
        assert!(client.network_worker_context_token.is_none());
        assert!(client.network_creator_worker_token.is_none());
        assert_eq!(request.destination, Destination::Worker);
        assert_eq!(request.url.url(), worker_url);

        let metadata = net_traits::FetchMetadata::Unfiltered(net_traits::Metadata::default(
            worker_url.clone(),
        ));
        callback
            .send(FetchResponseMsg::ProcessResponse(request.id, Ok(metadata)))
            .map_err(|_| "deliver response headers")?;
        callback
            .send(FetchResponseMsg::ProcessResponseEOF(
                request.id,
                Ok(()),
                net_traits::ResourceFetchTiming::new(net_traits::ResourceTimingType::Resource),
            ))
            .map_err(|_| "deliver response eof")?;
        let status = status_receiver.recv().map_err(|_| "bootstrap status")?;
        assert_eq!(status, DedicatedWorkerBootstrapStatus::ScriptLoaded);
        handle.join().map_err(|_| "bootstrap thread")?;
        Ok(())
    }
}
