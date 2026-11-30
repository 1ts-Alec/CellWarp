# CellWarp — Phase 6 Handoff

Written at the end of Phase 5 / start of Phase 6. Read this before touching anything: it
records what actually works, what is broken, the exact commands that reproduce each
result, and the Phase 6 plan.

---

## 1. Repo state at handoff

- Workspace: 6 crates — `cellwarp-protocol`, `cellwarp-transport`, `cellwarp-client`,
  `cellwarp-host`, `cellwarp-client-cli`, `cellwarp-session` (new in Phase 5).
- Baseline: `cargo clippy --workspace --all-targets --offline -- -D warnings` → clean;
  `cargo test --workspace --offline` → **81 passed, 0 failed**.
- Builds/tests run `--offline`. Dependencies were fetched once into `~/.cargo`; do not
  vendor. New crates are fetchable (`cargo` has network when you first add them).
- Real hardware: RX 6750 XT, Ryzen 7 5800X, `/dev/dri/renderD128`. The host's compositor,
  encoder, vision analyzer, and the client decoder all run on this machine.
- The host's KDE Plasma session is `wayland-1`, `DISPLAY=:1`. CellWarp must never touch
  seat0; the headless compositor uses only the render node.

Phase 5 delivered (verified): isolated runtime dir, Smithay headless compositor with
zero-copy XRGB8888/linear GBM export, HID seat injection, Xwayland, launcher, virtual
output resize with encoder rebuild, 120 Hz client reprojection; 79 tests at that point.

---

## 2. What changed during Phase 6 preparation (verified)

### 2.1 Xwayland DRI3 — **fixed, critical**
The compositor advertised a hand-written linear-only dmabuf format list via
`create_global` (v3). Result: Xwayland never enabled DRI3, so any Vulkan/D3D12 title died
with `MESA: info: vulkan: No DRI3 support detected - required for presentation`.
Fix in `crates/cellwarp-session/src/compositor/state.rs`: advertise
`renderer.dmabuf_formats()` through `DmabufFeedbackBuilder::new(dev_t, formats)` +
`create_global_with_default_feedback`. Proton/GDK titles now initialise their renderer.

### 2.2 Nexus/Xodus GDK titles launch headless — **solved**
The Nexus launcher is single-instance; `xodus-nexus --launch-game <id>` forwards into the
already-running instance (normally the desktop), so it cannot be used for a headless
session. The launcher's real work is (`nexus-launcher/src/main/index.ts` +
`src/main/xodus-service.ts`):

1. `mkdtemp(<userData>/service-sessions/game-XXXXXX)`, `chmod 0700`.
2. Spawn `xodus-service` (sibling of `xodus-cli`) with `XDG_RUNTIME_DIR` set to that
   directory — **not** the user's runtime dir. The service binds `…/xodus.sock` there.
3. Start a loopback bridge on `127.0.0.1:0`: it generates a 64-char hex key, and on each
   connection reads at least 64 bytes, compares them to the key, strips them, and splices
   the connection onto the unix socket. Returns `{port, key}`.
4. Inject into the game env: `XODUS_SOCKET`, `XODUS_BRIDGE_PORT`, `XODUS_BRIDGE_KEY`,
   `XODUS_SAVE_SYNC=auto`, and `XODUS_ACCOUNT_HASH` =
   `sha256(lowercase(account))[..32]` (verified: `leo227789@outlook.com` →
   `4199654c4cc2208713a62720898e0f4b`).
5. Run `xodus-cli run <gameDir> <compatdata>/<id>/xodus-proton-game --exe <exe>
   --materialize-chain --market neutral --license-cache <dir>`.

Implemented in this repo:
- `scripts/launch-nexus-game.sh` — resolves game id/path/exe/account from
  `~/.config/xodus-nexus/launcher-state.json`, creates the session dir under the
  *session's* `XDG_RUNTIME_DIR`, spawns service + bridge, exports the env, runs the CLI,
  tears everything down on exit.
- `scripts/nexus-bridge.py` — the authenticated TCP↔unix splicer.

Verified: FH6 boots to its title screen **inside the headless session** and streams to the
client with 0 ticket errors. Without the env the game dies right after its Bink splash
with `Tickets.h::get_rps_tickets … hr 0x8007273f` (= `WSAEAFNOSUPPORT`).

