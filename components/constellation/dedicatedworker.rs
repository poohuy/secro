/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use embedder_traits::ScriptToEmbedderChan;
use fonts::SystemFontServiceProxySender;
use net_traits::request::{DedicatedWorkerCreator, NetworkWorkerToken};
use net_traits::{CoreResourceMsg, CoreResourceThread, ResourceThreads};
use paint_api::CrossProcessPaintApi;
use profile_traits::{mem, time as profile_time};
use servo_base::generic_channel::{
    self, GenericReceiver, GenericSender,
};
use servo_base::id::{PipelineId, PipelineNamespaceRequest, ScriptEventLoopId, WebViewId};
use servo_config::opts::{self, Opts};
use servo_config::prefs::{self, Preferences};
use servo_constellation_traits::{
    DedicatedWorkerCreationRequest, DedicatedWorkerNetworkIdentity, DedicatedWorkerParentMsg,
    DedicatedWorkerProcessInit, ScriptToConstellationSender,
};
pub use servo_constellation_traits::{DedicatedWorkerBootstrapStatus, DedicatedWorkerProcessControlMsg};

use crate::process_manager::Process;
use crate::sandboxing::{UnprivilegedContent, spawn_multiprocess};

/// Maximum time the browser waits for the network process to acknowledge a
/// dedicated worker process registration before revoking the worker token.
const DEDICATED_WORKER_REGISTRATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Browser-side channels required to create a process-isolated dedicated
/// worker.
pub struct DedicatedWorkerBrowserResources {
    pub browser_network_sender: CoreResourceThread,
    pub script_to_constellation_chan: ScriptToConstellationSender,
    pub script_to_embedder_chan: ScriptToEmbedderChan,
    pub mem_profiler_chan: mem::ProfilerChan,
    pub time_profiler_chan: profile_time::ProfilerChan,
    pub paint_api: CrossProcessPaintApi,
    pub system_font_service_sender: SystemFontServiceProxySender,
    pub namespace_request_sender: GenericSender<PipelineNamespaceRequest>,
}

/// Serializable bootstrap wrapper for a process-isolated dedicated worker.
///
/// The startup message carries only the worker's own network token. Creator
/// document and manager tokens are registered with the network process by the
/// browser and are never placed in the worker process.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct DedicatedWorkerUnprivilegedContent {
    pub opts: Opts,
    pub prefs: Box<Preferences>,
    pub init: DedicatedWorkerProcessInit,
}

impl DedicatedWorkerUnprivilegedContent {
    /// Start the worker process in its own content process.
    pub fn spawn_multiprocess(self) -> Result<Process, ipc_channel::IpcError> {
        spawn_multiprocess(UnprivilegedContent::DedicatedWorker(self))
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
            Self::Spawn(error) => {
                write!(formatter, "dedicated worker process spawn failed: {error}")
            },
        }
    }
}

impl std::error::Error for DedicatedWorkerSpawnError {}

pub(crate) struct PreparedDedicatedWorkerProcess {
    pub worker_token: NetworkWorkerToken,
    pub control_sender: GenericSender<DedicatedWorkerProcessControlMsg>,
    pub status_receiver: GenericReceiver<DedicatedWorkerBootstrapStatus>,
    pub worker_to_parent: GenericSender<DedicatedWorkerParentMsg>,
    pub browser_network_sender: CoreResourceThread,
    pub content: DedicatedWorkerUnprivilegedContent,
}

