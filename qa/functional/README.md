# Secro functional page tests

Small functional page suite: one self-contained page per engine/web feature.
Each page both executes (DOM/JS assertions written into `window.__qa`) and
renders (a screenshot is compared against a per-platform golden image).
Pages never touch the external network: the harness serves them through
`WebViewDelegate::load_web_resource` interception. Loopback requests
(`127.0.0.1`, `localhost`, `::1`) are deliberately not intercepted so that
`lna_listener` / p05 exercise the real local-network permission policy.

## Layout

```
qa/functional/
  manifest.json                 # page list, URL, prefs, steps, golden flags
  pages/common/qa.js            # page-side helpers, served as /__qa/qa.js
  pages/<slug>/index.html       # one page = one feature test
  pages/<slug>/...              # optional assets (worker.js, json, svg, png)
  goldens/<os>-<arch>/<slug>.png
```

The Rust harness lives in `components/servo/tests/functional_pages.rs`.

## Running

```sh
cargo test -p servo --test functional_pages -- --nocapture
```

The parent test spawns one child process per page (`SECRO_QA_CHILD_PAGE=<slug>`)
because Servo options and preferences are process-global. Each child prints a
single `PASS <slug> (...)`, `SKIP <slug> (...): <reason>`, or
`FAIL <slug> (...): <reason>` line; the parent requires a matching libtest
`1 passed` summary line and rejects a missing/duplicate status line.

Filter one page while iterating:

```sh
SECRO_QA_PAGE=c08-forms-input cargo test -p servo --test functional_pages -- --nocapture
```

Goldens are platform-specific because font rasterisation differs across
platforms. A missing golden for the current platform is reported as `SKIP`
(and does not fail the pixel-comparison step); create/refresh them with:

```sh
SECRO_QA_UPDATE_GOLDENS=1 cargo test -p servo --test functional_pages
```

`SECRO_QA_UPDATE_GOLDENS` is truthy only for `1`, `true`, `yes`, or `on`
(case-insensitive); `SECRO_QA_UPDATE_GOLDENS=0` does not rewrite goldens.

When a page fails, artifacts are written under the system temp directory in
`secro-functional-artifacts/<slug>/`: `failure.log` and `actual.png` (when a
screenshot was captured). Golden mismatches also write `expected.png` and
`diff.png`.

## Page contract

- Load `<script src="/__qa/qa.js"></script>` first.
- Use `qa.check(name, ok, got, expected)`, `qa.eq(name, got, expected)`,
  `qa.eqRect(name, selector, [left, top, width, height], tolerance = 1)`, and
  `qa.rect(selector)` (returns rounded `[left, top, width, height]` or `null`).
- `qa.section()` returns an independent check collector with the same
  `check`/`eq`/`rect`/`eqRect` methods plus `finish()`. Assign it to
  `window.__qa.<name>` and call `section.finish()` so the matching `wait` step
  can collect it after an interaction.
- `qa.sleep(milliseconds)` resolves after a `setTimeout`; `qa.raf()` resolves
  after two `requestAnimationFrame` callbacks.
- End with `qa.finishPage()` (adds a `no-js-errors` check from
  `window.__qa.errors` and sets `done`) or `qa.skip("reason")` for
  feature-gated pages (for example WebGL when no context is available in the
  headless software renderer). A skipped page is reported as `SKIP` only when
  no other check or harness failure occurred.
- Pages must be deterministic: default viewport 800x600 (overridable per
  page), no wall-clock randomness, paused/fixed animations, no external
  resources, and no network.
- Interaction steps live in `manifest.json` (`click`, `type`, `resize`,
  `wait`). A `click` requires the element's center to be inside the viewport,
  have a non-zero box, and be the topmost hit-tested element at that point.
  Input events reported as `DispatchFailed` are harness failures.

## Manifest options

- `url`: page URL (default `https://qa.test/<slug>/index.html`). The request
  path is resolved under `qa/functional/pages/` (the host is ignored; include
  the slug directory in the path). Use multiple hosts such as
  `alpha.test`/`beta.test` for cross-site tests.
- `viewport`: optional `[width, height]` override for this page (falls back to
  the manifest top-level `viewport`, default `[800, 600]`). The `resize` step
  changes the viewport in the middle of a run.
- `timeout_ms`: page-level timeout in ms for initial load, reload, and private
  view completion (default 20000). `wait` steps have their own `timeout_ms`
  (default 5000).
- `prefs`: Servo preferences applied through the fallible
  `Preferences::try_set_value`; unknown names or values of the wrong type fail
  the page instead of panicking. JSON integers are accepted for float prefs.
- `steps`: interaction steps executed after the initial page checks:
  - `{"action": "click", "selector": "#id"}`;
  - `{"action": "type", "text": "..."}`;
  - `{"action": "resize", "width": 500, "height": 600}`;
  - `{"action": "wait", "expression": "...", "checks": "<section>",
    "timeout_ms": 5000}` polls `expression` until truthy, then collects checks
    from `window.__qa.<checks>` when given.
- `response_headers`: object mapping exact request URL paths (leading `/`,
  query string and host ignored) to `{ "Header-Name": "value" }` objects.
  Headers are inserted into intercepted `WebResourceResponse` headers
  (including synthetic `/__qa/qa.js`, `/__qa/config.json`, and static files),
  replacing same-name headers. Not applied to loopback requests, because those
  are not intercepted. Example: p03 sets `Permissions-Policy` on its document.
- `reload`: reload the page and wait for `window.__qa.generation === 2` and
  `window.__qa.done`.
- `private_isolation`: after the main page, open a private WebView with
  `?mode=private` and run its checks. It still runs when the main view had
  failures (unless the page itself was skipped); a skipped private page is a
  failure because isolation was not verified. Private-view console errors honor
  `allow_console_errors`, and crashes are reported.
- `offline`: call `NetworkManager::set_online_state(false)` before loading.
- `lna_listener`: start a loopback TCP listener; its port is exposed to the
  page via `/__qa/config.json` (`{"lna_port": <port>}`) and the harness asserts
  after both main and private views that no connection reached it.
- `expect_lna_prompt`: assert that the embedder received at least one
  local-network permission request for the main page (other permission prompts
  do not count; the harness denies all prompts).
- `allow_console_errors`: do not fail on console error messages (used by pages
  that intentionally trigger a blocked request).
- `golden`: compare the final screenshot with the platform golden if present.
- `golden_channel_tolerance` (default 12, allowed 0..=255) and
  `golden_max_diff_ratio` (default 0.001, allowed 0.0..=1.0): per-page pixel
  comparison thresholds.

## Synthetic routes

- `/__qa/qa.js` -> `pages/common/qa.js`
- `/__qa/config.json` -> `{"lna_port": <port-or-0>}`
- `/favicon.ico` -> 204 No Content
- Any other path -> file under `pages/` (host ignored); content type by
  extension (`html`, `js`, `css`, `json`, `svg`, `png`, `jpg`/`jpeg`, `webp`,
  `wasm`, `txt`).
- Loopback hosts are forwarded to the real network stack instead of being
  intercepted.

## Result protocol

- `PASS`: all checks passed; optional warning text (for example `golden
  updated: ...`) is printed after the status line.
- `SKIP`: `qa.skip(...)` reason or missing platform golden.
- `FAIL`: any failed check, `no-js-errors`/`post-interaction-js-errors`,
  console error (unless `allow_console_errors`), WebView crash, timeout,
  missing expected local-network prompt, input dispatch failure, invalid click
  target, or a connection reaching the LNA listener.
