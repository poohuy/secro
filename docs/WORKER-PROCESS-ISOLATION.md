# Worker process isolation design

Status: Stage 1 (worker process bootstrap and network capability split) is
complete in `60025009ae` (initial bootstrap in `faeff55223`); Stages 2-3 are
pending. Production dedicated workers still run in the creator content
process, so the A2 (compromised content process) residuals in T-04 and T-35
remain open until Stage 3 lands. The per-worker token, managed-context, and
browser-attested response-policy work (T-35 and RT-06) is implemented and
remains necessary for this design; it is not a substitute for process
isolation.

## Why same-process tokens cannot close the A2 residual

Dedicated workers currently run as threads inside the creator content process
(`DedicatedWorkerGlobalScope::run_worker_scope`), share the process address
space, and use in-process channels (`DedicatedWorkerScriptMsg`,
`ScriptEventLoopSender`, `TrustedWorkerAddress`) and a parent SpiderMonkey
runtime (`Runtime::new_with_parent`). The worker token, creator document token,
and parent manager context token all live in memory readable by the same
process.

Consequently, after a content-process compromise (A2):

- a document-backed dedicated worker can omit its worker token and issue
  requests under the creator document token; document CSP/permissions/referrer
  ceilings still apply, but the worker script's own response CSP is not
  enforced by the network process;
- a managed dedicated worker created inside a shared/service worker can omit
  its child context token and use the parent manager context; the parent and
  document ceilings still apply, but the child's own response CSP is not
  enforced against a process that can reuse the parent token.

No additional token check inside the same process can prevent this: the
compromised renderer controls the IPC fields and holds every token that the
process owns. Full closure requires giving each worker execution context a
separate trust domain with a distinct token set.

## Target architecture

1. **Separate content process per dedicated worker (or per worker agent
   cluster).**
   Add a dedicated-worker variant to `UnprivilegedContent` and spawn it through
   `constellation::sandboxing::spawn_multiprocess`, inheriting the existing
   sandbox, environment clearing, and `close_inherited_fds_on_spawn` hygiene.
   The worker process runs its own SpiderMonkey `Runtime` without
   `Runtime::new_with_parent`; the parent content process only keeps a proxy
   `Worker` DOM object.

2. **Browser-issued, process-scoped network capabilities.**
   The constellation/browser registers the worker context (manager token or
   creator document binding plus expected script URL) directly in the network
   process and transfers the resulting worker token **only** to the worker
   content process. The worker process never receives the creator document
   token or the parent manager context token. The network process therefore
   enforces:
   - document token requests from the document process;
   - worker token requests from the worker process;
   - no cross-use of one process's token by another process.

   Because IPC messages arrive on a process-specific channel, the network
   process can also reject a request carrying a token that the sender process
   was not issued (capability binding per content process).

3. **Serialized worker IPC bridge.**
   Replace in-process `TrustedWorkerAddress`/crossbeam worker channels with a
   serialized proxy protocol between the parent `Worker` object and the worker
   process:
   - `postMessage`/`onmessage` sends the already serialized
     `StructuredSerializedData` payload over an IPC channel;
   - `MessagePort` and transferable endpoints move over
     `ipc-channel`/generic IPC handles;
   - error events, termination, close, and devtools/console messages are
     routed through the worker process IPC channel;
   - worker event loop timers, interrupt, and hang-monitor cancellation are
     owned by the worker process and controlled via IPC.

4. **Lifecycle and revocation.**
   Constellation owns the worker process handle and integrates it with
   `ProcessManager` limits and termination. Document revocation removes the
   worker token/context and terminates the worker process; parent manager
   token revocation clears all managed contexts and kills child worker
   processes. Sandbox activation remains fail-closed in every new process.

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
  URL, origin, partition key, initial policy container, worker options (type,
  name, credentials), and the browser-issued `NetworkWorkerToken`; creator
  document and manager/context tokens are never placed in the worker process.
- `DedicatedWorkerProcess::spawn` runs in the browser: it issues the worker
  token, creates the dedicated network channel and control/status channels,
  registers the token/creator/script URL/channel through the browser-only
  `CoreResourceMsg::RegisterDedicatedWorkerProcess` with a ready handshake,
  and spawns the content process. The returned handle exposes bootstrap status,
  graceful `terminate`, explicit `revoke`, `kill`, and `terminate_and_revoke`;
  dropping it sends shutdown, revokes the network registration, and kills the
  worker process. Registration failure, timeout, or spawn failure revokes the
  token fail-closed.
- `DedicatedWorkerUnprivilegedContent::start()` fetches the worker script
  through the worker's dedicated network channel with a `RequestClient` that
  carries only `network_worker_token` (document, manager, context, and creator
  tokens are `None`), reports `DedicatedWorkerBootstrapStatus::ScriptLoaded` or
  `Failed`, and after a successful load keeps the worker process bootstrap
  event loop alive until the browser sends `DedicatedWorkerProcessControlMsg::Exit`
  or the control channel closes. A failed fetch exits immediately.
