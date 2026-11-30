# CellWarp Project Status & PrismPlay Integration Roadmap

_Snapshot as of 2026-11-30 (Phase 7: host finished for PrismPlay)._
Start here, then: [host-daemon.md](host-daemon.md) (operating the host) and
[prismplay-host-integration.md](prismplay-host-integration.md) (client contract).

---

## 1. Where the Project Stands Today

Phases 1–6 plus the **Phase 7 host work** are complete and verified on the RX 6750 XT:
- **Workspace verification:** `145 passed, 0 failed` (`XDG_RUNTIME_DIR=/run/user/1000 cargo test --workspace --offline --no-fail-fast`), `0` clippy warnings (`-D warnings`), C11 header syntax + Rust/C struct layout test for `cellwarp_ffi.h`.
- **Protocol v2** (`PROTOCOL_VERSION = 2`, interoperates with v1 peers): pairing, persistent sessions, app catalog, ACK-driven recovery flags, `VirtualOutputOffer` handled.
- **9 workspace crates** (unchanged layout; see Phase 6 docs for the per-crate feature list).

### Phase 7 host additions
| area | what | where |
|---|---|---|
| Loss recovery (P1) | ACK-driven HEVC RPS: host keeps prev + confirmed anchor + RTT-spaced candidates, answers a client loss with a recovery P-frame instead of an IDR; client tracks chain cleanliness and never decodes dirty frames | `encode/refs.rs`, `encode/vaapi.rs`, `hevc_headers.rs`, `client/src/video.rs` |
| Sessions | game, desktop, audio sink and gamepad outlive the connection; resume, newest-connection takeover, linger (default 300 s), `EndSession`, neutral gamepad on detach | `host/src/session_mgr.rs` |
| Pairing | Sunshine-style PIN UX secured with SPAKE2 bound to both cert fingerprints; trust store; desktop notification; `cellwarp-host pair` | `transport/src/pairing.rs`, `host/src/pairing_host.rs`, `trust_store.rs`, `admin.rs` |
| Apps | `apps.toml` catalog, `ListApps/LaunchApp/StopApp/AppStatus` (+ async exit push), whole-process-group supervision | `host/src/apps.rs`, `headless.rs`, `session/src/launcher.rs` |
| Display | `VirtualOutputOffer` (panel refresh, e.g. 120 Hz), any client resolution/aspect ratio (verified 19.5:9 and 21:9), warp-after-video renegotiation, frame-id continuity across pipeline restarts | `host/src/lib.rs` |
| Congestion control | OWD path-change baseline rebase; one rate cut per RTT (window capped at 400 ms); jitter-tolerant fps step-up; shorter step-up hold with ample headroom | `protocol/src/scream.rs` |
| Compositor | `EGL_IMG_context_priority = HIGH` (fallback to default) | `session/src/compositor/state.rs` |
| Ops | systemd user unit (installed and running on this PC), `install-host-service.sh`, admin socket (`status`, `end-session`, `clients`) | `packaging/`, `scripts/` |
| Web UI | Sunshine-style HTTPS page on :47991 (LAN-allowed): session + live stats, apps/covers/Steam import, PIN approval, devices, settings, logs | `host/src/web/`, [host-daemon.md](host-daemon.md) §8 |
| FFI | pairing, session/apps/end/virtual-output/event calls, per-frame ACK builder, `chain_clean`, cancel-safe control reader | `ffi/src/lib.rs`, `include/cellwarp_ffi.h` |
| Bench | `cellular-rtt-step` (30→200 ms + 20→8 Mbit handover) and `cellular-drive` (gradual) profiles, `rtt_step_recovery` gate | `scripts/cellular-profiles.sh`, `cellwarp-bench` |

### Phase 7 characterization (`pan-hud`, same desktop-contended RX 6750 XT as Phase 6, single runs)
| profile | joined (Phase 6) | gaps >250 ms (P6) | host→present p50 / p99 ms (P6 p99) | OWD qdelay p99 ms (P6) | notes |
|---|---|---|---|---|---|
| wifi-baseline | 1200 (1200) | 0 (0) | 10.6 / 22.9 (22.4) | 2.0 (1.2) | GPU 62% busy from desktop |
| cellular-good | 1185 (1180) | 0 (0) | 49.9 / 70.1 (79.4) | 24.2 (32.4) | |
| cellular-typical | 783–1153 (750) | 0 (1) | 84.5–86.5 / 134–149 (150.5) | 64–67 (74) | two runs |
| cellular-edge | 524 (465) | 7 (10) | 142.3 / 518 (537) | 379 (375) | 11 recovery P-frames vs 2 IDR fallbacks |
| cellular-bufferbloat | 646 (647) | 1 (1) | 91.6 / 354 (342) | 277 (268) | qdelay recovery 921 ms (< 3 s) |
| cellular-swing | 738–880 (1183) | 1 (1) | 86 / **130–232 (1028)** | **52–157 (954)** | far smaller queue at the 8→1.2 Mbit drop; fewer frames (lower fps during the drop) |
| cellular-handoff | 711–881 (992) | 0–1 (1) | 86–89 / 136–167 (144) | 61–84 (67) | fewer frames delivered than Phase 6, latency on par |
| cellular-rtt-step | 1460 | 2 | 38.7 / 161 | 123 | rebase 4 s after handover; full 60 fps back after ~10.9 s (was: stuck at 30 fps) |
| cellular-drive | 1247 | 2 | 62.2 / 134 | 37 | gradual 30→200 ms / 20→6 Mbit |

