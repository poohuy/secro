# Secro test plan — full embedder, API and scenario coverage

- **Date:** 2026-12-16
- **Role:** QA
- **Companion report:** `QA-REPORT-IMPLEMENTATION.md`
- **Status:** living document; update alongside API changes

## 1. Purpose and definition of "covered"

Goal: catch integration failures before the desktop shell is written on top of the
engine. A feature is **covered** only when all of the following exist and pass:

1. At least one **positive** test for the documented behaviour.
2. At least one **negative/contract** test: null/invalid arguments, wrong type,
   invalid UTF-8, out-of-range value, failed operation, or unsupported platform.
3. A **lifecycle** test where ownership exists: create → use → free, temporary
   handle lifetime, callback after free (must not happen), reentrancy.
4. A **platform check** for every supported OS/kernel and a **fail-closed** test
   for every unsupported one.
5. **Traceability:** the symbol/callback/scenario maps to a test case ID in this
   document, and CI enforces the mapping for C API symbols.

Coverage is measured mechanically:

- every exported `servo_*` function in `ffi/capi` is referenced by a C test and
  has contract cases;
- every `WebViewDelegate`/`ServoDelegate` callback and embedder delegate method
  is listed in the delegate matrices below;
- every `Opts` field, every `Preferences::all_fields()` entry, every
  `InputEvent` variant, every `EmbedderControl` kind, every `PermissionFeature`
  variant and every threat T-01..T-33 has a mapped test;
- every platform/packaging row in the platform matrix has a gate.

## 2. Test levels and tooling

| Level | What | Tooling | Typical runtime |
|---|---|---|---|
| L0 | Build, format, clippy, cross-checks, header generation | `cargo check --locked`, `cargo fmt --check`, `cargo clippy`, cross `cargo check`, `cbindgen`/`cargo cinstall` | minutes |
| L1 | Unit tests (parser, styles, workers, storage, sandbox policy helpers) | `cargo test -p ...`; `servo-sandbox` unit + policy probes | seconds |
| L2 | Rust integration tests (engine + embedder API) | `components/servo/tests/*.rs`, process-per-test | seconds–minutes |
| L3 | Functional pages (DOM/JS assertions + golden screenshots) | `qa/functional`, `functional_pages` child-process runner | ~40 s |
| L4 | C API contract + integration tests | `tests/capi/c/*.c`, `tests/capi` Rust runner, `cargo-c`, generated header compile checks | minutes |
| L5 | Reference shell end-to-end ("golden embedder") | Rust and/or C/C++/ObjC shell fixture driven by scripted scenarios | minutes |
| L6 | Platform, sandbox, multiprocess, packaging | macOS `.app` + Seatbelt, Linux Landlock ABI v4+, Android/GrapheneOS, unsupported fail-closed | minutes–hours |
| L7 | Security/privacy adversarial suite | threat-model scenarios, LNA, CHIPS, permission prompts, C API ownership/abuse | minutes |
| L8 | Robustness, soak, sanitizers, fuzzing | ASan/UBSan/TSan, leak/fd/process counters, fuzz targets, long navigation soak | nightly |
| L9 | Performance baselines (non-gating unless regressed) | page load/paint timing, memory reports, start-up time | nightly/weekly |

Global conventions:

- **One Servo instance per process.** `Opts` is process-global; every L2/L3/L4
  scenario runs in its own process (nextest or the child-process pattern used
  by `components/servo/tests/functional_pages.rs`).
- **Deterministic environment:** fixed viewport (800x600 unless a page/test
  overrides it), DPR=1 for software goldens, no proxy, bundled fonts, no wall
  clock/randomness in functional pages; animations paused/fixed.
- **No external network.** Pages/resources are served through a test protocol
  handler or loopback fixture with the in-tree test certificate; TLS validation
  is never disabled for normal tests.
- **Timeouts and artifacts:** every wait is bounded; failure writes actual
  screenshot/log and reproduces the exact command.
- **Skip policy:** feature-gated tests (e.g. WebGL context unavailable) report
  an explicit skip reason; silent skips are forbidden. Security/sandbox tests
  never skip on a supported platform.
- **No security weakening for tests:** tests must not disable production
  validation checks in engine code.

## 3. C API coverage matrix

Current surface: 266 exported `servo_*` functions (plus the default event-loop
waker callback). The complete per-function
inventory, ownership/threading contract and C-vs-Rust parity matrix are in
[`docs/EMBEDDER-CONTRACT.md`](../docs/EMBEDDER-CONTRACT.md).
`tests/capi/tests/c_api_coverage.rs` enforces that every exported function is
referenced by a C test and present in the contract inventory, and that every
`ServoWebViewDelegate`/`ServoServoDelegate` callback field is referenced by C
tests. `tests/capi/build.rs` enforces C11/C17/C++17/Objective-C header
compilation, installed header/pkg-config/library layout and header/export
drift.

### 3.1 Standard contract suites (apply to every C API function where relevant)

| Suite ID | Checks |
|---|---|
| `CAPI-STD-01` Null contract | Every pointer argument: null handle → documented result (NULL/false/-1/no-op) without crash; null callback where allowed. |
| `CAPI-STD-02` UTF-8/string contract | Invalid UTF-8, embedded NUL where allowed, empty string, very long string; no panic across FFI. |
| `CAPI-STD-03` Panic contract | Fault injection / invalid state cannot unwind across FFI (`catch_unwind` or equivalent); error is returned or recorded. |
| `CAPI-STD-04` Lifetime contract | Handles and callback arguments valid only in documented scope; free/drop followed by rejected/no use; no callback after free. |
| `CAPI-STD-05` Ownership contract | Builder/options/delegate ownership transfer documented and tested; double free not possible via API misuse where technically preventable; free(NULL) safe. |
| `CAPI-STD-06` Roundtrip contract | Setters/getters roundtrip; defaults documented; repeated set/get; setting after build returns documented error/no-op. |
| `CAPI-STD-07` Threading contract | Callbacks arrive on documented thread; wake callback may fire from another thread; calling from a callback is tested or explicitly unsupported. |
| `CAPI-STD-08` Header/ABI contract | Symbol present in generated `servo_capi.h`; parameter/return types valid C ABI; header compiles as C11, C17, C++17. |