### 2.3 Input macro replay — implemented, **open bug (see §3)**
- `crates/cellwarp-session/src/macro_rec.rs`: `.evemu` parser (`RecordedMacro`),
  normalising to the first event, plus `summary()`; tested.
- Host flags `--macro-path <file>` and `--macro-settle-ms <ms>`: after the game presents
  its first frame, settle, then inject events with their recorded relative timings.
  `CELLWARP_MACRO_FORCE=1` skips the "wait for a presented frame" step (diagnostics).
- `crates/cellwarp-session/src/compositor/focus.rs`: `FocusTarget { Wayland(WlSurface),
  X11(X11Surface) }` implementing `KeyboardTarget`/`PointerTarget`/`TouchTarget`/
  `IsAlive`/`WaylandFocus`. Rationale: smithay issues X `SetInputFocus` from
  `X11Surface`'s keyboard target, so focusing a raw `wl_surface` of an Xwayland window
  never sets X input focus. The seat now focuses X11 windows through this enum.

---

## 3. Open bug — keys do not reach X11 clients

Evidence (reproduced twice):

- FH6 headless + macro: macro replays (`X 8xDOWN 2xENTER DOWN ENTER`, 26 events, 20.2 s),
  `hid_events` counter increments (e.g. 22–24), **game ignores it** — title screen stays.
- Controlled probe: launch `sh -c 'xinput test-xi2 --root > /tmp/xi2.log 2>&1 & exec env -u
  WAYLAND_DISPLAY kitty'` in-session with the same macro → X11 window maps
  (`toplevels=1 x11_windows=1 elements=1`), `hid_events=24`, `/tmp/xi2.log` contains
  **0 EV_KEY lines**. So keys are injected into the seat but never reach the X server.

Hypotheses to check, in order:
1. `X11Surface::enter` may not run: confirm with logging in `FocusTarget::KeyboardTarget
   ::enter` (does the X11 branch execute?) and with `xdotool getwindowfocus
   getwindowname` run *inside* the session (`sh -c 'sleep N; xdotool getwindowfocus
   getwindowname > /tmp/focus.txt'`).
2. Xwayland may need `WM_TAKE_FOCUS` / an `_NET_ACTIVE_WINDOW`-style hint, or the window may
   be unmapped/unfocusable from the XWM's point of view. Check `X11Wm` for focus helpers
   (`raise_window` exists; no `set_input_focus` was found in smithay 0.7).
3. Keycode offset: `inject_hid` passes `Keycode::new(evdev + 8)`; that is correct for
   smithay/xkb, but verify with a Wayland-native client (`kitty` under Wayland, or
   `es2gears`) that keys arrive at all — this separates "seat plumbing broken" from
   "X11 focus broken".
4. Timing: focus is set per key right before the key event; the X server processes
   `SetInputFocus` asynchronously, so the first key may race. Set focus once when the
   window maps and delay ~200 ms before the first event.

**Pragmatic workaround for GDK titles:** they are console-first, and Proton reads gamepads
from evdev directly, bypassing X focus entirely. The host's `/dev/uinput` Xbox pad
(`UplinkInputDatagram` → `VirtualInput` path, Phase 1) can drive their menus. `evemu` can
record a controller macro the same way it recorded the keyboard one. This is the shortest
path to driving the FH6 benchmark headless and is recommended unless §3 is quick to fix.

---

## 4. Fixtures available

### FH6 (Nexus/GDK) — primary real-content fixture
- 160 GB, `forzahorizon6.exe`, `BenchmarkDefinition.x64.Release.dll` (built-in benchmark).
- Benchmark: triggered from **X (keyboard) → settings → "Graphics & Performance" → "Start
  Benchmark Mode" → confirm "Yes"**; runs **60 s**; deterministic course; **Y** reruns from
  the results screen; does not pause when unfocused (it marks the run "invalid" but still
  completes and collects data); stays on results until dismissed.
- Settings used in the reference run: 1280×720, windowed (`Full Screen: Off`), VSync Off,
  preset High, AMD FSR 3.1.5 AA On, Motion Blur Short. Results screen reports system
  config, per-setting table, FPS/CPU/GPU percentiles, stutter count, GPU-limited %, and an
  "Achieved FPS" (59 in the reference run on the desktop).
- Known: first run after launch has shader-compile stutter → discard run 1 for measurements.
- Launcher command: `scripts/launch-nexus-game.sh 17cf1be720517bcc` (or a title substring).

