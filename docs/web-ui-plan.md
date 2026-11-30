# CellWarp Host Web UI — Plan

**Status (2026-11-30): M1–M4 implemented** in `crates/cellwarp-host/src/web/`
and deployed (see `host-daemon.md` §8). Differences from the plan below: the
page polls `/api/status` every 2 s instead of using SSE; LAN access shipped
with password + HTTPS from the start (no token URL); log lines come from an
in-process ring buffer (last 2000), not journald; "last seen" for devices is
per daemon run. Still open: drag-to-reorder apps, rename devices, a click
action on the pairing notification.

A Sunshine-style management page served by `cellwarp-host` itself. Today the
same jobs are done with `apps.toml` + `cellwarp-host pair|clients|status|end-session`;
the web UI wraps those and adds a GUI for apps and covers. Interactive mockups
were made alongside this plan (claude.ai artifact "CellWarp Host — Web UI
mockups"); this doc is the source of truth.

---

## 1. Goals

| page | does | backed by (exists today) |
|---|---|---|
| **Dashboard** | session state (idle / streaming / lingering with countdown), attached device + address, running app with cover, live stream stats (bitrate, fps, queue delay, loss, FEC %, recovery frames vs IDRs, RTT), **Stop app** / **End session** | `SessionManager::status`, `HostAdaptationShared` atomics, `LiveSession` |
| **Apps** | cover grid; add / edit / delete; reorder; set cover (upload, or pick the Steam grid image); **Import from Steam shortcuts** (preview list with checkboxes); "Launch now" | `CatalogSource`, `scripts/import-steam-shortcuts.py` logic, `LiveSession::launch_app` |
| **Devices** | **pending pairing requests with a PIN box** (the Sunshine flow); paired devices (name, fingerprint, paired date, last seen) with rename / unpair; "pairing enabled" toggle | `PairingRegistry`, `TrustStore`, `ClientTrust::set_allow_unpaired` |
| **Settings** | the `host.env` flags as a form: default resolution/fps, headless refresh, bitrate min/start/max, overscan, audio, linger, pairing, bind address; shows "restart required" for flags that need it | `host.env` (systemd) |
| **Logs** | tail of the host log with level filter; download | journald (`journalctl --user -u cellwarp-host`) or an in-process ring buffer |

Non-goals for v1: multi-user accounts, remote (internet) access, editing
anything inside a running game.

## 2. Architecture

* **Server**: `crates/cellwarp-host/src/web/` — `axum` on the existing tokio
  runtime, started by the daemon (`--web-bind 127.0.0.1:47991`, on by default,
  localhost only).
* **Frontend**: static HTML/CSS + vanilla JS (or Preact via ES modules), no
  Node build step; embedded in the binary with `include_str!`/`rust-embed` so
  the daemon stays a single file.
* **Look** (agreed from the mockups): plain, Sunshine-like — dark top bar with
  Home / Applications / PIN / Configuration / Logs, one centered column,
  ordinary tables and forms, system font, blue primary buttons, inline forms
  instead of modals. Dark mode by default with a toggle in the top bar
  (follow `prefers-color-scheme` on first visit, remember the choice in
  `localStorage`); all colors come from CSS variables on a `.light`/`.dark`
  root class.
* **Live data**: Server-Sent Events at `/api/events` (session changes, app
  status, pairing requests, 1 Hz stream stats). Needs a small `HostStats`
  snapshot published by the video pipeline (most fields already exist on
  `HostAdaptationShared`; add RTT, recovery/IDR counters, connected-since).
* **Writes to `apps.toml`**: use `toml_edit` so hand-written comments and
  ordering survive; the existing `CatalogSource` hot-reload picks the change up.
  Covers go to `<data-dir>/covers/<id>.<ext>`.
* **Settings**: write `host.env`; offer "Restart daemon" (`systemctl --user
  restart cellwarp-host` via D-Bus) for flags that can't change live. Candidates
  to make live later: bitrate limits, linger, pairing toggle.
* **Notifications**: give the pairing notification a default action that opens
  `http://127.0.0.1:47991/devices` (freedesktop notifications support actions).

## 3. Security

* Localhost-only by default. Access token: a random 32-byte token stored in
  `<data-dir>/web_token` (0600); `cellwarp-host web` prints/opens
  `http://127.0.0.1:47991/#token=…`, the page exchanges it for an HttpOnly,
  SameSite=Strict session cookie. Any local user can reach the port, so the
  token is required even on localhost.
* LAN access only behind an explicit flag **and** a password set in the UI,
  served over HTTPS with the host's existing Ed25519 identity (self-signed,
  browsers will warn — document the fingerprint).
* Mutating endpoints require the session cookie plus a CSRF header.
* PIN entry keeps the current properties: one SPAKE2 attempt per request, the
  request id must be pending, 2-minute expiry.
* Never expose command lines from the network to anything but this
  authenticated page; the streaming protocol still only accepts app ids.

## 4. HTTP API (sketch)

| method | path | body / result |
|---|---|---|
| GET | `/api/status` | `{session: {active, attached, peer, uptime_s, detached_for_s, linger_s}, app: AppStatus, stream?: HostStats}` |
| GET | `/api/events` | SSE: `session`, `app`, `pairing`, `stats` |
| POST | `/api/session/end` · `/api/session/stop-app` | — |
| GET | `/api/apps` | `[{id, name, command, cwd, env, pre_launch, cover_url, cover_etag}]` |
| POST | `/api/apps` · PUT `/api/apps/{id}` · DELETE `/api/apps/{id}` | app fields (validated by `AppCatalog::from_apps`) |
| PUT | `/api/apps/order` | `[id…]` |
| PUT | `/api/apps/{id}/cover` | image upload (≤ 4 MB JPEG/PNG/WebP) |
| GET | `/api/apps/{id}/cover` | image (ETag = `cover_etag`) |
| GET | `/api/import/steam` | shortcut preview `[{name, command, cover_available, already_imported}]` |
| POST | `/api/import/steam` | `{ids:[…]}` → adds apps + covers |
| POST | `/api/apps/{id}/launch` | launches in the current session |
| GET | `/api/devices` · `/api/pairing` | paired list · pending requests |
| POST | `/api/pairing/{id}/accept` `{pin}` · `/api/pairing/{id}/reject` | result `{ok, name}` / error |
| PATCH / DELETE | `/api/devices/{fp}` | rename / unpair |
| GET / PUT | `/api/settings` | flags; `{restart_required: bool}` |
| GET | `/api/logs?level=&since=` | lines |

## 5. Milestones

1. **M1 — read-mostly**: server + token auth, Dashboard (SSE stats, stop/end),
   Devices with pending-pairing PIN entry and unpair. Replaces the CLI for the
   two things done most.
2. **M2 — apps**: Apps grid with covers, add/edit/delete/reorder via
   `toml_edit`, cover upload, Steam import (port `import-steam-shortcuts.py`
   to Rust: binary VDF parser is ~60 lines), Launch now.
3. **M3 — settings & logs**: `host.env` form + restart, log tail.
4. **M4 — LAN access**: password + HTTPS.

## 6. Open questions for later

* Should the PrismPlay app itself get an "admin" mode (pair/approve from the
  phone with a host-side confirmation) instead of only the web page?
* Per-app overrides (resolution, bitrate cap, overscan) in `apps.toml` — useful
  for 2D games that don't benefit from warp overscan.
* Hero/banner art in addition to the portrait cover (currently portrait only,
  by choice).