### 3.2 `lib.rs` — builder and event-loop waker (8 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_builder_create` | all C tests | std; repeated create/free; error path when already built |
| `servo_builder_set_preferences` | `test_api.c` | std; null prefs; replace prefs; ownership after set |
| `servo_builder_set_options` | all C tests | std; null options; replace options; sandbox/multiprocess invalid combinations |
| `servo_builder_set_event_loop_waker` | all C tests | std; null callback; wake invoked from Servo thread; waker clone/drop during spin |
| `servo_builder_add_protocol_handler` | `test_custom_scheme.c`, `test_contract.c` | header fix; null builder/scheme/callback; invalid/empty scheme; `:` in scheme; reserved schemes (`http`, `https`, `file`, `data`, `blob`, `about`, ...); duplicate scheme; `is_fetchable` true/false; handler thread affinity; malformed handler responses |
| `servo_builder_build` | all C tests | std; invalid options fail closed (NULL); builder freed/consumed; failed build frees cleanly |
| `servo_builder_free` | `test_api.c`, `test_custom_scheme.c` | std; free after build; null free |
| `default_event_loop_waker_wake_callback` | indirectly | default waker when not set; calling it is a no-op and does not crash |

### 3.3 `options.rs` — Opts (23 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_options_create` / `servo_options_free` | all C tests | std; defaults match Rust `Opts::default()`; repeated free; mutation after free not tested as UB |
| `servo_options_enable_time_profiling_to_file` | `test_contract.c` | valid path, unwritable path, null path; profiling format documented |
| `servo_options_set_time_profiler_trace_path` | `test_contract.c` | valid/empty/null path; side effects |
| `servo_options_enable_time_profiling_to_stdout` | `test_api.c` | behavior with/without profiler |
| `servo_options_set_hard_fail` | `test_api.c` | true/false; effect on content-process failure |
| `servo_options_set_multiprocess` | all C tests | true/false; combined with sandbox (fail-closed matrix); iOS/macOS/Linux behavior |
| `servo_options_set_force_ipc` | `test_api.c` | true/false; single-process IPC channel selection |
| `servo_options_set_background_hang_monitor` | `test_api.c` | true/false; hang-handling behavior |
| `servo_options_set_sandbox` | all C tests | true/false; fail-closed on unsupported platform; sandbox=true + multiprocess=false rejected |
| `servo_options_set_ignore_certificate_errors` | `test_api.c` | false default; true only for test certificate fixture; never silently enabled |
| `servo_options_set_unminify_js` / `set_unminify_css` | `test_api.c` | toggle + output dir behavior; sandbox compatibility |
| `servo_options_set_certificate_path` | `test_contract.c` | valid PEM, missing file, invalid PEM, null |
| `servo_options_set_local_script_source` | `test_contract.c` | null/empty/valid override; effect on script loading |
| `servo_options_set_shaders_path` | `test_contract.c` | valid/missing directory; shader load behavior |
| `servo_options_set_storage_dir` | `test_contract.c` | directory created/used; read-only/missing/disk-full; profile data location |
| `servo_options_set_cache_dir` | `test_contract.c` | cache location; private cache remains memory-only; missing/read-only |
| `servo_options_set_random_pipeline_closure_probability` | `test_api.c` | 0, valid fraction, >1 rejected; seed reproducibility |
| `servo_options_set_random_pipeline_closure_seed` | `test_contract.c` | deterministic closure sequence with fixed seed |
| `servo_options_set_debug_option` | `test_api.c` | every `ServoDiagnosticsLoggingOption` value; invalid enum rejected |

`servo_options_set_host_file` and `servo_options_set_unminification_output_directory` implement the remaining `Opts` fields (tested in `test_contract.c`). Invalid probability/debug-option values and null/invalid UTF-8 inputs are rejected and recorded in `servo_last_error`.

### 3.4 `preferences.rs` — Preferences (14 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_preferences_create` / `servo_preferences_free` | `test_api.c` | std; defaults = Rust `Preferences::default()`; repeated free |
| `set_bool` / `get_bool` | `test_api.c` | std; wrong type returns documented status; unknown name; roundtrip true/false |
| `set_string` / `get_string` | `test_api.c` | std; invalid UTF-8; empty; long string; wrong type; unknown name |
| `set_i64` / `get_i64` | `test_api.c` | min/max, negative, wrong type, overflow |
| `set_u64` / `get_u64` | `test_api.c` | 0/max, negative rejection, wrong type |
| `set_f64` / `get_f64` | `test_api.c` | NaN/infinity where applicable, integer JSON accepted for float pref, wrong type |
| `set_f64_array` / `get_f64_array` | `test_api.c` | empty, 4-element, wrong length, null array, capacity query |

Data-driven requirement in `PREF-01` (see §7).

### 3.5 `rendering_context.rs`, `refresh_driver.rs` and `window_rendering.rs` (13 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_rendering_context_create_software` | all non-driver tests | sizes 1x1, 800x600, zero/negative; resize/screenshot; free |
| `servo_rendering_context_create_software_with_refresh_driver` | `test_refresh_driver.c` | null driver; driver frame-callback ordering; free with pending frame |
| `servo_rendering_context_free` | `test_api.c` | null; free after WebView destroyed (document order); owner lifetime |
| `servo_refresh_driver_create` / `start_frame` / `free` | `test_refresh_driver.c` | callback invocation, repeated start, free while pending, null |
| `servo_window_rendering_context_*` (7 symbols) | `test_window_rendering.c`, `test_webview_parity.c`, `components/shared/paint/rendering_context.rs` | native handle validation for all supported handle kinds, 1x1 minimum, refresh driver, null/error strings; positive software/surfman coverage for offscreen child contexts, `take_window` size/reset behavior including destroy failure, CGL GL-object deletion, CGL present owner/make-current isolation, `destroy_surface_texture` owner/current-context handling, swap-chain unbind/destroy failure cleanup and retry retention (present/resize/destroy/drop), resize cleanup error after an applied resize, poisoned back buffer after failed rebind, front/back stencil-mask restoration on `clear_surface` rollback, `set_window` bind/make-current rollback, initial-unbind detach size reset, and success-path old-surface destroy failure, make-current-failure fallbacks, and deterministic cancellation of cookie/JavaScript/screenshot callbacks via `cancel_pending_async_callbacks` in Rust tests. Windows/ANGLE surface-texture ownership and per-frame keyed-mutex acquire/release, including the `servo-webxr` OpenXR integration, are compile-checked by `surfman-windows-check` and require a Windows/ANGLE/OpenXR runtime to execute. Full native-window `create`/`set_window`/`take_window` roundtrips require a display and are validated manually/runtime on macOS. |

