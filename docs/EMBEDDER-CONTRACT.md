# Secro embedder contract

This document is the normative contract for embedders using the Rust API
(`components/servo`) and the C API (`ffi/capi`, header installed as
`servo/servo_capi.h`). It complements the per-function Rust documentation in
`ffi/capi/*.rs` and the security material in `README.md`,
`SANDBOX-BACKENDS.md`, and `THREAT-MODEL.json`.

## 1. Process model

- Servo uses process-global options (`Opts`) and accepts **one successfully
  built `Servo` instance per process**. A second `servo_builder_build` in the
  same process fails (returns `NULL` and records an error in
  `servo_last_error`); after `servo_builder_build` fails because options were
  rejected, no instance is created and the error is recorded.
- Integration tests and embedders that need multiple profiles or pages run one
  process per `Servo` instance (child-process harness). The C API test suites
  in `tests/capi/tests/` each run in a separate test binary.
- A single `Servo` instance may host multiple `WebView`s. `WebView`s sharing a
  `UserContentManager` receive content-manager updates; independent `WebView`s
  and profiles remain isolated.

## 2. Threading model and event loop

- All Servo API objects (`Servo`, `ServoBuilder`, `WebView`, delegates,
  controls, requests, rendering contexts, managers, preferences, options) are
  **embedder-thread affine** unless a function's documentation explicitly says
  otherwise. C API handles have no internal locking; the embedder must not call
  them concurrently from multiple threads.
- `servo_spin_event_loop()` drives dispatch of all callbacks and delivers
  async results (site-data clearing, JS evaluation, screenshots, memory
  reports). It must be called regularly by the embedder; callbacks run on the
  thread that calls it. Shutdown never invokes embedder callbacks: pending
  callbacks are cancelled without invocation by `servo_free`, by freeing the
  owning `WebView`, and before the last internal engine handle tears down.
- The embedder installs an `EventLoopWaker` with
  `servo_builder_set_event_loop_waker`. The default waker is a no-op:
  `servo_spin_event_loop` polls with an internal timeout, so a no-op waker
  still works but adds wake latency. A real shell should wake its OS event loop
  (for example via a user event proxy) and then call `servo_spin_event_loop`.
- Callbacks may call read-only getters and response APIs on the callback
  arguments. They must not free the object or close the `WebView` whose
  callback is running, and must not build a second `Servo` in the same process.
  Creating or closing an unrelated `WebView` from a callback is allowed only
  through the documented request handles (for example
  `servo_create_new_webview_request_builder`) and after the callback returns
  where required by the per-function documentation. Reentrant
  `servo_spin_event_loop` and `servo_webview_evaluate_javascript` on a live
  `WebView` are allowed from callbacks; callbacks are invoked without holding
  internal evaluator or paint `RefCell` borrows.
- Rendering (paint / screenshot) happens through the renderer thread and is
  driven by `servo_spin_event_loop` and the rendering context's refresh driver;
  `servo_webview_paint` requests presentation to the current window. Resize and
  page zoom requests are asynchronous and become observable on subsequent
  event-loop spins.

## 3. Handles, ownership, and lifetimes

- Opaque handles are allocated by `*_create`, `*_builder_*`, delegate
  callbacks, and manager functions. Every handle has exactly one documented
  ownership rule:
  - Caller-owned handles: freed with the matching `*_free`; freeing `NULL` is a
    no-op.
  - Callback request/control handles: valid only for the duration of the
    callback unless the documentation says otherwise. The callback must
    explicitly consume each non-`NULL` handle through a response function
    (`allow`, `deny`, `submit`, `dismiss`, `confirm`, `context_menu_select`,
    `pick`, `authenticate`, `intercept`, `finish`, `cancel`) or its matching
    `*_free` function. There is no automatic drop of a callback handle:
    returning without consuming it leaks the handle and leaves the request
    pending. A `NULL` argument is not consumed; response/control functions
    consume any non-`NULL` handle on every path, including argument-validation
    errors.
  - Owned builder/request/control handles are single-consumption: any
    non-`NULL` handle passed to a consuming function (for example
    `servo_builder_set_options`, `servo_builder_set_preferences`,
    `servo_webview_builder_create`, response functions, or intercepted-load
    functions) is consumed on every path, including when a sibling argument is
    `NULL` or validation fails. Once a handle is consumed or freed, the pointer
    is invalid: using it again is undefined behavior that the C API cannot
    detect safely and does not promise to report as an error. Only `NULL` is
    safely rejected as an already-invalid handle value.