### Tier A — authored, ground-truth content (recommended primary for measurement)
`gst-launch-1.0` renders fixtures, `mpv` plays them inside the session
(`--vo=gpu --gpu-context=wayland --loop-file=inf`). Planned fixtures: `pan-linear`
(authored pan at exactly N px/frame → known warp gain), `pan-hud` (authored static corner
HUD + subtitle strip), `complexity-steps`, `menu-static`. These are Wayland-native, so they
avoid §3 entirely and are the only content whose true camera motion is known.

---

## 5. Phase 6 plan — "Real-Content Cellular Characterization & Regression Gate"

Goal: measure and gate the whole stack under the brief's cellular conditions on real
content, and produce a repeatable report. Not a feature phase.

### Step 1 — `cellwarp-telemetry` crate (new, zero-dependency)
Histograms (`p50/p90/p95/p99/p999/max`, mergeable), per-frame trace records, CSV writer
behind a bounded ring buffer with a drain thread (drop-on-full, counted), JSON report
summary, `Baseline` + `compare()` for regression detection. Tests: bucket boundaries,
percentiles vs sorted-vec reference on 100k samples, merge equivalence, drop accounting.

### Step 2 — Host per-stage attribution
`OutputFrame` gains `render_duration` (compositor `bind→finish`) plus a render start
timestamp, threaded through `into_host_frame()`. `SessionStatus` gains render percentiles.
`encode/pipeline.rs` emits one `FrameTrace` per frame:
`frame_id, capture_ts_us, render_us, mailbox_wait_us, encode_us, slices, bytes, idr, rir,
pacer_queue_us, send_span_us, c2s_us, target_bitrate_kbps, target_fps, qdelay_us`.
Flags: `--trace-out`, `--trace-every`, `--stats-interval`.

### Step 3 — Client per-stage attribution + join
Per decoded frame: `frame_id, first/last_slice_ts_us, completed_ts_us, decode_us,
decoded_w/h, present_ts_us, warp_offset_uv, warp_ticks, fec_recovered, ack_input_seq,
host_encode_ts_us, owd_us`. Canonical runs put host and client on the same machine (still
under netns), so both share `CLOCK_MONOTONIC` and frames join exactly: `present_ts −
capture_ts` is the true host→glass latency. Keep `host_encode_ts_us` so an on-device build
can fall back to OWD estimation later.

### Step 4 — Cellular profile matrix (`scripts/cellular-profiles.sh`)
Extend the existing `scripts/netem-test.sh` (netns + veth + tc). Profiles:
`wifi-baseline` (no shaping), `cellular-good` (4 Mbps, 60 ms, 0.5 % loss),
`cellular-typical` (2.5 Mbps, 120 ms, 2 %), `cellular-edge` (1.2 Mbps, 200 ms, 5 %, 1 %
reorder), `cellular-handoff` (veth re-IP mid-run → QUIC migration), `cellular-bufferbloat`
(shallow 300 ms queue + bursty cross-traffic), `cellular-swing` (8→1.2→6 Mbps steps).
Each profile must verify its own shaping (measured RTT/loss) and write it into the report
header; a run whose shaping failed is rejected rather than silently reported.

### Step 5 — Characterization runner (`scripts/characterize.sh`)
`--profile <p> --content <fixture|fh6> --seconds <n> [--input sweep]`:
create netns → verify shaping → start host with `--capture headless --launch … --trace-out
… --headless-refresh 120` → wait for a mapped toplevel → start client with `--trace-out …`
→ run timeline (macro/HID) → collect → analyse → write
`benchmarks/<utc>-<profile>-<content>.json` (+ raw frames, 7-day retention).