### 3.6 `servo.rs` (4 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_free` | all C tests | std; free with no WebViews; free after WebView closed; callbacks stop |
| `servo_spin_event_loop` | 5 C tests incl. reentrant callback spin in `test_javascript.c` | null; no work; wake from another thread; reentrant call from callback (defined behavior); `NULL` is rejected; using a freed handle is undefined behavior and is not tested |
| `servo_run_content_process` | `test_contract.c` | valid token handshake from packaged shell; invalid/missing/tampered token exits non-zero; sandbox activation failure exits non-zero; called before Servo creation; C argv parsing contract |
| `servo_setup_logging` | `test_api.c`, `test_integration.c` | before build/after build/repeated; null; malformed RUST_LOG |

### 3.7 `webview.rs` (16 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_webview_builder_create` | all C tests | std; null servo/context; multiple builders from one Servo |
| `servo_webview_builder_set_url` | all C tests | null; valid `https/http/data/about/file`; invalid URL; relative URL; non-UTF-8 |
| `servo_webview_builder_set_delegate` | `test_api.c`, `test_delegates_functional.c`, `test_contract.c` | null delegate/callbacks; delegate copied and valid for WebView lifetime; changing delegate not possible after build; callback on temporary webview handle |
| `servo_webview_builder_build` | all C tests | std; build failure NULL; multiple WebViews; private flag (`set_private`); user content manager (`set_user_content_manager`); HiDPI scale setter (`set_hidpi_scale_factor`); builder consumed |
| `servo_webview_builder_free` | 5 C tests | null; free after build; free twice |
| `servo_webview_paint` | 3 C tests | null; paint without new frame; paint after resize/DPI change |
| `servo_webview_set_hidpi_scale_factor` / `get_hidpi_scale_factor` | `test_api.c` | std; 1.0/2.0/0/invalid; get reflects set; layout/paint scaling |
| `servo_webview_resize` | `test_integration.c` | 0/1/large; resize event; paint after resize; screenshot dimensions |
| `servo_webview_load` | `test_contract.c`, `test_webview_parity.c` | valid URL, invalid URL, null, navigation events, relative URL, custom protocol URL |
| `servo_webview_take_screenshot` | `test_input.c`, `test_integration.c` | std; callback invoked once; null callback; dimensions/format; screenshot after interactions; `NULL` is rejected; using a freed WebView handle is undefined behavior and is not tested |
| `servo_webview_evaluate_javascript` | `test_javascript.c` (incl. reentrant evaluate/spin from callback) and `webview.rs` callback-lifecycle tests | all JSValue kinds, errors, long scripts; `NULL` arguments are rejected; using a freed WebView handle or callback after free is undefined behavior and is not tested; reentrant evaluate from callback |
| `servo_webview_free` | all C tests | std; closes view, stops callbacks, last view shutdown, multiple views |

### 3.8 `input.rs` (4 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_webview_notify_mouse_move` | `test_input.c` | null; coordinates at/outside viewport; with/without buttons; HiDPI scaling |
| `servo_webview_notify_mouse_button` | `test_input.c` | primary/secondary/auxiliary/back/forward/invalid; down/up pairing; double-click; input handled result/event_id |
| `servo_webview_notify_wheel` | `test_input.c` | wheel modes/units, negative/zero/huge deltas, null webview |
| `servo_webview_notify_keyboard` | `test_input.c` | key down/up, character/named keys, modifiers, repeat, focus absent; return event_id and callback result |

### 3.9 `javascript.rs` (9 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_js_value_kind` | `test_javascript.c` | every kind: undefined, null, boolean, number, string, array, object, window, element, shadow root; wrong-kind null/value handles |
| `servo_js_value_boolean` / `number` / `string` | `test_javascript.c` | wrong kind returns documented default; string invalid UTF-8/large value; number NaN/infinity; handle lifetime in callback |
| `servo_js_value_length` / `array_item` | `test_javascript.c` | non-array, empty, index 0/last/out-of-range/negative; nested arrays |
| `servo_js_value_object_visit` | `test_javascript.c`, `test_contract.c` | header fix; null visitor; empty object; multiple entries; keys with NUL/UTF-8; value alias inside callback |
| `servo_js_value_object_key` / `object_value` | `test_javascript.c`, `test_contract.c` | test all 9 JS functions (cover direct key/value access, bounds, wrong kind, lifetime) |

### 3.10 `protocol.rs` (5 symbols)

| Function | Existing C tests | Required coverage |
|---|---|---|
| `servo_protocol_request_url` / `request_method` | `test_custom_scheme.c`, `test_contract.c` | null request; non-NUL-terminated/UTF-8 edge; method for GET/POST/HEAD; lifetime inside callback only |
| `servo_protocol_response_set_status` | `test_custom_scheme.c` | valid 200/204/301/404/500; invalid codes; repeated calls |
| `servo_protocol_response_add_header` | `test_custom_scheme.c` | multiple headers, duplicate names, empty name/value, non-UTF-8, invalid header chars |
| `servo_protocol_response_set_body` | `test_custom_scheme.c` | null body/zero length; body >32 MiB limit; repeated set; response after handler returned (invalid) |

## 4. Delegate and callback matrices

### 4.1 `WebViewDelegate` callbacks (32)

