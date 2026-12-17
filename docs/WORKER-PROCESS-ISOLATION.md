# Worker process isolation design

Status: Stages 1-3 are complete. Stage 1 landed in `60025009ae` (initial
bootstrap in `faeff55223`); Stages 2-3 are implemented in `b13ac5d722`.
Production dedicated workers now run in a separate content process whenever
`multiprocess` is enabled (the default together with `sandbox` on supported
platforms). The A2 (compromised content process) token-omission residuals in
T-04 and T-35 are closed for this configuration: a dedicated worker process
holds only its own browser-issued process-bound `NetworkWorkerToken`, while
creator document, manager, worker-context, and creator-worker tokens remain in
the creator, browser, and network processes. Explicit single-process mode
(`multiprocess=false`) remains explicitly unsandboxed, warns at startup, and
uses the self-contained in-process runtime described below.

## Why same-process tokens could not close the A2 residual

Before Stage 3, dedicated workers ran as threads inside the creator content
process (`DedicatedWorkerGlobalScope::run_worker_scope`), shared the process
address space, and used in-process channels (`DedicatedWorkerScriptMsg`,
`ScriptEventLoopSender`, `TrustedWorkerAddress`) and a parent SpiderMonkey
runtime (`Runtime::new_with_parent`). The worker token, creator document token,
and parent manager context token all lived in memory readable by the same
process.

Consequently, after a content-process compromise (A2):

- a document-backed dedicated worker could omit its worker token and issue
  requests under the creator document token; document CSP/permissions/referrer
  ceilings still applied, but the worker script's own response CSP was not
  enforced by the network process;
- a managed dedicated worker created inside a shared/service worker could omit
  its child context token and use the parent manager context; the parent and
  document ceilings still applied, but the child's own response CSP was not
  enforced against a process that could reuse the parent token.

No additional token check inside the same process could prevent this: the
compromised renderer controls the IPC fields and holds every token that the
process owns. Full closure requires giving each worker execution context a
separate trust domain with a distinct token set.

## Target architecture

1. **Separate content process per dedicated worker (or per worker agent
   cluster).**
   `UnprivilegedContent::DedicatedWorker` is spawned through
   `constellation::sandboxing::spawn_multiprocess`, inheriting the existing
   sandbox, environment clearing, and `close_inherited_fds_on_spawn` hygiene.
   The worker process runs its own SpiderMonkey `Runtime` without a parent
   runtime pointer; the parent content process only keeps a proxy `Worker` DOM
   object.

2. **Browser-issued, process-scoped network capabilities.**
   The constellation/browser registers the worker context (creator document
   token, manager token + context token, or parent process-bound worker token)
   directly in the network process and transfers the resulting worker token
   **only** to the worker content process. The worker process never receives
   the creator document token or the parent manager/creator-worker token. The
   network process therefore enforces:
   - document token requests from the document process;
   - worker token requests from the worker process;
   - no cross-use of one process's token by another process.

   Because IPC messages arrive on a process-specific channel, the network
   process also rejects a request carrying a token that the sender process was
   not issued (capability binding per content process).

3. **Serialized worker IPC bridge.**
   `components/shared/constellation/dedicated_worker.rs` defines the serialized
   proxy protocol between the parent `Worker` object and the worker process:
   - `DedicatedWorkerChildMsg` (parent to worker): `PostMessage`,
     `SetNetworkOnlineState`, `AnimationFrameProviderUnsupported`, `Terminate`;
   - `DedicatedWorkerParentMsg` (worker to parent): `PostMessage`,
     `ForwardError`, `ForwardSimpleError`, `ReportCspViolations`;
   - `DedicatedWorkerProcessControlMsg::{Exit, Terminate}` and
     `DedicatedWorkerBootstrapStatus::{ScriptLoaded, Failed}`;
   - `DedicatedWorkerCreationRequest` and `DedicatedWorkerProcessInit`.

   `StructuredSerializedData` and transferred `MessagePort` endpoints cross the
   process boundary through generic IPC channels; the worker process reports
   errors, CSP violations, and termination through the same proxy.