### Step 6 — Assertion gate (`crates/cellwarp-bench`, `cwbench analyze|gate|compare`)
Budgets (720p HEVC, 60 fps encode, 120 Hz output):
| metric | budget |
|---|---|
| compositor render p99 | ≤ 3.5 ms |
| capture→socket p99 | ≤ 12 ms (Phase 2: 6.3 ms avg) |
| host frame latency p99 | ≤ 20 ms |
| client decode p99 | ≤ 10 ms (measured 4.9–5.1 ms avg) |
| host→present p99 (same-machine join) | ≤ 20 ms + 1 RTT |
| unrecoverable input gaps | 0 |
| frame gap > 250 ms | 0 in 10 min |
| OWD qdelay p99 (`bufferbloat`) | ≤ 80 ms, recovery < 3 s |
| bitrate convergence after 4→1.2 Mbps | < 3 s to within 15 % |
| FEC overhead (`cellular-edge`) | ≤ 25 % |
| reprojection tick p99 | ≥ 115 Hz |
| warp offset error (`pan-linear` p50) | ≤ 1.5 % of width |
| HUD masked-tile displacement | 0.000; detection < 2 s; `clean_bg` ≤ 2 tiles |
| audio | ≤ 1 underrun / 10 min; A/V skew p95 ≤ 40 ms |
| trace overhead | p99 ≤ 0.3 ms/frame; trace drop < 0.1 % |
| GPU headroom | encode+render < 85 % GPU busy |

`cwbench gate` exits non-zero on breach; `compare --baseline` fails on >10 % p95
regression. Commit baselines for `wifi-baseline`, `cellular-typical`, `cellular-edge`.

### Step 7 — Findings & docs
Fix in-phase anything the traces blame in Phase 3 constants (SCReAM thresholds, FEC floor,
pacing burst) or in p99 spikes, with before/after numbers. Structural work goes to
`benchmarks/BACKLOG.md`. Write `docs/phase6-characterization.md` (profile definitions,
budget rationale, every measured number with hardware/commit).

### Out of scope
On-device (Android/iOS) runs, real carrier measurements, Windows/macOS host, public relay,
multi-client, HDR/VRR.

---

## 6. Environment cheat-sheet

```bash
# build / lint / test
cargo build --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline

# FH6 headless, streamed, with window on the desktop (visual oracle)
cellwarp-host --bind 127.0.0.1:48001 --dev-pair --mock-gamepad --capture headless \
  --launch "/home/alec/cellwarp/scripts/launch-nexus-game.sh 17cf1be720517bcc" \
  --macro-path /home/alec/cw-macro/03-keyboard-event8.evemu --macro-settle-ms 14000 \
  --width 1280 --height 720 --fps 60 --bitrate-kbps 6000 --headless-refresh 60
cellwarp-client-cli --server 127.0.0.1:48001 --dev-pair --trust-host <fp> --video-window \
  --width 1280 --height 720 --fps 60 --rate-hz 250

# screenshots (KDE; captures both monitors in one image)
spectacle -b -f -n -o /tmp/shot.png

# headless client (no window, no visual oracle)
cellwarp-client-cli … --headless-decode --video-frames 300

# recorded macros
./scripts/record-macro.sh ~/cw-macro 420      # evemu-record on all keyboards/mice

# netem harness (root, passwordless sudo works)
sudo ./scripts/netem-test.sh phase3
```

Installed during this work: `evemu`, `evtest`. Also present: `tc`, `ip`, `spectacle`,
`xdotool`, `xinput`, `mpv`, `gst-launch-1.0`, `gamescope`, `Steam` (logged in as `alec`),
Nexus (21 GDK titles at `/mnt/slab/Xodus Nexus/`).

---

## 7. Gotchas that cost time

- `pkill -f <pattern>` matches your own shell's command line → kills the tool call. Use
  `pgrep` into a variable, exclude `$$`/`$PPID`, then `kill`.
- Killing the client tears down the session (host stops game + compositor). Expected.
- Running two FH6 instances does not work (shared Wine prefix / single instance). Close the
  desktop instance before testing headless.
- Nexus is single-instance too; never invoke `xodus-nexus --launch-game` for headless runs.
- `evemu` timestamps are per-recording, so cross-device alignment is lost; the keyboard
  recording's first event is the X press (the launch click was a separate device).
- The benchmark's first run after launch carries shader-compile stutter; discard run 1.
- Session dirs are removed on clean exit; `SessionRuntime` prunes dead-pid leftovers at
  startup, but `SIGKILL`ed sessions need `/run/user/1000/cellwarp-*` cleaned manually.
- FH6 is CPU-bound on this machine (~50–60 fps achieved in the reference benchmark), so
  host CPU headroom is a real measurement variable: compare game FPS with and without the
  session active, and keep `--headless-refresh` in mind (a 60 Hz virtual output caps the
  game's own render rate; characterize at 120 Hz and let encode step 60/40/30).
