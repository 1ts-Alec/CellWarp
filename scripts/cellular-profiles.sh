#!/usr/bin/env bash
# Configure and verify Phase 6 cellular link shaping inside network namespaces.
#
# Subcommands:
#   cellular-profiles.sh apply <profile> <host_ns> <veth_host> <client_ns> <veth_client> <host_ip> <verify_json>
#   cellular-profiles.sh background <profile> <host_ns> <veth_host> <client_ns> <veth_client> <client_ip> <seconds> <pidfile>
set -euo pipefail

ACTION="${1:-}"
if [[ -z "$ACTION" ]]; then
    echo "usage: $0 <apply|background> ..." >&2
    exit 2
fi
shift

clear_qdiscs() {
    local host_ns="$1" veth_host="$2" client_ns="$3" veth_client="$4"
    ip netns exec "$host_ns" tc qdisc del dev "$veth_host" root >/dev/null 2>&1 || true
    ip netns exec "$client_ns" tc qdisc del dev "$veth_client" root >/dev/null 2>&1 || true
}

apply_profile() {
    local profile="$1" host_ns="$2" veth_host="$3" client_ns="$4" veth_client="$5" host_ip="$6" verify_json="$7"
    clear_qdiscs "$host_ns" "$veth_host" "$client_ns" "$veth_client"

    local exp_rtt_ms="0.0"
    local exp_loss_pct="0.0"
    local bw_cap_kbps="0"
    local rtt_min_ok="0.0"
    local rtt_max_ok="10.0"

    case "$profile" in
        wifi-baseline)
            exp_rtt_ms="0.2"
            exp_loss_pct="0.0"
            bw_cap_kbps="0"
            rtt_min_ok="0.0"
            rtt_max_ok="10.0"
            ;;
        cellular-good)
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" root handle 1: tbf rate 4mbit burst 32kbit latency 120ms
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" parent 1:1 handle 10: netem delay 30ms 4ms loss 0.5%
            ip netns exec "$client_ns" tc qdisc add dev "$veth_client" root netem delay 30ms 4ms
            exp_rtt_ms="60.0"
            exp_loss_pct="0.5"
            bw_cap_kbps="4000"
            rtt_min_ok="40.0"
            rtt_max_ok="90.0"
            ;;
        cellular-typical|cellular-handoff)
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" root handle 1: tbf rate 2500kbit burst 24kbit latency 120ms
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" parent 1:1 handle 10: netem delay 60ms 10ms loss 2%
            ip netns exec "$client_ns" tc qdisc add dev "$veth_client" root netem delay 60ms 10ms 25%
            exp_rtt_ms="120.0"
            exp_loss_pct="2.0"
            bw_cap_kbps="2500"
            rtt_min_ok="80.0"
            rtt_max_ok="170.0"
            ;;
        cellular-edge)
            # Reorder 1% sends 1% of packets ahead of the 100ms delay queue.
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" root handle 1: tbf rate 1200kbit burst 16kbit latency 150ms
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" parent 1:1 handle 10: netem delay 100ms 15ms loss 5% reorder 1% 50%
            ip netns exec "$client_ns" tc qdisc add dev "$veth_client" root netem delay 100ms 15ms 25%
            exp_rtt_ms="200.0"
            exp_loss_pct="5.0"
            bw_cap_kbps="1200"
            rtt_min_ok="140.0"
            rtt_max_ok="280.0"
            ;;
        cellular-bufferbloat)
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" root handle 1: tbf rate 2500kbit burst 24kbit latency 300ms
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" parent 1:1 handle 10: netem delay 60ms 10ms loss 1%
            ip netns exec "$client_ns" tc qdisc add dev "$veth_client" root netem delay 60ms 10ms 25%
            exp_rtt_ms="120.0"
            exp_loss_pct="1.0"
            bw_cap_kbps="2500"
            rtt_min_ok="80.0"
            rtt_max_ok="180.0"
            ;;
        cellular-swing)
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" root handle 1: tbf rate 8mbit burst 32kbit latency 120ms
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" parent 1:1 handle 10: netem delay 60ms 10ms loss 2%
            ip netns exec "$client_ns" tc qdisc add dev "$veth_client" root netem delay 60ms 10ms 25%
            exp_rtt_ms="120.0"
            exp_loss_pct="2.0"
            bw_cap_kbps="8000"
            rtt_min_ok="80.0"
            rtt_max_ok="170.0"
            ;;
        cellular-rtt-step|cellular-drive)
            # Start on a fast, close cell: 20 Mbit, ~30 ms RTT. The background
            # timeline then changes propagation delay (and bandwidth) mid-run.
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" root handle 1: tbf rate 20mbit burst 64kbit latency 120ms
            ip netns exec "$host_ns" tc qdisc add dev "$veth_host" parent 1:1 handle 10: netem delay 15ms 2ms loss 0.2%
            ip netns exec "$client_ns" tc qdisc add dev "$veth_client" root netem delay 15ms 2ms 25%
            exp_rtt_ms="30.0"
            exp_loss_pct="0.2"
            bw_cap_kbps="20000"
            rtt_min_ok="15.0"
            rtt_max_ok="60.0"
            ;;
        *)
            echo "error: unknown cellular profile '$profile'" >&2
            exit 2
            ;;
    esac

    local ping_out tc_host tc_client
    ping_out="$(ip netns exec "$client_ns" ping -c 20 -i 0.05 -W 1 "$host_ip" 2>&1 || true)"
    tc_host="$(ip netns exec "$host_ns" tc qdisc show dev "$veth_host" | tr '\n' ';' | sed 's/"/\\"/g')"
    tc_client="$(ip netns exec "$client_ns" tc qdisc show dev "$veth_client" | tr '\n' ';' | sed 's/"/\\"/g')"

    python3 - "$profile" "$exp_rtt_ms" "$exp_loss_pct" "$bw_cap_kbps" "$rtt_min_ok" "$rtt_max_ok" "$verify_json" "$tc_host" "$tc_client" "$ping_out" <<'PY'