Status update: all 32 callbacks below are now exposed by
`ServoWebViewDelegate` (plus `load_web_resource`, notifications, console,
embedder controls, accessibility tree updates and crash notifications). C
contract tests live in `test_delegate_contracts.c` and positive/ordering tests
in `test_delegates_functional.c`; `tests/capi/tests/c_api_coverage.rs` enforces
that every delegate callback field is referenced by a C test. The C API column
below retains the initial planning baseline; the current contract matrix is in
[`docs/EMBEDDER-CONTRACT.md`](../docs/EMBEDDER-CONTRACT.md).

| Callback | C API | Trigger scenario / required checks |
|---|---|---|
| `screen_geometry` | no | screen size/position/scale; None when unavailable; DPR interactions |
| `notify_url_changed` | no | navigation, redirect, history traversal; URL value and ordering |
| `notify_page_title_changed` | no | `<title>` change, empty/None title, dynamic title |
| `notify_status_text_changed` | no | hover link status, clear to None |
| `notify_animating_changed` | no | CSS animation/scroll starts and stops; balanced true/false |
| `notify_load_status_changed` | yes | Started/HeadParsed/Complete/Stopped; failed load; multiple navigations; ordering |
| `notify_cursor_changed` | no | CSS cursor names, image cursor, invalid cursor fallback, hotspot limits |
| `notify_custom_cursors_removed` | no | navigation removes registered custom cursors; id list contents |
| `notify_favicon_changed` | no | favicon link added/removed; image available; no favicon case |
| `notify_new_frame_ready` | yes | frame after load, interaction, resize, animation; paint from callback |
| `notify_history_changed` | no | pushState/replaceState, back/forward, entries+current index |
| `notify_traversal_complete` | no | matches `TraversalId` returned by go_back/go_forward |
| `notify_closed` | no | `servo_webview_free`/window close; exactly once; no callbacks afterwards |
| `notify_input_event_handled` | yes | every input kind; event id matches; result flags; ordering |
| `notify_crashed` | no | content process kill/crash; reason/backtrace; private and public views |
| `notify_media_session_event` | no | play/pause/metadata actions; media feature on/off |
| `notify_fullscreen_state_changed` | no | enter/exit fullscreen; denied permission; ESC exit |
| `request_navigation` | no | link click/form submit/redirect; allow/deny; deny reply; cancellation |
| `request_unload` | no | beforeunload with/without user activation; allow/deny; timeout |
| `request_move_to` | no | window.moveTo; bounds/clamping; permission |
| `request_protocol_handler` | no | registerProtocolHandler; allow/deny; invalid scheme |
| `request_resize_to` | no | window.resizeTo; requested outer size; clamping |
| `request_create_new` | no | target=_blank/window.open; noopener/noreferrer; child builder API; deny; popup blocker; parent/child lifecycle |
| `request_permission` | no | all 17 features; verified origin; local-network message; focus/hidden; cancel/deny/allow; stale/late response |
| `request_authentication` | no | 401/407 prompts; credentials supplied/cancelled; proxy auth; empty credentials |
| `show_bluetooth_device_dialog` | no | bluetooth feature enabled/disabled; device list; cancel |
| `show_embedder_control` | no | all 7 kinds; rect/position; focus; stale id |
| `hide_embedder_control` | no | element removed/hidden/navigation; id matches shown control |
| `load_web_resource` | no | request headers/method/destination/main-frame/referrer; intercept response body/headers/status; DoNotIntercept; cancel; 32 MiB body limit |
| `show_notification` | no | permission granted/denied; title/body/icon/actions; private WebView; close event |
| `show_console_message` | no | log/debug/info/warn/error/trace; formatting/truncation; level mapping |
| `notify_accessibility_tree_update` | no | accessibility active/inactive; tree id; role/name/bounds; action forwarding |

### 4.2 `ServoDelegate` callbacks (9)

`notify_error`, `notify_devtools_server_started`, `request_devtools_connection`,
`request_devtools_connection_from`, `show_devtools_connection_prompt`,
`dismiss_devtools_connection_prompt`, `load_web_resource`,
`show_notification`, `show_console_message`.

All 9 callbacks are exposed by `ServoServoDelegate` and installed in
`tests/capi/c/test_delegates_functional.c`; `ServoError` variants map to
`SERVO_ERROR_CODE_*` codes and `servo_last_error` diagnostics. Crash
notification (`notify_crashed`) is covered by both the Rust crash test and the
C API crash test (`tests/capi/c/test_crash.c`).

### 4.3 Other embedder traits and managers

| Surface | Methods | Required coverage |
|---|---|---|
| `ClipboardDelegate` | `clear`, `get_text`, `set_text`, `read_text`, `write_text` | sync/async success/failure, empty/large text, permission denied, default delegate behavior, closed WebView |
| `GeolocationDelegate` | `request_position`, `start_watch`, `stop_watch` | success/error/timeout, multiple watches, stop unknown id, permission denied, default backend |
| `GamepadDelegate` | `handle_haptic_effect_request` | feature gate, play/stop, invalid params, disconnect |
| `EventLoopWaker` | `clone_box`, `wake` | wake from any thread, clone lifetime, no deadlock under spin |
| `UserContentManager` | `new`, `add/remove_script`, `add/remove_stylesheet` | injection before/after load, order, removal, worlds/private views |
| `SiteDataManager` | `site_data`, `site_data_with_status`, `clear_site_data`, `clear_cookies*`, `clear_session_cookies*`, `cookies_for_url*`, `set_cookie_for_url` | failure statuses, both profiles, permission errors, corrupt DB, private data isolation |
| `NetworkManager` | `set_online_state`, `clear_cache`, `cache_entries`, `store_http_cache_to_disk` | event transitions, hidden-state privacy, cache errors, private cache memory-only |
| `RenderingContext` trait | `prepare_for_rendering`, `read_to_image`, `size`, `resize`, `present`, `make_current`, `connection`, DPR | Software/Window/Offscreen implementations; resize/DPR/occlusion; multi-WebView shared context; wrong-thread use |
| `RefreshDriver` | frame start/stop scheduling | vsync ordering, repeated start, free pending, manual mode |
| `JavaScriptEvaluator` / `JSValue` | evaluate, callback, value kinds | all kinds, errors, many pending evaluations, callback after WebView close, huge results |