- The browser-only `CoreResourceMsg::RegisterDedicatedWorkerProcess` command
  binds the worker token to a `DedicatedWorkerCreator` (document token, or
  manager token + context token), the expected script URL, and the creator's
  page webview/pipeline; it is rejected on the shared content port. Local-scheme
  script URLs (data/about/blob) are accepted for both document and manager
  creators, consistent with the in-process legacy path. The network process
  spawns a per-registration port thread that feeds a profile-scoped
  demultiplexer, tagging each message with the channel's worker token as
  `DedicatedWorkerNetworkMessage`.
- Worker-channel messages are authorized against the channel token:
  `Fetch` must carry exactly that worker token with no document, manager,
  context, or creator token, and use `ResponseMsg` without an observer (no
  `Prefetch`). Before policy recording the request must be a
  `Destination::Worker` fetch of the expected script URL for the expected
  creator webview/pipeline; after recording only non-worker destinations are
  accepted. Missing, document-token, manager-context, foreign worker tokens,
  registration/privileged messages, `RevokeDedicatedWorkerProcess`, and
  `DedicatedWorkerProcessClosed` are rejected on worker/content ports; only
  `Cancel` and `SetResponseBackpressure` are otherwise allowed. The ordinary
  content port also rejects any `Fetch` carrying a registered process-bound
  worker token, with or without a document token.
- The network process revokes the process-bound token and recorded/expected
  contexts on the browser-only `CoreResourceMsg::RevokeDedicatedWorkerProcess`
  command and automatically when the dedicated network channel closes
  (`CoreResourceMsg::DedicatedWorkerProcessClosed` emitted by the worker port
  thread). The initial worker script response is recorded once with the
  creator policy ceiling (creator document policy, or the managed parent's
  recorded response policy) and final-URL origin validation; subsequent worker
  fetches use the recorded process-bound policy. Revoking the creator document
  or rebinding the parent manager worker clears linked process-bound worker
  tokens and contexts.
- Acceptance tests: token-isolation, managed-parent-ceiling,
  webview/pipeline, Prefetch and post-record `Destination::Worker` rejection
  unit tests in `components/net/fetch/fetch_params.rs`
  (`dedicated_worker_process_tests`); registration/internal-message/content-port
  rejection in `components/net/resource_thread.rs`; end-to-end channel binding,
  document/manager/foreign token rejection, explicit revocation, channel-close
  auto-revocation, and document revocation in
  `components/net/tests/resource_thread.rs`; bootstrap-only-token fetch,
  failure exit, persistent event-loop shutdown, browser registration/ready
  handshake, and registration refusal in
  `components/constellation/dedicatedworker.rs`.
- Stage 1 scope boundary: the worker process event loop is a bootstrap/shutdown
  loop and does not yet host the SpiderMonkey worker global or parent-child
  proxy messaging; `Worker::Constructor` still creates in-process workers until
  Stage 2 implements the serialized proxy/runtime bridge and wires production
  dispatch through `DedicatedWorkerProcess::spawn` and `ProcessManager` limits
  and hang monitoring.

### Stage 2 — worker messaging and transferables

- Replace `DedicatedWorkerScriptMsg`/`TrustedWorkerAddress` in-process wiring
  with a serialized parent-child proxy protocol.
- Implement `postMessage`, error propagation, `terminate`, `importScripts`,
  module workers, MessagePorts/transferables, worker event loop timers, and
  shared-memory/blob transfer over IPC.
- Keep the existing in-process path behind a temporary build/runtime switch
  only while Stage 2 tests are landing; remove it before Stage 3 so it cannot
  remain a bypass.

### Stage 3 — default isolation and residual closure

- Flip the default to worker processes whenever multiprocess + sandbox are
  enabled; single-process mode remains explicitly unsandboxed.
- Remove the in-process dedicated-worker path and the parent runtime pointer.
- Run worker CSP, nested worker CSP, postMessage/transferable, SharedWorker,
  ServiceWorker, module worker, termination, and sandbox regression suites.
- Update T-04/T-35: A2 token omission is closed once worker tokens are
  process-bound and creator/parent tokens are not present in the worker
  process. Update `THREAT-MODEL.json` and this document with the verifying
  commit and tests.

## Why the residual is still open

Stage 1 landed the worker process bootstrap and network capability split in
`faeff55223` and completed the browser registration/lifecycle and revocation
pieces in `60025009ae`, but production dedicated workers still run in the
creator content process until Stage 2 adds the serialized worker
runtime/messaging bridge and Stage 3 switches the default and removes the
in-process path. A partial implementation that keeps the in-process worker path
active would not close the A2 residual and would add a second, less-tested
execution path. The residual therefore remains documented in
`THREAT-MODEL.json` (T-04, T-35) until Stage 3 passes the full worker
integration suite.
