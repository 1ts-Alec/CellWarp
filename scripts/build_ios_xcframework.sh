#!/usr/bin/env bash
# Build CellWarpFFI.xcframework (device + Apple-silicon simulator) for PrismPlay.
#
#   scripts/build_ios_xcframework.sh [OUTPUT_DIR]     (default: ./dist)
#
# Needs macOS with Xcode and rustup targets aarch64-apple-ios and
# aarch64-apple-ios-sim. Only the cellwarp-ffi crate (and its client-side
# dependencies) is compiled. Set CELLWARP_KEEP_TARGET=1 to keep the cargo build
# directory for faster rebuilds; by default it is deleted afterwards because it
# is ~1-2 GB.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$(mkdir -p "${1:-$ROOT_DIR/dist}" && cd "${1:-$ROOT_DIR/dist}" && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target-ios}"
TARGETS=(aarch64-apple-ios aarch64-apple-ios-sim)
FRAMEWORK="$OUT_DIR/CellWarpFFI.xcframework"
# libopus (audiopus_sys) is built with CMake; its cmake_minimum_required
# predates 3.5, which CMake 4 rejects without this.
export CMAKE_POLICY_VERSION_MINIMUM="${CMAKE_POLICY_VERSION_MINIMUM:-3.5}"
command -v cmake >/dev/null || { echo "error: cmake missing (brew install cmake)" >&2; exit 1; }

[[ "$(uname)" == Darwin ]] || { echo "error: run this on macOS" >&2; exit 1; }
command -v xcodebuild >/dev/null || { echo "error: Xcode command line tools missing" >&2; exit 1; }
for t in "${TARGETS[@]}"; do
    rustup target list --installed | grep -qx "$t" || {
        echo "error: missing rust target $t (rustup target add $t)" >&2; exit 1; }
done

export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-17.0}"
for t in "${TARGETS[@]}"; do
    echo "==> cargo build cellwarp-ffi ($t)"
    cargo rustc --manifest-path "$ROOT_DIR/Cargo.toml" -p cellwarp-ffi --lib \
        --release --target "$t" --target-dir "$TARGET_DIR" --crate-type staticlib
done

STAGE="$(mktemp -d)"
trap 'rm -r -- "$STAGE"' EXIT
mkdir -p "$STAGE/include"
cp "$ROOT_DIR/crates/cellwarp-ffi/include/cellwarp_ffi.h" \
   "$ROOT_DIR/crates/cellwarp-ffi/include/module.modulemap" "$STAGE/include/"

args=()
for t in "${TARGETS[@]}"; do
    lib="$TARGET_DIR/$t/release/libcellwarp_ffi.a"
    strip -S -x -o "$STAGE/libcellwarp_ffi-$t.a" "$lib" 2>/dev/null || cp "$lib" "$STAGE/libcellwarp_ffi-$t.a"
    args+=(-library "$STAGE/libcellwarp_ffi-$t.a" -headers "$STAGE/include")
done

if [[ -d "$FRAMEWORK" ]]; then rm -r -- "$FRAMEWORK"; fi
xcodebuild -create-xcframework "${args[@]}" -output "$FRAMEWORK" >/dev/null
echo "==> $FRAMEWORK ($(du -sh "$FRAMEWORK" | cut -f1))"

if [[ "${CELLWARP_KEEP_TARGET:-0}" != 1 && -d "$TARGET_DIR" && "$TARGET_DIR" == "$ROOT_DIR/target-ios" ]]; then
    rm -r -- "$TARGET_DIR"
    echo "==> removed build directory (set CELLWARP_KEEP_TARGET=1 to keep it)"
fi
