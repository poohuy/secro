# Secro sandbox backends

Working note and implementation roadmap for content-process isolation.
Related: `AGENTS.md`, `README.md`, `THREAT-MODEL.json`, `components/sandbox/`.

## Current coverage

| Platform | Mechanism | Status |
| --- | --- | --- |
| macOS | Seatbelt | Implemented (`components/sandbox/macos.rs`) |
| Linux 5.13+ | Landlock ABI v1+ and seccomp | Implemented (`components/sandbox/linux/`); ABI v1/v2 accepted with seccomp truncation fallback, and seccomp denies truncation/fallocate and VFS metadata mutation on every ABI |
| Android | seccomp and the Android application sandbox, plus Landlock when available | Implemented; `filesystem_isolation_supported()` reports whether Landlock ABI v1+ is active |
| Windows | AppContainer (planned) | Fail-closed placeholder (`components/sandbox/windows.rs`); launch/IPC blockers below |
| FreeBSD | Capsicum (planned) | Fail-closed placeholder (`components/sandbox/freebsd.rs`); capability/fd blockers below |
| iOS and other platforms | No content processes / no backend | Fail-closed (`components/sandbox/unsupported.rs`) |

## Required guarantees

A platform reports `is_supported() == true` only if the backend enforces the
full content-process policy described by `SandboxProfile`:

- read-only filesystem allowlist: no writes and no metadata changes or
  truncation outside the profile;
- no network access unless `allows_network()` is set (content processes
  normally have none: network requests go through the trusted network process);
- no process creation or exec, no ptrace/debugging, no signals to other
  processes;
- no access to user files, the profile, cookies/cache/storage, or other
  documents;
- IPC over already-open handles keeps working;
- read-only access to system fonts, shared libraries, and embedder resources;
- fail closed when the OS/kernel cannot enforce the policy.

Do not relax these guarantees to support a platform. Platforms without a
backend require external isolation (VM, jail, container, host-level
AppContainer, or similar).

## Windows: AppContainer

AppContainer is a Microsoft security boundary available since Windows 8 and is
the native Windows mechanism used by Chromium and Firefox content sandboxes.

### Current implementation status

Not enabled yet; `is_supported()` is `false` and startup fails closed. The
remaining work is not just a child-side hook:

1. **Parent-side launch API.** `servo-sandbox` currently exposes only
   `activate_in_child(&SandboxProfile)`. AppContainer must be established by
   the parent at process creation, so the crate needs a launcher/setup API
   (and constellation integration) that creates the AppContainer SID/profile,
   grants ACLs, creates a Job Object, and calls `CreateProcessW` with
   `STARTUPINFOEXW`, `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`,
   `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, `CREATE_SUSPENDED`, assigns the job,
   and only then resumes the primary thread. `std::process::Command` cannot
   attach arbitrary process attributes or expose the primary thread handle, so
   a custom Windows child handle/reaper wrapper is required.
2. **IPC compatibility blocker.** The vendored `ipc-channel` Windows backend
   creates named pipes with `lpSecurityAttributes = None` (`mod.rs:148,164`),
   so the bootstrap pipe has no AppContainer SID DACL. It also transfers
   handles by calling `GetNamedPipeServerProcessId` and opening the peer
   process with `PROCESS_DUP_HANDLE` (`mod.rs:1335-1353,269-329`). An
   AppContainer child cannot open the browser process with `PROCESS_DUP_HANDLE`,
   and the pipe server PID becomes stale when a receiver endpoint is
   transferred to another process. Consequently bootstrap connection,
   child-to-parent handle/shared-memory transfers and parent-to-child OOB
   transfers after receiver transfer all break. Enabling AppContainer needs an
   AppContainer-aware pipe DACL plus a safe handle-transfer design (for
   example an authenticated receiver-pull/broker protocol or explicit inherited
   bootstrap handles), and tests on a real Windows host.
3. **ACL grants and profile folder.** Read/execute ACEs for the AppContainer SID
   must be applied to the allowlisted files/dirs and the content executable,
   without following reparse points outside the allowlist, and cleaned up with
   the profile. The AppContainer profile folder is writable by default; either
   deny writes there or explicitly treat it as per-process sandbox-owned scratch
   that is removed on exit (the `SandboxProfile` itself stays read-only).
4. **Child verification and mitigations.** `activate_in_child()` must verify
   the current token with `TokenIsAppContainer`, `TokenAppContainerSid`, zero
   capabilities unless `allows_network()` was configured, and restricted-token
   membership; verify Job membership; and apply/fail-closed process mitigation
   policies (win32k system-call disable / win32k lockdown, child-process
   restriction, extension-point disable). Do not disable dynamic code (JS/Wasm
   JIT needs it) and do not enable signature policies that break embedder
   resources without explicit validation.
5. **GPU/WebGL trade-off.** Before enabling the backend, decide whether any
   content-process graphics work needs win32k/D3D access (separate trusted GPU
   process versus limited graphics access) and verify media/GStreamer behavior
   under the AppContainer and mitigation policies. The profile is read-only and
   networkless by default.

Until these items land and Windows escape tests pass, Windows remains
fail-closed and embedders must supply external isolation.

What it provides:

- **Network**: an AppContainer process without `internetClient` /
  `privateNetworkClientServer` capabilities has no network access at all,
  including loopback. Content processes do not need network.
- **Filesystem**: access only to paths granted through ACLs to the
  AppContainer SID plus the container's own profile folder. Granting
  read/execute ACLs to system DLLs, fonts, and embedder resources yields the
  read-only allowlist. The container profile folder is writable by default; the
  `SandboxProfile` is read-only, so either deny writes there or explicitly
  treat it as sandbox-owned scratch.
- **Process restrictions**: combine with a Job Object (UI restrictions,
  kill-on-close, limits), a restricted token, and process mitigation policies
  (`ProcessSystemCallDisablePolicy` for win32k lockdown,
  `ProcessChildProcessPolicy` to block child processes,
  `ProcessExtensionPointDisablePolicy`, and similar mitigations).
- **IPC**: named pipes and shared memory must have DACLs that include the
  AppContainer SID; verify `third_party/ipc-channel` and pass only required
  handles (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
- **GPU/WebGL**: if WebGL runs in the content process, decide between moving
  GPU work out of the sandbox (separate GPU process, as Chromium/Gecko do) or
  granting limited graphics access. Document the trade-off.

References and existing implementations:

- Firefox `security/sandbox/win` — MPL-2.0, vendors the Chromium sandbox
  library and uses AppContainer plus low-integrity tokens; the closest
  reference for this repository.
- Chromium `src/sandbox` — BSD-3-Clause, reference implementation.
- `birdcage` (Rust, macOS/Linux/Windows AppContainer) — useful reference, but
  GPL-3.0 (undesirable as an MPL-2.0 dependency) and has security advisories.

Newer Windows options (2026) — evaluate, do not depend on them yet:

- `Experimental_CreateProcessInSandbox` / `CreateProcessInSandbox` —
  declarative AppContainer/LPAC creation. The API is experimental: on a tested
  Windows 11 build 26200 the export exists but calls return
  `ERROR_CALL_NOT_IMPLEMENTED`; BaseContainer/LPAC requires 25H2+ (build
  26600+) with the feature enabled.
- Microsoft MXC (`microsoft/mxc`, MIT, Rust, GA October 2026) — policy-driven
  execution containers with a Windows `processcontainer` backend
  (AppContainer-based), bubblewrap on Linux, and Seatbelt on macOS. Worth
  studying as a reference or an optional runner; classic AppContainer remains
  the reliable path for a per-content-process sandbox.

## FreeBSD: Capsicum

The native mechanism is Capsicum (`cap_enter`). `components/sandbox/freebsd.rs`
remains a fail-closed placeholder because capability mode denies all global
namespace access and the content process still opens absolute paths after
sandbox activation:

- FreeType opens local font files by absolute path
  (`components/fonts/platform/freetype/font.rs`), populated from fontconfig's
  `FC_FILE`.
- The embedder resource reader may read files with `std::fs::read` using
  absolute paths, and the `SharedWorker` content-process branch reads the
  broken-image resource after `create_sandbox()`.
- GStreamer initialization scans/loads plugins and may execute
  `gst-plugin-scanner` after `create_sandbox()` when the media feature is
  enabled (the media fallback keeps the process alive but disables media).
- Script features such as unminify/multipart temp files also assume normal
  filesystem writes/exec and must be disabled or redesigned in the sandboxed
  content process.

Pre-opening descriptors from the parent would not by itself make those callers
work. A real backend needs, at minimum:

1. A parent-to-child capability/fd-passing protocol and a parent-side
   pre-launch hook (the current API is child-only).
2. Conversion of font, resource, and media loading to fd-based or
   capability-relative `openat()` access, or preloading the required data
   before `cap_enter()`.
3. Rights limiting for every passed descriptor (`cap_rights_limit`,
   `cap_ioctls_limit`, `cap_fcntls_limit`), with `cap_enter()` before script
   initialization, IPC channels (`AF_UNIX`) opened before `cap_enter()`, and
   Casper only if a required service such as DNS is ever needed in the child.
4. Explicit enforcement/tests for the no-process-creation/exec/ptrace/signal
   guarantees in addition to capability mode (including `fexecve`, process
   descriptors and `procctl` behavior).

Context: the Firefox FreeBSD port still lacks content-process sandboxing
("requires Capsicum backend"), and no browser on FreeBSD uses Capsicum today.
This is a real engineering project, not a ready-made drop-in.

Interim strategy: keep fail-closed and document external isolation for
embedders — FreeBSD `jail(8)` or a VM. If OpenBSD is ever supported,
`pledge(2)` / `unveil(2)` are simple native mechanisms already used by
Chromium and Firefox ports.

## Linux 5.13–6.1: older Landlock ABIs

Landlock ABI versions: v1 in Linux 5.13 (filesystem), v2 in 5.19 (`refer`),
v3 in 6.2 (`truncate`). Secro now accepts ABI v1+ (kernel 5.13+) using option 1
below. `LANDLOCK_ACCESS_FS_REFER` is included when ABI v2+ is available;
read-only rules grant no write/remove/make rights, so lacking REFER on ABI v1
does not allow filesystem writes outside the allowlist.

**Implemented fallback (option 1: Landlock v1/v2 + seccomp)**

- `MIN_LANDLOCK_ABI = 1`; `is_supported()` requires seccomp architecture plus
  Landlock ABI v1+ on Linux, and `unsupported_reason()` names the kernel 5.13+
  requirement. Android still works with seccomp + app sandbox when Landlock is
  absent and applies Landlock when present.
- `open(..., O_TRUNC)` is covered by Landlock's `WRITE_FILE` right from ABI v1
  (and `TRUNCATE` on ABI v3+; read-only rules never grant either) and is asserted
  by the child probe.
- The seccomp filter denies `truncate`, `ftruncate` (plus 32-bit `truncate64`/
  `ftruncate64`), `fallocate`, and VFS metadata mutation (`chmod`/`fchmod`/
  `fchmodat`/`fchmodat2`, `chown` variants, `utimensat`/`utime` variants,
  xattr writes) on **every** Landlock ABI. Container testing on Linux 6.8 (ABI
  v4) showed Landlock does not restrict `ftruncate`/`fallocate` on descriptors
  opened before enforcement and does not mediate chmod/utimensat/setxattr at
  all, so relying on ABI v3 TRUNCATE alone would be insufficient. Seccomp also
  rejects `prctl(PR_SET_DUMPABLE)` and `prctl(PR_SET_PTRACER)` so the
  non-dumpable state cannot be reverted after activation.
- Runtime sandbox policy tests were executed in a Linux 6.8 container (ABI v4):
  allowed reads, denied secret reads/writes, denied `O_TRUNC`, denied
  `ftruncate` on a pre-opened descriptor, denied metadata changes, random
  device, threads, network, process creation and signals. Cross-compilation
  checks passed for `x86_64-unknown-linux-gnu`,
  `aarch64-unknown-linux-gnu` and `aarch64-linux-android`. The ABI v1/v2
  ruleset construction and handled-access masks are unit-tested; actual
  kernel 5.13–6.1 runtime tests still need a host/VM with those kernels.

**Not implemented (option 2: namespaces + seccomp)**

User, mount, network, and PID namespaces with read-only bind mounts of
allowlisted paths, an empty scratch directory, and seccomp syscall filtering.
Independent of Landlock, but requires unprivileged user namespaces and must
fail closed when they are unavailable or disabled (for example by distribution
AppArmor policy).

Android stays as documented: seccomp plus the Android application sandbox, and
Landlock when the kernel provides it (ABI v1+).

A security review against the security-blue checklist is still recommended
before a release; the new seccomp denials were verified by tests and container
behavior checks, not by an independent line-by-line audit.

## Priorities

1. **Windows AppContainer backend** — still the largest platform gap. The
   parent-side launch design and blockers are documented above; it requires an
   IPC handle-transfer/DACL redesign and a Windows test host before it can be
   enabled. Keep fail-closed until then.
2. **Linux Landlock v1/v2 + seccomp fallback** — implemented (kernel 5.13+);
   runtime-verified on ABI v4 in a container, ABI masks unit-tested, with actual
   kernel 5.13–6.1 host verification and independent security review still
   recommended.
3. **FreeBSD Capsicum backend** — blocked by absolute-path font/resource/media
   access and the missing parent capability-descriptor protocol; keep
   fail-closed and document `jail`/VM external isolation.
4. **Evaluate MXC / `CreateProcessInSandbox`** — evaluated below; do not build
   the primary security boundary on an experimental API.

## MXC / `CreateProcessInSandbox` evaluation

Neither option is used as the primary sandbox boundary:

- `CreateProcessInSandbox` / `Experimental_CreateProcessInSandbox` is
  experimental and unavailable on tested Windows 11 builds (the export exists
  but returns `ERROR_CALL_NOT_IMPLEMENTED`; LPAC/BaseContainer requires 25H2+
  build 26600+ with the feature enabled). It cannot be verified on this
  codebase's supported baseline.
- Microsoft MXC (`microsoft/mxc`, MIT) is useful as a reference or optional
  runner for policy-driven containers, but adopting it as a dependency would
  add a new runtime boundary that is not independently audited here and still
  faces the same IPC handle-transfer and Windows runtime-test requirements.

Classic AppContainer + Job Object + restricted token/mitigation policies remains
the reliable path, to be revisited with a Windows host/test pipeline.

## Checklist for a new backend

- [ ] `is_supported()` reflects actual OS/kernel capability, not a compile-time
      assumption. (Linux ABI v1+ fallback: implemented and tested; Windows and
      FreeBSD still fail closed.)
- [ ] `filesystem_isolation_supported()` is accurate. (Linux/Android updated;
      Windows/FreeBSD report false.)
- [ ] `unsupported_reason()` returns a human-readable reason. (Updated with
      actual blockers.)
- [ ] `activate_in_child()` fails closed; the caller terminates the content
      process on failure. (Linux seccomp/Landlock and existing backends fail
      closed; Windows/FreeBSD placeholders return `Unsupported` and startup
      rejects `sandbox=true`.)
- [ ] Tests: `components/sandbox`, `components/servo/tests/multiprocess.rs`,
      plus platform-specific escape tests (network, file write, truncate,
      process creation, signals, ptrace).
      (Linux probe now checks `O_TRUNC`, pre-opened `ftruncate`, metadata
      mutation, network, process creation and signals; run in Linux container.
      Windows/FreeBSD escape tests remain pending and block enabling those
      backends.)
- [x] `README.md` and `THREAT-MODEL.json` (T-14 and related) are updated when a
      backend lands. `SECURITY-AUDIT.md` is absent from this repository and is
      intentionally gitignored/legacy (see `THREAT-MODEL.json`); the tracked
      model is `THREAT-MODEL.json`.
- [x] No existing security guarantee is weakened (see `AGENTS.md`). The Linux
      changes strengthen truncation and metadata handling.

## References

- Landlock documentation: https://docs.kernel.org/userspace-api/landlock.html
- Capsicum on FreeBSD: https://wiki.freebsd.org/Capsicum
- Firefox sandboxing: https://searchfox.org/mozilla-central/source/security/sandbox
- Chromium sandbox: https://chromium.googlesource.com/chromium/src/+/main/sandbox/
- Win32 App Isolation: https://github.com/microsoft/win32-app-isolation
- CreateProcessInSandbox: https://learn.microsoft.com/windows/win32/secauthz/createprocessinsandbox
- Microsoft MXC: https://github.com/microsoft/mxc
- birdcage: https://github.com/phylum-dev/birdcage
