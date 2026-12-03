#ifndef CELLWARP_FFI_H
#define CELLWARP_FFI_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define CW_CODEC_HEVC 1
#define CW_CODEC_AV1  2
#define CW_CODEC_H264 3

#define CW_VIDEO_FLAG_INTRA_REFRESH (1u << 0)
#define CW_VIDEO_FLAG_FEC_PARITY    (1u << 1)
#define CW_VIDEO_FLAG_END_OF_FRAME  (1u << 2)
#define CW_VIDEO_FLAG_IDR           (1u << 3)
/* Protocol v2: recovery P-frame referencing a client-confirmed anchor. */
#define CW_VIDEO_FLAG_RECOVERY      (1u << 4)

/* App lifecycle states (CwAppStatus.state). */
#define CW_APP_IDLE    0
#define CW_APP_RUNNING 1
#define CW_APP_EXITED  2
#define CW_APP_FAILED  3

/* CwSessionEvent.kind */
#define CW_EVENT_APP_STATUS         1
#define CW_EVENT_STREAM_ADAPTATION  2
#define CW_EVENT_SESSION_ENDED      3
#define CW_EVENT_CONNECTION_CLOSED  4

/* QUIC application close codes (CwSessionEvent.close_code). Do not
 * auto-reconnect after SUPERSEDED or SESSION_ENDED. */
#define CW_CLOSE_NOT_PAIRED    0x4E50u
#define CW_CLOSE_SUPERSEDED    0x5355u
#define CW_CLOSE_SESSION_ENDED 0x5345u

typedef enum CwStatus {
    CW_STATUS_OK = 0,
    CW_STATUS_NULL_POINTER = 1,
    CW_STATUS_INVALID_UTF8 = 2,
    CW_STATUS_BUFFER_TOO_SMALL = 3,
    CW_STATUS_PROTOCOL_ERROR = 4,
    CW_STATUS_TRANSPORT_ERROR = 5,
    CW_STATUS_CLIENT_ERROR = 6,
    CW_STATUS_NO_DATA = 7,
    CW_STATUS_PANIC = 8,
    CW_STATUS_NOT_PAIRED = 9,
    CW_STATUS_PAIRING_FAILED = 10,
    CW_STATUS_REFUSED = 11
} CwStatus;

typedef struct CwInputState {
    uint16_t buttons;
    uint8_t lt;
    uint8_t rt;
    int16_t lx;
    int16_t ly;
    int16_t rx;
    int16_t ry;
} CwInputState;

typedef struct CwVideoConfig {
    uint8_t codec;
    uint16_t width;
    uint16_t height;
    uint16_t fps;
    uint32_t bitrate_kbps;
    uint16_t max_datagram_payload;
    /* Offer: request HDR10 (BT.2020 + PQ, HEVC Main10; only honoured when
     * CwSessionInfo.hdr_capable). Accept: the stream actually is HDR10. */
    bool hdr;
} CwVideoConfig;

typedef struct CwWarpConfig {
    bool enabled;
    uint8_t overscan_percent;
    bool hud_mask_enabled;
    uint8_t fov_deg;
    uint16_t nominal_width;
    uint16_t nominal_height;
    uint8_t hud_grid_w;
    uint8_t hud_grid_h;
} CwWarpConfig;

typedef struct CwEncodedFrame {
    uint32_t frame_id;
    uint32_t ack_input_seq;
    uint32_t host_encode_ts_us;
    uint32_t client_recv_ts_us;
    uint16_t fec_recovered_slices;
    uint8_t flags;
    /* Reference chain intact. Do NOT decode frames where this is false; keep
     * showing the last clean frame until a CW_VIDEO_FLAG_RECOVERY / IDR frame
     * arrives (decoders may otherwise evict the host's recovery anchor). */
    bool chain_clean;
    uint8_t *data_ptr;
    size_t data_len;
} CwEncodedFrame;

typedef struct CwHudMask {
    uint8_t grid_w;
    uint8_t grid_h;
    uint8_t *texels_ptr;
    size_t texels_len;
} CwHudMask;

typedef struct CwWarpRenderParams {
    float inv_homography_cols[3][4];
    float uv_shift[2];
    float overscan_min_uv[2];
    float overscan_max_uv[2];
    float hud_mask_enabled;
} CwWarpRenderParams;