- Returned `const char*` strings (URLs, titles, error messages, listing
  values reached through callback handles) are owned by Servo and remain valid
  until the owning object is freed, the next call that invalidates that buffer,
  or (for `servo_last_error`) until another C API call records or clears an
  error on the same thread. Callers must not free or modify them.
- Allocated `char*` strings returned by C API functions (for example
  `servo_webview_url`, `servo_webview_page_title`,
  `servo_embedder_control_simple_dialog_message`,
  `servo_embedder_control_select_option_label`,
  `servo_site_data_listing_site_name`, and
  `servo_preferences_get_string`) are allocated with the system allocator and
  must be released with `servo_string_free()` or `free()`. Interior NUL bytes
  in Rust strings are normalized to spaces before crossing the C boundary so
  strings are not silently truncated at an embedded NUL.
- HTTP header names and values exchanged through web-resource interception and
  protocol responses are byte strings: header values may contain non-UTF-8
  obs-text octets (`0x80..=0xFF`) and are passed through unchanged. They are
  NUL-terminated because HTTP header values cannot contain NUL.
- File-picker current paths are UTF-8 C strings:
  `servo_embedder_control_file_select_paths` rejects non-UTF-8 paths, and
  `servo_embedder_control_file_current_path` returns `NULL` with an error for
  non-UTF-8 paths instead of a lossy value.
- `servo_web_resource_load_destination` returns the lowercase Fetch destination
  token (`""` when no destination is set), not a debug-formatted enum.
- Callback strings and spans are only valid during the callback invocation.
  Copy any data needed after the callback returns.
- Pending asynchronous callbacks (site-data cookie clearing, JavaScript
  evaluation, screenshots) are cancelled without invocation when the owning
  `Servo` or `WebView` is freed, whichever applies to their documented
  lifetime. Freeing a `WebView` that shares a `RenderingContext`/`Painter`
  with other WebViews cancels only the freed WebView's pending screenshot
  callbacks. Completed screenshot callbacks in a paint batch retain their
  `WebViewId` and are re-checked for WebView liveness immediately before each
  invocation, so an earlier callback that destroys another WebView suppresses
  the remaining callbacks for it. In particular, `servo_free` cancels pending
  callbacks before it returns even when a live `WebView`, builder, or
  `UserContentManager` keeps the internal engine state alive; shutdown drains
  embedder channels without invoking callbacks.
- Intercepted web-resource bodies are bounded to 32 MiB; bodies or protocol
  responses above the bound are rejected with an error instead of allocating
  unbounded memory.
