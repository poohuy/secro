#!/bin/sh
# Build and run the libFuzzer harness for the stateless C API boundary.
#
# Requires clang with libFuzzer support and cargo-c. Uses a separate cinstall
# output directory so it never disturbs test builds. Set SECRO_FUZZ_SECONDS to
# bound runtime (default 30 seconds).
#
# SanitizerCoverage and ASan/UBSan instrument the C harness compiled below;
# libservo_capi is built normally (the ASan/UBSan CI job instruments the Rust
# library and C test units instead).
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"

TARGET=$(rustc -vV | awk '/^host:/ { print $2 }')
OUT="$ROOT/target/capi-fuzz-install"
FUZZ_BIN="$ROOT/target/c_api_boundary_fuzz"

cargo cinstall --locked -p servo-capi \
    --target "$TARGET" \
    --profile medium \
    --library-type cdylib \
    --target-dir "$ROOT/target/cinstall" \
    --destdir "$OUT" \
    --prefix / \
    --meson-paths

CLANG=${CLANG:-clang}
"$CLANG" -fsanitize=fuzzer,address,undefined -g -O1 \
    -I"$OUT/include" \
    "$ROOT/fuzz/c_api_boundary_fuzz.c" \
    -L"$OUT/lib" -lservo_capi \
    -Wl,-rpath,"$OUT/lib" \
    -o "$FUZZ_BIN"

exec "$FUZZ_BIN" \
    -max_total_time="${SECRO_FUZZ_SECONDS:-30}" \
    -rss_limit_mb=4096 \
    "$@"