typedef struct CwSessionConfig {
    const char *host_addr;
    const char *server_name;
    const char *client_name;
    const char *client_cert_pem;
    const char *client_key_pem;
    const char *expected_host_fingerprint;
    uint16_t uplink_rate_hz;
    CwVideoConfig video;
    CwWarpConfig warp;
} CwSessionConfig;

typedef struct CwNegotiatedSession {
    uint8_t protocol_version;
    uint16_t max_datagram_payload;
    uint16_t negotiated_input_rate_hz;
    CwVideoConfig video;
    CwWarpConfig warp;
} CwNegotiatedSession;

typedef struct CwAppStatus {
    char *app_id;      /* "" when no app */
    uint8_t state;     /* CW_APP_* */
    uint32_t pid;
    int32_t exit_code;
    char *message;     /* detail for CW_APP_FAILED */
} CwAppStatus;

typedef struct CwSessionInfo {
    bool resumed;
    bool can_launch_apps;
    uint32_t linger_secs; /* 0 = ends on disconnect, UINT32_MAX = until ended */
    CwAppStatus app;
    bool hdr_capable; /* host can stream HDR10 (false on pre-v3 hosts) */
} CwSessionInfo;

typedef struct CwAppEntry {
    char *id;
    char *name;
    uint64_t cover_etag; /* 0 = no cover; cache covers by (id, cover_etag) */
} CwAppEntry;

/* Cover image formats (CwAppCover.format). */
#define CW_IMAGE_NONE 0
#define CW_IMAGE_JPEG 1
#define CW_IMAGE_PNG  2
#define CW_IMAGE_WEBP 3

typedef struct CwAppCover {
    uint8_t format;      /* CW_IMAGE_*; NONE with data_len 0 = no cover */
    uint64_t cover_etag;
    uint8_t *data_ptr;   /* encoded image bytes; free with cw_app_cover_free */
    size_t data_len;
} CwAppCover;

typedef struct CwSessionEvent {
    uint8_t kind;               /* CW_EVENT_* */
    CwAppStatus app;            /* CW_EVENT_APP_STATUS */
    uint16_t target_fps;        /* CW_EVENT_STREAM_ADAPTATION */
    uint32_t target_bitrate_kbps;
    uint16_t fec_ratio_permille;
    uint32_t close_code;        /* CW_EVENT_CONNECTION_CLOSED */
} CwSessionEvent;

typedef struct CwClientCore CwClientCore;
typedef struct CwSession CwSession;

CwStatus cw_identity_generate(
    const char *common_name,
    char **out_cert_pem,
    char **out_key_pem,
    char **out_fingerprint);

void cw_string_free(char *ptr);

CwClientCore *cw_core_new(size_t ring_capacity);

void cw_core_free(CwClientCore *core);

CwStatus cw_core_configure_warp(
    CwClientCore *core,
    const CwWarpConfig *warp,
    const CwVideoConfig *video);

CwStatus cw_core_push_input(
    CwClientCore *core,
    uint32_t timestamp_us,
    const CwInputState *state,
    uint64_t *out_sample_idx);

CwStatus cw_core_build_uplink_input(
    CwClientCore *core,
    uint32_t client_time_us,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len);

CwStatus cw_core_push_video_slice(
    CwClientCore *core,
    const uint8_t *data,
    size_t len,
    uint32_t recv_ts_us,
    CwEncodedFrame *out_frame);

void cw_encoded_frame_free(CwEncodedFrame *frame);

CwStatus cw_core_notify_decode_error(CwClientCore *core);

/* Per-frame feedback (0x03) for every successfully decoded frame; carries the
 * REF_CLEAN flag that enables cheap recovery frames. Only metadata is read. */
CwStatus cw_core_build_frame_feedback(
    CwClientCore *core,
    const CwEncodedFrame *frame,
    uint32_t client_decode_ts_us,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len);

CwStatus cw_core_build_network_feedback(
    CwClientCore *core,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len);

CwStatus cw_core_push_warp_telemetry(
    CwClientCore *core,
    const uint8_t *data,
    size_t len);

CwStatus cw_core_push_hud_mask(
    CwClientCore *core,
    const uint8_t *data,
    size_t len);

