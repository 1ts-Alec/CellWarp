# CellWarp Host Daemon — Operating Guide

How to run `cellwarp-host` as a daily-driver daemon: pairing devices, the app
catalog, session resume, admin commands, and the systemd user service.
(Protocol details for client authors: [`prismplay-host-integration.md`](prismplay-host-integration.md).)

---

## 1. Quick start

```bash
# Build + install as a systemd user service (keeps the existing .cellwarp-host identity)
./scripts/install-host-service.sh --enable
journalctl --user -u cellwarp-host -f

# Or run it in a terminal
cargo run --release -p cellwarp-host -- \
  --data-dir ~/.config/cellwarp --capture headless --headless-refresh 120 \
  --audio pipewire --overscan-pct 8
```

Files in the data dir (`--data-dir`, `~/.config/cellwarp` for the service):

| file | purpose |
|---|---|
| `host.cert.pem` / `host.key.pem` | host Ed25519 identity (clients pin its SHA-256) |
| `paired_clients.toml` | paired devices, managed by the daemon (`0600`) |
| `apps.toml` | app catalog clients can launch (see §3) |
| `host.env` | service flags (`CELLWARP_HOST_ARGS=…`), service only |

---

## 2. Pairing a device (PIN, Sunshine-style)

1. On the device, start pairing. It shows a 6-digit PIN (the Linux client:
   `cellwarp-client-cli --server <host>:47990 --pair`).
2. The host shows a desktop notification: *“<device> wants to pair”*.
3. Open the web UI's **PIN** page (§8), type the PIN and press Send. Or on the
   host run `cellwarp-host pair`, pick the request if several are
   pending, and type the PIN shown on the device. Done: the device is
   persisted in `paired_clients.toml` and the device stores the host
   fingerprint it saw.

```text
$ cellwarp-host pair
Pending pairing requests:
  [1] PrismPlay iPhone  from 100.94.2.7:51522  (cert 3f9a1c0e8b2d4471…, 6 s ago)
PIN shown on the device: 482913
Paired “PrismPlay iPhone”.
```

Non-interactive: `cellwarp-host pair --id 1 --pin 482913`, reject with
`cellwarp-host pair --id 1 --reject`. Requests expire after 2 minutes; at most
4 wait at once.

**Security model.** Pairing runs SPAKE2 with the PIN as the password and both
certificate fingerprints (as each side saw them in the TLS handshake) as the
identities, followed by key confirmation. An eavesdropper or man-in-the-middle
cannot brute-force the PIN offline, and a substituted certificate on either
side makes pairing fail. Unknown certificates may complete the TLS handshake
(so they can ask to pair) but are confined to the pairing exchange: no
datagrams are read and no session is attached. Use `--no-pairing` to refuse
unknown devices outright once everything is paired.

Manage devices:

```bash
cellwarp-host clients                  # list paired devices
cellwarp-host clients --remove 3f9a1c  # unpair by fingerprint prefix
```

`--trust-client <SHA256>` still works (not persisted), and `--dev-pair`
accepts everyone (development only).

---

## 3. App catalog (`apps.toml`)

Clients see the catalog (`ListApps`, with a cover fingerprint per app) and
launch by id (`LaunchApp`); command lines never come from the network. The
host **re-reads the file automatically** when it changes (checked at most once
a second); a broken edit keeps the last good catalog and logs a warning.

```toml
[[app]]
id = "forza-horizon-6"
name = "Forza Horizon 6"
command = "/bin/sh /home/alec/.config/xodus-nexus/shortcuts/launch-game 17cf1be720517bcc"
cover = "covers/forza-horizon-6.jpg"          # portrait cover, relative to apps.toml
pre_launch = "/home/alec/cellwarp/scripts/close-desktop-nexus.sh"
# cwd = "/home/alec"
# env = { DXVK_HUD = "fps" }
```

* **Importing non-Steam shortcuts.** `python3 -I scripts/import-steam-shortcuts.py
  --out ~/.config/cellwarp/apps.toml` reads Steam's `shortcuts.vdf`, keeps
  each shortcut's own launch command (Nexus's `launch-game <id>`), copies the
  600×900 portrait grid cover (`<appid>p.*`) into `covers/`, and adds the
  Nexus `pre_launch` hook. `--list` previews; `--all` includes non-Nexus
  shortcuts; `--force` overwrites. The current file was generated this way
  (20 Nexus titles).
* **Covers** (`cover = …`): JPEG/PNG/WebP ≤ 4 MB, loaded when the catalog
  loads; clients fetch them with `GetAppCover` and cache by `cover_etag`.
* **`pre_launch`** runs in the host's own (desktop) environment before a real
  launch; a non-zero exit (or > 30 s) aborts the launch with `Failed`.
  `close-desktop-nexus.sh` quits a desktop Nexus instance (Nexus is
  single-instance and would otherwise open the game on your monitor); it never
  touches a Nexus running inside a CellWarp session.
* The command must **stay in the foreground** while the game runs: the app is
  reported as exited when that process exits. Nexus's `launch-game` does.