4. **Lifecycle and revocation.**
   Constellation owns each worker process through `DedicatedWorkerProcess` and
   registers it with `ProcessManager` (`add_named` with a dedicated monitoring
   id) for process limits, resource monitoring, and termination. Document or
   manager revocation removes the worker token/context and terminates linked
   worker processes, including recursively nested workers. Sandbox activation
   remains fail-closed in every new process.

## Staged implementation plan

### Stage 0 — already done

- Browser-attested dedicated/manager worker contexts and record-once response
  policy parsing (T-35, RT-05, RT-06).
- Per-worker context tokens for nested managed dedicated workers and combined
  parent/child response policy enforcement.
- Browser-only `RegisterNetworkWorkerContext` registration and bounded pending
  expectations.
- Inherited fd hygiene and Linux sandbox runtime verification.

### Stage 1 — complete in `60025009ae` (worker process bootstrap and network capability split)

- `UnprivilegedContent::DedicatedWorker` and the serializable
  `DedicatedWorkerUnprivilegedContent` startup context carry only the worker
  metadata and the browser-issued `NetworkWorkerToken`; creator document and
  manager/context tokens are never placed in the worker process.
- `DedicatedWorkerProcess::spawn` runs in the browser: it issues the worker
  token, creates the dedicated network channel and control/status channels,
  registers the token/creator/script URL/channel through the browser-only
  `CoreResourceMsg::RegisterDedicatedWorkerProcess` with a ready handshake,
  and spawns the content process. Registration failure, timeout, or spawn
  failure revokes the token fail-closed.
- The browser-only `RegisterDedicatedWorkerProcess` command binds the worker
  token to a `DedicatedWorkerCreator`, the expected script URL, and the
  creator's page webview/pipeline; it is rejected on the shared content port.
  Local-scheme script URLs (data/about/blob) are accepted consistent with the
  legacy path. The network process spawns a per-registration port thread that
  feeds a profile-scoped demultiplexer, tagging each message with the channel's
  worker token as `DedicatedWorkerNetworkMessage`.
- Worker-channel messages are authorized against the channel token: `Fetch`
  must carry exactly that worker token with no document, manager, context, or
  creator token, and use `ResponseMsg` without an observer (no `Prefetch`).
  Before policy recording the request must be a `Destination::Worker` fetch of
  the expected script URL for the expected creator webview/pipeline; after
  recording, non-worker destinations and CORS-mode `Destination::Worker`
  module-graph dependencies are accepted (SameOrigin post-record worker-script
  fetches stay rejected). Missing/document/manager-context/foreign tokens and
  registration/privileged commands are rejected on worker/content ports; only
  `Cancel` and `SetResponseBackpressure` are otherwise allowed. The content
  port also rejects any `Fetch` carrying a registered process-bound worker
  token, with or without a document token.