## 5. Input, cursor and interaction coverage

### 5.1 `InputEvent` variants (9)

| Variant | Required scenarios |
|---|---|
| `EditingAction` | cut/copy/paste/select-all/undo/redo, each with focus/no focus, readonly input, clipboard delegate success/failure |
| `Keyboard` | keydown/keyup, named keys, character keys, modifiers, repeat, composition, focus absent, shortcut conflict, IME active |
| `MouseButton` | primary/secondary/auxiliary/back/forward, click/double-click, drag sequences, press outside then release inside, button state |
| `MouseMove` | coordinates, with buttons held, outside viewport, DPR scaling, hit-test across iframes |
| `MouseLeftViewport` | hover reset, cursor restore, mouse capture release |
| `Wheel` | lines/pixels/pages, horizontal/vertical, zero/huge deltas, nested scroll containers, fixed header |
| `Touch` | start/move/end/cancel, single/multi-touch, preventDefault, touch-action, legacy APIs off by default |
| `Ime` | composition update/commit/cancel, beforeinput/input events, preventDefault, caret/selection |
| `Gamepad` | feature off/on, connect/disconnect, haptic request, state snapshot |

### 5.2 Cursors and focus

- Every `NamedCursor` value maps to expected embedder cursor; custom image
  cursor registration/validation: max 64 cursors, max 128x128 dimension, hotspot
  inside image, BGRA8/RGBA8 only, URL <= 64 KiB, invalid entries rejected.
- `notify_custom_cursors_removed` fires on navigation/clear.
- Keyboard focus: Tab/Shift-Tab order, focus ring, focus/blur events, iframe
  focus, `document.hasFocus()`, window focus/occlusion behavior.

## 6. Embedder controls and permissions

### 6.1 Embedder controls (7 kinds)

For each kind: show event (position/rect/control id), interaction and response
API, hide event, cancel/escape, stale/duplicate response, WebView closed while
open, theme change, HiDPI/scroll offset.

- `SelectElement`: option list, selected index, multiple/size, out-of-range.
- `ColorPicker`: initial color, accept/cancel, invalid color.
- `FilePicker`: single/multiple, accept filters, cancel, selected FileList
  reflection, sandbox/FileScope restrictions.
- `InputMethod`: IME enabled/disabled, composition, text/selection update.
- `SimpleDialog`: alert/confirm/prompt, accept/cancel, default text, focus.
- `ContextMenu`: items, enabled/disabled, selection, separator, keyboard.
- `Tooltip`: text/position, timeout, hide.

### 6.2 Permissions (17 `PermissionFeature` variants)

`LocalNetwork`, `Geolocation`, `Notifications`, `Push`, `Midi`, `Camera`,
`Microphone`, `CameraAndMicrophone`, `Speaker`, `DeviceInfo`, `BackgroundSync`,
`Bluetooth`, `PersistentStorage`, `ScreenWakeLock(WakeLockType)`, `Gamepad`,
`ClipboardRead`, `ClipboardWrite`.

For each feature: prompt required / auto-denied / policy-denied / grant / deny /
cancel / late response; verified `requesting_origin`; document binding
(foreground, focused, visible, state); private WebView (`allow: false` paths);
local-network target/message format; permission state observable via
Permissions API and Permissions-Policy; feature disabled by preference.

Permissions-Policy: closed 16-feature allowlist, unknown/malformed/empty
headers, nested iframe delegation, worker/global-scope enforcement — keep
existing security tests and add shell-level prompt checks (`PERM-01..17`,
`CTL-01..07`, `SEC-20`).

## 7. Options and preferences

### 7.1 Options matrix

20 `Opts` fields vs C API setter:

- Covered by C API: time_profiling (stdout/file), time_profiler_trace_path,
  hard_fail, debug, multiprocess, force_ipc, background_hang_monitor, sandbox,
  random_pipeline_closure_probability, random_pipeline_closure_seed,
  shaders_path, storage_directory, cache_directory, certificate_path,
  ignore_certificate_errors, unminify_js, unminify_css,
  local_script_source_override, host_file (`servo_options_set_host_file`;
  validation is deferred to the first lazy read with O_NOFOLLOW and a 1 MiB
  bound) and unminification_output_directory
  (`servo_options_set_unminification_output_directory`).

Required tests (`OPT-01..20`): every field: default value; valid set; invalid
value (null/empty/out-of-range/non-UTF-8); behavioral effect; combination
matrix (`sandbox`/`multiprocess`, `hard_fail`, `force_ipc`); unsupported
platform fail-closed; free/ownership; no silent ignore.

### 7.2 Preferences data-driven matrix (`PREF-01`)

`PREF-01` iterates every field returned by `Preferences::all_fields()`:

1. `Preferences::exists(name)` and `type_of(name)` match the field type.
2. Default value obtainable via `get_value()` and equals `Preferences::default()`.
3. `set_value(name, valid_sample_of_type)` then `get_value(name)` roundtrips
   and is accepted/rejected as documented.
4. Wrong type is rejected without changing state.
5. Unknown name is rejected (`exists == false`, setter error/no-op).
6. C API roundtrip: for each type, `servo_preferences_set_*` →
   `servo_preferences_get_*` returns the stored value for representative fields
   of that type; `get_*` on wrong type returns documented failure/default.
7. Observer notification: exactly one change per actual change, none on no-op;
   `prefs_changed` names match.
8. Reset to defaults restores behavior.

Behavioral suites for critical preference groups (`PREF-10+`):

- **Privacy/network:** cookies/CHIPS prefs, LNA, WebRTC network, online state,
  proxy/no-proxy, blocked third-party storage, private profile.
- **Security limits:** content-process memory/CPU/count limits, worker/script
  timeouts, canvas buffers, Service Worker timeouts, cookie/cache quotas.
