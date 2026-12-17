/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{
    CredentialsMode, DedicatedWorkerCreator, Destination, InsecureRequestsPolicy,
    NetworkPartitionKey, NetworkWorkerToken, Origin, ParserMetadata, Referrer, RequestBuilder,
    RequestClient, RequestMode,
};
use net_traits::{
    CoreResourceMsg, CoreResourceThread, FetchChannels, FetchResponseMsg, ResourceThreads,
};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{
    self, GenericCallback, GenericReceiver, GenericSender, SendError,
};
use servo_base::id::{PipelineId, WebViewId, WorkerId};
use servo_config::opts::{self, Opts};
use servo_config::prefs::{self, Preferences};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::process_manager::Process;
use crate::sandboxing::{UnprivilegedContent, spawn_multiprocess};

/// Maximum time the browser waits for the network process to acknowledge a
/// dedicated worker process registration before revoking the worker token.
const DEDICATED_WORKER_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Progress of the process-isolated dedicated worker bootstrap.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DedicatedWorkerBootstrapStatus {
    /// The initial worker script fetch completed successfully and its response
    /// policy was recorded by the network process.
    ScriptLoaded,
    /// The initial worker script fetch failed or the bootstrap was rejected.
    Failed,
}

/// Control messages sent by the browser/creator process to the event loop of a
/// process-isolated dedicated worker.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum DedicatedWorkerProcessControlMsg {
    /// Shut down the dedicated worker process event loop.
    Exit,
}

/// Serializable bootstrap context supplied by the browser for a
/// process-isolated dedicated worker.
///
/// This intentionally excludes creator document and manager/context tokens;
/// those are registered directly with the network process by the browser and
/// are never placed in the worker process.
#[derive(Clone)]
pub struct DedicatedWorkerBootstrapContext {
    pub worker_url: ServoUrl,
    pub origin: ImmutableOrigin,
    pub network_partition_key: NetworkPartitionKey,
    pub policy_container: Arc<PolicyContainer>,
    pub insecure_requests_policy: InsecureRequestsPolicy,
    pub has_trustworthy_ancestor_origin: bool,
    pub is_nested_browsing_context: bool,
    pub is_module: bool,
    pub worker_name: String,
    pub credentials: CredentialsMode,
    pub webview_id: WebViewId,
    pub pipeline_id: PipelineId,
    pub worker_id: WorkerId,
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
    pub credentials: CredentialsMode,
    pub webview_id: WebViewId,
    pub pipeline_id: PipelineId,
    pub worker_id: WorkerId,
    /// Browser-issued network token bound to this worker process's dedicated
    /// network channel.
    pub worker_token: NetworkWorkerToken,
    /// Dedicated network channel of this worker process. It is the only
    /// resource thread endpoint available in the worker process.
    pub resource_threads: ResourceThreads,
    /// Control channel used by the browser/creator process to stop the worker
    /// process event loop.
    pub control_receiver: GenericReceiver<DedicatedWorkerProcessControlMsg>,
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
    /// token, report the result, and keep the process event loop alive until
    /// the browser terminates it or the control channel closes.
    pub fn start(self) {
        let status = self.fetch_worker_script();
        if let Some(sender) = &self.bootstrap_status {
            let _ = sender.send(status);
        }
        if status == DedicatedWorkerBootstrapStatus::ScriptLoaded {
            self.run_event_loop();
        }
    }

    /// Bootstrap event loop of the worker process. Stage 1 waits for the
    /// browser's shutdown control message or control-channel closure; Stage 2
    /// will extend this into a persistent proxy/runtime event loop.
    fn run_event_loop(&self) {
        let _ = self.control_receiver.recv();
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
            .credentials_mode(self.credentials)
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

/// Failure to prepare or spawn a process-isolated dedicated worker.
#[derive(Debug)]
pub enum DedicatedWorkerSpawnError {
    /// A required IPC channel could not be created.
    Channel,
    /// The browser network port could not be reached.
    RegistrationSend,
    /// The network process rejected the worker registration.
    RegistrationRefused,
    /// The network process did not acknowledge the registration in time.
    RegistrationTimeout,
    /// The worker content process could not be spawned.
    Spawn(ipc_channel::IpcError),
}

impl fmt::Display for DedicatedWorkerSpawnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel => formatter.write_str("dedicated worker channel unavailable"),
            Self::RegistrationSend => {
                formatter.write_str("dedicated worker registration could not be sent")
            },
            Self::RegistrationRefused => {
                formatter.write_str("dedicated worker registration was refused")
            },
            Self::RegistrationTimeout => {
                formatter.write_str("dedicated worker registration timed out")
            },
            Self::Spawn(error) => write!(formatter, "dedicated worker process spawn failed: {error}"),
        }
    }
}