Run-to-run variance on this shared desktop GPU is large (e.g. `cellular-typical` 783 vs 1153 joined); treat ±25 % frame counts as noise. Gates still fail where Phase 6 accepted design trade-offs (`host_frame_p99` on paced cellular profiles, `capture_to_socket_p99` around 12 ms from desktop GPU contention, `host_to_present` on `cellular-edge`) and `rtt_step_recovery` (10.9 s vs a 6 s budget: two 2 s fps step-up holds after the 4 s rebase).

### Completion Estimates
- **Host (`cellwarp-host` + `cellwarp-session`):** **~95 %** — ready for PrismPlay. Remaining: AV1 (hardware pending), direct scanout, real-game Tier B validation, Phase 6 §3 X11 keyboard focus (unverified).
- **Client Core + FFI:** **~98 %** — audio FFI and the `.xcframework` script are done; `cw_session_send_hid` (touch/keyboard) still open.
- **Linux Reference Client:** **~90 %** — pairing/apps/resume/refresh added; `--hid` forwarding and async decode still open.
- **PrismPlay iOS Frontend:** **first pass in** (2026-11-30): `PrismPlay/Packages/PrismCellWarp` (Swift wrapper over `CellWarpFFI.xcframework`: Keychain identity, PIN pairing, app list + covers, VideoToolbox decode with chain-clean skip + per-frame ACK, Opus via `AudioConverter`, 250 Hz input, NWPathMonitor rebind) plus app wiring (`LaunchTarget.cellwarp`, Settings → CellWarp PC, `CellWarpStreamView`). Full app builds for the iOS Simulator; a live test in the Simulator paired with the real host over LAN, listed 20 apps, fetched a cover, negotiated audio and decoded 415 frames in 6 s at 1560×720 with 0 decode errors. Not yet done: Metal 120 Hz warp renderer (streams with warp off), trackpad/keyboard (`cw_session_send_hid`), on-device test, real-game run.

---

## 2. What Remains on the Host

1. **Real-game Tier B validation over real cellular** (P3) — once PrismPlay connects: FH6/Steam inside the headless session over 5G/LTE tethering; verify VideoToolbox keeps RPS anchors across skipped frames (see integration doc §6).
2. **RDNA 4 / VCN 5.0 Smart AV1** (P1, hardware pending) — design in [av1-smart-encoder-design.md](av1-smart-encoder-design.md).
3. **Headless compositor direct scanout** (P2) — bypass the GLES blit for a single fullscreen dmabuf surface (EGL high priority is done).
4. **X11 keyboard focus** (Phase 6 §3) — re-verify whether keys reach Xwayland clients; matters for touch-keyboard input into X11 launchers.
5. **Flaky `cellular_e2e` under parallel tests** — see `benchmarks/BACKLOG.md`.

---

## 3. What Needs to Be Done to Ease & Complete Adding CellWarp to PrismPlay

### A. Rust / FFI Side (Small Additions in This Repo)
1. **Done in Phase 7:** pairing (`cw_pair_generate_pin`, `cw_session_pair`), sessions/apps (`cw_session_query`, `cw_session_list_apps`, `cw_session_launch_app`, `cw_session_stop_app`, `cw_session_end`), `cw_session_offer_virtual_output`, `cw_session_poll_event`, per-frame ACK `cw_core_build_frame_feedback`, `CwEncodedFrame.chain_clean`, warp-before-video negotiation, cancel-safe control channel.
2. **Expose Audio in `crates/cellwarp-ffi`** — **done**: `cw_session_negotiate_audio`, `CwAudioBuffer` (`cw_audio_buffer_new/push/pop/free`); see integration doc §5a. Original notes:
   - Add `CwAudioConfig`, audio negotiation in `cw_session_connect` (or `cw_session_negotiate_audio`), `cw_core_push_audio_packet` (feeding `AudioJitterBuffer`), and a pop call returning the next Opus packet / PLC / silence action (`AudioPlayoutAction`). `cellwarp-client` has no Opus decoder (the Linux CLI uses libopus); on iOS decode with `AVAudioConverter` (`kAudioFormatOpus`, 48 kHz stereo, 20 ms frames) so no C library has to be cross-compiled. The host's audio sink is session-lifetime, so audio survives reconnects.
   - Add `cw_session_send_hid(...)` if PrismPlay will forward touch-trackpad/keyboard events over `UplinkHidDatagram`.
