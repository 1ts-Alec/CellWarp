#!/usr/bin/env bash
# End-to-end Phase 6 characterization runner across netns + tc cellular profiles.
#
# Usage:
#   sudo ./scripts/characterize.sh --profile <p> --content <fixture|fh6> --seconds <n> \
#       [--input sweep] [--out-dir benchmarks] [--gate] [--debug]
set -euo pipefail

if [[ "${EUID}" -ne 0 ]]; then
    echo "error: characterize.sh requires root (CAP_NET_ADMIN for ip netns / tc)" >&2
    echo "Run with: sudo $0 --profile wifi-baseline --content pan-hud --seconds 20 --gate" >&2
    exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE="wifi-baseline"
CONTENT="pan-hud"
SECONDS_RUN=20
INPUT_MODE=""
OUT_DIR="${ROOT_DIR}/benchmarks"
RUN_GATE=0
BUILD_MODE="release"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile) PROFILE="$2"; shift 2 ;;
        --content) CONTENT="$2"; shift 2 ;;
        --seconds) SECONDS_RUN="$2"; shift 2 ;;
        --input) INPUT_MODE="$2"; shift 2 ;;
        --out-dir) OUT_DIR="$2"; shift 2 ;;
        --gate) RUN_GATE=1; shift ;;
        --debug) BUILD_MODE="debug"; shift ;;
        --release) BUILD_MODE="release"; shift ;;
        *)
            echo "unknown flag: $1" >&2
            exit 2
            ;;
    esac
done

RUN_USER="${SUDO_USER:-$(id -un)}"
RUN_UID="${SUDO_UID:-$(id -u)}"
RUN_GID="${SUDO_GID:-$(id -g)}"
RUN_HOME="$(getent passwd "$RUN_USER" | cut -d: -f6)"
USER_RUNTIME_DIR="/run/user/${RUN_UID}"

if [[ ! -d "$USER_RUNTIME_DIR" ]]; then
    echo "error: expected user runtime dir $USER_RUNTIME_DIR to exist" >&2
    exit 1
fi

as_user() {
    sudo -u "$RUN_USER" env \
        HOME="$RUN_HOME" \
        XDG_RUNTIME_DIR="$USER_RUNTIME_DIR" \
        PATH="$PATH" \
        "$@"
}

CARGO_FLAG=""
TARGET_SUBDIR="debug"
if [[ "$BUILD_MODE" == "release" ]]; then
    CARGO_FLAG="--release"
    TARGET_SUBDIR="release"
fi

echo "==> Building cellwarp-host, cellwarp-client-cli, cwbench (${BUILD_MODE})..."
# shellcheck disable=SC2086
as_user cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" --offline ${CARGO_FLAG} \
    -p cellwarp-host -p cellwarp-client-cli -p cellwarp-bench

HOST_BIN="${ROOT_DIR}/target/${TARGET_SUBDIR}/cellwarp-host"
CLIENT_BIN="${ROOT_DIR}/target/${TARGET_SUBDIR}/cellwarp-client-cli"
CWBENCH_BIN="${ROOT_DIR}/target/${TARGET_SUBDIR}/cwbench"

LAUNCH_CMD=""
MACRO_ARGS=()
if [[ "$CONTENT" == "fh6" ]]; then
    LAUNCH_CMD="${ROOT_DIR}/scripts/launch-nexus-game.sh 17cf1be720517bcc"
    if [[ -f "${RUN_HOME}/cw-macro/03-keyboard-event8.evemu" ]]; then
        MACRO_ARGS=(--macro-path "${RUN_HOME}/cw-macro/03-keyboard-event8.evemu" --macro-settle-ms 14000)
    fi
else
    FIXTURE_PATH="${ROOT_DIR}/benchmarks/fixtures/${CONTENT}.mkv"
    if [[ ! -f "$FIXTURE_PATH" ]]; then
        echo "==> Fixture ${FIXTURE_PATH} missing; generating Tier A fixtures..."
        as_user "${ROOT_DIR}/scripts/gen-fixtures.sh"
    fi
    if [[ ! -f "$FIXTURE_PATH" ]]; then
        echo "error: fixture ${FIXTURE_PATH} not found" >&2
        exit 1
    fi
    LAUNCH_CMD="mpv --no-config --hwdec=no --vo=gpu --gpu-context=wayland --fullscreen --no-osc --no-osd-bar --loop-file=inf --no-audio --really-quiet ${FIXTURE_PATH}"
fi

UTC_TAG="$(date -u +%Y%m%dT%H%M%SZ)"
RAW_DIR="${OUT_DIR}/raw/${UTC_TAG}-${PROFILE}-${CONTENT}"
REPORT_JSON="${OUT_DIR}/${UTC_TAG}-${PROFILE}-${CONTENT}.json"
mkdir -p "$RAW_DIR"
chown -R "${RUN_UID}:${RUN_GID}" "$OUT_DIR"

HOST_NS="cw-char-h-$$"
CLIENT_NS="cw-char-c-$$"
VETH_HOST="veth-cwh-$$"
VETH_CLIENT="veth-cwc-$$"
HOST_IP="10.99.0.1"
CLIENT_IP="10.99.0.2"

