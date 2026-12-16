# secro
Privacy focused Servo engine fork

Secro is an embeddable web engine for desktop applications. Its Rust library is
`components/servo`, and its C interface is `ffi/capi`. The engine includes
the networking, storage, script, layout and rendering components used by those
interfaces. The host application supplies the window and handles user permission
prompts.

The source is derived from Servo revision
`b26e81f4f32e7cd643887098132c3dfa87e592fb` and incorporates selected engine updates
through `70d181a98ecbac4f3b3e7f31f6d60b4e877b489c`. Fork changes include partitioning
of the HTTP cache by top-level site, CHIPS partitioning for `Partitioned`
cookies in cross-site contexts (unpartitioned third-party cookies are blocked;
first-party and same-site cookies follow RFC 6265bis and SameSite rules),
isolation of private-profile storage, and permission checks for connections to
local network addresses. HTTP keepalive requests (including `sendBeacon`) are
bounded per fetch group to 64 KiB of body data and 64 concurrent requests.
Give each application its own profile and cache directories when embedding.
Private-profile IndexedDB, CacheStorage and Service Worker databases are kept
in an owner-only (0700) session directory that is removed on clean shutdown and
swept at the next private session creation (including at engine startup) after
a crash; in-memory private cookies, HSTS, caches and connection pools are reset
when the last private WebView closes. Protect the cache and temporary
directories with OS permissions and disk encryption.

Network WebRTC is fail-closed: `RTCPeerConnection` is rejected unless the
embedder explicitly enables `dom_webrtc_network_enabled` (off by default), and
the GStreamer `webrtcbin` backend is only built with the opt-in `webrtc-network`
feature and refuses to construct without a local-network/proxy/TLS policy.

## Content process sandbox

Content-process isolation is enabled by default: `Opts::default()` and the C
API's `servo_options_create()` enable both `multiprocess` and `sandbox` on all
platforms except iOS (where content processes are unavailable). Sandboxed
content processes are currently supported on:

- macOS (Seatbelt): deny-by-default profile with read-only access to system
  fonts/frameworks and embedder resources; no network access.
- Linux 6.7+ (Landlock ABI v4+ and seccomp, on
  x86/x86_64/ARM/aarch64/riscv64/powerpc64): read-only filesystem allowlist,
  no writes/metadata changes/truncation, no non-UNIX sockets, no process
  creation/exec/ptrace, and no signals to other processes. Seccomp also denies
  truncation and metadata mutations because even Landlock ABI v4 does not
  control already-open descriptors or chmod/chown/utime/xattr operations.
- GrapheneOS (Android 16+) with a Landlock-enabled kernel (Landlock ABI v4+,
  for example the checked-in 6.12/6.18 kernels) and permitted Landlock
  syscalls: the same read-only allowlist and seccomp policy as Linux, plus
  Android platform fonts, APEX/system libraries, linker configuration and
  timezone data. Embedder resources and native libraries must be supplied
  through `SandboxProfile`. Legacy Android/GrapheneOS configurations (Android
  <16 where the app seccomp policy blocks Landlock syscalls, GrapheneOS
  6.1/6.6 kernels without `CONFIG_SECURITY_LANDLOCK`, or kernels with Landlock
  ABI <4) are unsupported and fail closed.

All other platforms and legacy kernels — Windows, FreeBSD, iOS, other Android
configurations, Linux <6.7 / Landlock ABI <4, and unsupported architectures —
are unsupported and fail closed when `sandbox=true` is requested.

Startup fails closed if `sandbox=true` is combined with `multiprocess=false`
or if the sandbox is requested on an unsupported platform/kernel or
architecture: `ServoBuilder::build()` panics, `ServoBuilder::try_build()`
returns an error, and the C API's `servo_builder_build()` returns `NULL`.
Such embedders must provide external isolation instead of disabling `sandbox`.
Explicitly setting `sandbox=false` (and `multiprocess=false` for
single-process mode) is allowed but prints a warning to stderr. C embedders
that keep multiprocess enabled must detect the `--content-process <token>`
child invocation and call `servo_run_content_process(token)` before creating a
Servo instance; that entry point exits the child with a non-zero status on an
invalid token or internal failure.

