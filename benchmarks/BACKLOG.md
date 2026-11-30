# CellWarp Engineering Backlog (Post-Phase 6)

Prioritized follow-up work informed by Phase 6 characterization findings and [cellwarp-origin-chat.md](file:///home/alec/cellwarp/docs/cellwarp-origin-chat.md) (targeting PrismPlay mobile integration and desktop/cellular tail-latency elimination).

---

## P0 — PrismPlay iOS Client Foundation (`Phase 7: cellwarp-ffi` + Swift/Metal)

`cellwarp-protocol`, `cellwarp-transport`, `cellwarp-client`, and `cellwarp-telemetry` are already 100% free of Linux-specific (`evdev`/`wayland`/`vaapi`) dependencies and ready to package for `aarch64-apple-ios`.

- **`crates/cellwarp-ffi` (C-ABI `rlib`/`staticlib`/`cdylib` + C11 header & `module.modulemap`):** **[DONE]** Implemented in [lib.rs](file:///home/alec/cellwarp/crates/cellwarp-ffi/src/lib.rs) with C11 header [cellwarp_ffi.h](file:///home/alec/cellwarp/crates/cellwarp-ffi/include/cellwarp_ffi.h) and Swift module map [module.modulemap](file:///home/alec/cellwarp/crates/cellwarp-ffi/include/module.modulemap). Exposes panic-safe `cw_identity_generate` (TOFU Ed25519), synchronous `CwClientCore` (`InputRingBuffer`, `InputTransmitter`, `FrameReassembler` + RS/XOR FEC + SCReAM feedback, `ClientWarpController` 120 Hz Metal homography & HUD mask), and managed `CwSession` (`cw_session_connect`, datagram I/O, `cw_session_rebind_socket` for Wi-Fi↔5G QUIC migration).
  - *Remaining P0 packaging/Swift side:* Xcode/Swift `.xcframework` build script (`cargo build --target aarch64-apple-ios --release`) and PrismPlay Swift integration below.
- **iPhone 15 Pro (`A17 Pro`) Hardware Video + 120 Hz Metal Shader:**
  - `VideoToolbox` `VTDecompressionSession` with `kVTDecompressionPropertyKey_RealTime = true`, `kVTDecompressionPropertyKey_MaximizePowerEfficiency = false`, and explicit `CVMetalTextureCache` zero-copy import for both HEVC and AV1.
  - `Metal` 120 Hz ProMotion fragment shader sampling decoded textures + `128x72` RLE/raw HUD mask with `overscan` UV clamping and perspective homography matrix.
  - `GCController` (`16-bit` full-range axis readouts) for wired USB-C telescopic controllers (e.g. GameSir X5 Lite), preserving full `i16` precision into `InputRingBuffer`.

---

## P1 — Next-Gen Host Codec & Cellular Recovery Resilience

- **Reorder-Resistant OWD Minimum Filter in `OwdDelayTracker`:** **[DONE]** Implemented per-1s-bucket 2nd-minimum floor (`current_bucket_min2` / `effective_bucket_min` requiring >= 2 samples) in [scream.rs](file:///home/alec/cellwarp/crates/cellwarp-protocol/src/scream.rs) with unit test `owd_tracker_ignores_single_reorder_early_outlier` so single early reordered packets (`tc netem reorder`) no longer poison the 10-second `base_owd` baseline.
- **RDNA 4 / VCN 5.0 "Smart AV1" (`VaapiAv1Encoder`):**
  - Implement `VideoEncoder` for `VAProfileAV1Profile0` inside `crates/cellwarp-host/src/encode/` alongside runtime attribute probing (`VA_RC_CQP` OBU slice QP control, `VAConfigAttribEncIntraRefresh`, `VAConfigAttribEncROI`).
  - Rank AV1 above Smart HEVC during `VideoOffer`/`VideoAccept` negotiation **only when** both host `libva` confirms AV1 Rolling Intra-Refresh + ROI QP maps and the client (e.g., iPhone 15 Pro / A17 Pro via `VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1)`) advertises hardware AV1 decode; otherwise retain Smart HEVC automatically.
- **Resilient HEVC RPS / Error Concealment Without Mandatory IDR Wait:**
  - Phase 6 showed every unrecovered slice erasure on `cellular-edge` (5% loss + 1% reorder) stalls VAAPI decoding (`Could not find ref with POC X`, `curr_poc - 1` RPS) for `RTT + 300–350 ms IDR cooldown` (~400 ms gap > 250 ms), even with 45-frame RIR active.
  - Add ACK-tracked long-term/multi-reference selection (referencing the latest client-acknowledged complete frame on loss recovery so RIR heals corrupted CTUs smoothly over 45 frames without a 19 KB IDR burst) and pair client `decode.rs` with error-concealed output / faster feedback recovery.

---

## P2 — Host/Client Micro-Latency & Pinned Phase 5b Client Polish

- **Pinned Phase 5b `cellwarp-client-cli` Items:**
  - Interactive `--hid` mouse/keyboard forwarding from `winit` events over `UplinkHidDatagram` (already implemented on protocol & host compositor).
  - Sending `VirtualOutputOffer` with panel/CLI `refresh_mhz` (`--fps` / display refresh) and overscan geometry on session start so dynamic mode changes don't require `--headless-refresh` flags.
- **`HeadlessCompositor` Direct Scanout Bypass:**
  - Forward fullscreen XDG/Xwayland `wp_linux_dmabuf_v1` client buffers straight into `SingleSlotMailbox` when a single opaque fullscreen surface covers the output, bypassing the GLES blit pass (`EGL_IMG_context_priority = HIGH` as secondary mitigation for workstation GFX-ring stalls).
- **Client Pipelined Async Decode:**
  - Decouple FFmpeg `avcodec_receive_frame` + NV12→RGBA download from the QUIC datagram recv loop onto a dedicated bounded decode worker (`sync_channel(1)`) so client slice ingestion (`owd_tracker` / `reassembler`) never blocks `~4.2 ms` per frame during VAAPI decode.

---

## P3 — Tier B Real-Game & Isolated Benchmark Harness

- **Tier B Automated Game Benchmarking (FH5 / Nexus GDK):**
  - Run automated Forza Horizon 5 (ProtonGE Wayland vs Xwayland) and Nexus/Xodus GDK captures with `cwbench --host-gpu-scope` (isolating host encoder/compositor GPU utilization from a co-located Linux client renderer when benchmarking on a single workstation GPU).
- **Real Mobile / Cellular Field Capture & Isolated Host Baseline:**
  - Re-capture `wifi-baseline` on a clean VT/minimal compositor without desktop wallpaper/recorder load (`gpu_busy < 5%`) and benchmark over real 5G/LTE hotspot tethering once `cellwarp-ffi` + PrismPlay iOS client lands.
