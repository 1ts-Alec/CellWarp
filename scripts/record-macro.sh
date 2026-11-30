#!/usr/bin/env bash
# Record keyboard + mouse (and any gamepad) at the evdev level for later replay
# into a headless CellWarp session seat.
#
# Usage: ./scripts/record-macro.sh [output-dir] [seconds]
#   defaults: ~/cw-macro  420
#
# Produces one .evemu file per detected input device plus MANIFEST.txt mapping
# device node -> file. The .evemu format carries the device descriptor and a
# timestamped EV_KEY/EV_REL/EV_ABS stream using raw evdev codes, which maps 1:1
# onto CellWarp's UplinkHidDatagram and the compositor's seat injector.
set -uo pipefail

OUT="${1:-$HOME/cw-macro}"
SECS="${2:-420}"

mkdir -p "$OUT" || exit 1
cd "$OUT" || exit 1

# Classify a device node from its sysfs capability bitmaps (evtest's query mode
# only understands EV_KEY/EV_SW/EV_LED/EV_SND, so it cannot see ABS/REL here).
classify() {
    python3 - "$1" <<'PY'
import os, sys
node = os.path.basename(sys.argv[1])
base = f"/sys/class/input/{node}/device/capabilities"

def bits(kind):
    try:
        raw = open(os.path.join(base, kind)).read().split()
    except OSError:
        return set()
    out = set()
    for i, word in enumerate(reversed(raw)):          # most-significant word first
        value = int(word, 16)
        for bit in range(64):
            if value >> bit & 1:
                out.add(i * 64 + bit)
    return out

keys, rel, absolute = bits("key"), bits("rel"), bits("abs")
try:
    name = open(f"/sys/class/input/{node}/device/name").read().strip()
except OSError:
    name = ""

# Virtual/synthetic nodes would create feedback loops if replayed.
if any(tag in name.lower() for tag in ("ydotoold", "libvirtualhid", "uinput", "virtual")):
    print("")
    raise SystemExit

if {30, 28} <= keys and 57 in keys:            # A, Enter, Space
    print("keyboard")
elif {0, 1} <= rel:                            # REL_X, REL_Y
    print("mouse")
elif {0, 1} <= absolute and 304 in keys:       # ABS_X/Y + BTN_SOUTH
    print("gamepad")
else:
    print("")
PY
}

declare -a DEVICES=()
for dev in /dev/input/event*; do
    [ -e "$dev" ] || continue
    kind=$(classify "$dev")
    [ -n "$kind" ] || continue
    node=$(basename "$dev")
    name=$(cat "/sys/class/input/$node/device/name" 2>/dev/null || echo unknown)
    DEVICES+=("$(printf '%s\t%s\t%s' "$dev" "$kind" "$name")")
done

if [ "${#DEVICES[@]}" -eq 0 ]; then
    echo "error: no keyboard/mouse/gamepad evdev nodes found" >&2
    exit 1
fi

echo "== recording ${SECS}s to ${OUT} =="
: > MANIFEST.txt
declare -a PIDS=()
idx=0
for entry in "${DEVICES[@]}"; do
    IFS=$'\t' read -r dev kind name <<<"$entry"
    idx=$((idx + 1))
    node=$(basename "$dev")
    file=$(printf '%02d-%s-%s.evemu' "$idx" "$kind" "$node")
    printf '%s\t%s\t%s\t%s\n' "$dev" "$kind" "$name" "$file" >> MANIFEST.txt
    printf '  %-9s %-22s %s\n' "$kind" "$node" "$name"
    sudo timeout "$SECS" evemu-record "$dev" >"$file" 2>"$file.err" &
    PIDS+=($!)
done

cat <<'HINT'

Start now. Do this in order:
  1. launch the game to its main menu
  2. open the settings screen that holds the benchmark entry
  3. start the benchmark run
  4. let it finish, sit on the results screen ~5 s
  5. stop touching input; recording ends on its own timer

Leave the game on the results screen afterwards.
HINT

for pid in "${PIDS[@]}"; do
    wait "$pid" 2>/dev/null
done

echo
echo "== captured =="
for f in *.evemu; do
    [ -e "$f" ] || continue
    events=$(grep -cE '^E: ' "$f" 2>/dev/null || true)
    [ "${events:-0}" -gt 0 ] || continue
    printf '  %-34s %6s events  %s\n' "$f" "$events" "$(grep -m1 '^N: ' "$f" 2>/dev/null | cut -c4-)"
done
echo
echo "MANIFEST: ${OUT}/MANIFEST.txt"