TMP_DIR="$(mktemp -d)"
chown -R "${RUN_UID}:${RUN_GID}" "$TMP_DIR"

HOST_PID=""
BG_PIDFILE="${TMP_DIR}/bg.pids"
GPU_PID=""

cleanup() {
    set +e
    if [[ -n "${GPU_PID}" ]]; then
        kill "${GPU_PID}" >/dev/null 2>&1 || true
        wait "${GPU_PID}" >/dev/null 2>&1 || true
    fi
    if [[ -f "${BG_PIDFILE}" ]]; then
        while read -r p; do
            [[ -n "$p" ]] && kill "$p" >/dev/null 2>&1 || true
        done < "${BG_PIDFILE}"
    fi
    if [[ -n "${HOST_PID}" ]] && kill -0 "${HOST_PID}" >/dev/null 2>&1; then
        kill -INT "${HOST_PID}" >/dev/null 2>&1 || true
        for _ in $(seq 1 30); do
            kill -0 "${HOST_PID}" >/dev/null 2>&1 || break
            sleep 0.1
        done
        if kill -0 "${HOST_PID}" >/dev/null 2>&1; then
            kill -TERM "${HOST_PID}" >/dev/null 2>&1 || true
            sleep 0.3
        fi
        wait "${HOST_PID}" >/dev/null 2>&1 || true
    fi
    ip netns del "${HOST_NS}" >/dev/null 2>&1 || true
    ip netns del "${CLIENT_NS}" >/dev/null 2>&1 || true
    rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

echo "==> Creating netns (${HOST_NS} <-> ${CLIENT_NS})..."
ip netns add "${HOST_NS}"
ip netns add "${CLIENT_NS}"
ip link add "${VETH_HOST}" type veth peer name "${VETH_CLIENT}"
ip link set "${VETH_HOST}" netns "${HOST_NS}"
ip link set "${VETH_CLIENT}" netns "${CLIENT_NS}"

ip netns exec "${HOST_NS}" ip addr add "${HOST_IP}/24" dev "${VETH_HOST}"
ip netns exec "${HOST_NS}" ip link set lo up
ip netns exec "${HOST_NS}" ip link set "${VETH_HOST}" up

ip netns exec "${CLIENT_NS}" ip addr add "${CLIENT_IP}/24" dev "${VETH_CLIENT}"
ip netns exec "${CLIENT_NS}" ip link set lo up
ip netns exec "${CLIENT_NS}" ip link set "${VETH_CLIENT}" up

VERIFY_JSON="${RAW_DIR}/verify.json"
"${ROOT_DIR}/scripts/cellular-profiles.sh" apply \
    "${PROFILE}" "${HOST_NS}" "${VETH_HOST}" "${CLIENT_NS}" "${VETH_CLIENT}" "${HOST_IP}" "${VERIFY_JSON}"
chown "${RUN_UID}:${RUN_GID}" "${VERIFY_JSON}"

HOST_TRACE="${RAW_DIR}/host_frames.csv"
CLIENT_TRACE="${RAW_DIR}/client_frames.csv"
HOST_LOG="${RAW_DIR}/host.log"
CLIENT_LOG="${RAW_DIR}/client.log"

OVERSCAN_PCT=0
INPUT_RATE_HZ=250
if [[ "$PROFILE" != "wifi-baseline" ]]; then
    INPUT_RATE_HZ=125
fi
CLIENT_EXTRA=()
if [[ "$INPUT_MODE" == "sweep" ]]; then
    OVERSCAN_PCT=8
    CLIENT_EXTRA+=(--simulate-sweep --overscan-pct 8)
fi
if [[ "$PROFILE" == "cellular-handoff" ]]; then
    MIG_AT=$(( SECONDS_RUN / 2 ))
    [[ "$MIG_AT" -lt 2 ]] && MIG_AT=2
    CLIENT_EXTRA+=(--migrate-at-secs "$MIG_AT")
fi

echo "==> Starting cellwarp-host (${CONTENT} @ 1280x720 60fps, headless refresh 120Hz)..."
ip netns exec "${HOST_NS}" sudo -u "$RUN_USER" env \
    HOME="$RUN_HOME" \
    XDG_RUNTIME_DIR="$USER_RUNTIME_DIR" \
    RUST_LOG="info,cellwarp_host=info,cellwarp_session=info" \
    "${HOST_BIN}" \
    --bind "${HOST_IP}:47990" \
    --data-dir "${TMP_DIR}/host-data" \
    --mock-gamepad \
    --dev-pair \
    --session-linger-secs 0 \
    --admin-socket "${TMP_DIR}/host-admin.sock" \
    --capture headless \
    --headless-refresh 120 \
    --width 1280 \
    --height 720 \
    --fps 60 \
    --bitrate-kbps 1500 \
    --min-bitrate-kbps 700 \
    --overscan-pct "${OVERSCAN_PCT}" \
    --launch "${LAUNCH_CMD}" \
    --trace-out "${HOST_TRACE}" \
    --trace-every 1 \
    "${MACRO_ARGS[@]}" \
    >"${HOST_LOG}" 2>&1 &
HOST_PID=$!

# Wait for QUIC endpoint to bind cleanly before starting client.
for _ in $(seq 1 40); do
    kill -0 "${HOST_PID}" >/dev/null 2>&1 || {
        echo "error: cellwarp-host exited early:" >&2
        cat "${HOST_LOG}" >&2
        exit 1
    }
    if grep -q "CellWarp host listening" "${HOST_LOG}" 2>/dev/null; then
        break
    fi
    sleep 0.1
done

"${ROOT_DIR}/scripts/cellular-profiles.sh" background \
    "${PROFILE}" "${HOST_NS}" "${VETH_HOST}" "${CLIENT_NS}" "${VETH_CLIENT}" "${CLIENT_IP}" "${SECONDS_RUN}" "${BG_PIDFILE}"

GPU_BUSY_SYSFS="$(ls /sys/class/drm/card*/device/gpu_busy_percent 2>/dev/null | head -n1 || true)"
GPU_SAMPLES="${TMP_DIR}/gpu_busy.txt"
if [[ -n "${GPU_BUSY_SYSFS}" ]]; then
    (
        while true; do
            cat "${GPU_BUSY_SYSFS}" >> "${GPU_SAMPLES}" 2>/dev/null || true
            sleep 0.25
        done
    ) &
    GPU_PID=$!
fi

echo "==> Running cellwarp-client-cli (${SECONDS_RUN}s, profile=${PROFILE})..."
ip netns exec "${CLIENT_NS}" sudo -u "$RUN_USER" env \
    HOME="$RUN_HOME" \
    XDG_RUNTIME_DIR="$USER_RUNTIME_DIR" \
    RUST_LOG="info,cellwarp_client=info" \
    "${CLIENT_BIN}" \
    --server "${HOST_IP}:47990" \
    --data-dir "${TMP_DIR}/client-data" \
    --dev-pair \
    --headless-decode \
    --headless-warp \
    --width 1280 \
    --height 720 \
    --fps 60 \
    --bitrate-kbps 1500 \
    --rate-hz "${INPUT_RATE_HZ}" \
    --duration-secs "${SECONDS_RUN}" \
    --trace-out "${CLIENT_TRACE}" \
    --trace-every 1 \
    "${CLIENT_EXTRA[@]}" \
    >"${CLIENT_LOG}" 2>&1

if [[ -n "${GPU_PID}" ]]; then
    kill "${GPU_PID}" >/dev/null 2>&1 || true
    wait "${GPU_PID}" >/dev/null 2>&1 || true
    GPU_PID=""
fi

# Give host a moment to finish the session, then interrupt cleanly so TraceWriter flushes.
sleep 0.4
if kill -0 "${HOST_PID}" >/dev/null 2>&1; then
    kill -INT "${HOST_PID}" >/dev/null 2>&1 || true
    for _ in $(seq 1 30); do
        kill -0 "${HOST_PID}" >/dev/null 2>&1 || break
        sleep 0.1
    done
    wait "${HOST_PID}" >/dev/null 2>&1 || true
    HOST_PID=""
fi

chown -R "${RUN_UID}:${RUN_GID}" "${RAW_DIR}"

GPU_AVG_ARGS=()
if [[ -s "${GPU_SAMPLES}" ]]; then
    GPU_AVG="$(awk '{s+=$1; n+=1} END {if(n>0) printf "%.2f", s/n}' "${GPU_SAMPLES}")"
    if [[ -n "${GPU_AVG}" ]]; then
        GPU_AVG_ARGS=(--gpu-busy-pct "${GPU_AVG}")
    fi
fi

INPUT_GAPS="$(grep -oE 'input_unrecoverable_gaps=[0-9]+' "${CLIENT_LOG}" | tail -n1 | cut -d= -f2 || echo 0)"
COMMIT_TAG="$(git -C "${ROOT_DIR}" rev-parse --short HEAD 2>/dev/null || echo workspace)"

echo "==> Analyzing joined traces -> ${REPORT_JSON}"
as_user "${CWBENCH_BIN}" analyze \
    --host-trace "${HOST_TRACE}" \
    --client-trace "${CLIENT_TRACE}" \
    --verify-json "${VERIFY_JSON}" \
    --profile "${PROFILE}" \
    --content "${CONTENT}" \
    --timestamp-utc "${UTC_TAG}" \
    --commit "${COMMIT_TAG}" \
    --input-gaps "${INPUT_GAPS:-0}" \
    "${GPU_AVG_ARGS[@]}" \
    --out "${REPORT_JSON}"

# 7-day retention pruning on raw CSV directories (never deletes baselines or summary JSONs).
find "${OUT_DIR}/raw" -mindepth 1 -maxdepth 1 -type d -mtime +7 -exec rm -rf {} + 2>/dev/null || true

if [[ "${RUN_GATE}" -eq 1 ]]; then
    echo "==> Running cwbench gate..."
    as_user "${CWBENCH_BIN}" gate --report "${REPORT_JSON}"
fi