import json, re, sys

profile, exp_rtt, exp_loss, bw_kbps, rtt_min, rtt_max, out_path, tc_h, tc_c, ping_out = sys.argv[1:]
exp_rtt = float(exp_rtt)
exp_loss = float(exp_loss)
bw_kbps = int(bw_kbps)
rtt_min = float(rtt_min)
rtt_max = float(rtt_max)

m_loss = re.search(r"(\d+(?:\.\d+)?)%\s*packet loss", ping_out)
m_rtt = re.search(r"(?:rtt|round-trip)\s+min/avg/max/(?:mdev|stddev)\s*=\s*[\d.]+/([\d.]+)/", ping_out)

measured_loss = float(m_loss.group(1)) if m_loss else 100.0
measured_rtt = float(m_rtt.group(1)) if m_rtt else -1.0

ok = True
reasons = []
if measured_rtt < 0:
    ok = False
    reasons.append("ping produced no RTT statistics")
elif not (rtt_min <= measured_rtt <= rtt_max):
    ok = False
    reasons.append(f"measured RTT {measured_rtt:.2f}ms outside [{rtt_min:.1f}, {rtt_max:.1f}]ms")

if measured_loss >= 50.0:
    ok = False
    reasons.append(f"excessive ping loss {measured_loss:.1f}%")

if profile != "wifi-baseline":
    if "netem" not in tc_h or "tbf" not in tc_h:
        ok = False
        reasons.append(f"expected tbf+netem on host veth, got: {tc_h}")

doc = {
    "profile": profile,
    "expected_rtt_ms": exp_rtt,
    "measured_rtt_ms": max(measured_rtt, 0.0),
    "expected_loss_pct": exp_loss,
    "measured_loss_pct": measured_loss,
    "bandwidth_cap_kbps": bw_kbps,
    "ok": ok,
    "details": ("verified: " + tc_h + " | " + tc_c) if ok else ("; ".join(reasons) + " | " + tc_h),
}
with open(out_path, "w") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")

print(f"shaping[{profile}]: rtt={measured_rtt:.2f}ms (exp {exp_rtt:.1f}ms), loss={measured_loss:.1f}% (exp {exp_loss:.1f}%), ok={ok}")
if not ok:
    print(f"shaping verification FAILED: {doc['details']}", file=sys.stderr)
    sys.exit(1)
PY
}