- `WindowRenderingContext` borrows the native display and window handles: the
  native display must remain valid until the context is freed. The native
  window must remain valid until the context is freed, a later successful
  `set_window` replaces it, or `take_window` successfully detaches it (even if
  destroying the detached surface then fails); if `set_window` returns an error
  because the new surface could not be unbound, the new surface remains
  attached and its native window must remain valid until a later successful
  `set_window` or context free. While the previous surface is still attached
  (including a failed `set_window` that restores it), the previous window must
  also remain valid. `set_window` validates that both dimensions are in
  `1..=i32::MAX` and restores the previous surface and size when surfman can
  roll back; if the new surface cannot be unbound, it remains attached and the
  reported size is updated to match it even though an error is returned. If
  the initial unbind in `set_window` fails after the backend has detached the
  old surface, leaving the context without an attached surface, the reported
  size is reset to `0x0`. On success, a failure to destroy the replaced surface
  is logged and the new surface and size remain installed while `Ok(())` is
  returned. `take_window` returns an error when no window surface is attached
  or when unbinding or destroying it fails; once unbinding succeeds, or if the
  backend detaches the surface before returning an unbind error, the reported
  size is reset to `0x0` even if destroying the detached surface subsequently
  fails. Surface destruction failures are reported as errors
  (leaking the detached surface rather than panicking in `Drop`) except on the
  successful `set_window` replacement path described above. Swap-chain
  present/resize/destroy failures clean up newly created surfaces, leave the
  previous back buffer attached when unbinding fails, poison the back buffer
  after a failed rebind, record a resize's new size as soon as the new back
  buffer is attached, log cleanup errors after a resize has been applied while
  still returning `Ok(())`, restore front and back stencil write masks and
  other GL state on failed `clear_surface`, validate the context before
  removing a swap chain from `SwapChains`, retain a swap chain whose destroy
  fails so callers can retry, add a no-panic path when unbinding a surface
  detaches it before returning an error (the back buffer is marked poisoned so
  a retry can retire the chain), and return an error from creating an attached
  swap chain without a context surface instead of panicking. When surface
  destruction already failed on the first destroy attempt, those surfaces were
  intentionally leaked; a retry only completes removal of the chain
  registration and never destroys the leaked surfaces a second time.
  `RenderingContext::present` and surfman presentation make the owning context
  current before GL work; ANGLE surface-texture creation also makes the owning
  context current, releases the local EGL surface, GL texture, and keyed mutex
  on failure, acquires the surface's keyed mutex when present for textures
  created from D3D11 textures, and keeps an existing `Surface`'s own EGL surface
  owned by that `Surface` so `destroy_surface_texture` does not destroy it
  before `destroy_surface`. For cached OpenXR images,
  `acquire_surface_texture_keyed_mutex`/`release_surface_texture_keyed_mutex`
  bracket each frame's GL use: the keyed mutex is released (after flushing GL)
  before `Swapchain::release_image`, reacquired before the next frame's use, and
  released by `destroy_surface_texture` if still held, after EGL
  `ReleaseTexImage`/local-surface teardown. OpenXR only marks an image as
  waited after `wait_image` succeeds; a failed `wait_image` poisons that
  swapchain and the session quits without calling `release_image` on the
  unwaited image, while earlier waited layers are still released. End-of-frame
  cleanup attempts to release every waited layer's mutex and image, always
  attempts to finalize the OpenXR frame, retains the waited state when
  `release_image` fails so teardown can retry, and propagates/logs errors so the
  session quits with normal cleanup. Partial `begin_frame` failures roll back
  previously waited images/mutexes and finalize the begun OpenXR frame with an
  empty layer list before returning the error (using secondary frame-end info
  when a secondary view configuration is active, matching normal `end_frame`);
  fallible view, space, and action queries run before images are acquired, and
  if one fails after `xrWaitFrame` the device submits an empty
  `begin_frame`/`end_frame` pair before propagating the error, and publishes
  the just-waited secondary activity together with `frame_state` so abort
  finalization never uses a stale view-configuration flag; `destroy_layer`
  releases a still-waited image and logs cleanup errors instead of panicking.
  Resize requests for a
  context without an attached surface are ignored without updating the reported
  size. Native handles are never copied; surfman retains and later reuses the
  raw pointers for presentation and teardown.

## 4. Error and return conventions

- Functions returning pointers return `NULL` on failure; functions returning
  `int` return `-1` on failure and `0` on success unless documented otherwise.
  Boolean predicates return `false` for invalid/NULL handles.
- Failures record a human-readable, NUL-terminated UTF-8 message on the calling
  thread, retrievable with `servo_last_error()` until the next recorded error
  or `servo_clear_last_error()`. The returned pointer is borrowed and must not
  be freed. Simple getters and predicates that return documented defaults for
  NULL/invalid handles do not necessarily record an error; fallible operations
  (returning `NULL`, `-1`, or an invalid input-event id) do.
- Every C entry point rejects `NULL` handles and invalid UTF-8 strings without
  panicking. All externally callable entry points that can panic are wrapped in
  `catch_unwind` with panic-hook suppression so a contained panic cannot reach
  the constellation crash handler or terminate the process in hard-fail mode;
  a caught panic records `"panic caught at C API boundary"` and returns the
  documented fallback (`NULL`, `-1`, `0`, or `false`). Entry points avoid
  panicking stderr macros and protect thread-local diagnostics with fallible
  accessors.
- The C API never uses `unwrap`/`expect` across an FFI boundary; input
  validation failures (invalid URL, invalid status code, invalid scheme or
  scheme syntax, invalid enum value, oversized body, wrong control kind) are
  reported through the return value and `servo_last_error`. Reuse of a
  consumed or freed handle is undefined behavior (see §3), not a validation
  error.
- Options and preferences: rejected option/preference values are ignored or
  rejected without changing the prior value and diagnostics are available via
  `servo_last_error` (for options and protocol registration) or the return
  contract. `servo_builder_build` fails closed (`NULL`) for invalid option
  combinations such as `sandbox=true` with `multiprocess=false`, or `sandbox`
  on an unsupported platform.
