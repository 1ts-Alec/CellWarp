#!/usr/bin/env bash
# Generate Tier A deterministic ground-truth video fixtures using GStreamer.
# Usage: ./scripts/gen-fixtures.sh [--force] [--out-dir benchmarks/fixtures]
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${ROOT_DIR}/benchmarks/fixtures"
FORCE=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --force)
            FORCE=1
            shift
            ;;
        --out-dir)
            OUT_DIR="$2"
            shift 2
            ;;
        *)
            echo "usage: $0 [--force] [--out-dir <dir>]" >&2
            exit 2
            ;;
    esac
done

mkdir -p "$OUT_DIR"

# 1280x720 @ 60 fps, 20 seconds = 1200 frames.
CAPS="video/x-raw,width=1280,height=720,framerate=60/1,format=I420"
ENC="x264enc speed-preset=ultrafast bitrate=8000 key-int-max=60 bframes=0 ! video/x-h264,profile=baseline"

generate() {
    local name="$1"
    local pipeline="$2"
    local target="${OUT_DIR}/${name}.mkv"
    if [[ -s "$target" && "$FORCE" -eq 0 ]]; then
        echo "==> skipping existing ${target}"
        return 0
    fi
    local tmp="${target}.tmp"
    rm -f "$tmp"
    echo "==> generating ${target}..."
    # shellcheck disable=SC2086
    gst-launch-1.0 -q -e ${pipeline} ! matroskamux ! filesink location="${tmp}"
    mv "$tmp" "$target"
}

# 1. pan-linear: deterministic 6 px/frame horizontal scroll across rich zone-plate pattern.
generate "pan-linear" \
    "videotestsrc pattern=zone-plate kx=16 ky=16 kx2=8 ky2=8 horizontal-speed=6 num-buffers=1200 ! ${CAPS} ! ${ENC}"

# 2. pan-hud: moving background at 6 px/frame + static corner HUD + bottom subtitle strip.
generate "pan-hud" \
    "videotestsrc pattern=zone-plate kx=16 ky=16 kx2=8 ky2=8 horizontal-speed=6 num-buffers=1200 ! ${CAPS} ! textoverlay text=\"HP 100 | AMMO 30/90 | 60 FPS\" valignment=top halignment=left font-desc=\"Sans Bold 22\" shaded-background=true ! textoverlay text=\"[Subtitles] Maintaining heading 270 toward sector four.\" valignment=bottom halignment=center font-desc=\"Sans Bold 20\" shaded-background=true ! ${ENC}"

# 3. complexity-steps: 4x 5-second segments alternating low/medium/high/low spatial entropy.
generate "complexity-steps" \
    "videotestsrc pattern=solid-color foreground-color=0xff203048 num-buffers=300 ! ${CAPS} ! c. \
     videotestsrc pattern=zone-plate kx=20 ky=20 kt=12 num-buffers=300 ! ${CAPS} ! c. \
     videotestsrc pattern=snow num-buffers=300 ! ${CAPS} ! c. \
     videotestsrc pattern=smpte num-buffers=300 ! ${CAPS} ! c. \
     concat name=c ! ${CAPS} ! ${ENC}"

# 4. menu-static: completely stationary high-contrast menu frame.
generate "menu-static" \
    "videotestsrc pattern=smpte horizontal-speed=0 num-buffers=1200 ! ${CAPS} ! textoverlay text=\"GRAPHICS &amp; PERFORMANCE  [PRESS ENTER]\" valignment=center halignment=center font-desc=\"Sans Bold 28\" shaded-background=true ! ${ENC}"

echo "==> Tier A fixtures ready in ${OUT_DIR}:"
ls -lh "${OUT_DIR}"/*.mkv
