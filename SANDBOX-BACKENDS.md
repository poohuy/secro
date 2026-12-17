# Secro sandbox backends

Working note and implementation roadmap for content-process isolation.
Related: `AGENTS.md`, `README.md`, `THREAT-MODEL.json`, `components/sandbox/`.

## Current coverage

The supported sandbox matrix is intentionally closed: **macOS**, **Linux 6.7+**
with Landlock ABI v4+, and **GrapheneOS (Android 16+)** with a Landlock-enabled
ABI v4+ kernel. Legacy kernels (Linux 5.13–6.6 / Landlock ABI v1–v3, Android
<16, GrapheneOS 6.1/6.6 without Landlock) and everything else are unsupported
and fail closed.

| Platform | Mechanism | Status |
| --- | --- | --- |
| macOS | Seatbelt | **Supported** (`components/sandbox/macos.rs`) |
| Linux 6.7+ | Landlock ABI v4+ and seccomp | **Supported** (`components/sandbox/linux.rs`, `linux/seccomp.rs`); legacy ABI v1–v3 rejected; seccomp denies truncation/fallocate and VFS metadata mutation on every supported ABI, restricts AF_UNIX `socket(2)` to STREAM and `socketpair(2)` to STREAM/SEQPACKET (DGRAM/RAW denied), and fails closed on 32-bit x86; `allow_network` requires Landlock ABI v9+ and fails closed on older kernels |
| GrapheneOS (Android 16+) | Landlock ABI v4+ and seccomp | **Supported only with a Landlock ABI v4+ kernel and permitted Landlock syscalls**; checked-in 6.12/6.18 kernel defconfigs enable Landlock and Android 17 API 37 emulator runtime verified; device validation pending; kernels without Landlock ABI v4 fail closed |
| Android (other / legacy / without Landlock) | No supported backend | **Unsupported, fail closed**; Android <16, GrapheneOS 6.1/6.6 kernels, and kernels with Landlock ABI <4 fail closed; only GrapheneOS is the supported Android target |
| Windows | AppContainer (not implemented) | **Unsupported, fail closed** placeholder (`components/sandbox/windows.rs`); blockers below retained for reference |
| FreeBSD | Capsicum (not implemented) | **Unsupported, fail closed** placeholder (`components/sandbox/freebsd.rs`); blockers below retained for reference |
| iOS and other platforms | No content processes / no backend | **Unsupported, fail closed** (`components/sandbox/unsupported.rs`) |

## Required guarantees

A platform reports `is_supported() == true` only if the backend enforces the
full content-process policy described by `SandboxProfile`:

- read-only filesystem allowlist: no writes and no metadata changes or
  truncation outside the profile;
- no network access unless `allows_network()` is set (content processes
  normally have none: network requests go through the trusted network process);
  enabling it permits only `AF_INET`/`AF_INET6` in addition to the always-allowed
  `AF_UNIX`, while `AF_PACKET`/`AF_NETLINK`/`AF_VSOCK`/`AF_ALG` stay denied;
  AF_UNIX `socket(2)` is restricted to `SOCK_STREAM` and `socketpair(2)` to
  `SOCK_STREAM`/`SOCK_SEQPACKET`, so no new unconnected or connected
  `SOCK_DGRAM`/`SOCK_RAW` socket (and no unconnected SEQPACKET socket) can be
  created for `sendmsg(2)` with an explicit destination; on ARM and powerpc64
  `socketcall(2)` is denied entirely, and 32-bit x86 fails closed as unsupported
  because its libc may route socket calls through `socketcall(2)`, whose socket
  type is hidden behind a userspace pointer; enabling `allow_network` on
  Linux/Android requires Landlock ABI v9+ (it fails closed on older kernels)
  so pathname AF_UNIX connect/sendmsg remains restricted by
  `LANDLOCK_ACCESS_FS_RESOLVE_UNIX`;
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

## Windows: AppContainer (unsupported)

AppContainer is a Microsoft security boundary available since Windows 8 and is
the native Windows mechanism used by Chromium and Firefox content sandboxes.
This platform is outside the supported matrix.

### Current implementation status

Unsupported; `is_supported()` is `false` and startup fails closed. The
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

## FreeBSD: Capsicum (unsupported)

The native mechanism is Capsicum (`cap_enter`). This platform is outside the
supported matrix. `components/sandbox/freebsd.rs` remains a fail-closed
placeholder because capability mode denies all global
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

## Linux 6.7+ and legacy kernels

Landlock ABI versions: v1 in Linux 5.13 (filesystem), v2 in 5.19 (`refer`),
v3 in 6.2 (`truncate`), v4 in 6.7 (TCP bind/connect handling). Secro requires
ABI v4+ (`MIN_LANDLOCK_ABI = 4`); legacy ABI v1–v3 (Linux 5.13–6.6) and
namespace-based fallback are unsupported and fail closed.