- `servo_options_set_host_file` stores the path without touching the
  filesystem. The hosts file is opened lazily on the first name resolution with
  `O_NOFOLLOW` (`FILE_FLAG_OPEN_REPARSE_POINT` on Windows), checked on the
  opened descriptor to be a regular file, and read with a 1 MiB bound; read or
  validation failures leave the hosts-override table empty. Because validation
  is deferred, the path does not need to exist when the setter is called; the
  embedder must still point at a private regular file with no symlink traps.

## 5. Delegates and callbacks

- `ServoWebViewDelegate` exposes the full `WebViewDelegate` surface:
  navigation/state, load status, URL/title/status, history/traversal, cursor,
  favicon, resize/move/fullscreen, create-new, navigation/unload/protocol
  handler/authentication requests, permissions, all 7 embedder controls
  (select, color, file, input method, simple dialog, context menu, tooltip),
  notifications, console, media session, accessibility tree updates, and crash
  notifications.
- `ServoServoDelegate` exposes the `ServoDelegate` surface: `notify_error`,
  notifications, console messages, web-resource loading/interception, and
  DevTools callbacks.
- Callbacks are invoked on the embedder thread during `servo_spin_event_loop`
  (or synchronously from the triggering API call where documented, such as
  custom protocol handlers and `load_web_resource` interception).
- Permission requests contain the `PermissionFeature`, optional wake-lock
  type, serialized requesting origin, and optional local-network prompt
  message. `servo_permission_request_allow`/`_deny` consume the request;
  `servo_permission_request_free` denies by default.
- Context-menu, select, color, file, input-method, simple-dialog, and tooltip
  controls are consumed by exactly one of `servo_embedder_control_submit`,
  `servo_embedder_control_confirm`, `servo_embedder_control_dismiss`,
  `servo_embedder_control_context_menu_select`, or
  `servo_embedder_control_free`; all accessors return documented defaults for
  `NULL` handles. Getters and the mutators
  `servo_embedder_control_select_set_selected`,
  `servo_embedder_control_color_select`,
  `servo_embedder_control_file_select_paths`, and
  `servo_embedder_control_simple_dialog_set_current_value` do not consume the
  handle and may be called until it is consumed. `submit` accepts select,
  color-picker, and file-picker controls; `confirm` accepts simple dialogs;
  `context_menu_select` accepts context menus. A non-`NULL` handle is consumed
  even when the control kind is wrong or an argument is invalid, but the
  control is then cancelled without applying any value.
- `servo_embedder_control_dismiss` and `servo_embedder_control_free` discard
  unsubmitted select/color changes without changing the page value, cancel
  confirm/prompt/file pickers, close context menus without an action, release
  input-method and tooltip controls, and acknowledge alert dialogs (which have
  only an acknowledge action).
- Delegate structs are copied by value when installed. The `user_data` pointer
  is passed through unchanged; the embedder owns the pointed-to memory and must
  keep it alive until the delegate is replaced/freed.
- Crash notifications: `Servo` installs a process-wide panic hook at startup
  (and in content-process startup) that logs non-suppressed panics as errors so
  script/content panics reach `WebViewDelegate::notify_crashed` with reason and
  optional backtrace, while still invoking the previous hook for non-suppressed
  panics. Panics suppressed through `PanicHookSuppressionGuard` (contained
  decoder/media failures and caught C API panics) are neither logged as crashes
  nor forwarded to the previous hook. Embedders that replace the panic hook
  must themselves consult `servo::should_panic_hook_suppress_termination()`
  before treating a panic as fatal and should log the panic message through the
  `log` crate during the hook if they want crash notifications to keep working.
  Diagnostic logs are routed to the constellation after `servo_setup_logging`
  (C) / `Servo::setup_logging` (Rust) installs the logger.
- The C API test build enables the test-only `testbinding` Cargo feature solely
  for `ServoTestUtils` crash injection; production C API builds do not enable
  it and do not expose the test helpers.

## 6. Security invariants

- Content-process isolation is enabled by default (`multiprocess=true`,
  `sandbox=true`). Supported sandbox backends: macOS Seatbelt, Linux 6.7+
  Landlock ABI v4+ with seccomp, and GrapheneOS/Android 16+ with Landlock ABI
  v4+. All other platforms/kernels fail closed when `sandbox=true`.
- Embedders keeping multiprocess enabled must detect `--content-process <token>`
  before creating Servo and call `servo_run_content_process(token)` (C) or
  `servo::run_content_process()` (Rust); invalid tokens exit non-zero.