- **Feature gates (off by default):** `dom_indexeddb_enabled`,
  `dom_serviceworker_enabled`, `dom_fontface_enabled`, `dom_permissions_enabled`,
  `dom_storage_manager_api_enabled`, `dom_webgl2_enabled`, `dom_webgpu_enabled`,
  `dom_webxr_enabled`, `dom_webrtc_*`, `dom_gamepad_enabled`,
  `dom_notification_enabled`, `dom_cookiestore_enabled`, `dom_testutils_enabled`.
- **Rendering/layout/fonts:** fonts size/family, caret blink, layout threads,
  WebRender/debug prefs, media/audio prefs.
- **Runtime toggle semantics:** document that WebIDL `[Pref]` changes apply to
  newly created realms; test existing realms remain consistent (residual risk).

## 8. Rust API coverage matrix

| API group | Methods / items | Required coverage |
|---|---|---|
| `ServoBuilder` | `opts`, `preferences`, `event_loop_waker`, `protocol_registry`, `build`, `try_build` | defaults, each setter, invalid combo error/panic, double build behavior, process-global restriction |
| `Servo` | `spin_event_loop`, `setup_logging`, `delegate`/`set_delegate`, `set_preference`, `network_manager`, `site_data_manager`, `create_memory_report`, `forward_accessibility_action`, `initialize_gl_accelerated_media`, `register_webxr_registry`, `execute_webdriver_command` | happy path + invalid/error + lifetime/threading; C parity where applicable |
| `WebViewBuilder` | `new`, `delegate`, `private`, `url`, `hidpi_scale_factor`, `user_content_manager`, `clipboard_delegate`, `gamepad_delegate`, `geolocation_delegate`, `build` | each field, private/public, multiple views, invalid callbacks/geom |
| `WebView` (33 methods) | `show`, `hide`, `focus`, `resize`, `size`, `notify_input_event`, `notify_scroll_event`, `load`, `load_request`, `reload`, `can_go_back/forward`, `go_back/forward`, `exit_fullscreen`, `set_page_zoom`/`page_zoom`, `adjust_pinch_zoom`/`pinch_zoom`, `set_hidpi_scale_factor`, `device_pixels_per_css_pixel`, `notify_theme_change`, `toggle_webrender_debugging`, `capture_webrender`, `paint`, `take_screenshot`, `evaluate_javascript`, `user_content_manager`, `clear_session_history`, `accesskit_tree_id`, `set_accessibility_active`, `notify_media_session_action_event` | every method: positive, invalid/edge, ordering, after-free/reentrancy contract; existing tests + gaps listed in `LIFE-*`/`SHELL-*` |
| Rendering contexts | `SoftwareRenderingContext`, `WindowRenderingContext`, `OffscreenRenderingContext` | construction/teardown, surface lifecycle, DPR, occlusion, multi-view sharing, resize, screenshot, errors |
| `UserContentManager` | add/remove script/stylesheet | injection timing/order/removal/private views |
| `SiteDataManager` / `NetworkManager` | see §4.3 | errors, profiles, permissions, quotas |
| `ProtocolRegistry` / protocol handlers | register/unregister/handler callback | scheme rules, redirects, fetchable/no-cors, error responses |
| Accessibility | `set_accessibility_active`, `accesskit_tree_id`, `forward_accessibility_action`, tree updates | role/name/bounds, actions, activation toggle |
| JavaScript value API | `JSValue` kinds, evaluator callbacks, errors | all kinds, callback lifetime, large values |

## 9. Functional page suite (`qa/functional`)

Existing 21 pages: `c01-layout-text`, `c02-flexbox`, `c03-grid`,
`c04-positioning-scroll`, `c05-images-svg`, `c06-canvas2d`, `c07-webgl`,
`c08-forms-input`, `c09-animation-transform`, `c10-table`,
`c11-media-query-resize`, `c12-shadow-dom`, `c13-js-events-fetch`,
`c14-web-worker`, `c15-wasm`, `p01-cookies-partitioning`,
`p02-storage-private`, `p03-permissions-policy`, `p04-webrtc-fail-closed`,
`p05-lna-local-denied`, `p06-online-timing`.

Planned additions for full rendering/platform coverage:

- `PAGE-22` native window rendering: real `WindowRenderingContext` or
  offscreen GPU context, resize/DPI/occlusion, golden per platform/renderer.
- `PAGE-23` media (`<video>`/`<audio>` under `media-gstreamer`; skip with
  explicit reason when feature disabled).
- `PAGE-24` fonts/text: bundled font, fallback chain, bidi/RTL, CJK, emoji,
  metrics/selection/caret.
- `PAGE-25` accessibility tree: roles/names/bounds/actions for semantic HTML.
- `PAGE-26` extended forms/controls: select dropdown, file input (FileScope),
  color picker, input validation states, focus/tab order.
- `PAGE-27` scrolling/overflow: wheel/keyboard/touch scrolling, scrollbars,
  fixed headers, smooth scroll, nested scrollers.
- `PAGE-28` image formats/decoders: WebP/ICO/GIF frame, broken/corrupt image
  containment, SVG animation.
- `PAGE-29` JS edge cases: unhandled rejection, `console.error`, deep objects,
  circular structures, object visitor/AccessKit interplay.
- `PAGE-30` service worker/offline (pref opt-in), cache quota/storage limits.
- `PAGE-31` navigation/redirect/TLS certificate error pages and custom schemes.
- `PAGE-32` WebGPU/WebXR/Gamepad (feature-gated, explicit skip).
- `PAGE-33` dark/light theme, system color scheme, focus ring/selection.

Each new page must have deterministic DOM/JS assertions, `expect` steps where
interactive, and per-platform goldens generated via
`SECRO_QA_UPDATE_GOLDENS=1`.

## 10. Security and privacy test matrix (threat model)

Existing suites already cover most engine-level mitigations; shell-level and
C API-level regression tests are required for every row.

