//! Low-delay stereo `libopus` audio encoder (`32-128 kbps`, CELT-only).
//! CELT has no in-band FEC; the client covers losses with Opus PLC.

mod bindings {
    #![allow(
        non_upper_case_globals,
        non_camel_case_types,
        non_snake_case,
        dead_code,
        unused_imports,
        clippy::all
    )]
    include!(concat!(env!("OUT_DIR"), "/opus_bindings.rs"));
}

use std::ffi::CStr;
use std::ptr;

use bindings::*;
use thiserror::Error;

/// Canonical stereo 20 ms PCM frame size per channel at 48 kHz.
pub const OPUS_SAMPLE_RATE_HZ: i32 = 48_000;
pub const OPUS_CHANNELS: i32 = 2;
pub const OPUS_FRAME_SAMPLES_20MS: usize = 960;

#[derive(Debug, Error)]
pub enum AudioEncodeError {
    #[error("libopus encoder error ({code}): {msg}")]
    Opus { code: i32, msg: String },
}

fn opus_err(code: i32) -> AudioEncodeError {
    let msg = unsafe {
        let p = opus_strerror(code);
        if p.is_null() {
            "unknown opus error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    };
    AudioEncodeError::Opus { code, msg }
}

/// Safe wrapper over `libopus` configured for low-delay stereo cellular streaming.
pub struct OpusAudioEncoder {
    st: *mut OpusEncoder,
    bitrate_bps: i32,
    expected_loss_pct: i32,
}

unsafe impl Send for OpusAudioEncoder {}

impl OpusAudioEncoder {
    pub fn new(bitrate_kbps: u16, inband_fec: bool) -> Result<Self, AudioEncodeError> {
        let mut err = 0i32;
        let st = unsafe {
            opus_encoder_create(
                OPUS_SAMPLE_RATE_HZ,
                OPUS_CHANNELS,
                OPUS_APPLICATION_RESTRICTED_LOWDELAY as i32,
                &mut err,
            )
        };
        if st.is_null() || err != OPUS_OK as i32 {
            return Err(opus_err(err));
        }

        let mut enc = Self {
            st,
            bitrate_bps: 0,
            expected_loss_pct: 0,
        };

        let clamped_bps = (i32::from(bitrate_kbps.clamp(16, 128))) * 1000;
        enc.set_bitrate_bps(clamped_bps)?;
        unsafe {
            let fec_val = i32::from(inband_fec);
            let r1 = opus_encoder_ctl(enc.st, OPUS_SET_INBAND_FEC_REQUEST as i32, fec_val);
            if r1 != OPUS_OK as i32 {
                return Err(opus_err(r1));
            }
            let r2 = opus_encoder_ctl(enc.st, OPUS_SET_COMPLEXITY_REQUEST as i32, 10i32);
            if r2 != OPUS_OK as i32 {
                return Err(opus_err(r2));
            }
            let r3 = opus_encoder_ctl(
                enc.st,
                OPUS_SET_SIGNAL_REQUEST as i32,
                OPUS_SIGNAL_MUSIC as i32,
            );
            if r3 != OPUS_OK as i32 {
                return Err(opus_err(r3));
            }
        }
        enc.set_expected_packet_loss_pct(if inband_fec { 5 } else { 0 })?;

        Ok(enc)
    }

    pub fn set_bitrate_bps(&mut self, bitrate_bps: i32) -> Result<(), AudioEncodeError> {
        let target = bitrate_bps.clamp(16_000, 128_000);
        if target == self.bitrate_bps {
            return Ok(());
        }
        let ret = unsafe { opus_encoder_ctl(self.st, OPUS_SET_BITRATE_REQUEST as i32, target) };
        if ret != OPUS_OK as i32 {
            return Err(opus_err(ret));
        }
        self.bitrate_bps = target;
        Ok(())
    }

    pub fn set_expected_packet_loss_pct(&mut self, loss_pct: i32) -> Result<(), AudioEncodeError> {
        let clamped = loss_pct.clamp(0, 50);
        if clamped == self.expected_loss_pct {
            return Ok(());
        }
        let ret = unsafe {
            opus_encoder_ctl(self.st, OPUS_SET_PACKET_LOSS_PERC_REQUEST as i32, clamped)
        };
        if ret != OPUS_OK as i32 {
            return Err(opus_err(ret));
        }
        self.expected_loss_pct = clamped;
        Ok(())
    }

    /// Encode one interleaved 48 kHz stereo `f32` frame (`frame_samples * 2` floats,
    /// typically `960 * 2` = `20 ms`).
    pub fn encode_f32(&mut self, pcm_interleaved: &[f32], out: &mut [u8]) -> Result<usize, AudioEncodeError> {
        let channels = OPUS_CHANNELS as usize;
        if !pcm_interleaved.len().is_multiple_of(channels) || pcm_interleaved.is_empty() {
            return Err(AudioEncodeError::Opus {
                code: OPUS_BAD_ARG,
                msg: "invalid interleaved stereo PCM slice length".to_string(),
            });
        }
        let samples_per_ch = (pcm_interleaved.len() / channels) as i32;
        let len = unsafe {
            opus_encode_float(
                self.st,
                pcm_interleaved.as_ptr(),
                samples_per_ch,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if len < 0 {
            return Err(opus_err(len));
        }
        Ok(len as usize)
    }
}

impl Drop for OpusAudioEncoder {
    fn drop(&mut self) {
        if !self.st.is_null() {
            unsafe { opus_encoder_destroy(self.st) };
            self.st = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_low_bitrate_stereo_opus_at_48_and_32_kbps() {
        let mut enc = OpusAudioEncoder::new(48, true).unwrap();
        let mut pcm = vec![0.0f32; OPUS_FRAME_SAMPLES_20MS * 2];
        for i in 0..OPUS_FRAME_SAMPLES_20MS {
            let t = (i as f32) / 48_000.0;
            pcm[i * 2] = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            pcm[i * 2 + 1] = 0.25 * (2.0 * std::f32::consts::PI * 554.37 * t).sin();
        }
        let mut out = [0u8; 512];
        let n1 = enc.encode_f32(&pcm, &mut out).unwrap();
        assert!((20..=260).contains(&n1), "48kbps packet size={n1}");

        enc.set_bitrate_bps(32_000).unwrap();
        enc.set_expected_packet_loss_pct(10).unwrap();
        let n2 = enc.encode_f32(&pcm, &mut out).unwrap();
        assert!((10..=220).contains(&n2), "32kbps packet size={n2}");
    }
}
