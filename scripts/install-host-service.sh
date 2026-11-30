#!/usr/bin/env bash
# Build cellwarp-host and install it as a systemd user service.
#
#   ./scripts/install-host-service.sh            # build + install, don't start
#   ./scripts/install-host-service.sh --enable   # ... and enable --now
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/cellwarp"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
BIN_DIR="$HOME/.local/bin"
ENABLE=0
[[ "${1:-}" == "--enable" ]] && ENABLE=1

echo "==> Building cellwarp-host (release)"
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml" -p cellwarp-host

install -Dm755 "$ROOT_DIR/target/release/cellwarp-host" "$BIN_DIR/cellwarp-host"
install -Dm644 "$ROOT_DIR/packaging/systemd/cellwarp-host.service" "$UNIT_DIR/cellwarp-host.service"
mkdir -p "$CONFIG_DIR"
chmod 700 "$CONFIG_DIR"
[[ -f "$CONFIG_DIR/host.env" ]] || install -m600 "$ROOT_DIR/packaging/host.env.example" "$CONFIG_DIR/host.env"
[[ -f "$CONFIG_DIR/apps.toml" ]] || install -m600 "$ROOT_DIR/packaging/apps.example.toml" "$CONFIG_DIR/apps.toml"

# Keep an existing host identity so already-paired clients stay paired.
if [[ ! -f "$CONFIG_DIR/host.cert.pem" && -f "$ROOT_DIR/.cellwarp-host/host.cert.pem" ]]; then
    echo "==> Reusing host identity from $ROOT_DIR/.cellwarp-host"
    install -m600 "$ROOT_DIR/.cellwarp-host/host.cert.pem" "$CONFIG_DIR/host.cert.pem"
    install -m600 "$ROOT_DIR/.cellwarp-host/host.key.pem" "$CONFIG_DIR/host.key.pem"
fi

if [[ ! -w /dev/uinput ]]; then
    echo "WARNING: /dev/uinput is not writable by $USER; the virtual gamepad will fail."
    echo "         Add a udev rule, e.g.:"
    echo "         echo 'KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\", OPTIONS+=\"static_node=uinput\"' | sudo tee /etc/udev/rules.d/60-cellwarp-uinput.rules"
    echo "         and make sure $USER is in the 'input' group."
fi

systemctl --user daemon-reload
echo "==> Installed. Edit $CONFIG_DIR/host.env and $CONFIG_DIR/apps.toml."
if [[ "$ENABLE" -eq 1 ]]; then
    systemctl --user enable --now cellwarp-host
    systemctl --user --no-pager status cellwarp-host || true
else
    echo "    Start with: systemctl --user enable --now cellwarp-host"
fi
echo "    Pair a device: cellwarp-host pair    (after the device shows its PIN)"
