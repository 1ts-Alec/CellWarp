# PrismPlay ↔ CellWarp Host Integration (Protocol v2)

For the agent building the PrismPlay iOS client. The host side is finished and
tested; this is the contract the Swift client should implement. Everything is
reachable through `crates/cellwarp-ffi` (`include/cellwarp_ffi.h`), and the
Linux reference client (`cellwarp-client-cli`) exercises every flow below, so
you can compare behaviour against it.

Operator-facing docs: [`host-daemon.md`](host-daemon.md).

---

## 1. What v2 adds (summary)

| feature | client obligation |
|---|---|
| **PIN pairing** | first run: `cw_pair_generate_pin` → show PIN → `cw_session_pair` → persist host fingerprint |
| **Persistent sessions / resume** | after connect, `cw_session_query` → `resumed`; reconnect on transport loss |
| **App catalog** | `cw_session_list_apps`, `cw_session_get_app_cover`, `cw_session_launch_app`, `cw_session_stop_app` |
| **Explicit end** | "Quit game" → `cw_session_end`; plain `cw_session_disconnect` leaves the game running |
| **ACK-driven recovery** | send `cw_core_build_frame_feedback` for **every decoded frame** |
| **Clean-chain flag** | skip decoding frames with `CwEncodedFrame.chain_clean == false` (§6) |
| **Panel shape + refresh** | `cw_session_offer_virtual_output(…)` with a size in the **phone's own aspect ratio** (§2a) and 120000 mHz on ProMotion |
| **Async events** | poll `cw_session_poll_event` on a background thread |
| **Audio** | `cw_session_negotiate_audio` → `cw_audio_buffer_push` / `cw_audio_buffer_render` (PCM, libopus PLC built in) (§5a) |

`PROTOCOL_VERSION` is now `2`. Clients accept any host ≥ 1; v2 features
require `CwNegotiatedSession.protocol_version >= 2`.

### The host you'll be testing against

* Runs as the systemd user service `cellwarp-host` on the PC
  (`192.168.12.151`), stream on **UDP 47990** (QUIC). The LAN firewall rule
  for UDP 47990 is still to be added on the PC
  (`sudo ufw allow from 192.168.12.0/24 to any port 47990 proto udp`); over
  cellular it needs a router port-forward or Tailscale.
* `CwSessionConfig.server_name`: any string (use `"host"`). Trust comes from
  the pinned fingerprint, not the TLS name.
* Headless display at 120 Hz, 8 % overscan, audio on, 5-minute linger.
* Pairing approval happens on the PC: the web UI's **PIN** page
  (`https://<pc>:47991`) or `cellwarp-host pair`.
* App ids are slugs like `forza-horizon-6`; always take them from
  `cw_session_list_apps`, never hard-code.
* Build the library for Xcode with `scripts/build_ios_xcframework.sh` (on the
  Mac; needs rustup targets `aarch64-apple-ios` + `aarch64-apple-ios-sim`) →
  `dist/CellWarpFFI.xcframework` (static lib + `cellwarp_ffi.h` + module map,
  `import CellWarpFFI` in Swift).

---

## 2. Connection lifecycle

```text
             first run / NOT_PAIRED
   ┌──────────────────────────────────────────┐
   ▼                                          │
 [Pair] ── cw_session_pair ok ──► store host fp in Keychain
   │                                          │
   ▼                                          │
 [Connect] cw_session_connect(expected_host_fingerprint = stored fp)
   │   └─ CW_STATUS_NOT_PAIRED ───────────────┘
   ▼
 cw_session_offer_virtual_output(panel w/h, 120000)    (optional, v2)
 cw_session_query ──► resumed && app.state == RUNNING ? ─► [Streaming]
   │ no
   ▼
 cw_session_list_apps → user picks → cw_session_launch_app ─► [Streaming]

 [Streaming] events (cw_session_poll_event):
   CW_EVENT_APP_STATUS (EXITED/FAILED) → back to app picker
   CW_EVENT_CONNECTION_CLOSED:
       close_code 0 / timeout      → reconnect with backoff → resumes
       CW_CLOSE_SUPERSEDED         → another device took over: stop, don't reconnect
       CW_CLOSE_SESSION_ENDED      → session over: go to app picker / home
       CW_CLOSE_NOT_PAIRED         → device was unpaired: pairing UI
   NWPathMonitor interface change  → cw_session_rebind_socket (QUIC migration);
                                     if the connection still dies → reconnect
   App backgrounded (iOS kills sockets) → on foreground: reconnect → resumed
   User "Quit game"  → cw_session_end, then cw_session_disconnect
   User "Disconnect" → cw_session_disconnect (game keeps running ≤ linger_secs)
```