/// Browser-side registration phase for a process-isolated dedicated worker.
///
/// The browser issues the worker token, creates the worker's dedicated network
/// channel, registers the token/creator/script URL/channel with the network
/// process through the browser-only port, and builds the serializable worker
/// startup context.
pub(crate) fn prepare_dedicated_worker_process(
    creator: DedicatedWorkerCreator,
    request: DedicatedWorkerCreationRequest,
    resources: DedicatedWorkerBrowserResources,
) -> Result<PreparedDedicatedWorkerProcess, DedicatedWorkerSpawnError> {
    let error_sender = request.worker_to_parent.clone();
    let DedicatedWorkerCreationRequest {
        worker_id,
        webview_id,
        pipeline_id,
        worker_url,
        origin,
        network_partition_key,
        policy_container,
        insecure_requests_policy,
        has_trustworthy_ancestor_origin,
        is_nested_browsing_context,
        is_module,
        worker_name,
        credentials,
        worker_load_origin,
        referrer,
        browsing_context,
        inherited_secure_context,
        upgrade_insecure_navigations_set,
        unminify_js,
        online,
        animation_frame_provider_supported,
        parent_to_worker,
        worker_to_parent,
        #[cfg(feature = "devtools")]
        to_devtools_sender,
        #[cfg(feature = "devtools")]
        from_devtools_sender,
        #[cfg(feature = "devtools")]
        devtools_receiver,
        #[cfg(feature = "webgl")]
        webgl_chan,
        ..
    } = request;

    let worker_token = NetworkWorkerToken::issue();
    let notification_sender = error_sender.clone();
    let channel_error = |error: DedicatedWorkerSpawnError| {
        let _ = notification_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
        error
    };
    let (network_sender, network_receiver) =
        generic_channel::channel::<CoreResourceMsg>().ok_or_else(|| channel_error(DedicatedWorkerSpawnError::Channel))?;
    let (control_sender, control_receiver) =
        generic_channel::channel::<DedicatedWorkerProcessControlMsg>()
            .ok_or_else(|| channel_error(DedicatedWorkerSpawnError::Channel))?;
    let (status_sender, status_receiver) =
        generic_channel::channel::<DedicatedWorkerBootstrapStatus>()
            .ok_or_else(|| channel_error(DedicatedWorkerSpawnError::Channel))?;
    let (register_sender, register_receiver) =
        generic_channel::channel::<bool>().ok_or_else(|| channel_error(DedicatedWorkerSpawnError::Channel))?;

    resources
        .browser_network_sender
        .send(CoreResourceMsg::RegisterDedicatedWorkerProcess {
            worker_token,
            creator,
            script_url: worker_url.url(),
            receiver: network_receiver,
            ready: register_sender,
        })
        .map_err(|_| {
            let _ = error_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
            DedicatedWorkerSpawnError::RegistrationSend
        })?;

    match register_receiver.try_recv_timeout(DEDICATED_WORKER_REGISTRATION_TIMEOUT) {
        Ok(true) => {},
        Ok(false) => {
            let _ = error_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
            return Err(DedicatedWorkerSpawnError::RegistrationRefused);
        },
        Err(_) => {
            let _ = resources
                .browser_network_sender
                .send(CoreResourceMsg::RevokeDedicatedWorkerProcess(worker_token));
            let _ = error_sender.send(DedicatedWorkerParentMsg::ForwardSimpleError);
            return Err(DedicatedWorkerSpawnError::RegistrationTimeout);
        },
    }

    let init = DedicatedWorkerProcessInit {
        worker_url,
        origin,
        network_identity: DedicatedWorkerNetworkIdentity::ProcessBound(worker_token),
        network_partition_key,
        policy_container,
        insecure_requests_policy,
        has_trustworthy_ancestor_origin,
        is_nested_browsing_context,
        is_module,
        worker_name,
        credentials,
        webview_id,
        pipeline_id,
        worker_id,
        resource_threads: ResourceThreads::new(network_sender.clone()),
        parent_to_worker,
        worker_to_parent,
        process_control_receiver: Some(control_receiver),
        bootstrap_status: Some(status_sender),
        worker_load_origin,
        referrer,
        browsing_context,
        inherited_secure_context,
        upgrade_insecure_navigations_set,
        unminify_js,
        online,
        animation_frame_provider_supported,
        script_to_constellation_chan: resources.script_to_constellation_chan,
        script_to_embedder_chan: resources.script_to_embedder_chan,
        mem_profiler_chan: resources.mem_profiler_chan,
        time_profiler_chan: resources.time_profiler_chan,
        paint_api: Some(resources.paint_api),
        system_font_service_sender: Some(resources.system_font_service_sender),
        namespace_request_sender: Some(resources.namespace_request_sender),
        #[cfg(feature = "devtools")]
        to_devtools_sender,
        #[cfg(feature = "devtools")]
        from_devtools_sender,
        #[cfg(feature = "devtools")]
        devtools_receiver,
        #[cfg(feature = "webgl")]
        webgl_chan,
    };
    let content = DedicatedWorkerUnprivilegedContent {
        opts: opts::get().clone(),
        prefs: Box::new(prefs::get().clone()),
        init,
    };
    Ok(PreparedDedicatedWorkerProcess {
        worker_token,
        control_sender,
        status_receiver,
        worker_to_parent: error_sender,
        browser_network_sender: resources.browser_network_sender,
        content,
    })
}