CwStatus cw_core_take_dirty_hud_mask(
    CwClientCore *core,
    CwHudMask *out_mask);

void cw_hud_mask_free(CwHudMask *mask);

CwStatus cw_core_compute_reprojection(
    CwClientCore *core,
    uint32_t ack_input_seq,
    uint32_t render_now_us,
    CwWarpRenderParams *out_params);

CwStatus cw_session_connect(
    const CwSessionConfig *config,
    CwNegotiatedSession *out_negotiated,
    CwSession **out_session);

CwStatus cw_session_send_datagram(
    CwSession *session,
    const uint8_t *data,
    size_t len);

CwStatus cw_session_recv_datagram(
    CwSession *session,
    uint32_t timeout_ms,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len);

CwStatus cw_session_rebind_socket(CwSession *session);

void cw_session_disconnect(CwSession *session);

/* ---- Protocol v2: pairing, persistent sessions, apps ---- */

/* Random 6-digit PIN to display; free with cw_string_free. */
char *cw_pair_generate_pin(void);

/* Pair with a host (user enters `pin` via `cellwarp-host pair`). On success
 * *out_host_fingerprint (free with cw_string_free) should be persisted and
 * used as expected_host_fingerprint. Video/warp config fields are ignored. */
CwStatus cw_session_pair(
    const CwSessionConfig *config,
    const char *pin,
    uint32_t timeout_ms,
    char **out_host_fingerprint);

void cw_app_status_free(CwAppStatus *status);

CwStatus cw_session_query(
    CwSession *session,
    uint32_t timeout_ms,
    CwSessionInfo *out_info);

CwStatus cw_session_list_apps(
    CwSession *session,
    uint32_t timeout_ms,
    CwAppEntry **out_apps,
    size_t *out_count);

void cw_app_list_free(CwAppEntry *apps, size_t count);

/* Portrait cover (~230 KB JPEG): fetch while browsing, not mid-stream. */
CwStatus cw_session_get_app_cover(
    CwSession *session,
    const char *app_id,
    uint32_t timeout_ms,
    CwAppCover *out_cover);

void cw_app_cover_free(CwAppCover *cover);

CwStatus cw_session_launch_app(
    CwSession *session,
    const char *app_id,
    uint32_t timeout_ms,
    CwAppStatus *out_status);

CwStatus cw_session_stop_app(
    CwSession *session,
    uint32_t timeout_ms,
    CwAppStatus *out_status);

/* End the host session (stops the game). Plain cw_session_disconnect keeps
 * the game running on the host for a later resume. */
CwStatus cw_session_end(CwSession *session, uint32_t timeout_ms);

CwStatus cw_session_offer_virtual_output(
    CwSession *session,
    uint16_t width,
    uint16_t height,
    uint32_t refresh_mhz,
    uint8_t overscan_percent,
    uint32_t timeout_ms,
    uint16_t *out_width,
    uint16_t *out_height,
    uint32_t *out_refresh_mhz);

/* Change the running stream: resolution, fps (up to 240), starting bitrate,
 * or HDR on/off. Size/fps/bitrate changes apply in place (new IDR); toggling
 * HDR restarts the encoder, so expect a new VPS/SPS/PPS + IDR with different
 * colour metadata. out_accepted receives what the host actually applied. */
CwStatus cw_session_reoffer_video(
    CwSession *session,
    const CwVideoConfig *video,
    uint32_t timeout_ms,
    CwVideoConfig *out_accepted);

/* Next host notification within timeout_ms, or CW_STATUS_NO_DATA. */
CwStatus cw_session_poll_event(
    CwSession *session,
    uint32_t timeout_ms,
    CwSessionEvent *out_event);

/* ---- Audio ------------------------------------------------------------
 * Negotiate once after connect, push every 0x04 datagram into a
 * CwAudioBuffer, and pop one 20 ms step per 20 ms of output. Decode the
 * Opus packets on the platform (iOS: AVAudioConverter, kAudioFormatOpus,
 * 48 kHz stereo). Push and pop may run on different threads. */

typedef struct CwAudioConfig {
    bool enabled;              /* false: host has no audio */
    uint8_t channels;          /* 2 */
    uint8_t frame_duration_ms; /* 20 */
    bool inband_fec;
    uint32_t sample_rate_hz;   /* 48000 */
    uint16_t bitrate_kbps;
    bool silence_suppression;
} CwAudioConfig;