- The network process revokes the process-bound token and recorded/expected
  contexts on the browser-only `CoreResourceMsg::RevokeDedicatedWorkerProcess`
  command and automatically when the dedicated network channel closes
  (`DedicatedWorkerProcessClosed`). The initial worker script response is
  recorded once with the creator policy ceiling (creator document policy, or
  the managed parent's recorded response policy) and final-URL origin
  validation; subsequent worker fetches use the recorded process-bound policy.
  Revoking the creator document or rebinding the parent manager worker clears
  linked process-bound worker tokens and contexts.
- Stage 1 scope boundary (superseded by Stage 2): the worker process event loop
  was initially a bootstrap/shutdown loop; Stage 2 replaced it with the full
  worker runtime and Stage 3 switched production dispatch to it.

### Stage 2 — complete in `b13ac5d722` (worker messaging and transferables)

- **Serialized proxy protocol.** `DedicatedWorkerChildMsg` and
  `DedicatedWorkerParentMsg` replace the in-process `CommonWorker`/parent-event-
  loop channel. The parent `Worker` DOM object stores only a
  `GenericSender<DedicatedWorkerChildMsg>`, a `terminated` flag, its
  `WorkerId`, and the creator's constellation channel. A parent-side relay
  thread routes serialized worker-to-parent messages onto the creator's
  ScriptThread task queue (using `Trusted<Worker>` clones that are rooted only
  inside script-thread tasks), so no worker `JSContext` or runtime is
  reachable from the parent process.
- **Parentless worker runtime.** The dedicated worker process builds its own
  SpiderMonkey `Runtime` with `ScriptEventLoopSender::DedicatedWorker` and no
  parent runtime pointer. `DedicatedWorkerGlobalScope::run_dedicated_worker_process`
  creates the worker's `FontContext`, image cache, and parentless runtime,
  installs the pipeline namespace and `ScriptEventLoopId`, and runs the worker
  event loop until its closing flag is set. Classic, module, `importScripts`,
  timers/tasks, CSP violation reporting, animation-frame callbacks, and
  `postMessage`/MessagePort transferables use the worker process's own runtime
  and worker-network channel.
- **Bootstrap and errors.** `DedicatedWorkerBootstrapStatus` reports script
  load success/failure to the browser. Load errors and uncaught worker errors
  are forwarded through `DedicatedWorkerParentMsg::{ForwardError,
  ForwardSimpleError}` and fire `error` events on the parent `Worker` object;
  CSP violations are forwarded through `ReportCspViolations`.
- **Control and termination.** A worker-process control thread multiplexes the
  parent proxy channel and the browser process-control channel. `Terminate`,
  process `Exit`/`Terminate`, or either channel closing sets the worker closing
  flag, requests a SpiderMonkey interrupt callback, and wakes the event loop.
  Process-isolated workers also arm a two-second bounded force-exit watchdog in
  case runtime teardown does not complete after termination.
- **Browser creation path.** `ScriptToConstellationMessage::CreateDedicatedWorker`
  carries a `DedicatedWorkerCreationRequest` from the creator content process to
  the browser. The browser validates the request's webview/pipeline, creator
  source endpoint (document token matches the pipeline's network document
  token; managed-worker creator requires a worker endpoint; nested worker
  creator requires a live host token bound to the requesting endpoint), origin
  and storage key, rejects duplicates, intersects the browser-effective policy
  container/CSP/Permissions-Policy and clamps secure-context, trustworthy-
  ancestor, nested-context, insecure-request, online, and animation-frame
  state. It creates a `ScriptSource::Worker` endpoint with a distinct
  `Arc<()>` endpoint identity, charges `ProcessManager::has_capacity()`, takes
  the blob URL transfer guard, registers the worker token/channel through
  `DedicatedWorkerProcess`, commits the blob claim on success, and records the
  `DedicatedWorkerHost` (process, monitor id, creator, endpoint, creator
  endpoint, animation capability). Creation failures forward
  `ForwardSimpleError` to the waiting parent relay and release/revoke the blob
  claim and token fail-closed.
- **Lifecycle ownership.** `TerminateDedicatedWorker(worker_id)` is accepted only
  when the sender's endpoint matches the host's stored creator endpoint and the
  webview/pipeline match; terminating a worker also recursively terminates
  hosts whose creator uses the terminated worker's network token. Pipeline exit,
  shared-worker/service-worker manager shutdown, and process termination remove
  and revoke associated hosts; shutdown drains all hosts. Host teardown sends
  graceful `Exit`, revokes the browser-issued worker token, and removes the
  process from `ProcessManager`. Resource/hang alerts for a worker's monitor id
  kill the process and clean up the host and nested children.
- **Nested process workers.** `DedicatedWorkerCreator::Worker(NetworkWorkerToken)`
  binds a nested worker's browser registration to its process-bound parent
  worker's recorded security policy. `revoke_dedicated_worker_process` and
  worker binding/revocation cleanup recursively revoke linked child process
  tokens to a fixed point.
- **Content-process dispatch.** `run_content_process` handles
  `UnprivilegedContent::DedicatedWorker` by running the script crate's
  dedicated-worker runtime with `ImageCacheFactoryImpl`, media-platform
  initialization, and `FetchThread::exit()` cleanup.
- **Acceptance tests.** Network unit tests (`dedicated_worker_process_tests`)
  cover token/channel binding, managed-parent ceiling, nested creator ceiling,
  and recursive revocation; the end-to-end multiprocess test
  (`components/servo/tests/multiprocess.rs::test_dedicated_worker_process_isolation`)
  runs under the macOS Seatbelt sandbox and verifies classic `postMessage`,
  `importScripts`, worker CSP allow/block enforcement, `MessagePort` transfer,
  nested process worker creation/CSP, and module workers with static imports.

### Stage 3 — complete in `b13ac5d722` (default isolation and residual closure)

- **Default flip.** `Worker::Constructor` checks `opts::get().multiprocess` and
  requests a process-isolated dedicated worker through
  `CreateDedicatedWorker`. There is no silent fallback if process creation,
  registration, or spawning fails: errors are forwarded to the `Worker` object
  through the parent relay. Explicit single-process mode (`multiprocess=false`)
  remains explicitly unsandboxed (startup warning) and executes the same
  parentless proxy runtime in-process with a legacy network identity.
- **Removed in-process parent-runtime path.** Removed `Runtime::new_with_parent`
  and all `ParentRuntime`/`runtime_handle` plumbing
  (`GlobalScope::runtime_handle`, `WorkerGlobalScope::runtime_handle`,
  `ScriptThread::runtime_handle`), `AutoWorkerReset`,
  `DedicatedWorkerScriptMsg::CommonWorker`/`TrustedWorkerAddress` worker
  plumbing, `TaskManager::set_sender`, and `WorkerScriptMsg::DOMMessage`.
  `WorkerGlobalScope` owns only its thread's runtime; there is no parent runtime
  pointer for dedicated workers.
- **Verification.** Final checks passed:
  - `cargo test --locked -p servo-constellation --features multiprocess` (64 tests);
  - `cargo test --locked -p servo-net --lib dedicated_worker_process_tests` (3 tests);
  - `cargo test --locked -p servo-net --test main dedicated_worker_process_channel` (1 test);
  - `cargo test --locked -p servo --test multiprocess -- --nocapture` (Seatbelt
    WebView harness plus process-isolated dedicated-worker scenario; 10 content
    processes verified);
  - single-process fallback suites: `worker_csp`, `nested_worker_csp`,
    `shared_worker_csp`, `service_worker_csp`, `permissions_policy`,
    `network_online_privacy`, `navigator_privacy`;
  - `cargo check --locked -p servo-constellation --no-default-features`,
    `cargo check --locked -p servo-script --lib`, and
    `cargo check --locked -p servo --features multiprocess`.

## Residual closure and boundaries

Stages 1-3 close the A2 dedicated-worker token-omission residual for the
default multiprocess + sandbox configuration. A compromised dedicated-worker
content process holds only its own process-bound `NetworkWorkerToken`; it
cannot omit that token to inherit creator document or parent manager authority
because those tokens are never sent to the worker process. The network process
enforces the process-bound channel token on every worker message, records the
worker script response policy once against the creator ceiling, and rejects
foreign/document/manager-context token combinations; revoking a creator
document, shared/service manager, or parent dedicated worker recursively revokes
and terminates linked worker processes. `THREAT-MODEL.json` model 2.5.29 records
the verifying commit (`b13ac5d722`) and tests for T-04 and T-35.

Remaining boundaries are explicit: single-process mode (`multiprocess=false`)
is unsandboxed and keeps the in-process token-sharing model because no process
isolation boundary exists; embedders that disable multiprocess must provide
their own outer isolation. The worker-process runtime relies on the
browser-process control channel, JS interrupt callback, `ProcessManager`
resource monitoring/alerts, and the bounded force-exit watchdog for termination
robustness rather than a separate worker-local background hang monitor thread.