* Each app runs in its own process group inside the isolated session
  (`WAYLAND_DISPLAY`, private Xwayland `DISPLAY`, `PULSE_SINK`), and every
  process it spawns inherits `CELLWARP_SESSION=<session dir>`. `StopApp` /
  `EndSession` signal the group (SIGTERM, then SIGKILL after 3 s) and then
  every process carrying the marker, which catches launchers that `setsid`
  the game away from the group (Nexus's backend does; verified with Brotato:
  16 such processes, all stopped).
* Launching a different app while one runs is refused (stop it first).
* `--launch "<cmd>"` still works: it starts when a session is created and
  appears in the catalog as id `default` (or under the id of an identical
  catalog entry).
* App launching needs `--capture headless`.

The same catalog can be managed from the web UI (§8).

---

## 4. Sessions survive disconnects

The isolated desktop, the running app, the PipeWire session sink and the
virtual gamepad belong to the **session**, not the connection:

* A disconnect *detaches*: the gamepad is reset to neutral (no stuck throttle)
  and the session lingers for `--session-linger-secs` (default 300 s;
  `--session-linger-forever` keeps it until ended; `0` restores the old
  end-on-disconnect behaviour).
* Any paired device that connects meanwhile resumes it (`SessionInfo.resumed`).
  The newest connection wins; a still-open older one is closed with
  `CLOSE_SUPERSEDED`.
* `EndSession` from the client, `cellwarp-host end-session`, linger expiry, or
  stopping the daemon ends it (app stopped, desktop torn down).
* QUIC connection migration still handles quick Wi-Fi ↔ cellular switches
  without any reconnect; resume covers the longer outages (tunnels, the app
  being backgrounded and its sockets killed).

```bash
cellwarp-host status
# session_active=true
# client_attached=false
# detached_for_s=42
# session_uptime_s=1830
# linger_s=300
# app=fh6 state=Running pid=48211
# pending_pairings=0
cellwarp-host end-session
```

The admin socket is `$XDG_RUNTIME_DIR/cellwarp-host.sock` (mode `0600`;
`--admin-socket` to move it).

---

## 5. Display mode and refresh

The headless output follows the client: the nominal size comes from the
client's `VideoOffer` (plus warp overscan), the refresh rate from
`VirtualOutputOffer` (e.g. 120 Hz on ProMotion), defaulting to
`--headless-refresh`. Changes resize the running desktop in place; the encoder
rebuilds and sends a fresh IDR.

---

## 6. Loss recovery (what changed in the stream)

On an unrecoverable loss the client asks for recovery. Since protocol v2 the
host answers with a small **recovery P-frame** that references the newest
frame the client confirmed as cleanly decoded (`FEEDBACK_FLAG_REF_CLEAN`),
instead of a full IDR. The stall drops from `RTT + 300–350 ms` plus an IDR burst
to about one RTT. IDRs remain the fallback when no confirmed frame is recent
enough (e.g. right after connecting). Requests inside one RTT are coalesced.
Validated on the RX 6750 XT by `crates/cellwarp-host/tests/rps_recovery_gpu.rs`
(lossy stream decodes error-free, recovery frame 49.7 dB vs a clean encode).

The client-side delay tracker also re-anchors its baseline after a
*propagation* step (cell handover, 30 → 200 ms RTT) within ~3–4 s instead of
reading it as a queue for the full 10 s window (see `cellular-rtt-step`).

---

## 7. Troubleshooting

| symptom | check |
|---|---|
| device gets “not paired” | `cellwarp-host clients`; re-pair; `--no-pairing` set? |
| `pair` says it cannot reach the daemon | daemon running? same `XDG_RUNTIME_DIR` / `--admin-socket`? |
| no pairing notification | needs a session D-Bus + notification daemon; `cellwarp-host pair` works regardless |
| app shows as exited immediately | its command hands off and returns; use a foreground command |
| gamepad not detected by games | `/dev/uinput` writable by the user (udev rule / `uinput` or `input` group) |
| game audio on desktop speakers | run with `--audio pipewire`; the session sink exists before the app starts |
| `another cellwarp-host is already running` | a second instance shares the admin socket; pass `--admin-socket` |

---

## 8. Web UI

`https://<host>:47991` — Home (session + live stream stats, stop app, end
session), Applications (add/edit/delete, cover upload, import from Steam,
launch), PIN (approve pairing requests, unpair), Configuration (writes
`host.env`, restart button), Logs. Served by the daemon itself over HTTPS with
a self-signed certificate (`<data-dir>/web.cert.pem`; the browser warns once —
compare the `cert_sha256` the daemon logs at startup).

* **Password**: generated on first start into
  `<data-dir>/web_initial_password.txt`; set your own with
  `cellwarp-host web-password` (applies immediately, removes that file).
  Five wrong attempts lock an address out for five minutes.
* **Who can connect**: loopback always; other addresses only inside
  `--web-allow` networks. The installed service uses
  `--web-bind 0.0.0.0:47991 --web-allow 192.168.12.0/24`, plus a ufw rule
  allowing TCP 47991 from that network. `--web-bind off` disables the UI.
* Sessions are kept in memory: a daemon restart logs everyone out.
* Everything the UI changes lands in the same files as before
  (`apps.toml` via `toml_edit` so comments survive, `covers/`,
  `paired_clients.toml`, `host.env`).

