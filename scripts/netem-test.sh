#!/usr/bin/env bash
set -euo pipefail

# Simulated cellular link harness using Linux network namespaces and `tc netem` / `tc tbf`.
# Modes:
#   sudo ./scripts/netem-test.sh          -> Phase 1: 150ms RTT, 30ms jitter, 5% loss + QUIC migration (input zero-loss)
#   sudo ./scripts/netem-test.sh phase3   -> Phase 3: dynamic 8Mbps -> 1.2Mbps -> 6Mbps + 150ms RTT + 5% loss (HEVC + FEC + SCReAM + Opus)

MODE="${1:-phase1}"

if [[ "${EUID}" -ne 0 ]]; then
    echo "error: this harness requires root / CAP_NET_ADMIN for ip netns and tc netem." >&2
    echo "Run with: sudo $0 [phase1|phase3]" >&2
    exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HOST_NS="cw-host-$$"
CLIENT_NS="cw-client-$$"
VETH_HOST="veth-cw-h-$$"
VETH_CLIENT="veth-cw-c-$$"
HOST_PID=""
SHAPER_PID=""
TMP_DIR="$(mktemp -d)"

cleanup() {
    set +e
    if [[ -n "${SHAPER_PID}" ]]; then
        kill "${SHAPER_PID}" >/dev/null 2>&1 || true
        wait "${SHAPER_PID}" >/dev/null 2>&1 || true
    fi
    if [[ -n "${HOST_PID}" ]]; then
        kill "${HOST_PID}" >/dev/null 2>&1 || true
        wait "${HOST_PID}" >/dev/null 2>&1 || true
    fi
    ip netns del "${HOST_NS}" >/dev/null 2>&1 || true
    ip netns del "${CLIENT_NS}" >/dev/null 2>&1 || true
    rm -rf "${TMP_DIR}"
}
trap cleanup EXIT

echo "==> Building cellwarp-host and cellwarp-client-cli..."
cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" -p cellwarp-host -p cellwarp-client-cli

HOST_BIN="${ROOT_DIR}/target/debug/cellwarp-host"
CLIENT_BIN="${ROOT_DIR}/target/debug/cellwarp-client-cli"

echo "==> Creating isolated network namespaces (${HOST_NS} <-> ${CLIENT_NS})..."
ip netns add "${HOST_NS}"
ip netns add "${CLIENT_NS}"
ip link add "${VETH_HOST}" type veth peer name "${VETH_CLIENT}"
ip link set "${VETH_HOST}" netns "${HOST_NS}"
ip link set "${VETH_CLIENT}" netns "${CLIENT_NS}"

ip netns exec "${HOST_NS}" ip addr add 10.99.0.1/24 dev "${VETH_HOST}"
ip netns exec "${HOST_NS}" ip link set lo up
ip netns exec "${HOST_NS}" ip link set "${VETH_HOST}" up

ip netns exec "${CLIENT_NS}" ip addr add 10.99.0.2/24 dev "${VETH_CLIENT}"
ip netns exec "${CLIENT_NS}" ip link set lo up
ip netns exec "${CLIENT_NS}" ip link set "${VETH_CLIENT}" up

if [[ "${MODE}" == "phase3" ]]; then
    echo "==> Applying Phase 3 downlink shaping: 8 Mbit -> 1.2 Mbit -> 6 Mbit + 150ms RTT + 30ms jitter + 5% loss..."
    ip netns exec "${HOST_NS}" tc qdisc add dev "${VETH_HOST}" root handle 1: tbf rate 8mbit burst 32kbit latency 120ms
    ip netns exec "${HOST_NS}" tc qdisc add dev "${VETH_HOST}" parent 1:1 handle 10: netem delay 75ms 15ms distribution normal loss 5%
    ip netns exec "${CLIENT_NS}" tc qdisc add dev "${VETH_CLIENT}" root netem delay 75ms 15ms distribution normal loss 5%

    echo "==> Starting Phase 3 cellwarp-host (test-pattern VAAPI + SCReAM + FEC + Pacer + Opus)..."
    ip netns exec "${HOST_NS}" "${HOST_BIN}" \
        --bind 10.99.0.1:47990 \
        --data-dir "${TMP_DIR}/host" \
        --mock-gamepad \
        --dev-pair \
        --capture test-pattern \
        --audio test-tone \
        --bitrate-kbps 3500 \
        --fps 60 \
        >"${TMP_DIR}/host.log" 2>&1 &
    HOST_PID=$!

    sleep 0.5
    if ! kill -0 "${HOST_PID}" >/dev/null 2>&1; then
        echo "error: cellwarp-host exited early:" >&2
        cat "${TMP_DIR}/host.log" >&2
        exit 1
    fi

    # Dynamic bandwidth swing background controller: step down to 1.2 Mbit at +2s, recover to 6 Mbit at +6s.
    (
        sleep 2
        ip netns exec "${HOST_NS}" tc qdisc change dev "${VETH_HOST}" root handle 1: tbf rate 1200kbit burst 24kbit latency 120ms 2>/dev/null || true
        sleep 4
        ip netns exec "${HOST_NS}" tc qdisc change dev "${VETH_HOST}" root handle 1: tbf rate 6mbit burst 32kbit latency 120ms 2>/dev/null || true
    ) &
    SHAPER_PID=$!

    echo "==> Running Phase 3 headless VAAPI + Opus client (360 frames)..."
    ip netns exec "${CLIENT_NS}" "${CLIENT_BIN}" \
        --server 10.99.0.1:47990 \
        --data-dir "${TMP_DIR}/client" \
        --dev-pair \
        --headless-decode \
        --headless-audio \
        --video-frames 360 \
        --bitrate-kbps 3500 \
        --fps 60

    echo "==> Phase 3 tc netem + tbf cellular survival test PASSED!"
    exit 0
fi

echo "==> Applying symmetric tc netem cellular impairment (150ms RTT, 30ms jitter, 5% loss)..."
ip netns exec "${HOST_NS}" tc qdisc add dev "${VETH_HOST}" root netem delay 75ms 15ms distribution normal loss 5%
ip netns exec "${CLIENT_NS}" tc qdisc add dev "${VETH_CLIENT}" root netem delay 75ms 15ms distribution normal loss 5%

echo "==> Starting cellwarp-host in ${HOST_NS}..."
ip netns exec "${HOST_NS}" "${HOST_BIN}" \
    --bind 10.99.0.1:47990 \
    --data-dir "${TMP_DIR}/host" \
    --mock-gamepad \
    --dev-pair \
    >"${TMP_DIR}/host.log" 2>&1 &
HOST_PID=$!

sleep 0.5
if ! kill -0 "${HOST_PID}" >/dev/null 2>&1; then
    echo "error: cellwarp-host exited early:" >&2
    cat "${TMP_DIR}/host.log" >&2
    exit 1
fi

echo "==> Running cellwarp-client-cli in ${CLIENT_NS} (250 Hz, 500 ticks, migration @ 250)..."
ip netns exec "${CLIENT_NS}" "${CLIENT_BIN}" \
    --server 10.99.0.1:47990 \
    --data-dir "${TMP_DIR}/client" \
    --dev-pair \
    --rate-hz 250 \
    --count 500 \
    --migrate-at 250 \
    --assert-zero-loss

echo "==> Netem cellular test PASSED!"