- Profiles are isolated: `storage_directory` and `cache_directory` are chosen
  by the embedder per application/profile and must be owner-only (0700 on
  Unix), non-shared and not symlink targets. Public and private WebViews use
  separate storage and network state; private-profile persistent SQLite stores
  use owner-only (0700) session directories that are removed on clean shutdown
  and swept at the next private session creation/startup after a crash. Live
  private stores remain on disk until teardown/sweep, so embedders should use
  disk encryption and separate OS users where confidentiality is required.
- `SiteDataManager` APIs list per-storage-type site data and per-profile
  failures (`ServoSiteDataError`), clear site data/cookies, inspect and set
  cookies for a URL, and clear session cookies. Async cookie-clear callbacks
  run at most once on the embedder thread during `servo_spin_event_loop`; a
  null callback drops the operation, and `callback`/`user_data` must remain
  valid until the callback runs or the `Servo` instance is freed. The callback
  is not invoked if `Servo` is freed before dispatch: `servo_free` cancels all
  pending callbacks without invocation before returning, including during
  shutdown triggered by the last internal handle. `NetworkManager` APIs
  toggle online state, enumerate and
  clear cache entries, and persist the HTTP cache to disk; failures return
  documented error codes instead of panicking on read-only/full storage.
- Cookies and HTTP cache are partitioned by top-level site; third-party
  unpartitioned cookies are blocked; `Partitioned` cookies use CHIPS.
- Local-network connections require permission; WebRTC network access is
  fail-closed unless `dom_webrtc_network_enabled` is explicitly enabled.
- TLS certificate validation is enabled by default; disabling it is a
  test-only debug option and release builds ignore it.
- Embedder-supplied protocol schemes are normalized to ASCII lower case and
  validated (RFC 3986 scheme syntax, case-insensitive duplicates, forbidden
  `http`/`https`/`chrome`/`about` and Servo's internal `data`/`blob`/`file`)
  and invoked on the embedder thread; top-level
  navigation to explicitly registered embedder schemes is
  browser-owned, while content-originated navigations remain restricted by the
  resource-thread security filter. Servo's internal schemes (`data`, `blob`,
  `file`) are tracked separately and never reported as embedder-registered
  schemes; the navigation allowlist is an explicit fixed set plus the
  embedder-registered scheme snapshot taken at startup.
- Intercepted response status codes accept `100..=599` (synchronized with
  protocol response status validation), and reason phrases containing CR/LF
  are rejected. Protocol response status validation reports invalid codes via
  `servo_last_error` without panicking.
- Embedder controls and requests are single-consumption; callbacks cannot be
  invoked after `free`, and late/duplicate responses are rejected.

## 7. ABI, packaging, and versioning

- The C header is generated by `cbindgen` from `ffi/capi` and installed by
  `cargo cinstall` under `<prefix>/include/servo/servo_capi.h`, alongside the
  shared library and pkg-config metadata. The header is checked to compile as
  C11, C17, C++17, and Objective-C (on macOS).
- C ABI policy: exported symbols use the `servo_*` prefix and are not removed
  or given incompatible signatures within a major release; enum values and
  struct layouts are append-only. The package version (currently `0.9.0`) is
  the ABI version; embedders should match the header and shared library from
  the same build.
- `servo_capi.h` is generated, never hand-edited. `tests/capi/tests/c_api_coverage.rs`
  verifies every exported `servo_*` symbol is referenced by C tests and the
  contract matrix below; `tests/capi/build.rs` verifies header compilation for
  each language standard.
- `tests/capi/build.rs` builds the C API with the test-only `testbinding`
  feature to expose crash-injection helpers; production builds do not enable
  it.
- Platform sandbox support and fail-closed behavior are documented in
  `README.md` and `SANDBOX-BACKENDS.md`; threat-model assumptions are tracked in
  `THREAT-MODEL.json`.

## 8. C API vs Rust API parity matrix