/// Reject a dedicated worker creation request and notify the creator's parent
/// relay so the `Worker` object can report the failure.
pub(crate) fn reject_dedicated_worker_creation(
    request: DedicatedWorkerCreationRequest,
    reason: &str,
) {
    log::warn!("Rejected dedicated worker creation: {reason}");
    let _ = request
        .worker_to_parent
        .send(DedicatedWorkerParentMsg::ForwardSimpleError);
}

/// Browser-owned state for one live process-isolated dedicated worker.
pub(crate) struct DedicatedWorkerHost {
    pub process: DedicatedWorkerProcess,
    /// Script event loop id used for process accounting and hang alerts.
    pub monitor_id: ScriptEventLoopId,
    pub webview_id: WebViewId,
    pub pipeline_id: PipelineId,
    pub creator: DedicatedWorkerCreator,
    /// Script endpoint owned by this worker process. Nested worker messages
    /// carry this endpoint and are bound to it by the constellation.
    pub endpoint: Arc<()>,
    /// Script endpoint that created this worker. Only that endpoint (the
    /// creator document or creator worker process) may terminate it.
    pub creator_endpoint: Arc<()>,
    /// Whether this worker was allowed to use the animation frame provider.
    pub animation_frame_provider_supported: bool,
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
    process: Option<Process>,
    revoked: bool,
}