/* bitrate_kbps 32..64 (0 = 48). */
CwStatus cw_session_negotiate_audio(
    CwSession *session,
    uint16_t bitrate_kbps,
    uint32_t timeout_ms,
    CwAudioConfig *out_config);

typedef struct CwAudioBuffer CwAudioBuffer;

#define CW_AUDIO_DECODE      1 /* decode data as a normal Opus packet */
#define CW_AUDIO_DECODE_FEC  2 /* decode data with in-band FEC: recovers the lost frame before it */
#define CW_AUDIO_CONCEAL     3 /* lost, no FEC: run packet-loss concealment for frame_samples */
#define CW_AUDIO_SILENCE     4 /* host silent: output frame_samples of silence */

typedef struct CwAudioAction {
    uint8_t kind;           /* CW_AUDIO_* */
    uint16_t frame_samples; /* per channel; 960 = 20 ms at 48 kHz */
    uint32_t data_len;      /* bytes copied into dst (0 for conceal/silence) */
} CwAudioAction;

/* 0 for any argument picks the default (2 frames before playout, 12 max, 960 samples). */
CwAudioBuffer *cw_audio_buffer_new(uint32_t target_depth_frames, uint32_t max_depth_frames, uint16_t frame_samples);
void cw_audio_buffer_free(CwAudioBuffer *buffer);
/* data = the whole datagram, header included. */
CwStatus cw_audio_buffer_push(CwAudioBuffer *buffer, const uint8_t *data, size_t len);
/* CW_STATUS_NO_DATA until the buffer has filled (play silence meanwhile).
 * dst_cap >= 1500 always fits an Opus packet. */
CwStatus cw_audio_buffer_pop(CwAudioBuffer *buffer, uint8_t *dst, size_t dst_cap, CwAudioAction *out_action);
/* Pop the next 20 ms step and decode it with the built-in libopus decoder:
 * packets decode, lost/late ones are concealed (PLC), silence is zeros.
 * Writes interleaved stereo 48 kHz floats; *out_frames = samples per channel.
 * out_cap_floats >= 1920 is enough. CW_STATUS_NO_DATA until filled.
 * Use this or cw_audio_buffer_pop on a buffer, not both. */
CwStatus cw_audio_buffer_render(CwAudioBuffer *buffer, float *out_pcm, size_t out_cap_floats, size_t *out_frames);

typedef struct CwAudioStats {
    uint64_t packets_received;
    uint64_t concealed_frames;    /* lost or late frames filled by PLC */
    uint64_t underruns;           /* next packet late; playout waited */
    uint64_t packets_dropped_late;
    uint32_t target_depth_frames; /* adaptive playout depth, 20 ms frames */
} CwAudioStats;
CwStatus cw_audio_buffer_stats(CwAudioBuffer *buffer, CwAudioStats *out_stats);

/* ---- Pointer / keyboard for the session's own seat ------------------------
 * Drives a pointer inside the streamed session only (never the host desktop).
 * ev_type 1 = key/button (value 1 press / 0 release), 2 = relative axis.
 * Codes: CW_BTN_*; CW_REL_X/Y deltas in output pixels, CW_REL_WHEEL steps.
 * A button press also re-focuses the game window. Datagrams can be lost:
 * send presses/releases twice. Send the result with cw_session_send_datagram. */
#define CW_HID_KEY 1
#define CW_HID_REL 2
#define CW_BTN_LEFT   0x110
#define CW_BTN_RIGHT  0x111
#define CW_BTN_MIDDLE 0x112
#define CW_REL_X      0
#define CW_REL_Y      1
#define CW_REL_HWHEEL 6
#define CW_REL_WHEEL  8

typedef struct CwHidEvent {
    uint16_t ev_type;
    uint16_t code;
    int32_t value;
} CwHidEvent;

/* Up to 4 events per datagram; out_cap >= 44. */
CwStatus cw_build_hid_datagram(
    uint32_t seq_id,
    uint32_t client_time_us,
    const CwHidEvent *events,
    size_t count,
    uint8_t *out_buf,
    size_t out_cap,
    size_t *out_len);

#ifdef __cplusplus
}
#endif

#endif /* CELLWARP_FFI_H */
