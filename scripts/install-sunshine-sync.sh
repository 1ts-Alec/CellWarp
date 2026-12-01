#!/usr/bin/env bash
# Keep Sunshine's app list in step with CellWarp's (apps.toml -> apps.json).
set -euo pipefail
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="$HOME/.local/bin"
UNIT_DIR="$HOME/.config/systemd/user"

install -Dm755 "$ROOT_DIR/scripts/sunshine-sync.py" "$BIN_DIR/cellwarp-sunshine-sync"
install -Dm644 "$ROOT_DIR/packaging/systemd/cellwarp-sunshine-sync.path" "$UNIT_DIR/cellwarp-sunshine-sync.path"
install -Dm644 "$ROOT_DIR/packaging/systemd/cellwarp-sunshine-sync.service" "$UNIT_DIR/cellwarp-sunshine-sync.service"
systemctl --user daemon-reload
systemctl --user enable --now cellwarp-sunshine-sync.path
echo "==> Installed. Preview with: cellwarp-sunshine-sync --dry-run"
echo "    Sync now:  systemctl --user start cellwarp-sunshine-sync.service"