impl DedicatedWorkerProcess {
    /// Issue the worker token, register the worker's dedicated network channel
    /// with the network process, and spawn the worker content process.
    pub(crate) fn spawn_from_request(
        creator: DedicatedWorkerCreator,
        request: DedicatedWorkerCreationRequest,
        resources: DedicatedWorkerBrowserResources,
    ) -> Result<Self, DedicatedWorkerSpawnError> {
        let PreparedDedicatedWorkerProcess {
            worker_token,
            control_sender,
            status_receiver,
            worker_to_parent,
            browser_network_sender,
            content,
        } = prepare_dedicated_worker_process(creator, request, resources)?;
        let process = match content.spawn_multiprocess() {
            Ok(process) => process,
            Err(error) => {
                let _ = worker_to_parent.send(DedicatedWorkerParentMsg::ForwardSimpleError);
                let _ = browser_network_sender
                    .send(CoreResourceMsg::RevokeDedicatedWorkerProcess(worker_token));
                return Err(DedicatedWorkerSpawnError::Spawn(error));
            },
        };
        drop(worker_to_parent);
        Ok(Self {
            worker_token,
            control_sender,
            browser_network_sender,
            status_receiver,
            process: Some(process),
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
        self.process.as_mut().is_some_and(Process::kill)
    }

    /// Transfer ownership of the OS process to the browser `ProcessManager`.
    pub(crate) fn take_process(&mut self) -> Option<Process> {
        self.process.take()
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
        if let Some(mut process) = self.process.take() {
            let _ = process.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use embedder_traits::{EmbedderMsg, EventLoopWaker, ScriptToEmbedderChan};
    use fonts::{SystemFontServiceMessage, SystemFontServiceProxySender};
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{
        InsecureRequestsPolicy, NetworkDocumentToken, Referrer, UpgradeInsecureNavigations,
    };
    use net_traits::CoreResourceMsg;
    use paint_api::CrossProcessPaintApi;
    use profile_traits::{mem, time as profile_time};
    use servo_base::generic_channel::{GenericCallback, SendError};
    use servo_base::id::{PipelineId, TEST_PIPELINE_ID, TEST_WEBVIEW_ID, WorkerId};
    use servo_constellation_traits::{ScriptToConstellationMessage, StructuredSerializedData};
    use servo_url::ServoUrl;

    use super::*;

    #[derive(Clone)]
    struct DummyEventLoopWaker;

    impl EventLoopWaker for DummyEventLoopWaker {
        fn clone_box(&self) -> Box<dyn EventLoopWaker> {
            Box::new(self.clone())
        }

        fn wake(&self) {}
    }

    fn test_creation_request(
        worker_id: WorkerId,
        child_sender: GenericSender<servo_constellation_traits::DedicatedWorkerChildMsg>,
        child_receiver: GenericReceiver<servo_constellation_traits::DedicatedWorkerChildMsg>,
        parent_sender: GenericSender<DedicatedWorkerParentMsg>,
        parent_receiver: GenericReceiver<DedicatedWorkerParentMsg>,
        pending: &mut Option<GenericReceiver<DedicatedWorkerParentMsg>>,
    ) -> DedicatedWorkerCreationRequest {
        let _ = child_sender;
        let _ = parent_sender;
        *pending = Some(parent_receiver);
        DedicatedWorkerCreationRequest {
            worker_id,
            webview_id: TEST_WEBVIEW_ID,
            pipeline_id: TEST_PIPELINE_ID,
            creator: DedicatedWorkerCreator::Document(NetworkDocumentToken::issue()),
            worker_url: UrlWithBlobClaim::new(
                ServoUrl::parse("https://worker.test/bootstrap.js").unwrap(),
                None,
            )
            .into_transfer()
            .expect("transferable url"),
            origin: ServoUrl::parse("https://worker.test/bootstrap.js")
                .unwrap()
                .origin(),
            network_partition_key: None,
            policy_container: Arc::new(net_traits::policy_container::PolicyContainer::default()),
            insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
            has_trustworthy_ancestor_origin: false,
            is_nested_browsing_context: false,
            is_module: true,
            worker_name: "named".to_owned(),
            credentials: net_traits::request::CredentialsMode::CredentialsSameOrigin,
            worker_load_origin: servo_constellation_traits::WorkerScriptLoadOrigin {
                referrer_url: None,
                referrer_policy: net_traits::ReferrerPolicy::EmptyString,
                pipeline_id: TEST_PIPELINE_ID,
            },
            referrer: Referrer::NoReferrer,
            browsing_context: None,
            inherited_secure_context: Some(true),
            upgrade_insecure_navigations_set: std::collections::HashSet::<
                UpgradeInsecureNavigations,
            >::default(),
            unminify_js: false,
            online: true,
            animation_frame_provider_supported: false,
            parent_to_worker: child_receiver,
            worker_to_parent: parent_sender,
            #[cfg(feature = "devtools")]
            to_devtools_sender: None,
            #[cfg(feature = "devtools")]
            from_devtools_sender: None,
            #[cfg(feature = "devtools")]
            devtools_receiver: None,
            #[cfg(feature = "webgl")]
            webgl_chan: None,
        }
    }

    fn test_resources(browser_sender: CoreResourceThread) -> DedicatedWorkerBrowserResources {
        let (mem_sender, _mem_receiver) =
            generic_channel::channel::<profile_traits::mem::ProfilerMsg>().expect("mem channel");
        let (embedder_sender, _embedder_receiver) = crossbeam_channel::unbounded::<EmbedderMsg>();
        let (font_sender, _font_receiver) =
            generic_channel::channel::<SystemFontServiceMessage>()
                .expect("font channel");
        let (namespace_sender, _namespace_receiver) =
            generic_channel::channel::<PipelineNamespaceRequest>().expect("namespace channel");
        DedicatedWorkerBrowserResources {
            browser_network_sender: browser_sender,
            script_to_constellation_chan: GenericCallback::<(
                servo_base::id::WebViewId,
                PipelineId,
                ScriptToConstellationMessage,
            )>::new(|_: Result<_, SendError>| {})
            .expect("constellation callback"),
            script_to_embedder_chan: ScriptToEmbedderChan::new(
                embedder_sender,
                Box::new(DummyEventLoopWaker),
            ),
            mem_profiler_chan: mem::ProfilerChan(mem_sender),
            time_profiler_chan: profile_time::ProfilerChan(None),
            paint_api: CrossProcessPaintApi::dummy(),
            system_font_service_sender: SystemFontServiceProxySender(font_sender),
            namespace_request_sender: namespace_sender,
        }
    }

    #[test]
    fn browser_registration_issues_token_and_binds_dedicated_network_channel()
    -> Result<(), &'static str> {
        let (browser_sender, browser_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("browser channel")?;
        let (child_sender, child_receiver) =
            generic_channel::channel().ok_or("child channel")?;
        let (parent_sender, parent_receiver) =
            generic_channel::channel().ok_or("parent channel")?;
        let mut received_parent = None;
        let creator = DedicatedWorkerCreator::Document(NetworkDocumentToken::issue());
        let worker_id = WorkerId::issue();
        let request = test_creation_request(
            worker_id,
            child_sender.clone(),
            child_receiver,
            parent_sender,
            parent_receiver,
            &mut received_parent,
        );
        let resources = test_resources(browser_sender);
        let handle = std::thread::spawn(move || {
            prepare_dedicated_worker_process(creator, request, resources)
        });
        let message = browser_receiver.recv().map_err(|_| "registration message")?;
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
        assert_eq!(
            script_url,
            ServoUrl::parse("https://worker.test/bootstrap.js").unwrap()
        );
        ready.send(true).map_err(|_| "registration ready")?;
        let prepared = handle
            .join()
            .map_err(|_| "prepare thread")?
            .map_err(|_| "prepare registration")?;
        assert_eq!(prepared.worker_token, worker_token);
        assert_eq!(prepared.content.init.worker_id, worker_id);
        assert!(prepared.content.init.is_module);
        assert_eq!(prepared.content.init.worker_name, "named");
        assert_eq!(
            prepared.content.init.credentials,
            net_traits::request::CredentialsMode::CredentialsSameOrigin
        );
        assert!(matches!(
            prepared.content.init.network_identity,
            DedicatedWorkerNetworkIdentity::ProcessBound(token) if token == worker_token
        ));

        child_sender
            .send(servo_constellation_traits::DedicatedWorkerChildMsg::PostMessage {
                origin: prepared.content.init.origin.clone(),
                data: Box::new(StructuredSerializedData::default()),
                pipeline_id: TEST_PIPELINE_ID,
            })
            .map_err(|_| "child message send")?;
        assert!(matches!(
            prepared.content.init.parent_to_worker.recv(),
            Ok(servo_constellation_traits::DedicatedWorkerChildMsg::PostMessage { .. })
        ));

        prepared
            .content
            .init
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
            .init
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
            .content
            .init
            .worker_to_parent
            .send(DedicatedWorkerParentMsg::ForwardSimpleError)
            .map_err(|_| "parent message send")?;
        assert!(matches!(
            received_parent
                .as_ref()
                .ok_or("parent receiver")?
                .try_recv_timeout(Duration::from_secs(1)),
            Ok(DedicatedWorkerParentMsg::ForwardSimpleError)
        ));

        prepared
            .control_sender
            .send(DedicatedWorkerProcessControlMsg::Exit)
            .map_err(|_| "control send")?;
        assert!(matches!(
            prepared
                .content
                .init
                .process_control_receiver
                .as_ref()
                .ok_or("control receiver")?
                .recv(),
            Ok(DedicatedWorkerProcessControlMsg::Exit)
        ));
        Ok(())
    }

    #[test]
    fn browser_registration_refuses_rejected_registration() -> Result<(), &'static str> {
        let (browser_sender, browser_receiver) =
            generic_channel::channel::<CoreResourceMsg>().ok_or("browser channel")?;
        let (child_sender, child_receiver) =
            generic_channel::channel().ok_or("child channel")?;
        let (parent_sender, parent_receiver) =
            generic_channel::channel().ok_or("parent channel")?;
        let mut received_parent = None;
        let creator = DedicatedWorkerCreator::Document(NetworkDocumentToken::issue());
        let request = test_creation_request(
            WorkerId::issue(),
            child_sender,
            child_receiver,
            parent_sender,
            parent_receiver,
            &mut received_parent,
        );
        let resources = test_resources(browser_sender);
        let handle = std::thread::spawn(move || {
            prepare_dedicated_worker_process(creator, request, resources)
        });
        let message = browser_receiver.recv().map_err(|_| "registration message")?;
        let CoreResourceMsg::RegisterDedicatedWorkerProcess { ready, .. } = message else {
            return Err("browser must send a dedicated worker registration");
        };
        ready.send(false).map_err(|_| "registration ready")?;
        let result = handle.join().map_err(|_| "prepare thread")?;
        assert!(matches!(
            result,
            Err(DedicatedWorkerSpawnError::RegistrationRefused)
        ));
        assert!(matches!(
            received_parent
                .as_ref()
                .ok_or("parent receiver")?
                .try_recv_timeout(Duration::from_secs(1)),
            Ok(DedicatedWorkerParentMsg::ForwardSimpleError)
        ));
        Ok(())
    }
}
