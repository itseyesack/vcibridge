#!/usr/bin/env bash
# Build the J2534 core (libvcibridge.so) for Android (T-061).
#
#   scripts/build_android.sh            # release, arm64-v8a + x86_64 (emulator)
#   scripts/build_android.sh --debug
#   scripts/build_android.sh --out DIR  # e.g. android/app/src/main/jniLibs (the Gradle build does this)
#   scripts/build_android.sh --package passthru-client --features c-api --out DIR   # libpassthru.so
#
# Output: dist/android/jniLibs/<abi>/libvcibridge.so (or DIR/<abi>/...), the
# layout Gradle expects for an app's jniLibs. Needs cargo-ndk (`cargo install cargo-ndk`)
# and an NDK under $ANDROID_HOME/ndk (default ~/Library/Android/sdk). The
# Rust targets come from rust-toolchain.toml.
#
# API 26 is the provisional minSdk (docs/ANDROID_PASSTHRU.md, open question 3).
set -euo pipefail
cd "$(dirname "$0")/.."

: "${ANDROID_HOME:=$HOME/Library/Android/sdk}"
export ANDROID_HOME
# Android Studio's Gradle doesn't get the login shell's PATH.
export PATH="$HOME/.cargo/bin:$PATH"
PLATFORM=26
PROFILE=(--release)
OUT=dist/android/jniLibs
PACKAGE=vcibridge
FEATURES=()
while [ $# -gt 0 ]; do
  case "$1" in
    --debug) PROFILE=() ;;
    --out) OUT="$2"; shift ;;
    --package) PACKAGE="$2"; shift ;;
    --features) FEATURES=(--features "$2"); shift ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

command -v cargo-ndk >/dev/null || { echo "cargo-ndk missing: cargo install cargo-ndk" >&2; exit 1; }

cargo ndk -t arm64-v8a -t x86_64 --platform "$PLATFORM" -o "$OUT" \
  build "${PROFILE[@]+"${PROFILE[@]}"}" -p "$PACKAGE" "${FEATURES[@]+"${FEATURES[@]}"}" --lib

for so in "$OUT"/*/*.so; do
  echo "$so: $(file -b "$so" | cut -d, -f1-2), $(du -h "$so" | cut -f1)"
done