impl std::error::Error for DedicatedWorkerSpawnError {}

pub(crate) struct DedicatedWorkerProcessRegistration {
    pub worker_token: NetworkWorkerToken,
    pub control_sender: GenericSender<DedicatedWorkerProcessControlMsg>,
    pub status_receiver: GenericReceiver<DedicatedWorkerBootstrapStatus>,
    pub content: DedicatedWorkerUnprivilegedContent,
}

/// Browser-side registration phase for a process-isolated dedicated worker.
///
/// The browser issues the worker token, creates the worker's dedicated network
/// channel, registers the token/creator/script URL/channel with the network
/// process through the browser-only port, and builds the serializable worker
/// startup context. The returned content can be spawned or inspected in tests.
pub(crate) fn prepare_dedicated_worker_process(
    creator: DedicatedWorkerCreator,
    context: DedicatedWorkerBootstrapContext,
    browser_network_sender: &CoreResourceThread,
) -> Result<DedicatedWorkerProcessRegistration, DedicatedWorkerSpawnError> {
    let worker_token = NetworkWorkerToken::issue();
    let (network_sender, network_receiver) = generic_channel::channel::<CoreResourceMsg>()
        .ok_or(DedicatedWorkerSpawnError::Channel)?;
    let (control_sender, control_receiver) =
        generic_channel::channel::<DedicatedWorkerProcessControlMsg>()
            .ok_or(DedicatedWorkerSpawnError::Channel)?;
    let (status_sender, status_receiver) =
        generic_channel::channel::<DedicatedWorkerBootstrapStatus>()
            .ok_or(DedicatedWorkerSpawnError::Channel)?;
    let (register_sender, register_receiver) = generic_channel::channel::<bool>()
        .ok_or(DedicatedWorkerSpawnError::Channel)?;

    browser_network_sender
        .send(CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token,
            creator,
            script_url: context.worker_url.clone(),
            receiver: network_receiver,
            ready: register_sender,
        })
        .map_err(|_| DedicatedWorkerSpawnError::RegistrationSend)?;

    match register_receiver.try_recv_timeout(DEDICATED_WORKER_REGISTRATION_TIMEOUT) {
        Ok(true) => {},
        Ok(false) => return Err(DedicatedWorkerSpawnError::RegistrationRefused),
        Err(_) => {
            let _ = browser_network_sender
                .send(CoreResourceMsg::RevokeDedicatedWorkerProcess(worker_token));
            return Err(DedicatedWorkerSpawnError::RegistrationTimeout);
        },
    }

    let content = DedicatedWorkerUnprivilegedContent {
        opts: opts::get().clone(),
        prefs: Box::new(prefs::get().clone()),
        worker_url: context.worker_url,
        origin: context.origin,
        network_partition_key: context.network_partition_key,
        policy_container: context.policy_container,
        insecure_requests_policy: context.insecure_requests_policy,
        has_trustworthy_ancestor_origin: context.has_trustworthy_ancestor_origin,
        is_nested_browsing_context: context.is_nested_browsing_context,
        is_module: context.is_module,
        worker_name: context.worker_name,
        credentials: context.credentials,
        webview_id: context.webview_id,
        pipeline_id: context.pipeline_id,
        worker_id: context.worker_id,
        worker_token,
        resource_threads: ResourceThreads::new(network_sender),
        control_receiver,
        bootstrap_status: Some(status_sender),
    };
    Ok(DedicatedWorkerProcessRegistration {
        worker_token,
        control_sender,
        status_receiver,
        content,
    })
}