| Threat | Existing coverage (engine) | Shell/C API additions (`SEC-xx`) |
|---|---|---|
| T-01 cookies/CHIPS/cache | `frame_history_and_storage.rs`, `functional p01`, `site_data_manager.rs`, WPT subset | shell cookie persistence/clear, protocol handler cookies, multi-tab isolation |
| T-02 private profile | private views tests, `functional p02`, `network_manager.rs` | shell private window lifecycle, crash sweep, profile directory permissions |
| T-03 local network | LNA tests in `servo-net`/`servo`, `functional p05`, `opener_policy.rs` | shell prompt UI for LNA, proxy target handling, loopback block |
| T-04 content IPC | `multiprocess.rs`, IPC unit tests | packaged shell child IPC, protocol handler messages |
| T-05 permissions/policy | `permissions_policy.rs`, `notifications.rs`, `device_api_privacy.rs`, `functional p03` | every permission flow through shell prompt (`PERM-*`) |
| T-06 TLS | rustls/TLS tests, cert fixtures | shell trust/cert error UI, `ignore_certificate_errors` off by default |
| T-07 file:// / FileScope | FileScope tests, `servo-net` | shell file picker + FileScope boundary, symlink escapes |
| T-08 DevTools/profile | devtools limits/token tests | shell DevTools prompt/token, listener address/limit |
| T-09 decoders/sandbox | sandbox probes, crash tests, multiprocess | packaged sandbox process launch, malicious image/media/font fixtures |
| T-10 C API boundary | `tests/capi` contract suites via `cargo test --locked -p servo-capi-tests` in the CI `capi` job; C API export coverage | full contract suite §3, ASan/UBSan CI job, invoke from C/C++/ObjC |
| T-11 resource limits | cookies/cache/SW/WebCrypto tests | shell memory/fd/process counters, quota UI, disk-full |
| T-12 identifiers/fingerprinting | out of scope | document accepted scope; ensure no shell-level leak |
| T-13 permission UI binding | prompt binding tests | verify origin/document/focus/hidden, cancel/late responses |
| T-14 sandbox boundary | `servo-sandbox` probes, Seatbelt multiprocess | packaged `.app`, Linux ABI4, Android real device; escape attempts |
| T-15 files outside FileScope | FileScope tests | shell path handling, picker cancel/limits |
| T-16 IPC buffers | IPC unit tests | C API protocol handler large bodies/headers |
| T-17 build/release integrity | git-based test checks | CI packaging provenance, golden review |
| T-18 host resolver config | resolver tests, `host_file` removal test | shell must not set env overrides; C API parity |
| T-19 WebCrypto budgets | `script_webcrypto` worker tests | shell evaluate_javascript overflow/large results |
| T-20 Permissions-Policy | `permissions_policy.rs`, `functional p03` | C API frame delegation/prompt interactions |
| T-21 third-party state | CHIPS tests, `functional p01` | shell multi-tab/private isolation |
| T-22 local addresses | LNA tests, `functional p05` | proxy/DNS target prompt, interface-subnet failures |
| T-23 WebRTC | `webrtc.rs`, `functional p04` | shell feature-off default; no network WebRTC |
| T-24..T-27 accepted fingerprinting | documented residual risk | baseline observations only; not failures; no shell weakenings |
| T-28 media device list | device privacy tests | shell prompt gating for enumerateDevices |
| T-29 permissions observable state | permissions tests | shell permission state/UI consistency |
| T-30 XR/gamepad devices | feature-gated tests | shell feature flags off by default |
| T-31 navigation history metadata | `window_name_privacy.rs`, `opener_policy.rs` | shell history/URL/title exposure, C API getters |
| T-32 timing | `performance_paint_timing.rs`, `functional p06` | shell timer/timing observability |
| T-33 network online state | `network_online_privacy.rs`, `functional p06` | C API online state default hidden, shell UI |

## 11. Lifecycle, error, reentrancy and robustness catalog

| ID | Scenario | Expected |
|---|---|---|
| `LIFE-01` | Default options/startup | multiprocess+sandbox enabled except iOS; warning when disabled; fail-closed errors on unsupported platform |
| `LIFE-02` | One Servo per process | second build returns error/panics with documented message; tests use child processes |
| `LIFE-03` | Shutdown order variants | free WebViews then Servo; free Servo with open WebViews (defined behavior); no callbacks after free |
| `LIFE-04` | Event loop | spin without work; wake from another thread; wake during callback; reentrant spin from callback documented/rejected |
| `LIFE-05` | Reentrancy from callbacks | create/close WebView, load URL, evaluate JS, respond to requests, free handles from inside delegate callback — defined and tested |
| `LIFE-06` | Multiple WebViews | public+private, same/different rendering contexts, independent delegates, close one keeps others alive |
| `LIFE-07` | Last private view closes | in-memory private state reset; session directory removed/swept at next start |
| `LIFE-08` | Crash/kill content process | `notify_crashed`, recovery/reload, no zombie processes, private sweep |
| `LIFE-09` | Crash/kill network/GPU/browser process | reported error, clean exit/restart; no hang |
| `LIFE-10` | Profile directory failures | missing dir creation, read-only, permission denied, disk full, corrupt DB/cache files |
| `LIFE-11` | Storage permissions | owner-only (0700) private session dir; private SQLite cleanup/sweep |
| `LIFE-12` | Invalid arguments | null/invalid UTF-8/negative/zero/out-of-range/unknown enum on every API |
| `LIFE-13` | Oversized inputs | URLs, headers, protocol bodies (32 MiB), JS results, cookies, cache entries |
| `LIFE-14` | Repeated operations | repeated reload/load/back-forward/JS eval/screenshots; no leaks or duplicate callbacks |
| `LIFE-15` | Long soak | hours of navigation, worker/SW creation, private sessions; memory/fd/thread/process baselines |
| `LIFE-16` | Concurrency/threading | callbacks on expected thread; wake multi-thread; TSan run; concurrent JS eval requests |
| `LIFE-17` | Configuration edge cases | bad service worker/worker timeout prefs, zero limits rejected, invalid debug options |
| `LIFE-18` | Unsupported platforms | Windows/FreeBSD/iOS/legacy Linux/Android/GrapheneOS kernels fail closed with actionable message |
| `LIFE-19` | Resource quotas | content-process memory/CPU/count limits, cookie/cache/SW quotas, keepalive limits |
| `LIFE-20` | WebCrypto queue | budget exhaustion, cancellation, worker shutdown with pending jobs |

