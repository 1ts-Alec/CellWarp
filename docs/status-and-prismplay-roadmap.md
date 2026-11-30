# CellWarp Project Status & PrismPlay Integration Roadmap

_Snapshot as of 2026-11-30 (post-Phase 6 completion + P0 `cellwarp-ffi` scaffold)._

---

## 1. Where the Project Stands Today

All **Phases 1–6** are complete, characterized on real AMD RX 6750 XT hardware, and verified offline:
- **Workspace verification:** `102 passed, 0 failed` (`XDG_RUNTIME_DIR=/run/user/1000 cargo test --workspace --offline`), `0` clippy warnings (`-D warnings`), and C11 header syntax verified for `crates/cellwarp-ffi/include/cellwarp_ffi.h`.
- **9 workspace crates:**
  - **Cross-platform (zero Linux-only deps, `aarch64-apple-ios`-ready):**
    - `cellwarp-protocol`: Zero-copy wire datagrams (`0x01`–`0x08`), 16-bit input deduplicator & anti-deadzone, Cauchy Reed-Solomon + XOR FEC, SCReAM OWD-gradient controller with reorder-resistant `min2` baseline filter, `128x72` RLE/bitpack HUD mask codec, camera calibration, control messages.
    - `cellwarp-transport`: `quinn` RFC 9221 unreliable datagrams capped to `1200` B MTU, Ed25519 mTLS TOFU certificate pinning (`DeviceIdentity::from_pem`, `CertFingerprint`), `UnblockedCellularController`, and `ClientEndpoint::migrate_to_new_socket` for QUIC Connection Migration.
    - `cellwarp-client`: `InputRingBuffer` (1,000 Hz), `InputTransmitter` (250 Hz + 3-snapshot history), `FrameReassembler` (FEC + SCReAM feedback + 350 ms IDR cooldown), `AudioJitterBuffer` (Opus + in-band FEC), `ClientWarpController` (120 Hz perspective inverse homography + washout + HUD mask).
    - `cellwarp-telemetry`: Monotonic clock, log-bucket latency histograms, per-frame host/client trace CSV & JSON baseline comparison.
    - `cellwarp-ffi`: Panic-safe C-ABI (`rlib`, `staticlib`, `cdylib`) + C11 header (`include/cellwarp_ffi.h`) + Swift module map (`include/module.modulemap`).
  - **Linux host & tooling:**
    - `cellwarp-host`: Capture (`portal`, `pw-node`, `headless`, `test-pattern`, `interactive-test`), zero-copy VAAPI VPP + HEVC encode (`VA_RC_CQP` with per-frame `slice_qp_delta` breaking Mesa's 1,201 kbps floor), Bresenham 45-frame Rolling Intra-Refresh, gameplay ROI QP maps, SCReAM + wire-rate packet pacer, PipeWire Opus audio, GPU optical-flow camera-gain & HUD mask analyzer, 16-bit `/dev/uinput` + private HID seat.
    - `cellwarp-session`: Embedded Smithay headless Wayland + isolated Xwayland compositor (`private XDG_RUNTIME_DIR`, dynamic `VirtualOutputMode` resize/overscan, game launcher, `.evemu` macro replay).
    - `cellwarp-client-cli`: Reference Linux Vulkan (`ash` + `winit`) 120 Hz warp client, FFmpeg/VAAPI decoder, `evdev` gamepad, `cpal` audio, headless decode mode.
    - `cellwarp-bench` (`cwbench`): Netem namespace harness + pass/fail regression gate (`benchmarks/baselines/{wifi-baseline,cellular-typical,cellular-edge}.json`).

### Completion Estimates
- **Host (`cellwarp-host` + `cellwarp-session`):** **~85–90%** (core streaming, cellular adaptation, headless isolation, and RX 6750 XT VAAPI Smart HEVC are working and benchmarked).
- **Cross-platform Client Core + FFI (`cellwarp-client` + `cellwarp-ffi`):** **~90–95%** (ready for Swift/Xcode packaging; missing audio FFI + `.xcframework` build script).
- **Linux Reference Client (`cellwarp-client-cli`):** **~85%** (missing minor Phase 5b CLI polish).
- **PrismPlay iOS Frontend (Swift / Metal / VideoToolbox / GCController):** **~0%** (Rust/C-ABI boundary is ready, Swift/Apple side not yet written).

---

## 2. What Needs to Be Done to Finish the Host / Server

Ordered from highest real-world impact to nice-to-have:

1. **Resilient HEVC RPS / Error Concealment Without Mandatory IDR Wait (P1)**
   - _Current gap:_ On `cellular-edge` (5% loss + 1% reorder), any unrecovered frame stalls decoding for ~400 ms (`RTT + 300–350 ms` IDR cooldown) because `vaapi.rs` references `curr_poc - 1` (`Could not find ref with POC X`).
   - _Work:_ Track client-acknowledged complete frames and select an ACKed reference frame on loss recovery so 45-frame Rolling Intra-Refresh heals corrupted CTUs smoothly without a ~19 KB IDR spike.
2. **Real-Game Tier B Validation & Host Daemon UX (P3)**
   - _Work:_ Run real ProtonGE / Steam games (e.g., Forza Horizon 5, Nexus GDK) end-to-end inside `cellwarp-session` (`--capture headless`) over real 5G/LTE tethering once PrismPlay connects.
   - _Daemon ergonomics:_ Add a simple pairing UX (e.g., one-shot `--pair` / QR or short fingerprint display + auto-trust workflow), clean reconnect/session-resume handling when a mobile client drops and reconnects mid-game, and an optional `systemd --user` service unit.
3. **Headless Compositor Direct Scanout & Priority EGL (P2)**
   - _Current gap:_ `HeadlessCompositor` always runs a GLES blit pass, which can contend with heavy workstation/game GPU workloads.
   - _Work:_ Forward single opaque fullscreen `wp_linux_dmabuf_v1` surfaces straight into `SingleSlotMailbox` (direct scanout bypass) and request `EGL_IMG_context_priority = HIGH`.
4. **RDNA 4 / VCN 5.0 "Smart AV1" (`VaapiAv1Encoder`) (P1)**
   - _Work:_ Implement `VideoEncoder` for `VAProfileAV1Profile0` in `crates/cellwarp-host/src/encode/` with runtime `libva` probing (`VA_RC_CQP` OBU slice QP, `VAConfigAttribEncIntraRefresh`, `VAConfigAttribEncROI`). Rank AV1 above Smart HEVC during `VideoOffer`/`VideoAccept` **only when** both host `libva` confirms AV1 RIR + ROI and the client (e.g., iPhone 15 Pro / A17 Pro) advertises hardware AV1 decode.

---

## 3. What Needs to Be Done to Ease & Complete Adding CellWarp to PrismPlay

### A. Rust / FFI Side (Small Additions in This Repo)
1. **Expose Audio in `crates/cellwarp-ffi`**
   - Currently `cellwarp-ffi` wraps session/transport, input, video/FEC/SCReAM feedback, warp telemetry, HUD mask, and 120 Hz reprojection — **not audio yet**.
   - Add `CwAudioConfig`, `cw_session_negotiate_audio` (or include `AudioStreamConfig` in `cw_session_connect` / `CwNegotiatedSession`), `cw_core_push_audio_packet` (feeding `AudioJitterBuffer`), and `cw_core_pop_audio_pcm` (returning decoded `i16`/`f32` stereo samples or Opus frames for `AVAudioEngine`).
   - Add `cw_session_send_hid(...)` if PrismPlay will forward touch-trackpad/keyboard events over `UplinkHidDatagram`.
2. **One-Command `.xcframework` Build Script (`scripts/build_ios_xcframework.sh`)**
   - Cross-compile `cellwarp-ffi` for `aarch64-apple-ios` (device) and `aarch64-apple-ios-sim` (simulator) using `--release` (`libcellwarp_ffi.a`).
   - Package `libcellwarp_ffi.a` + `crates/cellwarp-ffi/include/cellwarp_ffi.h` + `crates/cellwarp-ffi/include/module.modulemap` via `xcodebuild -create-xcframework` into `CellWarpFFI.xcframework` so PrismPlay only needs to drag-and-drop one `.xcframework` (or reference a local Swift Package `Package.swift` binaryTarget).
3. **Optional Thin Swift Package (`swift/CellWarpKit/`)**
   - Wrap the raw `CwClientCore` / `CwSession` C pointers in ARC-managed Swift classes (`deinit` calling `cw_core_free` / `cw_session_disconnect`) and Swift `Data`/struct helpers so PrismPlay's app target never touches `UnsafeMutablePointer` or manual `cw_*_free` calls.

### B. PrismPlay App Side (iOS / iPhone 15 Pro + GameSir X5 Lite)
1. **Transport & Cellular Handoff (`NWPathMonitor`)**
   - Persist generated client Ed25519 cert/key (`cw_identity_generate`) in Keychain/AppSupport and pin host SHA-256 fingerprint via TOFU.
   - Run a background recv loop calling `cw_session_recv_datagram`, routing by leading byte (`0x02` video slice -> `cw_core_push_video_slice`, `0x04` audio, `0x05` HUD mask -> `cw_core_push_hud_mask`, `0x07` warp telemetry -> `cw_core_push_warp_telemetry`).
   - Hook `NWPathMonitor.pathUpdateHandler` to call `cw_session_rebind_socket` whenever interface changes (Wi-Fi <-> 5G/LTE).
2. **Input (`GCController` -> `CwClientCore`)**
   - Read GameSir X5 Lite / USB-C controller via `GCController` (`extendedGamepad`), mapping normalized floats to full `i16` (`-32768..32767`) into `CwInputState` and calling `cw_core_push_input` on input events / high-rate poll, plus `cw_core_build_uplink_input` at 250 Hz over `cw_session_send_datagram`.
3. **Hardware Video Decode (`VideoToolbox`)**
   - Create `VTDecompressionSession` with `kVTDecompressionPropertyKey_RealTime = true`, `kVTDecompressionPropertyKey_MaximizePowerEfficiency = false`, and `CVPixelBuffer` Metal compatibility (`kCVPixelBufferMetalCompatibilityKey = true`).
   - Feed Annex-B HEVC (or AV1) access units from `cw_core_push_video_slice` (`CwEncodedFrame`, then immediately `cw_encoded_frame_free`), attaching `frame.ack_input_seq` to the decoded `CVPixelBuffer`. On decode error, call `cw_core_notify_decode_error` and send `cw_core_build_network_feedback`.
4. **120 Hz ProMotion Warp Renderer (`Metal` + `CADisplayLink`)**
   - Import the latest decoded `CVPixelBuffer` (`NV12` / `P010` planes) zero-copy via `CVMetalTextureCacheCreateTextureFromImage`.
   - Upload `CwHudMask` (`cw_core_take_dirty_hud_mask` -> `cw_hud_mask_free`) into an `MTLPixelFormatR8Unorm` texture when dirty.
   - Every 120 Hz `CADisplayLink` tick, call `cw_core_compute_reprojection(core, displayedFrame.ackInputSeq, renderNowUs, &params)` and pass `CwWarpRenderParams` (`inv_homography_cols`, `uv_shift`, `overscan_min_uv`, `overscan_max_uv`, `hud_mask_enabled`) into the Metal fragment shader (sampling warped video UV clamped inside overscan bounds outside HUD-masked tiles).
5. **Audio Playout (`AVAudioEngine`)**
   - Feed decoded stereo 48 kHz PCM from `AudioJitterBuffer` into an `AVAudioSourceNode` / ring buffer.

---

## 4. Nice-to-Have Linux Reference Client Polish (`cellwarp-client-cli`, P2)
- Wire interactive `--hid` mouse/keyboard forwarding from `winit` events over `UplinkHidDatagram`.
- Send `VirtualOutputOffer(refresh_mhz)` from CLI/panel refresh on session start.
- Move FFmpeg `avcodec_receive_frame` + NV12->RGBA download onto a bounded async decode worker (`sync_channel(1)`) so slice ingestion never waits ~4.2 ms during VAAPI decode.