- `is_supported()` requires the seccomp architecture plus Landlock ABI v4+ on
  both Linux and Android; `unsupported_reason()` names the kernel 6.7+/ABI v4+
  requirement on Linux or the Android 16+/Landlock ABI v4+ requirement on
  Android. Android has no application-sandbox fallback.
- `open(..., O_TRUNC)` requires Landlock's `WRITE_FILE` and `TRUNCATE` rights;
  read-only rules grant neither.
- The seccomp filter always denies `truncate`, `ftruncate` (plus 32-bit
  `truncate64`/`ftruncate64`), `fallocate`, and VFS metadata mutation
  (`chmod`/`fchmod`/`fchmodat`/`fchmodat2`, `chown` variants,
  `utimensat`/`utime` variants, xattr writes). Container testing on Linux 6.8
  (ABI v4) showed Landlock does not restrict `ftruncate`/`fallocate` on
  descriptors opened before enforcement and does not mediate
  chmod/utimensat/setxattr at all. Seccomp also rejects
  `prctl(PR_SET_DUMPABLE)` and `prctl(PR_SET_PTRACER)` so the non-dumpable state
  cannot be reverted after activation. The `socket(2)` family allowlist is always
  applied (`AF_UNIX`, plus `AF_INET`/`AF_INET6` only when `allows_network()` is
  set); AF_UNIX `socket(2)` is restricted to `SOCK_STREAM` and `socketpair(2)`
  to `SOCK_STREAM`/`SOCK_SEQPACKET`, denying `SOCK_DGRAM`/`SOCK_RAW` (and
  unconnected SEQPACKET) so unconnected or connected datagram sockets cannot be
  used with `sendmsg(2)` to target user services; on ARM and powerpc64
  `socketcall(2)` is denied entirely; 32-bit x86 fails closed as unsupported
  because `socketcall(2)` hides socket type behind a userspace pointer. In
  addition, without network access seccomp denies `connect`, `sendmmsg` and
  `sendto` with an explicit destination as defense in depth; enabling
  `allow_network` requires Landlock ABI v9+ and fails closed on older kernels
  so AF_UNIX pathname connect/sendmsg cannot reopen.
- Runtime coverage: sandboxed content spawn calls
  `close_inherited_fds_on_spawn`, which closes all inherited descriptors above
  stdio before `exec` (`close_range(2)` on Linux/Android, bounded close loop on
  macOS); the `fd_hygiene` test verifies inherited pipe descriptors are gone
  while stdio survives. `sandbox_policy` also verifies AF_UNIX `SOCK_DGRAM`
  creation, `socketpair(2)` and `socket(2)` SEQPACKET denial, connected
  STREAM/SEQPACKET IPC, `allow_network` ABI v9+ fail-closed behavior, and raw
  `socketcall(2)` denial on arm/powerpc64.
- Runtime verification now covers:
  - Linux 6.8 Docker container, Landlock ABI v4, arm64: full unit/policy/fd suite;
  - Linux 7.0 QEMU (`7.0.0-44-generic`), Landlock ABI v8, arm64: full suite plus
    direct Landlock probe showing abstract UNIX socket scope denied while
    pathname connect remains controlled by seccomp on ABI v8;
  - Linux 7.3 QEMU (`7.3.0-9-generic`), Landlock ABI v11, arm64/armhf/ppc64le:
    full suite plus direct probe showing abstract scope and
    `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` pathname connect denied; the
    `allow_network` integration probe verifies AF_UNIX abstract and pathname
    connect remain denied when TCP is allowed; raw `socketcall(2)` calls are
    denied on armhf and ppc64le at runtime.
  Cross-compilation checks pass for `x86_64-unknown-linux-gnu`,
  `aarch64-unknown-linux-gnu`, `armv7-unknown-linux-gnueabihf`,
  `powerpc64le-unknown-linux-gnu` and `aarch64-linux-android`.

## Android / GrapheneOS support

Android is supported only through the strict Linux/Android backend; there is no
seccomp + application-sandbox fallback.

- **Kernel requirement.** GrapheneOS kernel configs for 6.12
  (`kernel_common-6.12/17`) and 6.18 (`kernel_common-6.18/17-qpr2`) set
  `CONFIG_SECURITY_LANDLOCK=y` and provide Landlock ABI v4+; their default
  `CONFIG_LSM` starts with `landlock`, so Landlock is enabled at boot. The 6.1
  and 6.6 GrapheneOS branches are legacy: they contain Landlock source but do
  not set `CONFIG_SECURITY_LANDLOCK` in `gki_defconfig`, so they are
  unsupported and fail closed.
- **Android seccomp requirement.** Android 16 (API 36, Baklava) permits the
  Landlock syscalls in the app seccomp policy; Android 15 and older block them
  even when the kernel has Landlock (Chromium gates Landlock on Android <
  Baklava for this reason). GrapheneOS is Android 16+ today. If the syscalls
  are blocked, the ABI probe fails and activation fails closed (`ENOSYS`/`EPERM`).