Windows and FreeBSD are unsupported and fail closed: startup rejects
`sandbox=true` there, requiring an external boundary (VM, FreeBSD `jail(8)`,
host-level isolation). Windows AppContainer remains blocked on a parent-side
launch API plus AppContainer-aware named-pipe DACLs and handle-transfer support
in the Windows IPC transport; FreeBSD Capsicum remains blocked on
parent-pre-opened capability descriptors and fd/`openat` resource and font
access across the content process. See `SANDBOX-BACKENDS.md` for the technical
blockers; these platforms are not part of the supported matrix.

A sandboxed content process starts with a cleared environment (only
`RUST_BACKTRACE` and `RUST_LOG` are forwarded), read-only access to system
fonts, shared libraries and embedder resources, and no network access.
On Linux/Android, AF_UNIX sockets remain available because ipc-channel uses
them for content IPC, including abstract namespace sockets; IP and other
non-UNIX socket families are denied. Sandbox activation failure terminates the
content process.

Standard Rust test binaries and the C API test programs set both
`multiprocess=false` and `sandbox=false` because their harnesses cannot act as
a `--content-process` child; sandbox backend policy probes live in
`components/sandbox/tests/sandbox_policy.rs`, and multiprocess/Seatbelt coverage
lives in `components/servo/tests/multiprocess.rs`.

## Checking the engine

Install the pinned Rust toolchain and the native Servo build dependencies for
your desktop platform. From the repository root, run

```sh
cargo check --locked -p servo -p servo-capi
cargo test --locked -p servo-system-resolver -p servo-storage -p vedro
cargo test -p servo-sandbox
```

Functional page tests (one self-contained page per web feature, with page
assertions and per-platform screenshot goldens) live in `qa/functional`;
see `qa/functional/README.md` for the page contract and golden workflow:

```sh
cargo test -p servo --test functional_pages
```

The network test suite uses local sockets. Run it with

```sh
cargo test --locked -p servo-net -- --test-threads=1
```

The C integration suite in `tests/capi` additionally requires `cargo-c` to build
and link an embedding application against the exported library and headers.
Run it with:

```sh
cargo test -p servo-capi-tests
```

## Embedder contract and reference shell

The normative embedder contract (threading, event loop, handle lifetimes,
callback reentrancy, error conventions, ABI/versioning, C-vs-Rust parity and the
complete exported C API inventory) is in
[`docs/EMBEDDER-CONTRACT.md`](docs/EMBEDDER-CONTRACT.md).

A minimal Rust reference embedder lives in `examples/reference-shell`. It uses
`WindowRenderingContext` with `winit`, handles the `--content-process <token>`
child handshake before creating Servo, forwards input, paints on frame-ready,
answers permission prompts with a deny-by-default policy, and exits cleanly in
`--smoke` mode. Build and smoke it with:

```sh
cargo build -p reference-shell
cargo run -p reference-shell -- --smoke
```

Automated gates are collected in `scripts/ci.sh` and mirrored in
`.github/workflows/ci.yml`: locked engine and C API checks, sandbox probes,
functional pages, crash handling, C API contract/integration tests, the
reference-shell smoke (Xvfb on headless Linux, packaged `.app` on macOS), a
bounded C API libFuzzer run on Linux, and a Linux nightly ASan/UBSan job that
instruments both the Rust C API library and the C test compilation units.
`.config/nextest.toml` configures `cargo nextest` (one process per test) for
local runs of tests that create a Servo instance; CI runs `cargo test`, where
the C API suites are already one test binary per file and the multiprocess test
uses a custom single-process harness. `scripts/package-macos-app.sh` wraps the
reference shell in a minimal `.app` bundle (honours `CARGO_TARGET_DIR`, reads
the version from the workspace manifest and fails on codesign errors) and runs
the packaged smoke test. `scripts/fuzz-capi.sh` builds the C API with
`cargo cinstall --locked` and runs the libFuzzer harness in
`fuzz/c_api_boundary_fuzz.c`; SanitizerCoverage instruments the C harness,
while the Rust shared library is built without fuzzer-coverage instrumentation
and is covered by the ASan/UBSan job instead. `scripts/ci.sh` skips the slow
fuzz and sanitizer gates unless the required tools and `SECRO_RUN_FUZZ=1` /
`SECRO_RUN_SANITIZERS=1` are provided.
