#!/bin/sh
# Build "VCI Bridge.app" and a zip of it in dist/ (project T-054).
#
#   scripts/package_macos.sh [--target <rust-triple>]
#
# The app is a menu-bar app (LSUIElement: no Dock icon) whose executable is
# the tray (vcibridge-tray). The tray starts the manager next to it
# (Contents/MacOS/vcibridge-manager --no-tray). The J2534 dylib goes in
# Contents/Frameworks for applications that load it. Ad-hoc signed, so the
# Bluetooth permission (NSBluetoothAlwaysUsageDescription) sticks to the app;
# not notarized (Gatekeeper: right-click > Open the first time).
set -eu
cd "$(dirname "$0")/.."

TARGET=""
while [ $# -gt 0 ]; do
    case "$1" in
        --target) TARGET="$2"; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

if [ -n "$TARGET" ]; then
    case "$TARGET" in
        aarch64-apple-darwin) ARCH="arm64" ;;
        x86_64-apple-darwin)  ARCH="x86_64" ;;
        *) ARCH="${TARGET%%-*}" ;;
    esac
    REL_DIR="target/$TARGET/release"
    cargo build --release --target "$TARGET" -p vcibridge --lib --bin vcibridge-manager --bin vcibridge-probe
    cargo build --release --target "$TARGET" -p vcibridge-tray
else
    ARCH="$(uname -m)"
    REL_DIR="target/release"
    cargo build --release -p vcibridge --lib --bin vcibridge-manager --bin vcibridge-probe
    cargo build --release -p vcibridge-tray
fi

APP="dist/VCI Bridge.app"
ZIP="dist/VCI-Bridge-$VERSION-macos-$ARCH.zip"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks"
cp "$REL_DIR/vcibridge-tray" "$REL_DIR/vcibridge-manager" "$REL_DIR/vcibridge-probe" "$APP/Contents/MacOS/"
cp "$REL_DIR/libvcibridge.dylib" "$APP/Contents/Frameworks/"
cp scripts/VCIBridge.icns "$APP/Contents/Resources/"

cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>vcibridge-tray</string>
    <key>CFBundleIdentifier</key>
    <string>com.vcibridge.tray</string>
    <key>CFBundleName</key>
    <string>VCI Bridge</string>
    <key>CFBundleDisplayName</key>
    <string>VCI Bridge</string>
    <key>CFBundleIconFile</key>
    <string>VCIBridge</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSBluetoothAlwaysUsageDescription</key>
    <string>VCI Bridge connects to your vehicle diagnostic adapter (VCI) over Bluetooth.</string>
</dict>
</plist>
EOF
plutil -lint "$APP/Contents/Info.plist" >/dev/null

# Inside out: nested code first, then the bundle.
for f in "$APP"/Contents/Frameworks/* "$APP"/Contents/MacOS/vcibridge-manager "$APP"/Contents/MacOS/vcibridge-probe; do
    codesign --force --sign - --timestamp=none "$f"
done
codesign --force --sign - --timestamp=none "$APP"
codesign --verify --strict --deep "$APP"

rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"
echo "built $APP ($VERSION) and $ZIP"
