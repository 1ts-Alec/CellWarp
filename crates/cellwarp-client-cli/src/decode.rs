//! Hardware VAAPI (via `libavcodec` + `AV_HWDEVICE_TYPE_VAAPI`) video decoder
//! implementing [`cellwarp_client::VideoDecoder`].

mod bindings {
    #![allow(
        non_upper_case_globals,
        non_camel_case_types,
        non_snake_case,
        dead_code,
        unused_imports,
        clippy::all
    )]
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_bindings.rs"));
}

use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;

use bindings::*;
use cellwarp_client::{
    DecodedFrame, DecodedFrameData, DecodedFrameMeta, EncodedVideoFrame, VideoDecodeError,
    VideoDecoder,
};
use cellwarp_protocol::video::{PixelFormat, VideoCodec, VideoStreamConfig};
use tracing::{debug, info, warn};

fn ff_err_string(err: i32) -> String {
    let mut buf = [0i8; 256];
    unsafe {
        av_strerror(err, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

unsafe extern "C" fn select_vaapi_or_sw_pix_fmt(
    _ctx: *mut AVCodecContext,
    pix_fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    let mut p = pix_fmts;
    while !p.is_null() && *p != AVPixelFormat_AV_PIX_FMT_NONE {
        if *p == AVPixelFormat_AV_PIX_FMT_VAAPI {
            return AVPixelFormat_AV_PIX_FMT_VAAPI;
        }
        p = p.add(1);
    }
    if pix_fmts.is_null() {
        AVPixelFormat_AV_PIX_FMT_NONE
    } else {
        *pix_fmts
    }
}

/// Hardware-accelerated VAAPI video decoder with automatic software fallback.
pub struct VaapiVideoDecoder {
    drm_device: PathBuf,
    codec_ctx: *mut AVCodecContext,
    hw_device_ctx: *mut AVBufferRef,
    pkt: *mut AVPacket,
    hw_frame: *mut AVFrame,
    sw_frame: *mut AVFrame,
    sws_ctx: *mut SwsContext,
    sws_w: i32,
    sws_h: i32,
    sws_fmt: AVPixelFormat,
    config: VideoStreamConfig,
    using_vaapi: bool,
}

unsafe impl Send for VaapiVideoDecoder {}

impl VaapiVideoDecoder {
    pub fn new(drm_device: &Path) -> Result<Self, VideoDecodeError> {
        let pkt = unsafe { av_packet_alloc() };
        let hw_frame = unsafe { av_frame_alloc() };
        let sw_frame = unsafe { av_frame_alloc() };
        if pkt.is_null() || hw_frame.is_null() || sw_frame.is_null() {
            unsafe {
                if !pkt.is_null() {
                    let mut p = pkt;
                    av_packet_free(&mut p);
                }
                if !hw_frame.is_null() {
                    let mut f = hw_frame;
                    av_frame_free(&mut f);
                }
                if !sw_frame.is_null() {
                    let mut f = sw_frame;
                    av_frame_free(&mut f);
                }
            }
            return Err(VideoDecodeError::Init(
                "failed allocating FFmpeg packet/frame".to_string(),
            ));
        }

        Ok(Self {
            drm_device: drm_device.to_path_buf(),
            codec_ctx: ptr::null_mut(),
            hw_device_ctx: ptr::null_mut(),
            pkt,
            hw_frame,
            sw_frame,
            sws_ctx: ptr::null_mut(),
            sws_w: 0,
            sws_h: 0,
            sws_fmt: AVPixelFormat_AV_PIX_FMT_NONE,
            config: VideoStreamConfig::default(),
            using_vaapi: false,
        })
    }

    pub fn is_using_hardware_vaapi(&self) -> bool {
        self.using_vaapi
    }

    fn reset_codec(&mut self) {
        unsafe {
            if !self.sws_ctx.is_null() {
                sws_freeContext(self.sws_ctx);
                self.sws_ctx = ptr::null_mut();
            }
            if !self.codec_ctx.is_null() {
                avcodec_free_context(&mut self.codec_ctx);
            }
            if !self.hw_device_ctx.is_null() {
                av_buffer_unref(&mut self.hw_device_ctx);
            }
        }
        self.sws_w = 0;
        self.sws_h = 0;
        self.sws_fmt = AVPixelFormat_AV_PIX_FMT_NONE;
        self.using_vaapi = false;
    }

    fn convert_to_rgba(&mut self, src: *mut AVFrame) -> Result<(u32, u32, Vec<u8>), VideoDecodeError> {
        let w = unsafe { (*src).width };
        let h = unsafe { (*src).height };
        let fmt = unsafe { (*src).format };
        if w <= 0 || h <= 0 {
            return Err(VideoDecodeError::Decode("decoded frame has empty dimensions".to_string()));
        }

        if self.sws_ctx.is_null() || self.sws_w != w || self.sws_h != h || self.sws_fmt != fmt {
            self.sws_ctx = unsafe {
                sws_getCachedContext(
                    self.sws_ctx,
                    w,
                    h,
                    fmt,
                    w,
                    h,
                    AVPixelFormat_AV_PIX_FMT_RGBA,
                    SwsFlags_SWS_BILINEAR as i32,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            if self.sws_ctx.is_null() {
                return Err(VideoDecodeError::Decode("sws_getCachedContext failed".to_string()));
            }
            self.sws_w = w;
            self.sws_h = h;
            self.sws_fmt = fmt;
        }

        let dst_stride = (w as usize) * 4;
        let mut rgba = vec![0u8; dst_stride * (h as usize)];
        let mut dst_data = [rgba.as_mut_ptr(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()];
        let dst_linesize = [dst_stride as i32, 0, 0, 0];

        let scaled_h = unsafe {
            sws_scale(
                self.sws_ctx,
                (*src).data.as_ptr().cast(),
                (*src).linesize.as_ptr(),
                0,
                h,
                dst_data.as_mut_ptr(),
                dst_linesize.as_ptr(),
            )
        };
        if scaled_h <= 0 {
            return Err(VideoDecodeError::Decode("sws_scale failed".to_string()));
        }

        Ok((w as u32, h as u32, rgba))
    }
}

impl VideoDecoder for VaapiVideoDecoder {
    fn configure(&mut self, cfg: &VideoStreamConfig) -> Result<(), VideoDecodeError> {
        self.reset_codec();
        self.config = *cfg;

        let codec_id = match cfg.codec {
            VideoCodec::Hevc => AVCodecID_AV_CODEC_ID_HEVC,
            VideoCodec::Av1 => AVCodecID_AV_CODEC_ID_AV1,
            VideoCodec::H264 => AVCodecID_AV_CODEC_ID_H264,
        };

        let codec = unsafe { avcodec_find_decoder(codec_id) };
        if codec.is_null() {
            return Err(VideoDecodeError::Init(format!(
                "libavcodec decoder not found for {:?}",
                cfg.codec
            )));
        }

        let ctx = unsafe { avcodec_alloc_context3(codec) };
        if ctx.is_null() {
            return Err(VideoDecodeError::Init("avcodec_alloc_context3 failed".to_string()));
        }

        unsafe {
            (*ctx).flags |= AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx).flags2 |= AV_CODEC_FLAG2_FAST as i32;
            (*ctx).thread_count = 1;
        }

        let drm_cstr = CString::new(self.drm_device.to_string_lossy().as_bytes())
            .map_err(|_| VideoDecodeError::Init("invalid DRM device path".to_string()))?;
        let mut hw_ctx: *mut AVBufferRef = ptr::null_mut();
        let hw_ret = unsafe {
            av_hwdevice_ctx_create(
                &mut hw_ctx,
                AVHWDeviceType_AV_HWDEVICE_TYPE_VAAPI,
                drm_cstr.as_ptr(),
                ptr::null_mut(),
                0,
            )
        };
        if hw_ret == 0 && !hw_ctx.is_null() {
            unsafe {
                (*ctx).hw_device_ctx = av_buffer_ref(hw_ctx);
                (*ctx).get_format = Some(select_vaapi_or_sw_pix_fmt);
            }
            self.hw_device_ctx = hw_ctx;
            self.using_vaapi = true;
            info!(device = %self.drm_device.display(), codec = ?cfg.codec, "initialized VAAPI hardware video decoder");
        } else {
            warn!(
                err = %ff_err_string(hw_ret),
                "VAAPI hwdevice unavailable for decode; falling back to libavcodec software decode"
            );
        }

        let open_ret = unsafe { avcodec_open2(ctx, codec, ptr::null_mut()) };
        if open_ret < 0 {
            let mut c = ctx;
            unsafe { avcodec_free_context(&mut c) };
            return Err(VideoDecodeError::Init(format!(
                "avcodec_open2 failed: {}",
                ff_err_string(open_ret)
            )));
        }

        self.codec_ctx = ctx;
        Ok(())
    }

    fn decode(
        &mut self,
        frame: &EncodedVideoFrame,
        decode_ts_us: u32,
    ) -> Result<Option<DecodedFrame>, VideoDecodeError> {
        if self.codec_ctx.is_null() {
            return Err(VideoDecodeError::Decode("decoder not configured".to_string()));
        }
        if frame.data.is_empty() {
            return Ok(None);
        }

        unsafe {
            av_packet_unref(self.pkt);
            let ret = av_new_packet(self.pkt, frame.data.len() as i32);
            if ret < 0 {
                return Err(VideoDecodeError::Decode(ff_err_string(ret)));
            }
            ptr::copy_nonoverlapping(frame.data.as_ptr(), (*self.pkt).data, frame.data.len());
            (*self.pkt).pts = i64::from(frame.frame_id);

            let send_ret = avcodec_send_packet(self.codec_ctx, self.pkt);
            av_packet_unref(self.pkt);
            if send_ret < 0 {
                return Err(VideoDecodeError::Decode(format!(
                    "avcodec_send_packet: {}",
                    ff_err_string(send_ret)
                )));
            }

            av_frame_unref(self.hw_frame);
            av_frame_unref(self.sw_frame);
            let recv_ret = avcodec_receive_frame(self.codec_ctx, self.hw_frame);
            if recv_ret == -(libc::EAGAIN) {
                return Ok(None);
            }
            if recv_ret < 0 {
                return Err(VideoDecodeError::Decode(format!(
                    "avcodec_receive_frame: {}",
                    ff_err_string(recv_ret)
                )));
            }

            let display_frame = if (*self.hw_frame).format == AVPixelFormat_AV_PIX_FMT_VAAPI {
                let xfer = av_hwframe_transfer_data(self.sw_frame, self.hw_frame, 0);
                if xfer < 0 {
                    return Err(VideoDecodeError::Decode(format!(
                        "av_hwframe_transfer_data: {}",
                        ff_err_string(xfer)
                    )));
                }
                self.sw_frame
            } else {
                self.hw_frame
            };

            let (w, h, rgba) = self.convert_to_rgba(display_frame)?;
            let pix_fmt = match (*display_frame).format {
                f if f == AVPixelFormat_AV_PIX_FMT_P010LE => PixelFormat::P010,
                _ => PixelFormat::Nv12,
            };
            debug!(frame_id = frame.frame_id, w, h, "decoded video frame");

            Ok(Some(DecodedFrame {
                meta: DecodedFrameMeta {
                    frame_id: frame.frame_id,
                    ack_input_seq: frame.ack_input_seq,
                    host_encode_ts_us: frame.host_encode_ts_us,
                    client_recv_ts_us: frame.client_recv_ts_us,
                    client_decode_ts_us: decode_ts_us,
                    width: w,
                    height: h,
                    pixel_format: pix_fmt,
                },
                data: DecodedFrameData::Rgba8(rgba),
            }))
        }
    }
}

impl Drop for VaapiVideoDecoder {
    fn drop(&mut self) {
        self.reset_codec();
        unsafe {
            if !self.pkt.is_null() {
                av_packet_free(&mut self.pkt);
            }
            if !self.hw_frame.is_null() {
                av_frame_free(&mut self.hw_frame);
            }
            if !self.sw_frame.is_null() {
                av_frame_free(&mut self.sw_frame);
            }
        }
    }
}
