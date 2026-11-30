#!/usr/bin/env bash
# Launch a Nexus (Xodus) GDK title without going through the Nexus Electron UI.
#
# The launcher is single-instance: `xodus-nexus --launch-game <id>` forwards into
# whatever launcher instance is already running (normally the interactive desktop
# session), which is useless for a headless CellWarp session. Instead we drive the
# managed backend CLI directly -- the same command the launcher's backend spawns --
# and recreate the private "service session" the launcher normally provides:
#
#   * a 0700 directory under $XDG_RUNTIME_DIR
#   * `xodus-service` spawned with XDG_RUNTIME_DIR pointing at that directory
#   * a loopback bridge (nexus-bridge.py) authenticating a 64-byte key
#   * XODUS_SOCKET / XODUS_BRIDGE_PORT / XODUS_BRIDGE_KEY / XODUS_SAVE_SYNC /
#     XODUS_ACCOUNT_HASH exported for the game
#
# Without those the GDK shim cannot obtain tickets and the title dies right after
# its splash video (`get_rps_tickets ... hr 0x8007273f`).
#
# Usage: ./scripts/launch-nexus-game.sh <gameId | title substring> [--print]
set -euo pipefail

STATE="${XDG_CONFIG_HOME:-$HOME/.config}/xodus-nexus/launcher-state.json"
BACKENDS="$HOME/.config/xodus-nexus/xodus-backends/releases"
DATA="$HOME/.local/share/xodus-nexus"
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

[ -f "$STATE" ] || { echo "error: $STATE not found" >&2; exit 1; }
want="${1:-}"
[ -n "$want" ] || { echo "error: pass a game id or a title substring" >&2; exit 1; }
shift || true

IFS=$'\t' read -r game_id game_path game_exe account <<<"$(python3 - "$STATE" "$want" <<'PY'
import json, sys
state_path, want = sys.argv[1], sys.argv[2].lower()
state = json.load(open(state_path))
for game in state.get("games", []):
    gid = str(game.get("id", ""))
    if gid == want or want in str(game.get("title", "")).lower():
        if game.get("installState") not in (None, "ready"):
            print("\t\t\t")
        else:
            print("\t".join([
                gid,
                game.get("path", ""),
                game.get("executable", ""),
                game.get("licenseAccount", ""),
            ]))
        break
else:
    print("\t\t\t")
PY
)"

if [ -z "${game_id:-}" ] || [ -z "${game_path:-}" ]; then
    echo "error: no ready Nexus game matches '$want'" >&2
    exit 1
fi

cli=$(find "$BACKENDS" -maxdepth 2 -name xodus-cli -type f 2>/dev/null | sort -V | tail -1)
[ -x "$cli" ] || { echo "error: xodus-cli not found under $BACKENDS" >&2; exit 1; }
release=$(dirname "$cli")

wrapper="$DATA/compatdata/$game_id/xodus-proton-game"
[ -x "$wrapper" ] || { echo "error: missing runtime wrapper $wrapper" >&2; exit 1; }

echo "game:       $game_id  $game_path" >&2
echo "executable: $game_exe" >&2
echo "account:    ${account:-<unset>}" >&2
echo "cli:        $cli" >&2

if [ "${1:-}" = "--print" ]; then
    printf '%q ' "$cli" run "$game_path" "$wrapper" --exe "$game_exe" \
        --materialize-chain --market neutral --license-cache "$DATA/license-cache"
    echo
    exit 0
fi

# --- Nexus service session ----------------------------------------------------
service="$release/xodus-service"
SERVICE_PID=""
BRIDGE_PID=""
SESSION_DIR=""
cleanup() {
    if [ -n "${BRIDGE_PID}" ]; then kill "${BRIDGE_PID}" 2>/dev/null || true; fi
    if [ -n "${SERVICE_PID}" ]; then
        kill -INT "${SERVICE_PID}" 2>/dev/null || true
        sleep 0.3
        kill "${SERVICE_PID}" 2>/dev/null || true
    fi
    if [ -n "${SESSION_DIR}" ]; then rm -rf "${SESSION_DIR}" 2>/dev/null || true; fi
}
trap cleanup EXIT INT TERM

runtime_base="${XDG_RUNTIME_DIR:-/tmp}"
SESSION_DIR="${runtime_base}/nexus-svc-$$"
mkdir -p "$SESSION_DIR"
chmod 700 "$SESSION_DIR"
sock="$SESSION_DIR/xodus.sock"

if [ -x "$service" ]; then
    # The service derives its socket path from XDG_RUNTIME_DIR, exactly as the
    # launcher does when it hands the service its private session directory.
    XDG_RUNTIME_DIR="$SESSION_DIR" XODUS_LOG=error "$service" \
        >"$SESSION_DIR/service.log" 2>&1 &
    SERVICE_PID=$!

    for _ in $(seq 1 900); do
        [ -S "$sock" ] && break
        kill -0 "$SERVICE_PID" 2>/dev/null || break
        sleep 0.1
    done

    if [ ! -S "$sock" ]; then
        echo "warning: xodus-service did not create $sock (see $SESSION_DIR/service.log)" >&2
    else
        "$script_dir/nexus-bridge.py" "$sock" \
            >"$SESSION_DIR/bridge.out" 2>"$SESSION_DIR/bridge.log" &
        BRIDGE_PID=$!

        for _ in $(seq 1 200); do
            [ -s "$SESSION_DIR/bridge.out" ] && break
            sleep 0.05
        done

        bridge_port=""
        bridge_key=""
        if [ -s "$SESSION_DIR/bridge.out" ]; then
            read -r bridge_port bridge_key <"$SESSION_DIR/bridge.out" || true
        fi

        if [ -n "$bridge_port" ] && [ -n "$bridge_key" ]; then
            export XODUS_SOCKET="$sock"
            export XODUS_BRIDGE_PORT="$bridge_port"
            export XODUS_BRIDGE_KEY="$bridge_key"
            export XODUS_SAVE_SYNC=auto
            if [ -z "${XODUS_ACCOUNT_HASH:-}" ] && [ -n "$account" ]; then
                # Mirrors accountCacheKey(): sha256(lowercased account)[:32].
                XODUS_ACCOUNT_HASH=$(printf '%s' "$account" | tr '[:upper:]' '[:lower:]' \
                    | sha256sum | cut -c1-32)
                export XODUS_ACCOUNT_HASH
            fi
            echo "nexus-service: bridge port=$bridge_port account=${XODUS_ACCOUNT_HASH:0:8}..." >&2
        else
            echo "warning: bridge did not report port/key (see $SESSION_DIR/bridge.log)" >&2
        fi
    fi
fi

"$cli" run "$game_path" "$wrapper" --exe "$game_exe" \
    --materialize-chain --market neutral --license-cache "$DATA/license-cache"
status=$?
exit $status