| Area | Rust API (`components/servo`) | C API (`ffi/capi`) |
|---|---|---|
| Builder and lifecycle | `ServoBuilder`, `Servo::spin_event_loop`, `run_content_process` | `servo_builder_*`, `servo_spin_event_loop`, `servo_run_content_process`, `servo_free` |
| Options and preferences | `Opts`, `Preferences` | `servo_options_*`, `servo_preferences_*` |
| WebView lifecycle and navigation | `WebViewBuilder`, `WebView` methods | `servo_webview_builder_*`, `servo_webview_*` |
| Rendering | `SoftwareRenderingContext`, `WindowRenderingContext`, `OffscreenRenderingContext`, refresh drivers | `servo_rendering_context_*`, `servo_window_rendering_context_*`, `servo_refresh_driver_*` |
| Delegates and requests | `WebViewDelegate`, `ServoDelegate`, `PermissionRequest`, embedding controls | `ServoWebViewDelegate`, `ServoServoDelegate`, `servo_*_request_*`, `servo_embedder_control_*` |
| JavaScript | `WebView::evaluate_javascript`, `JSValue` | `servo_webview_evaluate_javascript`, `servo_js_value_*` |
| Input | `InputEvent` / `WebView::notify_input_event` | `servo_webview_notify_*` |
| User content | `UserContentManager`, `UserScript`, `UserStyleSheet` | `servo_user_content_manager_*`, `servo_user_script_*`, `servo_user_style_sheet_*` |
| Site data, network, memory | `SiteDataManager`, `NetworkManager`, memory reports | `servo_site_data_*`, `servo_network_*`, `servo_create_memory_report` |
| Protocols | `ProtocolRegistry`, `ProtocolHandler` | `servo_builder_add_protocol_handler`, `servo_protocol_*` |

## Appendix: exported C API inventory

This inventory is checked against the actual `#[unsafe(no_mangle)]` exports by
`tests/capi/tests/c_api_coverage.rs`; add new exports here and to the
generated header together.

### `ffi/capi/delegate.rs`

- `servo_navigation_request_url`
- `servo_navigation_request_allow`
- `servo_navigation_request_deny`
- `servo_navigation_request_free`
- `servo_allow_or_deny_request_allow`
- `servo_allow_or_deny_request_deny`
- `servo_allow_or_deny_request_free`
- `servo_permission_request_feature`
- `servo_permission_request_wake_lock_type`
- `servo_permission_request_requesting_origin`
- `servo_permission_request_local_network_message`
- `servo_permission_request_allow`
- `servo_permission_request_deny`
- `servo_permission_request_free`
- `servo_authentication_request_url`
- `servo_authentication_request_for_proxy`
- `servo_authentication_request_authenticate`
- `servo_authentication_request_cancel`
- `servo_authentication_request_free`
- `servo_bluetooth_device_selection_count`
- `servo_bluetooth_device_selection_address`
- `servo_bluetooth_device_selection_name`
- `servo_bluetooth_device_selection_pick`
- `servo_bluetooth_device_selection_cancel`
- `servo_bluetooth_device_selection_free`
- `servo_create_new_webview_request_free`
- `servo_create_new_webview_request_builder`
- `servo_embedder_control_kind`
- `servo_embedder_control_id`
- `servo_embedder_control_position`
- `servo_embedder_control_select_option_count`
- `servo_embedder_control_select_option_label`
- `servo_embedder_control_select_option_disabled`
- `servo_embedder_control_select_option_group`
- `servo_embedder_control_select_allow_multiple`
- `servo_embedder_control_select_selected_count`
- `servo_embedder_control_select_selected_index`
- `servo_embedder_control_select_set_selected`
- `servo_embedder_control_color_current`
- `servo_embedder_control_color_select`
- `servo_embedder_control_file_filter_count`
- `servo_embedder_control_file_filter_pattern`
- `servo_embedder_control_file_allow_multiple`
- `servo_embedder_control_file_select_directory`
- `servo_embedder_control_file_current_path_count`
- `servo_embedder_control_file_current_path`
- `servo_embedder_control_file_select_paths`
- `servo_embedder_control_input_method_type`
- `servo_embedder_control_input_method_text`
- `servo_embedder_control_input_method_insertion_point`
- `servo_embedder_control_input_method_multiline`
- `servo_embedder_control_input_method_allow_virtual_keyboard`
- `servo_embedder_control_simple_dialog_kind`
- `servo_embedder_control_simple_dialog_message`
- `servo_embedder_control_simple_dialog_current_value`
- `servo_embedder_control_simple_dialog_set_current_value`
- `servo_embedder_control_context_menu_item_count`
- `servo_embedder_control_context_menu_item_is_separator`
- `servo_embedder_control_context_menu_item_label`
- `servo_embedder_control_context_menu_item_enabled`
- `servo_embedder_control_context_menu_item_action`
- `servo_embedder_control_context_menu_select`
- `servo_embedder_control_tooltip_text`
- `servo_embedder_control_submit`
- `servo_embedder_control_dismiss`
- `servo_embedder_control_confirm`
- `servo_embedder_control_free`
- `servo_web_resource_load_url`
- `servo_web_resource_load_method`
- `servo_web_resource_load_destination`
- `servo_web_resource_load_referrer`
- `servo_web_resource_load_is_for_main_frame`
- `servo_web_resource_load_is_redirect`
- `servo_web_resource_load_header_count`
- `servo_web_resource_load_header_name`
- `servo_web_resource_load_header_value`
- `servo_web_resource_load_free`
- `servo_web_resource_response_create`
- `servo_web_resource_response_set_status_code`
- `servo_web_resource_response_set_status_message`
- `servo_web_resource_response_add_header`
- `servo_web_resource_response_free`
- `servo_web_resource_load_intercept`
- `servo_intercepted_web_resource_load_send_body_data`
- `servo_intercepted_web_resource_load_finish`
- `servo_intercepted_web_resource_load_cancel`
- `servo_intercepted_web_resource_load_free`
- `servo_accessibility_tree_update_tree_id`
- `servo_accessibility_tree_update_root`
- `servo_accessibility_tree_update_focus`
- `servo_accessibility_tree_update_node_count`
- `servo_accessibility_tree_update_node_id`
- `servo_accessibility_tree_update_node_role`
- `servo_accessibility_tree_update_node_label`
- `servo_accessibility_tree_update_node_bounds`
- `servo_accessibility_tree_update_node_is_hidden`
- `servo_memory_report_result_free`
- `servo_memory_report_result_entry_count`
- `servo_memory_report_result_entry_pid`
- `servo_memory_report_result_entry_is_main_process`
- `servo_memory_report_result_entry_kind`
- `servo_memory_report_result_entry_size`
- `servo_memory_report_result_entry_path`

