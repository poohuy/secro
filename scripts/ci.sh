#!/bin/sh
# Secro continuous integration gates.
#
# Mirrors .github/workflows/ci.yml. Servo options are process-global, so tests
# that create a Servo instance must run one per process: the C API suites are
# split into one test binary per file, components/servo/tests/multiprocess.rs
# uses a custom single-process harness, and `.config/nextest.toml` configures
# `cargo nextest` for local runs of tests that create a Servo instance. The
# slow Linux-only fuzz and sanitizer jobs are opt-in locally via
# SECRO_RUN_FUZZ=1 and SECRO_RUN_SANITIZERS=1.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"

run() {
    printf '\n==> %s\n' "$*"
    "$@"
}

skip() {
    printf '\n==> skipping %s\n' "$*"
}

run_exact_webview_test() {
    name=$1
    printf '\n==> cargo test --locked -p servo --test webview %s -- --exact --nocapture\n' "$name"
    output=$(cargo test --locked -p servo --test webview "$name" -- --exact --nocapture 2>&1) || {
        printf '%s\n' "$output"
        return 1
    }
    printf '%s\n' "$output"
    if ! printf '%s\n' "$output" | grep -q 'test result: ok\. 1 passed; 0 failed'; then
        printf 'Expected exactly one test to run: %s\n' "$name" >&2
        return 1
    fi
}

run_surfman_cgl_tests() {
    printf '\n==> cargo test --locked --manifest-path third_party/surfman/Cargo.toml --lib cgl::device::tests -- --nocapture\n'
    output=$(cargo test --locked --manifest-path third_party/surfman/Cargo.toml --lib cgl::device::tests -- --nocapture 2>&1) || {
        printf '%s\n' "$output"
        return 1
    }
    printf '%s\n' "$output"
    if ! printf '%s\n' "$output" | grep -q 'test result: ok\. [1-9][0-9]* passed; 0 failed;'; then
        printf 'Expected at least one Surfman CGL device test to run\n' >&2
        return 1
    fi
}

run cargo check --locked -p servo -p servo-capi
run cargo check --locked -p servo-webxr --features glwindow,headless
run cargo test --locked -p servo-sandbox -- --nocapture
run cargo test --locked -p servo-paint-api --lib -- --nocapture
if [ "$(uname -s)" = "Darwin" ]; then
    run_surfman_cgl_tests
else
    skip "Surfman CGL device unit tests (macOS only)"
fi
run_exact_webview_test test_callbacks_capturing_last_webview_handle_do_not_reborrow
run_exact_webview_test test_shared_rendering_context_screenshot_cancelled_on_webview_drop
run_exact_webview_test test_completed_screenshot_batch_skips_callback_for_destroyed_webview
run_exact_webview_test test_cancel_pending_async_callbacks_prevents_cookie_js_and_screenshot_delivery
run cargo test --locked -p servo --test functional_pages -- --nocapture
run cargo test --locked -p servo --test crash -- --nocapture
if command -v cargo-cinstall >/dev/null 2>&1; then
    run cargo test --locked -p servo-capi-tests -- --nocapture
else
    skip "C API tests (cargo-cinstall/cargo-c is required)"
fi

if [ "${SECRO_SKIP_MULTIPROCESS:-0}" != "1" ]; then
    run cargo test --locked -p servo --test multiprocess -- --nocapture
fi

# The reference shell needs a window server. macOS runs the packaged .app
# smoke; Linux uses Xvfb in CI and needs DISPLAY or WAYLAND_DISPLAY here.
case "$(uname -s)" in
    Darwin)
        run sh scripts/package-macos-app.sh
        ;;
    *)
        if [ -n "${DISPLAY:-}" ] || [ -n "${WAYLAND_DISPLAY:-}" ]; then
            run cargo run --locked -p reference-shell -- --smoke
        else
            skip "reference shell smoke (no display available)"
        fi
        ;;
esac

if [ "${SECRO_RUN_FUZZ:-0}" = "1" ]; then
    if command -v clang >/dev/null 2>&1 && command -v cargo-cinstall >/dev/null 2>&1; then
        SECRO_FUZZ_SECONDS=${SECRO_FUZZ_SECONDS:-30}
        export SECRO_FUZZ_SECONDS
        run sh scripts/fuzz-capi.sh
    else
        skip "C API fuzzing (clang and cargo-c are required)"
    fi
else
    skip "C API fuzzing (set SECRO_RUN_FUZZ=1 to enable)"
fi

if [ "${SECRO_RUN_SANITIZERS:-0}" = "1" ]; then
    CC_BIN=${CC:-clang}
    CXX_BIN=${CXX:-clang++}
    if [ "$(uname -s)" = "Linux" ] &&
        command -v rustup >/dev/null 2>&1 &&
        command -v cargo-cinstall >/dev/null 2>&1 &&
        command -v "$CC_BIN" >/dev/null 2>&1 &&
        command -v "$CXX_BIN" >/dev/null 2>&1 &&
        rustup component list --toolchain nightly --installed 2>/dev/null | grep -q 'rust-src'; then
        TARGET=$(rustc +nightly -vV | awk '/^host:/ { print $2 }')
        CFLAGS="-fsanitize=address,undefined -fno-sanitize-recover=all -fno-omit-frame-pointer -g"
        CXXFLAGS="$CFLAGS"
        RUSTFLAGS="-Zsanitizer=address -C link-arg=-fsanitize=undefined"
        UBSAN_OPTIONS="halt_on_error=1:print_stacktrace=1"
        CC=$CC_BIN
        CXX=$CXX_BIN
        export CFLAGS CXXFLAGS RUSTFLAGS UBSAN_OPTIONS CC CXX
        run cargo +nightly test -Zbuild-std --locked --target "$TARGET" \
            -p servo-capi-tests --test c_contract_tests --test c_delegate_contract_tests \
            -- --nocapture
    else
        skip "ASan/UBSan C API contract tests (Linux with nightly, rust-src, cargo-c, and clang/clang++ are required)"
    fi
else
    skip "ASan/UBSan C API contract tests (set SECRO_RUN_SANITIZERS=1 to enable)"
fi