- **Android read-only allowlist.** In addition to `/dev/urandom` and
  `/dev/null` (the only writable file), `components/sandbox/linux.rs` allows
  read-only files `/linkerconfig/ld.config.txt`, `/system/etc/fonts.xml`,
  `/system/etc/font_fallback.xml`, `/system/etc/ld.config.txt`,
  `/system/usr/share/zoneinfo/tzdata`, `/apex/com.android.runtime/etc/tz/tzdata`
  and read-only directories for platform fonts (`/system/fonts`,
  `/product/fonts`, `/system_ext/fonts`, `/vendor/fonts`, `/data/fonts`, and
  matching `etc/fonts` dirs), system/APEX libraries (`/system/lib*`,
  `/product/lib*`, `/system_ext/lib*`, `/vendor/lib*`,
  `/apex/com.android.runtime/lib*`, `com.android.art`, `conscrypt`, `media`),
  and `/proc/self`. Whole `/system`, `/apex`, or `/data` trees are never
  allowed. Embedder resources and native libraries (including GStreamer
  plugins) must be returned by `ResourceReader::sandbox_access_files*` so they
  enter `SandboxProfile`.
- **Emulator verification.** On the Android 17 API 37.0 default arm64-v8a
  emulator (`system-images;android-37.0;default;arm64-v8a`, kernel
  `6.12.81-android16-6`, `CONFIG_SECURITY_LANDLOCK=y`, `CONFIG_LSM` starting
  with `landlock`), the full suite passed: 7 unit tests and 2 policy tests,
  including real Landlock activation and the child probe (secret reads,
  writes, `O_TRUNC`, `ftruncate`, metadata, network, fork/exec, signals,
  threads, `/dev/urandom`). On the Android 16 API 36 default emulator (kernel
  `6.6.66-android15`, `# CONFIG_SECURITY_LANDLOCK is not set`), the same 7+2
  tests passed and verified strict fail-closed (`is_supported() == false`,
  `activate_in_child() -> Unsupported`). The Android probe honors
  `SECRO_SANDBOX_PROBE_ROOT` so an instrumented app test can use an
  app-writable directory; emulator runs used the adb root/shell context, so
  final on-device validation on a GrapheneOS 6.12/6.18 device in an app
  process is still required. The same Linux residual limits apply: sandboxed
  content spawn closes inherited descriptors above stdio before `exec`; AF_UNIX
  socket egress is blocked by the seccomp socket-type restriction on ABI v4+
  and Landlock ABI v6/v9 abstract/pathname scoping is runtime-verified on Linux
  QEMU ABI v8/v11; direct callers that invoke `activate_in_child` with an
  already-open untrusted descriptor still require embedder discipline.

A security review against the security-blue checklist is still recommended
before a release; the new seccomp denials were verified by tests and container
behavior checks, not by an independent line-by-line audit.

## Priorities

1. **Supported matrix** — macOS, Linux 6.7+ with Landlock ABI v4+, and
   GrapheneOS (Android 16+) with a Landlock-enabled ABI v4+ kernel. Keep these
   supported and fail closed everywhere else; run the on-device GrapheneOS
   6.12/6.18 check before release.
2. **Unsupported platforms and legacy kernels** — Windows, FreeBSD, Android
   without Landlock (including Android <16 and GrapheneOS 6.1/6.6 kernels),
   Linux <6.7 / Landlock ABI <4, unsupported architectures, and other OS
   targets fail closed. Windows AppContainer and FreeBSD Capsicum blockers are
   documented below for reference only; they are not planned work for this
   support matrix.
3. **MXC / `CreateProcessInSandbox`** — evaluated below; do not use as the
   primary security boundary.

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
the technical path if Windows is ever added to the support matrix; it is not
current planned work.

## Checklist for a new backend

- [x] `is_supported()` reflects actual OS/kernel capability, not a compile-time
      assumption. (Linux and Android probe Landlock ABI v4+; macOS uses
      Seatbelt; legacy kernels, Windows/FreeBSD and other platforms fail
      closed.)
- [x] `filesystem_isolation_supported()` is accurate. (macOS/Linux/GrapheneOS
      true when active; unsupported platforms and Android without Landlock
      report false.)
- [x] `unsupported_reason()` returns a human-readable reason. (Updated with
      actual blockers.)
- [x] `activate_in_child()` fails closed; the caller terminates the content
      process on failure. (Landlock/Seatbelt backends fail closed; Windows,
      FreeBSD, and Android without Landlock return `Unsupported` and startup
      rejects `sandbox=true`.)
- [ ] Tests: `components/sandbox`, `components/servo/tests/multiprocess.rs`,
      plus platform-specific escape tests (network, file write, truncate,
      process creation, signals, ptrace).
      (Linux probe checks `O_TRUNC`, pre-opened `ftruncate`, metadata mutation,
      network, fork/process creation and signals; run in Linux container.
      Android 16 API 36 emulator unit/policy tests pass and verify fail-closed
      without Landlock; the on-device GrapheneOS 6.12/6.18 Landlock success-path
      run remains required before release. Windows/FreeBSD are unsupported and
      out of the support matrix.)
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