### `ffi/capi/input.rs`

- `servo_webview_notify_mouse_move`
- `servo_webview_notify_mouse_button`
- `servo_webview_notify_wheel`
- `servo_webview_notify_keyboard`

### `ffi/capi/javascript.rs`

- `servo_js_value_kind`
- `servo_js_value_boolean`
- `servo_js_value_number`
- `servo_js_value_string`
- `servo_js_value_length`
- `servo_js_value_array_item`
- `servo_js_value_object_visit`
- `servo_js_value_object_key`
- `servo_js_value_object_value`

### `ffi/capi/lib.rs`

- `servo_last_error`
- `servo_clear_last_error`
- `servo_string_free`
- `servo_builder_create`
- `servo_builder_set_preferences`
- `servo_builder_set_options`
- `servo_builder_set_event_loop_waker`
- `servo_builder_add_protocol_handler`
- `servo_builder_build`
- `servo_builder_free`

### `ffi/capi/managers.rs`

- `servo_user_content_manager_create`
- `servo_user_content_manager_free`
- `servo_user_script_create`
- `servo_user_script_free`
- `servo_user_style_sheet_create`
- `servo_user_style_sheet_free`
- `servo_user_content_manager_add_script`
- `servo_user_content_manager_remove_script`
- `servo_user_content_manager_add_style_sheet`
- `servo_user_content_manager_remove_style_sheet`
- `servo_string_list_count`
- `servo_string_list_get`
- `servo_string_list_free`
- `servo_site_data_list`
- `servo_site_data_listing_site_count`
- `servo_site_data_listing_site_name`
- `servo_site_data_listing_site_storage_types`
- `servo_site_data_listing_failure_count`
- `servo_site_data_listing_failure_storage_type`
- `servo_site_data_listing_failure_profile`
- `servo_site_data_listing_failure_error`
- `servo_site_data_listing_free`
- `servo_site_data_clear`
- `servo_site_data_clear_cookies`
- `servo_site_data_clear_cookies_async`
- `servo_site_data_clear_session_cookies_async`
- `servo_site_data_cookies_for_url`
- `servo_site_data_set_cookie`
- `servo_network_set_online_state`
- `servo_network_cache_entries`
- `servo_network_clear_cache`
- `servo_network_store_http_cache_to_disk`
- `servo_create_memory_report`

### `ffi/capi/options.rs`