The host keeps a detached session for `CwSessionInfo.linger_secs` (default
300 s; `0` = ends on disconnect; `UINT32_MAX` = until ended). Show that in the
UI ("Game keeps running for 5 min").

---

## 2a. Matching the phone's aspect ratio

The host has no fixed resolution: its headless display is created at whatever
size the client asks for, so the game renders natively at the phone's shape
(no letterbox, no stretch). Send it in **both** places, before launching:

* `CwSessionConfig.video.width/height` **and** `.warp.nominal_width/nominal_height`
  = `w`/`h` before `cw_session_connect`, so the first stream already has the
  right shape;
* then `cw_session_offer_virtual_output(s, w, h, 120000, overscan, …)` right
  after connect (sets the refresh rate; same `w`/`h`, so no extra resize).

Pick `w × h` = the panel's aspect at a streaming height, not the native
pixel count: e.g. iPhone 15/16 Pro (2556 × 1179, 19.5:9) → **1560 × 720**
(or 1872 × 864 on good links). Use landscape (`w > h`), even numbers, and the
ratio from `UIScreen.nativeBounds` (pixels, portrait-oriented: swap). Ignore
the safe area: stream the full panel and let the game's own HUD margins handle
the notch/Dynamic Island.

The host adds its overscan border and 16-aligns, so the reply is bigger
(1560 × 720 → 1824 × 848 at 8 %); the decoder gets that size, and the warp
crop (`overscan_uv_margin`) brings it back to exactly `w × h` on screen.

Verified on the host 2026-11-30: 1560 × 720 @120, 2556 × 1179 @120 and
1680 × 720 (21:9) each streamed 240 frames clean. Caveats: games that only
support 16:9 will pillarbox inside the stream; changing the size mid-game
(e.g. resuming from a different device) resizes the display under the running
game, which most games handle but some only on restart.

---

## 3. Pairing

```c
char *pin = cw_pair_generate_pin();          // "482913" → display as "482 913"
char *host_fp = NULL;
CwStatus st = cw_session_pair(&cfg, pin, 150000 /* ms */, &host_fp);
// CW_STATUS_OK            → save host_fp (Keychain), use as cfg.expected_host_fingerprint
// CW_STATUS_PAIRING_FAILED → rejected, expired, or wrong PIN: offer retry with a NEW pin
// CW_STATUS_NO_DATA        → timed out waiting for the host user
cw_string_free(pin); cw_string_free(host_fp);
```

* `cfg` is the normal `CwSessionConfig` (video/warp ignored). Leave
  `expected_host_fingerprint` NULL for first contact (TOFU); SPAKE2 binds the
  fingerprint the client saw to the PIN, so a MITM fails instead of being
  trusted. Set it when re-pairing a known host.
* `client_name` is what the host user sees ("PrismPlay — Alec's iPhone").
* Persist the client identity (`cw_identity_generate`) **before** pairing and
  never regenerate it: the host pins that certificate.
* Instruct the user: "On your PC, open CellWarp's PIN page and enter this
  PIN". The PC shows a desktop notification when the request arrives; the web
  UI (`https://<pc>:47991`, PIN page) and `cellwarp-host pair` both accept it.
  One attempt per request: after a wrong PIN, generate a new PIN and retry.

---

## 4. Connecting and the control channel

`cw_session_connect` performs Hello → **Warp → Video** (warp first so the host
sizes the overscanned virtual output before the pipeline starts). It returns
`CW_STATUS_NOT_PAIRED` for an unknown device.

After connect, a background task owns the control stream; these calls are
synchronous request/response with a timeout and serialize with each other:

| call | notes |
|---|---|
| `cw_session_query(s, ms, &info)` | `resumed`, `can_launch_apps`, `linger_secs`, current `app` |
| `cw_session_list_apps(s, ms, &apps, &n)` / `cw_app_list_free` | `{id, name, cover_etag}` (`cover_etag == 0`: no cover) |
| `cw_session_get_app_cover(s, id, ms, &cover)` / `cw_app_cover_free` | portrait cover bytes (`CW_IMAGE_JPEG/PNG/WEBP`); cache on device by `(id, cover_etag)` and only refetch when the etag changes. ~230 KB each: fetch while browsing, not mid-stream |
| `cw_session_launch_app(s, id, ms, &status)` | `CW_STATUS_REFUSED` + `status.message` if another app runs / unknown id |
| `cw_session_stop_app(s, ms, &status)` | session stays up |
| `cw_session_end(s, ms)` | stops the app and ends the session; host closes the connection |
| `cw_session_offer_virtual_output(s, w, h, mhz, overscan, ms, &w, &h, &mhz)` | returns applied (overscanned) size; `0x0` = no headless display |
| `cw_session_poll_event(s, ms, &ev)` | `CW_STATUS_NO_DATA` when idle; keep `ms` short (100–250) |