/// Browser-owned handle for one process-isolated dedicated worker process.
///
/// Dropping the handle terminates the worker process, revokes its
/// browser-issued network token, and lets the process reaper collect it.
pub struct DedicatedWorkerProcess {
    worker_token: NetworkWorkerToken,
    control_sender: GenericSender<DedicatedWorkerProcessControlMsg>,
    browser_network_sender: CoreResourceThread,
    status_receiver: GenericReceiver<DedicatedWorkerBootstrapStatus>,
    process: Process,
    revoked: bool,
}

impl DedicatedWorkerProcess {
    /// Issue the worker token, register the worker's dedicated network channel
    /// with the network process, and spawn the worker content process.
    pub fn spawn(
        creator: DedicatedWorkerCreator,
        context: DedicatedWorkerBootstrapContext,
        browser_network_sender: &CoreResourceThread,
    ) -> Result<Self, DedicatedWorkerSpawnError> {
        let DedicatedWorkerProcessRegistration {
            worker_token,
            control_sender,
            status_receiver,
            content,
        } = prepare_dedicated_worker_process(creator, context, browser_network_sender)?;
        let process = match content.spawn_multiprocess() {
            Ok(process) => process,
            Err(error) => {
                let _ = browser_network_sender
                    .send(CoreResourceMsg::RevokeDedicatedWorkerProcess(worker_token));
                return Err(DedicatedWorkerSpawnError::Spawn(error));
            },
        };
        Ok(Self {
            worker_token,
            control_sender,
            browser_network_sender: browser_network_sender.clone(),
            status_receiver,
            process,
            revoked: false,
        })
    }

    pub fn worker_token(&self) -> NetworkWorkerToken {
        self.worker_token
    }

    /// Wait for the initial worker script bootstrap status from the worker
    /// process, if it arrives before the timeout.
    pub fn wait_for_bootstrap_status(
        &self,
        timeout: Duration,
    ) -> Option<DedicatedWorkerBootstrapStatus> {
        self.status_receiver.try_recv_timeout(timeout).ok()
    }

    /// Ask the worker process event loop to shut down gracefully.
    pub fn terminate(&mut self) {
        let _ = self
            .control_sender
            .send(DedicatedWorkerProcessControlMsg::Exit);
    }

    /// Revoke the worker's network registration and process-bound token. This
    /// is idempotent and does not require the worker process to be alive.
    pub fn revoke(&mut self) {
        if !self.revoked {
            let _ = self.browser_network_sender.send(
                CoreResourceMsg::RevokeDedicatedWorkerProcess(self.worker_token),
            );
            self.revoked = true;
        }
    }

    /// Terminate the worker process and revoke its network capability.
    pub fn terminate_and_revoke(&mut self) {
        self.terminate();
        self.revoke();
    }

    /// Forcibly kill the worker content process.
    pub fn kill(&mut self) -> bool {
        self.process.kill()
    }
}

impl Drop for DedicatedWorkerProcess {
    fn drop(&mut self) {
        let _ = self
            .control_sender
            .send(DedicatedWorkerProcessControlMsg::Exit);
        if !self.revoked {
            let _ = self.browser_network_sender.send(
                CoreResourceMsg::RevokeDedicatedWorkerProcess(self.worker_token),
            );
        }
        let _ = self.process.kill();
    }
}

#[cfg(test)]
mod tests {
    use net_traits::NetworkError;
    use net_traits::request::{
        DedicatedWorkerCreator, InsecureRequestsPolicy, NetworkDocumentToken,
    };

    use super::*;

    fn test_bootstrap_context(worker_url: &ServoUrl) -> DedicatedWorkerBootstrapContext {
        DedicatedWorkerBootstrapContext {
            worker_url: worker_url.clone(),
            origin: worker_url.origin(),
            network_partition_key: None,
            policy_container: Arc::new(PolicyContainer::default()),
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            has_trustworthy_ancestor_origin: false,
            is_nested_browsing_context: false,
            is_module: false,
            worker_name: "bootstrap".to_owned(),
            credentials: CredentialsMode::CredentialsSameOrigin,
            webview_id: servo_base::id::TEST_WEBVIEW_ID,
            pipeline_id: servo_base::id::TEST_PIPELINE_ID,
            worker_id: WorkerId::issue(),
        }
    }