- `servo_options_create`
- `servo_options_enable_time_profiling_to_file`
- `servo_options_set_time_profiler_trace_path`
- `servo_options_enable_time_profiling_to_stdout`
- `servo_options_set_hard_fail`
- `servo_options_set_multiprocess`
- `servo_options_set_force_ipc`
- `servo_options_set_background_hang_monitor`
- `servo_options_set_sandbox`
- `servo_options_set_ignore_certificate_errors`
- `servo_options_set_unminify_js`
- `servo_options_set_unminify_css`
- `servo_options_set_certificate_path`
- `servo_options_set_local_script_source`
- `servo_options_set_host_file`
- `servo_options_set_unminification_output_directory`
- `servo_options_set_shaders_path`
- `servo_options_set_storage_dir`
- `servo_options_set_cache_dir`
- `servo_options_set_random_pipeline_closure_probability`
- `servo_options_set_random_pipeline_closure_seed`
- `servo_options_set_debug_option`
- `servo_options_free`

### `ffi/capi/preferences.rs`

- `servo_preferences_create`
- `servo_preferences_free`
- `servo_preferences_set_bool`
- `servo_preferences_get_bool`
- `servo_preferences_set_string`
- `servo_preferences_get_string`
- `servo_preferences_set_i64`
- `servo_preferences_get_i64`
- `servo_preferences_set_u64`
- `servo_preferences_get_u64`
- `servo_preferences_set_f64`
- `servo_preferences_get_f64`
- `servo_preferences_set_f64_array`
- `servo_preferences_get_f64_array`

### `ffi/capi/protocol.rs`

- `servo_protocol_request_url`
- `servo_protocol_request_method`
- `servo_protocol_response_set_status`
- `servo_protocol_response_add_header`
- `servo_protocol_response_set_body`

### `ffi/capi/refresh_driver.rs`

- `servo_refresh_driver_create`
- `servo_refresh_driver_start_frame`
- `servo_refresh_driver_free`

### `ffi/capi/rendering_context.rs`

- `servo_rendering_context_create_software`
- `servo_rendering_context_create_software_with_refresh_driver`
- `servo_rendering_context_free`

### `ffi/capi/servo.rs`

- `servo_free`
- `servo_spin_event_loop`
- `servo_run_content_process`
- `servo_setup_logging`

### `ffi/capi/servo_delegate.rs`

- `servo_set_delegate`

### `ffi/capi/webview.rs`

- `servo_webview_builder_create`
- `servo_webview_builder_set_url`
- `servo_webview_builder_set_delegate`
- `servo_webview_builder_set_hidpi_scale_factor`
- `servo_webview_builder_set_private`
- `servo_webview_builder_set_user_content_manager`
- `servo_webview_builder_build`
- `servo_webview_builder_free`
- `servo_webview_paint`
- `servo_webview_set_hidpi_scale_factor`
- `servo_webview_get_hidpi_scale_factor`
- `servo_webview_resize`
- `servo_webview_load`
- `servo_webview_take_screenshot`
- `servo_webview_evaluate_javascript`
- `servo_webview_free`

### `ffi/capi/webview_methods.rs`

- `servo_webview_load_status`
- `servo_webview_url`
- `servo_webview_page_title`
- `servo_webview_status_text`
- `servo_webview_get_size`
- `servo_webview_is_focused`
- `servo_webview_set_focused`
- `servo_webview_is_animating`
- `servo_webview_reload`
- `servo_webview_can_go_back`
- `servo_webview_can_go_forward`
- `servo_webview_go_back`
- `servo_webview_go_forward`
- `servo_webview_show`
- `servo_webview_hide`
- `servo_webview_notify_theme_change`
- `servo_webview_set_page_zoom`
- `servo_webview_page_zoom`
- `servo_webview_adjust_pinch_zoom`
- `servo_webview_pinch_zoom`
- `servo_webview_device_pixels_per_css_pixel`
- `servo_webview_exit_fullscreen`
- `servo_webview_clear_session_history`
- `servo_webview_notify_scroll_event`
- `servo_webview_notify_media_session_action`
- `servo_webview_set_accessibility_active`
- `servo_webview_accessibility_tree_id`
- `servo_forward_accessibility_action`
- `servo_webview_favicon_size`
- `servo_webview_favicon_format`
- `servo_webview_copy_favicon`

### `ffi/capi/window_rendering.rs`

- `servo_window_rendering_context_create`
- `servo_window_rendering_context_create_with_refresh_driver`
- `servo_window_rendering_context_free`
- `servo_window_rendering_context_as_rendering_context`
- `servo_window_rendering_context_take_window`
- `servo_window_rendering_context_set_window`
- `servo_window_rendering_context_create_offscreen`
