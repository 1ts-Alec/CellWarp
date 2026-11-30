# Smart AV1 (`VaapiAv1Encoder`) — Design Notes (not implemented)

Deferred until the RDNA 4 card (VCN 5.0) is installed: AV1 encode cannot be
developed or validated on the RX 6750 XT (VCN 3.0 is AV1 *decode*-only). This
records what the encoder must do so it can be built quickly later. Background
and the HEVC-vs-AV1 reasoning are in [`cellwarp-origin-chat.md`](cellwarp-origin-chat.md).

## Goal and ranking rule

AV1 is only worth using when it is *as cellular-smart as Smart HEVC*. Rank it
first **only if all hold**, otherwise stay on HEVC automatically:

1. libva exposes `VAProfileAV1Profile0` + `VAEntrypointEncSlice` (or `EncSliceLP`);
2. `VAConfigAttribEncIntraRefresh` reports rolling/row refresh;
3. `VAConfigAttribEncROI` reports ≥ 3 regions with QP-delta (`roi_rc_qp_delta_support`);
4. CQP with per-frame base QIndex works (so the software rate loop from Phase 6
   Fix 15–16 applies; CBR on Mesa had a bitrate floor for HEVC — re-check AV1);
5. arbitrary reference selection works (needed for ACK-driven recovery, below);
6. the client advertises hardware AV1 decode (iPhone 15 Pro+: `VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1)`).

## Negotiation (protocol work needed)

`VideoOffer` carries a single `codec`. Add client capability advertisement
without breaking v2 peers, e.g. a new control message
`CodecCapabilities { hw_decode: bitmask(HEVC|AV1|H264), max_width, max_height }`
sent before `VideoOffer`, and let the host override `codec` in `VideoAccept`
(clients must then configure the decoder from the *accepted* codec — the FFI
already returns `CwNegotiatedSession.video.codec`). Extend
`GpuEncoderCapabilities` with per-codec RIR/ROI/CQP/ref-selection flags from
`probe_vaapi_capabilities`.

## Encoder implementation (`crates/cellwarp-host/src/encode/vaapi_av1.rs`)

Mirror `VaapiHevcEncoder`:

* **Input path**: identical zero-copy DMA-BUF import + VPP to NV12/P010.
* **Bitstream**: packed headers for the OBU sequence header (on keyframes and
  resizes) and frame headers (`VA_ENC_PACKED_HEADER_SEQUENCE |
  VA_ENC_PACKED_HEADER_PICTURE` as Mesa requires for AV1); temporal delimiters
  per frame. Low-delay only: no alt-ref/hidden frames, `enable_order_hint` on,
  `show_frame = 1` everywhere, no frame reordering.
* **Rate control**: `VA_RC_CQP`, base `base_qindex` per frame from the same
  feed-forward/feedback loop (map the HEVC QP 0–51 controller to qindex 0–255
  roughly ×5).
* **Rolling intra-refresh**: `VAEncMiscParameterRIR` (row mode) with the same
  Bresenham 45-frame schedule over 64×64 superblock rows.
* **ROI**: `VAEncMiscParameterBufferROI` with `build_roi_map(..., block_align = 64)`.
* **ACK-driven recovery**: reuse `encode::refs::RefManager` unchanged. AV1 maps
  it onto its 8 reference slots: keep `prev`, the confirmed anchor and pending
  candidates in `ref_frame_idx`/`refresh_frame_flags` (only the chosen reference
  in `ref_frame_ctrl_l0`), and emit recovery frames as inter frames that
  reference only the anchor slot. `refresh_frame_flags` must never overwrite a
  slot holding a retained anchor. Error-resilient mode (`error_resilient_mode =
  1` on recovery frames, `primary_ref_frame = NONE`) avoids CDF/context
  dependence on lost frames.
* **Fallbacks**: any probe failure → return `EncodeError::Unsupported` so
  `create_best_encoder` stays on HEVC.

## Validation plan (on the RDNA 4 machine)

1. Port `tests/rps_recovery_gpu.rs` to AV1 (decode with `ffmpeg -c:v libdav1d`):
   lossy stream must decode error-free and the recovery frame must match a clean
   encode (≥ 30 dB).
2. `vaapi_video_e2e.rs`-style loopback with the Linux client (FFmpeg/VAAPI AV1 decode).
3. `characterize.sh` on `cellular-typical`/`cellular-edge`/`cellular-rtt-step`
   comparing AV1 vs HEVC at equal bitrate (PSNR/VMAF on `pan-hud`, frame size
   distribution, encode p99). Ship AV1 as preferred only if it wins at
   1.5–4 Mbps without worse tail latency.