    #[test]
    fn worker_bootstrap_fetches_with_only_the_worker_token() -> Result<(), &'static str> {
        let worker_url = ServoUrl::parse("https://worker.test/worker.js").expect("worker url");
        let origin = worker_url.origin();
        let worker_token = NetworkWorkerToken::issue();
        let context = test_bootstrap_context(&worker_url);
        let (core_thread, core_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("network channel")?;
        let (control_sender, control_receiver) =
            generic_channel::channel::<DedicatedWorkerProcessControlMsg>()
                .ok_or("control channel")?;
        let (status_sender, status_receiver) =
            generic_channel::channel::<DedicatedWorkerBootstrapStatus>().ok_or("status channel")?;
        let content = DedicatedWorkerUnprivilegedContent {
            opts: opts::get().clone(),
            prefs: Box::new(prefs::get().clone()),
            worker_url: context.worker_url,
            origin: origin.clone(),
            network_partition_key: None,
            policy_container: Arc::new(PolicyContainer::default()),
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            has_trustworthy_ancestor_origin: false,
            is_nested_browsing_context: false,
            is_module: false,
            worker_name: context.worker_name,
            credentials: context.credentials,
            webview_id: servo_base::id::TEST_WEBVIEW_ID,
            pipeline_id: servo_base::id::TEST_PIPELINE_ID,
            worker_id: WorkerId::issue(),
            worker_token,
            resource_threads: ResourceThreads::new(core_thread),
            control_receiver,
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
        assert!(
            !handle.is_finished(),
            "worker process event loop must stay alive after script load"
        );
        control_sender
            .send(DedicatedWorkerProcessControlMsg::Exit)
            .map_err(|_| "send exit")?;
        handle.join().map_err(|_| "bootstrap thread")?;
        Ok(())
    }

    #[test]
    fn worker_bootstrap_reports_failed_fetch_and_exits() -> Result<(), &'static str> {
        let worker_url = ServoUrl::parse("https://worker.test/missing.js").expect("worker url");
        let worker_token = NetworkWorkerToken::issue();
        let (core_thread, core_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("network channel")?;
        let (_control_sender, control_receiver) =
            generic_channel::channel::<DedicatedWorkerProcessControlMsg>()
                .ok_or("control channel")?;
        let (status_sender, status_receiver) =
            generic_channel::channel::<DedicatedWorkerBootstrapStatus>().ok_or("status channel")?;
        let content = DedicatedWorkerUnprivilegedContent {
            opts: opts::get().clone(),
            prefs: Box::new(prefs::get().clone()),
            worker_url: worker_url.clone(),
            origin: worker_url.origin(),
            network_partition_key: None,
            policy_container: Arc::new(PolicyContainer::default()),
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            has_trustworthy_ancestor_origin: false,
            is_nested_browsing_context: false,
            is_module: false,
            worker_name: "failing".to_owned(),
            credentials: CredentialsMode::CredentialsSameOrigin,
            webview_id: servo_base::id::TEST_WEBVIEW_ID,
            pipeline_id: servo_base::id::TEST_PIPELINE_ID,
            worker_id: WorkerId::issue(),
            worker_token,
            resource_threads: ResourceThreads::new(core_thread),
            control_receiver,
            bootstrap_status: Some(status_sender),
        };

        let handle = std::thread::spawn(move || content.start());
        let message = core_receiver.recv().map_err(|_| "worker fetch message")?;
        let CoreResourceMsg::Fetch(request, FetchChannels::ResponseMsg(callback, None)) = message
        else {
            return Err("worker bootstrap must send a response Fetch");
        };
        callback
            .send(FetchResponseMsg::ProcessResponse(
                request.id,
                Err(NetworkError::ConnectionFailure),
            ))
            .map_err(|_| "deliver response error")?;
        callback
            .send(FetchResponseMsg::ProcessResponseEOF(
                request.id,
                Ok(()),
                net_traits::ResourceFetchTiming::new(net_traits::ResourceTimingType::Error),
            ))
            .map_err(|_| "deliver response eof")?;
        let status = status_receiver.recv().map_err(|_| "bootstrap status")?;
        assert_eq!(status, DedicatedWorkerBootstrapStatus::Failed);
        handle.join().map_err(|_| "bootstrap thread")?;
        Ok(())
    }

    #[test]
    fn browser_registration_issues_token_and_binds_dedicated_network_channel()
    -> Result<(), &'static str> {
        let worker_url = ServoUrl::parse("https://worker.test/bootstrap.js").expect("worker url");
        let creator = DedicatedWorkerCreator::Document(NetworkDocumentToken::issue());
        let mut context = test_bootstrap_context(&worker_url);
        context.is_module = true;
        context.worker_name = "named".to_owned();
        let (browser_sender, browser_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("browser channel")?;
        let handle = std::thread::spawn(move || {
            prepare_dedicated_worker_process(creator, context, &browser_sender)
        });
        let message = browser_receiver
            .recv()
            .map_err(|_| "registration message")?;
        let CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token,
            creator: registered_creator,
            script_url,
            receiver,
            ready,
        } = message
        else {
            return Err("browser must send a dedicated worker registration");
        };
        assert_eq!(registered_creator, creator);
        assert_eq!(script_url, worker_url);
        ready.send(true).map_err(|_| "registration ready")?;
        let prepared = handle
            .join()
            .map_err(|_| "prepare thread")?
            .map_err(|_| "prepare registration")?;
        assert_eq!(prepared.worker_token, worker_token);
        assert_eq!(prepared.content.worker_token, worker_token);
        assert_eq!(prepared.content.worker_url, worker_url);
        assert!(prepared.content.is_module);
        assert_eq!(prepared.content.worker_name, "named");
        assert_eq!(
            prepared.content.credentials,
            CredentialsMode::CredentialsSameOrigin
        );

        prepared
            .content
            .resource_threads
            .core_thread
            .send(CoreResourceMsg::Cancel(vec![]))
            .map_err(|_| "worker network send")?;
        assert!(matches!(
            receiver.recv().map_err(|_| "worker network receive")?,
            CoreResourceMsg::Cancel(_)
        ));

        prepared
            .content
            .bootstrap_status
            .as_ref()
            .ok_or("bootstrap status sender")?
            .send(DedicatedWorkerBootstrapStatus::ScriptLoaded)
            .map_err(|_| "bootstrap status send")?;
        assert_eq!(
            prepared
                .status_receiver
                .try_recv_timeout(Duration::from_secs(1))
                .ok(),
            Some(DedicatedWorkerBootstrapStatus::ScriptLoaded)
        );

        prepared
            .control_sender
            .send(DedicatedWorkerProcessControlMsg::Exit)
            .map_err(|_| "control send")?;
        assert!(matches!(
            prepared.content.control_receiver.recv(),
            Ok(DedicatedWorkerProcessControlMsg::Exit)
        ));
        Ok(())
    }

    #[test]
    fn browser_registration_refuses_rejected_registration() -> Result<(), &'static str> {
        let worker_url = ServoUrl::parse("https://worker.test/rejected.js").expect("worker url");
        let creator = DedicatedWorkerCreator::Document(NetworkDocumentToken::issue());
        let context = test_bootstrap_context(&worker_url);
        let (browser_sender, browser_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("browser channel")?;
        let handle = std::thread::spawn(move || {
            prepare_dedicated_worker_process(creator, context, &browser_sender)
        });
        let message = browser_receiver
            .recv()
            .map_err(|_| "registration message")?;
        let CoreResourceMsg::RegisterDedicatedWorkerProcess { ready, .. } = message else {
            return Err("browser must send a dedicated worker registration");
        };
        ready.send(false).map_err(|_| "registration ready")?;
        let result = handle.join().map_err(|_| "prepare thread")?;
        assert!(matches!(
            result,
            Err(DedicatedWorkerSpawnError::RegistrationRefused)
        ));
        Ok(())
    }
}
