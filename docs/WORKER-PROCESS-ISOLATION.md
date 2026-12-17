# Worker process isolation design

Status: proposed; not yet implemented. This document tracks the architectural
work required to close the remaining A2 (compromised content process) residuals
in T-04 and T-35. The per-worker token, managed-context, and browser-attested
response-policy work (T-35 and RT-06) is implemented and remains necessary for
this design; it is not a substitute for process isolation.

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

### Stage 1 — worker process bootstrap and network capability split

- Add `DedicatedWorker` to `UnprivilegedContent` and a worker startup message
  that contains only serializable context: URL, origin, partition key,
  initial policy container, worker options, and a worker network token issued
  by the browser/network registration.
- Implement the worker process event loop/runtime bootstrap and script fetch
  using only the worker token; verify the parent document/manager token is
  absent from the worker process (`RequestClient` cannot carry a document
  token or parent context token).
- Add network-process checks binding the worker token to the worker process
  channel and rejecting requests that omit the token or present another
  process's token.
- Acceptance: unit tests for token isolation; a worker process cannot fetch
  under a document or parent manager token even when a test deliberately tries
  to construct such a request.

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

## Why this is not implemented in the current change

The change would replace the worker threading model, SpiderMonkey runtime
parenting, DOM worker proxy messaging, transferable/MessagePort IPC, worker
lifecycle ownership, and process management in one coordinated change. A
partial implementation that keeps the in-process worker path active would not
close the A2 residual and would add a second, less-tested execution path.
Stages 1–3 should therefore land as an isolated architecture project with the
full worker integration suite; the residual remains documented in
`THREAT-MODEL.json` until Stage 3 passes.