3. **One-Command `.xcframework` Build Script (`scripts/build_ios_xcframework.sh`)** — **done**, verified on macOS 27 / Xcode 27 (≈1 min, 20 MB framework; deletes its 400 MB build dir unless `CELLWARP_KEEP_TARGET=1`).
   - Cross-compile `cellwarp-ffi` for `aarch64-apple-ios` (device) and `aarch64-apple-ios-sim` (simulator) using `--release` (`libcellwarp_ffi.a`). Note the new `spake2` / `curve25519-dalek` dependencies are pure Rust.
   - Package `libcellwarp_ffi.a` + `crates/cellwarp-ffi/include/cellwarp_ffi.h` + `crates/cellwarp-ffi/include/module.modulemap` via `xcodebuild -create-xcframework` into `CellWarpFFI.xcframework`.
4. **Optional Thin Swift Package (`swift/CellWarpKit/`)**
   - Wrap the raw `CwClientCore` / `CwSession` C pointers in ARC-managed Swift classes (`deinit` calling `cw_core_free` / `cw_session_disconnect`) and free helpers for `CwAppStatus`/app lists.

### B. PrismPlay App Side (iOS / iPhone 15 Pro + GameSir X5 Lite)
0. **Follow [prismplay-host-integration.md](prismplay-host-integration.md)** for pairing, session resume, apps, recovery ACKs and the dirty-frame rule.
1. **Transport & Cellular Handoff (`NWPathMonitor`)**
   - Persist generated client Ed25519 cert/key (`cw_identity_generate`) in Keychain/AppSupport; pair with `cw_session_pair` and pin the returned host fingerprint.
   - Run a background recv loop calling `cw_session_recv_datagram`, routing by leading byte (`0x02` video slice -> `cw_core_push_video_slice`, `0x04` audio, `0x05` HUD mask -> `cw_core_push_hud_mask`, `0x07` warp telemetry -> `cw_core_push_warp_telemetry`).
   - Hook `NWPathMonitor.pathUpdateHandler` to call `cw_session_rebind_socket` whenever interface changes (Wi-Fi <-> 5G/LTE).
2. **Input (`GCController` -> `CwClientCore`)**
   - Read GameSir X5 Lite / USB-C controller via `GCController` (`extendedGamepad`), mapping normalized floats to full `i16` (`-32768..32767`) into `CwInputState` and calling `cw_core_push_input` on input events / high-rate poll, plus `cw_core_build_uplink_input` at 250 Hz over `cw_session_send_datagram`.
3. **Hardware Video Decode (`VideoToolbox`)**
   - Create `VTDecompressionSession` with `kVTDecompressionPropertyKey_RealTime = true`, `kVTDecompressionPropertyKey_MaximizePowerEfficiency = false`, and `CVPixelBuffer` Metal compatibility (`kCVPixelBufferMetalCompatibilityKey = true`).
   - Feed Annex-B HEVC access units from `cw_core_push_video_slice` (`CwEncodedFrame`, then `cw_encoded_frame_free`) **only when `chain_clean`**, attaching `frame.ack_input_seq` to the decoded `CVPixelBuffer`; send `cw_core_build_frame_feedback` for every decoded frame. On decode error, call `cw_core_notify_decode_error`.
4. **120 Hz ProMotion Warp Renderer (`Metal` + `CADisplayLink`)**
   - Import the latest decoded `CVPixelBuffer` (`NV12` / `P010` planes) zero-copy via `CVMetalTextureCacheCreateTextureFromImage`.
   - Upload `CwHudMask` (`cw_core_take_dirty_hud_mask` -> `cw_hud_mask_free`) into an `MTLPixelFormatR8Unorm` texture when dirty.
   - Every 120 Hz `CADisplayLink` tick, call `cw_core_compute_reprojection(core, displayedFrame.ackInputSeq, renderNowUs, &params)` and pass `CwWarpRenderParams` (`inv_homography_cols`, `uv_shift`, `overscan_min_uv`, `overscan_max_uv`, `hud_mask_enabled`) into the Metal fragment shader (sampling warped video UV clamped inside overscan bounds outside HUD-masked tiles).
5. **Audio Playout (`AVAudioEngine`)**
   - Feed decoded stereo 48 kHz PCM from `AudioJitterBuffer` into an `AVAudioSourceNode` / ring buffer.

---

## 4. Nice-to-Have Linux Reference Client Polish (`cellwarp-client-cli`, P2)
- Wire interactive `--hid` mouse/keyboard forwarding from `winit` events over `UplinkHidDatagram`.
- ~~Send `VirtualOutputOffer(refresh_mhz)` from CLI/panel refresh on session start.~~ Done (`--refresh-hz`).
- Move FFmpeg `avcodec_receive_frame` + NV12->RGBA download onto a bounded async decode worker (`sync_channel(1)`) so slice ingestion never waits ~4.2 ms during VAAPI decode.