Free every returned `CwAppStatus` (inside `CwSessionInfo`/`CwSessionEvent`
too) with `cw_app_status_free`.

Recommended threading: one background thread loops `cw_session_poll_event(s,
200, …)`; UI actions call the request functions from another thread (they
wait at most one poll interval for the lock).

`CW_EVENT_STREAM_ADAPTATION` reports the host's SCReAM target fps/bitrate —
useful for an on-screen stats overlay; no action required.

---

## 5. Datagram loop (unchanged routing, one new obligation)

| leading byte | handler |
|---|---|
| `0x02` video slice | `cw_core_push_video_slice` → `CwEncodedFrame` → VideoToolbox |
| `0x04` audio | `cw_audio_buffer_push` (§5a) |
| `0x05` HUD mask | `cw_core_push_hud_mask` |
| `0x07` warp telemetry | `cw_core_push_warp_telemetry` |

Uplink:

* input every 4 ms (250 Hz): `cw_core_build_uplink_input` → send;
* network feedback every ~25 ms: `cw_core_build_network_feedback` → send;
* **new — per decoded frame**: after VideoToolbox outputs a frame, call
  `cw_core_build_frame_feedback(core, &frame, decode_ts_us, buf, cap, &len)`
  and send it (24 bytes). Frames with an intact chain carry
  `FEEDBACK_FLAG_REF_CLEAN`; those ACKs are what let the host answer a loss
  with a ~P-frame-sized recovery frame instead of an IDR. Without them,
  recovery silently falls back to IDRs (works, but slower and burstier).
* decode error (`kVTVideoDecoderBadDataErr`, missing reference) →
  `cw_core_notify_decode_error(core)`; the next network feedback asks the host
  for recovery. Do **not** send frame feedback for frames that failed.

Only metadata is read by `cw_core_build_frame_feedback`, so call it after
`cw_encoded_frame_free` if convenient (keep the struct).

---

## 5a. Audio

```c
CwAudioConfig ac;
cw_session_negotiate_audio(s, 0 /* host default */, 2000, &ac);   // after connect
CwAudioBuffer *ab = cw_audio_buffer_new(2, 16, ac.sample_rate_hz * ac.frame_duration_ms / 1000);
// datagram thread:  if (buf[0] == 0x04) cw_audio_buffer_push(ab, buf, len);
// audio render thread, every 20 ms of output needed:
float pcm[1920]; size_t frames;
if (cw_audio_buffer_render(ab, pcm, 1920, &frames) != CW_STATUS_OK) {
    /* still filling: play 960 frames of silence */
}
/* else: pcm holds `frames` interleaved stereo 48 kHz samples */
```

* `cw_audio_buffer_render` decodes with a bundled libopus, so nothing on the
  platform side decodes Opus. A lost packet is concealed (Opus PLC continues
  the last sound and fades it, instead of a 20 ms hole); silence keep-alives
  play as zeros without PLC.
* The buffer adapts: a late packet (nothing newer queued yet) is concealed
  and still played when it lands, and raises the playout depth by a frame
  (up to half of `max_depth_frames`); the depth decays after 10 s without an
  underrun, and a buffer left over-full sheds a frame. `cw_audio_buffer_stats`
  reports concealed frames, underruns and the current depth.
* The host adapts the Opus rate to the link: 32 kbps below 0.6 Mbps, 48 below
  1.2, 64 below 2, 96 above, capped by its `--audio-bitrate-kbps` (default 96).
  It is CELT-only (lowest delay), which has no in-band FEC; PLC covers loss.
* `cw_audio_buffer_pop` still hands out raw Opus packets (`CW_AUDIO_*`
  actions) for a client that brings its own decoder; use one or the other.
* Pull-driven: render from the audio callback (PrismPlay's
  `CellWarpAudioPlayer` does this into an `AVAudioSourceNode`).
