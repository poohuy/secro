#!/bin/sh
# Build a minimal macOS .app bundle for the reference shell and smoke-test it.
#
# This exercises packaged content-process launch: the bundled executable must
# honor `--content-process <token>` itself (re-exec of current_exe) while
# production defaults keep multiprocess + Seatbelt sandbox enabled.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"

# Build and locate the executable reported by cargo so CARGO_TARGET_DIR and
# CARGO_BUILD_TARGET are honoured instead of hardcoding target/debug.
MANIFEST=$(mktemp)
trap 'rm -f "$MANIFEST"' EXIT
cargo build --locked -p reference-shell --message-format=json >"$MANIFEST"
EXECUTABLE=$(sed -n 's/.*"executable":"\([^"]*reference-shell[^"]*\)".*/\1/p' "$MANIFEST" | tail -n 1)
rm -f "$MANIFEST"
trap - EXIT
if [ -z "$EXECUTABLE" ] || [ ! -x "$EXECUTABLE" ]; then
    echo "package-macos-app.sh: cargo did not report a reference-shell executable" >&2
    exit 1
fi

VERSION=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\([^"]*\)".*/\1/p' Cargo.toml | head -n 1)
if [ -z "$VERSION" ]; then
    echo "package-macos-app.sh: failed to read the workspace version from Cargo.toml" >&2
    exit 1
fi

# Ask Cargo for the resolved target directory so custom CARGO_TARGET_DIR,
# --target-dir and [build] target-dir configurations are honoured.
TARGET_DIR=$(cargo metadata --locked --format-version 1 --no-deps |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -n 1)
if [ -z "$TARGET_DIR" ]; then
    echo "package-macos-app.sh: cargo metadata did not report target_directory" >&2
    exit 1
fi

APP="$TARGET_DIR/reference-shell.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$EXECUTABLE" "$APP/Contents/MacOS/reference-shell"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Secro Reference Shell</string>
    <key>CFBundleDisplayName</key>
    <string>Secro Reference Shell</string>
    <key>CFBundleIdentifier</key>
    <string>org.secro.reference-shell</string>
    <key>CFBundleExecutable</key>
    <string>reference-shell</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST

# Ad-hoc sign for local bundle validation; distribution builds must use the
# embedder's Developer ID certificate and the intended hardened-runtime policy.
# Signing or verification failures abort the script instead of being ignored.
if command -v codesign >/dev/null 2>&1; then
    codesign --force --sign - "$APP/Contents/MacOS/reference-shell"
    codesign --verify --strict "$APP/Contents/MacOS/reference-shell"
else
    echo "package-macos-app.sh: warning: codesign is unavailable; skipping ad-hoc signing" >&2
fi

"$APP/Contents/MacOS/reference-shell" --smoke