start_background() {
    local profile="$1" host_ns="$2" veth_host="$3" client_ns="$4" veth_client="$5" client_ip="$6" seconds="$7" pidfile="$8"
    : > "$pidfile"

    case "$profile" in
        cellular-swing)
            local t1=$(( seconds / 3 ))
            local t2=$(( (seconds * 2) / 3 ))
            [[ "$t1" -lt 2 ]] && t1=2
            [[ "$t2" -le "$t1" ]] && t2=$(( t1 + 2 ))
            local d2=$(( t2 - t1 ))
            (
                sleep "$t1"
                echo "==> [cellular-swing] stepping tbf down to 1200 kbit..." >&2
                ip netns exec "$host_ns" tc qdisc change dev "$veth_host" root handle 1: tbf rate 1200kbit burst 16kbit latency 120ms 2>/dev/null || true
                sleep "$d2"
                echo "==> [cellular-swing] recovering tbf up to 6 mbit..." >&2
                ip netns exec "$host_ns" tc qdisc change dev "$veth_host" root handle 1: tbf rate 6mbit burst 32kbit latency 120ms 2>/dev/null || true
            ) &
            echo $! >> "$pidfile"
            ;;
        cellular-rtt-step)
            # Sudden handover to a far/congested cell at T/2: RTT 30 -> 200 ms and
            # 20 -> 8 Mbit at once. Exercises the OWD path-change rebase: video
            # should recover to full rate within a few seconds, not ~10-15 s.
            local t_step=$(( seconds / 2 ))
            [[ "$t_step" -lt 2 ]] && t_step=2
            (
                sleep "$t_step"
                echo "==> [cellular-rtt-step] handover: RTT 30 -> 200 ms, 20 -> 8 Mbit" >&2
                ip netns exec "$host_ns" tc qdisc change dev "$veth_host" root handle 1: tbf rate 8mbit burst 32kbit latency 200ms 2>/dev/null || true
                ip netns exec "$host_ns" tc qdisc change dev "$veth_host" parent 1:1 handle 10: netem delay 100ms 10ms loss 0.5% 2>/dev/null || true
                ip netns exec "$client_ns" tc qdisc change dev "$veth_client" root netem delay 100ms 10ms 25% 2>/dev/null || true
            ) &
            echo $! >> "$pidfile"
            ;;
        cellular-drive)
            # Gradual drift over the run (driving away from a tower): RTT ramps
            # 30 -> 200 ms and bandwidth 20 -> 6 Mbit in 1 s steps.
            (
                for (( i = 1; i <= seconds; i++ )); do
                    sleep 1
                    local one_way=$(( 15 + (85 * i) / seconds ))
                    local kbit=$(( 20000 - (14000 * i) / seconds ))
                    ip netns exec "$host_ns" tc qdisc change dev "$veth_host" root handle 1: tbf rate "${kbit}kbit" burst 32kbit latency 200ms 2>/dev/null || true
                    ip netns exec "$host_ns" tc qdisc change dev "$veth_host" parent 1:1 handle 10: netem delay "${one_way}ms" 5ms loss 0.5% 2>/dev/null || true
                    ip netns exec "$client_ns" tc qdisc change dev "$veth_client" root netem delay "${one_way}ms" 5ms 25% 2>/dev/null || true
                done
                echo "==> [cellular-drive] reached ~200 ms RTT / 6 Mbit" >&2
            ) &
            echo $! >> "$pidfile"
            ;;
        cellular-bufferbloat)
            # Periodic 400ms ~2.2Mbps UDP cross-traffic bursts every 4s into a discard port
            # to exercise shallow 300ms queue dynamics & SCReAM backoff/recovery.
            ip netns exec "$host_ns" python3 - "$client_ip" "$seconds" <<'PY' &
import socket, sys, time
dst_ip, secs = sys.argv[1], float(sys.argv[2])
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
payload = b"X" * 1100
start = time.monotonic()
next_burst = start + 2.0
while time.monotonic() - start < secs:
    now = time.monotonic()
    if now < next_burst:
        time.sleep(min(0.2, next_burst - now))
        continue
    burst_end = now + 0.40
    while time.monotonic() < burst_end:
        try:
            sock.sendto(payload, (dst_ip, 55555))
        except OSError:
            pass
        time.sleep(0.004)  # ~2.2 Mbps burst
    next_burst += 4.0
PY
            echo $! >> "$pidfile"
            ;;
        *)
            ;;
    esac
}

case "$ACTION" in
    apply)
        apply_profile "$@"
        ;;
    background)
        start_background "$@"
        ;;
    *)
        echo "unknown action '$ACTION'" >&2
        exit 2
        ;;
esac