* Audio survives reconnects (the host's sink is session-lifetime); negotiate
  again after every `cw_session_connect`.

---

## 6. Displaying frames after a loss (`chain_clean`)

When a frame is lost, later P-frames reference a picture the client never got
(or got corrupt) until a frame flagged `CW_VIDEO_FLAG_RECOVERY` (or IDR)
arrives — typically one RTT later. `CwEncodedFrame.chain_clean` tracks this.

Required policy:

1. **Do not feed frames with `chain_clean == false` to the decoder.** Drop
   them (no frame feedback either) until a frame with `CW_VIDEO_FLAG_RECOVERY`
   or `CW_VIDEO_FLAG_IDR` arrives; `chain_clean` becomes `true` exactly then.
2. Meanwhile keep **presenting the last clean frame**, reprojected by the
   120 Hz warp (camera motion still tracks the stick).

Why this is required, not a preference: a dirty frame's RPS names pictures the
decoder never received. FFmpeg's VAAPI path fails to construct that RPS and,
because it clears all reference marks first, evicts the host's anchor with it;
the recovery frame then has nothing to reference and the stream stalls until an
IDR. This was measured on the Linux client (`cellular-edge` dropped to 130 of
611 frames decoded before the client skipped dirty frames). VideoToolbox's
behaviour with missing references is undocumented; skipping keeps its DPB
exactly as of the last clean frame, whose RPS (by host construction) still
lists the confirmed anchor, so the recovery frame always decodes.

The host validated anchor survival with FFmpeg by dropping every frame between
anchor and recovery (`crates/cellwarp-host/tests/rps_recovery_gpu.rs`). Verify
the same on VideoToolbox early (drop frames deliberately in a debug build).

## 7. Video stream facts (host side)

* HEVC Main/Main10, Annex-B, single slice per picture, no B-frames, POC LSB 8
  bits, `sps_max_dec_pic_buffering = 6` (prev + confirmed anchor + up to 3 candidates),
  VUI BT.709 limited range, 45-frame rolling intra-refresh, IDR only at start /
  resize / explicit request / recovery fallback.
* VPS/SPS/PPS precede every IDR. Resolution changes (VirtualOutputOffer,
  VideoOffer re-offer) arrive as a new IDR with new parameter sets: recreate
  the `VTDecompressionSession` format description when the SPS changes.
* AV1 is not implemented yet (see [`av1-smart-encoder-design.md`](av1-smart-encoder-design.md));
  offer HEVC.

---

## 8. New protocol elements (for reference)

Control messages (reliable stream, `[type u8][len u16 LE][payload]`):

| type | message | direction |
|---|---|---|
| 0x11 / 0x12 | `SessionQuery` / `SessionInfo{resumed, can_launch_apps, linger_secs, app}` | C→H / H→C |
| 0x13 / 0x14 | `ListApps` / `AppList([{id, name}])` | C→H / H→C |
| 0x15 | `LaunchApp{app_id}` → `AppStatus` | C→H |
| 0x16 | `StopApp` → `AppStatus` | C→H |
| 0x17 | `AppStatus{app_id, state, pid, exit_code, message}` (reply **and** async push on exit) | H→C |
| 0x18 / 0x19 | `EndSession` / `SessionEnded` | C→H / H→C |
| 0x1A–0x1D | `PairRequest` / `PairChallenge` / `PairConfirm` / `PairResult` | both |
| 0x1E / 0x1F | `GetAppCover{app_id}` / `AppCoverChunk{app_id, cover_etag, format, total_len, offset, data ≤ 3584 B}` (streamed back-to-back; `total_len == 0` = no cover) | C→H / H→C |
| 0x0F / 0x10 | `VirtualOutputOffer` / `VirtualOutputAccept` (now handled by the host) | C→H / H→C |

Flags: `VIDEO_FLAG_RECOVERY = 1<<4` (slice header), `FEEDBACK_FLAG_REF_CLEAN = 1<<1`
(`UplinkFeedbackDatagram`). Close codes: `0x4E50` not paired, `0x5355`
superseded, `0x5345` session ended, `0x5044` pairing done.

---

## 9. Testing against the host without PrismPlay

The installed service is already listening on 47990. With the reference
client (on the PC itself, or any Linux box on the LAN once UDP 47990 is open):

```bash
C="cellwarp-client-cli --server 192.168.12.151:47990 --data-dir $HOME/.local/share/cw-client"
$C --pair                         # prints a PIN: enter it on the web UI's PIN page
$C --list-apps
$C --video-window --app forza-horizon-6 --width 1560 --height 720 --refresh-hz 120
$C --video-window                 # resumes the running game
$C --headless-decode --duration-secs 5 --end-session-on-exit
```

Netem profiles for client tuning: `sudo ./scripts/characterize.sh --profile
cellular-rtt-step|cellular-drive|cellular-edge … --gate`.
