#!/usr/bin/env bash
# pre_launch hook for Nexus titles in apps.toml.
#
# Nexus is single-instance: `xodus-nexus --launch-game <id>` hands the launch to
# an already-running launcher, so with Nexus open on the desktop the game would
# start on the monitor instead of inside the CellWarp stream. This quits every
# Nexus launcher that is NOT running inside a CellWarp session, so the launch
# that follows starts a fresh Nexus inside the session.
#
# Processes inside a session are recognised by their XDG_RUNTIME_DIR
# (".../cellwarp-<pid>-<n>"). Exit 0 once no desktop Nexus is left.
set -euo pipefail

GRACE_SECS="${CELLWARP_NEXUS_GRACE_SECS:-10}"

desktop_nexus_pids() {
    local pid cmd env
    for dir in /proc/[0-9]*; do
        pid="${dir#/proc/}"
        [[ -O "$dir" ]] || continue                       # our own processes only
        cmd="$(tr '\0' ' ' < "$dir/cmdline" 2>/dev/null || true)"
        [[ "$cmd" == *xodus-nexus* ]] || continue
        [[ "$cmd" == *close-desktop-nexus* ]] && continue
        env="$(tr '\0' '\n' < "$dir/environ" 2>/dev/null | grep '^XDG_RUNTIME_DIR=' || true)"
        [[ "$env" == *"/cellwarp-"* ]] && continue         # inside a CellWarp session
        echo "$pid"
    done
}

# Main processes only (Chromium helpers carry --type=...); they take the
# helpers down with them on a graceful quit.
main_pids() {
    local pid
    for pid in $(desktop_nexus_pids); do
        tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -q -- '--type=' && continue
        echo "$pid"
    done
}

mapfile -t mains < <(main_pids)
if [[ ${#mains[@]} -eq 0 ]]; then
    echo "close-desktop-nexus: no desktop Nexus running" >&2
    exit 0
fi

echo "close-desktop-nexus: asking desktop Nexus to quit (pids ${mains[*]})" >&2
kill -TERM "${mains[@]}" 2>/dev/null || true

for (( i = 0; i < GRACE_SECS * 10; i++ )); do
    [[ -z "$(desktop_nexus_pids)" ]] && { echo "close-desktop-nexus: closed" >&2; exit 0; }
    sleep 0.1
done

mapfile -t left < <(desktop_nexus_pids)
echo "close-desktop-nexus: still running after ${GRACE_SECS}s, killing (pids ${left[*]})" >&2
kill -KILL "${left[@]}" 2>/dev/null || true
sleep 0.5
[[ -z "$(desktop_nexus_pids)" ]]