## 12. Platform, packaging and sandbox matrix

| ID | Platform / target | Required checks |
|---|---|---|
| `PTF-01` | macOS arm64 | build/check, L1–L4, functional pages + goldens, sandbox probes, multiprocess/Seatbelt, packaged `.app` with hardened runtime/signing, reference shell |
| `PTF-02` | macOS x86_64 / Rosetta | build/check, key tests, functional golden set (if distributed), packaged app |
| `PTF-03` | Linux x86_64/aarch64, kernel >=6.7, Landlock ABI v4+ | build/check, unit/integration, functional pages, sandbox/seccomp probes, X11/Wayland/headless, packaged app |
| `PTF-04` | GrapheneOS/Android 16+, Landlock ABI v4+ | cross-build, instrumented app tests with `SECRO_SANDBOX_PROBE_ROOT`, emulator API37 success, API36 fail-closed, real device run, resource reader allowlist |
| `PTF-05` | Unsupported: Windows (AppContainer placeholder), FreeBSD Capsicum placeholder | build check; `sandbox=true` fail-closed (panic/error/NULL, `servo_builder_build` NULL); C API error path |
| `PTF-06` | Unsupported: iOS, Android <16, GrapheneOS 6.1/6.6, Linux <6.7 / ABI <4, unsupported arch | fail-closed tests; `is_supported()==false`; `unsupported_reason()`; C API parity |
| `PTF-07` | Packaging/ABI | `cargo cinstall` artifacts, header install layout, pkg-config, dylib/soname/rpath, C11/C17/C++17/ObjC compile, universal binary if required |
| `PTF-08` | Content-process launch in package | `--content-process <token>` argv contract; sandboxed child starts/fails closed; invalid token exit non-zero; child reaping; C and Rust embedder paths |
| `PTF-09` | Cross-compilation | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-linux-android`, others supported by README |
| `PTF-10` | Distribution smoke | install from package, run reference shell, load local page, permission prompt, quit/restart |

## 13. CI and release gates

| ID | Gate | Contents / status in `.github/workflows/ci.yml` |
|---|---|---|
| `CI-01` | PR build gate | `cargo check --locked -p servo -p servo-capi` and `cargo check --locked -p servo-webxr --features glwindow,headless` on Ubuntu/macOS; Windows `surfman-windows-check` runs locked `cargo check --tests` for ANGLE with `sm-angle-default,sm-failpoints` and `cargo check --locked -p servo-webxr --features glwindow,headless,openxr-api`; `cargo fmt --check` and `cargo clippy` are local/optional gates, not CI jobs |
| `CI-02` | PR test gate | `servo-sandbox`, `servo-paint-api` lib tests, exact WebView lifecycle tests with zero-test guard, `functional_pages`, `crash`, `multiprocess`; macOS-only locked `cgl::device::tests` with zero-test guard; nextest and golden comparison are local/optional, not CI jobs |
| `CI-03` | C API gate | `cargo test --locked -p servo-capi-tests -- --nocapture` with cargo-c installed; includes export coverage; failure blocks merge |
| `CI-04` | macOS checks | PR: packaged `.app` reference-shell smoke and locked Surfman CGL device unit tests with zero-test guard; nightly PTF-01/PTF-02/PTF-07/PTF-08 runs are manual/not configured |
| `CI-05` | Linux checks | PR: build/tests, Xvfb reference-shell smoke, sandbox/functional; ABI4 container/seccomp nightly job is manual/not configured |
| `CI-06` | Android/GrapheneOS job | not configured in `.github/workflows/ci.yml`; release prerequisite |
| `CI-07` | Sanitizers | Linux CI job (push/pull_request; pinned `nightly-2026-12-01` toolchain, no `schedule` trigger) runs ASan/UBSan on `c_contract_tests` and `c_delegate_contract_tests`; reference-shell sanitizers and TSan are manual/not configured |
| `CI-08` | Fuzzing (time-boxed) | Linux CI job runs `scripts/fuzz-capi.sh` for 30 seconds with libFuzzer; broader IPC/network parser fuzzing is manual/not configured |
| `CI-09` | Soak/leak job | not configured in `.github/workflows/ci.yml`; manual/release prerequisite |
| `CI-10` | Coverage/documentation gate | C API export coverage, contract inventory and generated-header declaration/compile checks run in the C API suite; QA matrices and threat-model status are maintained manually, not an automated CI gate |
| `CI-11` | Release gate | manual: full supported platform matrix, packaged shell, C API tests, sandbox/multiprocess, functional goldens reviewed, no open S0/S1 |

## 14. Entry/exit criteria, severity and reporting

**Entry criteria for a test run:** clean checkout at known revision, pinned
toolchain (`rust-toolchain.toml`), native dependencies, `cargo-c` for C API
tests, available platform stands/devices, fresh test profile directories.

**Exit criteria (green build):**

- all CI gates above pass on supported platforms;
- zero open S0 (fail-open security, sandbox/IPC boundary break, private data
  leak, C API UB/crash) and S1 (data corruption, broken core API) defects;
- every exported C API function, delegate callback, option/pref, input/control/
  permission variant and threat-row has mapped passing tests;
- reference shell passes smoke on macOS and Linux;
- known residual risks/accepted items (T-24..T-27, residual risks in
  `THREAT-MODEL.json`) documented and accepted by release owner.

**Severity:** S0 security/fail-open/crash across FFI; S1 core functionality or
data loss; S2 degraded behaviour/edge case; S3 cosmetic/documentation.

Every failure report includes: revision, OS/kernel/ABI, toolchain, exact
command, expected/actual, logs/screenshots/artifacts path, affected API/callback
and threat/test IDs.

**Maintenance:** any new exported function, callback, option, preference,
control, permission, input variant or platform must add/update the matching
matrix row and tests in the same change. The C API suite checks that exported
functions are covered by C tests, that the `docs/EMBEDDER-CONTRACT.md`
inventory matches exports, and that the generated header declares exports and
compiles as C11/C17/C++17/ObjC (via `tests/capi/build.rs`); QA matrices and
threat-model status are maintained manually and are not an automated CI drift
gate.
