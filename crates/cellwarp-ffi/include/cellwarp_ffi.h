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

typedef enum CwStatus {
    CW_STATUS_OK = 0,
    CW_STATUS_NULL_POINTER = 1,
    CW_STATUS_INVALID_UTF8 = 2,
    CW_STATUS_BUFFER_TOO_SMALL = 3,
    CW_STATUS_PROTOCOL_ERROR = 4,
    CW_STATUS_TRANSPORT_ERROR = 5,
    CW_STATUS_CLIENT_ERROR = 6,
    CW_STATUS_NO_DATA = 7,
    CW_STATUS_PANIC = 8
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

#ifdef __cplusplus
}
#endif

#endif /* CELLWARP_FFI_H */
