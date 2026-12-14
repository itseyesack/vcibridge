#!/bin/sh
# Build the Windows packages in dist/ from the Mac (project T-054):
#
#   dist/VCI-Bridge-<v>-x64.msi      64-bit Windows (x64 + 32-bit WOW64 DLL for DAS/Xentry)
#   dist/VCI-Bridge-<v>-x86.msi      32-bit Windows
#   dist/VCI-Bridge-<v>-windows.zip  x64/ + x86/ + install scripts, for
#                                    scripts/windows_install.ps1 -Restore-able installs
#
#   scripts/package_windows.sh
#
# Needs the mingw cross toolchains (rust-toolchain.toml targets) and wixl
# (brew install msitools). The MSIs register the "VCI Bridge" J2534
# entry; windows_install.ps1 (the tested path) also retires an old Autel
# install and can restore it.
set -eu
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
STAGE=dist/windows   # the .wxs files read their sources from here

for t in x86_64 i686; do
    cargo build --release --target "$t-pc-windows-gnu" -p vcibridge --lib --bin vcibridge-manager --bin vcibridge-probe
    cargo build --release --target "$t-pc-windows-gnu" -p vcibridge-tray
done

for pair in x64:x86_64 x86:i686; do
    arch=${pair%%:*}
    out="target/${pair##*:}-pc-windows-gnu/release"
    mkdir -p "$STAGE/$arch"
    for f in vcibridge.dll vcibridge-manager.exe vcibridge-probe.exe vcibridge-tray.exe; do
        cp "$out/$f" "$STAGE/$arch/$f"
    done
done
cp scripts/windows-install.md "$STAGE/windows-install.md"

for arch in x64 x86; do
    wixl -a "$arch" -D Version="$VERSION.0" -o "dist/VCI-Bridge-$VERSION-$arch.msi" "scripts/vcibridge-$arch.wxs"
done

ZIP="$PWD/dist/VCI-Bridge-$VERSION-windows.zip"
rm -f "$ZIP"
tmp=$(mktemp -d)
mkdir -p "$tmp/VCI-Bridge-$VERSION"
for arch in x64 x86; do
    mkdir -p "$tmp/VCI-Bridge-$VERSION/$arch"
    cp "$STAGE/$arch"/vcibridge* "$tmp/VCI-Bridge-$VERSION/$arch/"
done
cp scripts/install-driver.ps1 scripts/windows_install.ps1 scripts/windows-install.md "$tmp/VCI-Bridge-$VERSION/"
(cd "$tmp" && zip -qr "$ZIP" "VCI-Bridge-$VERSION")
rm -rf "$tmp"
ls -la dist/VCI-Bridge-"$VERSION"-*
