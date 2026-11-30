//! Client-side `libopus` stereo audio decoder (with in-band FEC / PLC)
//! and real-time `cpal` speaker playback output.

mod bindings {
    #![allow(
        non_upper_case_globals,
        non_camel_case_types,
        non_snake_case,
        dead_code,
        unused_imports,
        clippy::all
    )]
    include!(concat!(env!("OUT_DIR"), "/opus_dec_bindings.rs"));
}

use std::collections::VecDeque;
use std::ffi::CStr;
use std::ptr;
use std::sync::{Arc, Mutex};

use bindings::*;
use cellwarp_client::{
    AudioDecodeError, AudioDecoder, AudioJitterBuffer, AudioOutputError, AudioPlayoutAction,
};
use cellwarp_protocol::control::AudioStreamConfig;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use tracing::warn;

const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: usize = 2;
const FRAME_SAMPLES_20MS: usize = 960;

fn opus_err(code: i32) -> String {
    unsafe {
        let p = opus_strerror(code);
        if p.is_null() {
            format!("opus error {code}")
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

/// Safe `libopus` decoder wrapper implementing [`AudioDecoder`].
pub struct OpusAudioDecoder {
    st: *mut OpusDecoder,
    sample_rate_hz: i32,
    channels: i32,
    frame_samples: usize,
}

unsafe impl Send for OpusAudioDecoder {}

impl OpusAudioDecoder {
    pub fn new(sample_rate_hz: u32, channels: u8) -> Result<Self, AudioDecodeError> {
        let mut dec = Self {
            st: ptr::null_mut(),
            sample_rate_hz: sample_rate_hz as i32,
            channels: i32::from(channels),
            frame_samples: FRAME_SAMPLES_20MS,
        };
        dec.configure(&AudioStreamConfig {
            sample_rate_hz,
            channels,
            ..Default::default()
        })?;
        Ok(dec)
    }
}

impl AudioDecoder for OpusAudioDecoder {
    fn configure(&mut self, cfg: &AudioStreamConfig) -> Result<(), AudioDecodeError> {
        if !self.st.is_null() {
            unsafe { opus_decoder_destroy(self.st) };
            self.st = ptr::null_mut();
        }
        let sr = cfg.sample_rate_hz as i32;
        let ch = i32::from(cfg.channels.clamp(1, 2));
        let mut err = 0i32;
        let st = unsafe { opus_decoder_create(sr, ch, &mut err) };
        if st.is_null() || err != OPUS_OK as i32 {
            return Err(AudioDecodeError::Init(opus_err(err)));
        }
        self.st = st;
        self.sample_rate_hz = sr;
        self.channels = ch;
        self.frame_samples = ((u32::from(cfg.frame_duration_ms.max(10)) * cfg.sample_rate_hz) / 1000) as usize;
        Ok(())
    }

    fn decode_packet(
        &mut self,
        payload: &[u8],
        decode_fec: bool,
    ) -> Result<Vec<f32>, AudioDecodeError> {
        if self.st.is_null() {
            return Err(AudioDecodeError::Decode("decoder uninitialized".to_string()));
        }
        let mut out = vec![0.0f32; self.frame_samples * (self.channels as usize)];
        let n = unsafe {
            opus_decode_float(
                self.st,
                payload.as_ptr(),
                payload.len() as i32,
                out.as_mut_ptr(),
                self.frame_samples as i32,
                i32::from(decode_fec),
            )
        };
        if n < 0 {
            return Err(AudioDecodeError::Decode(opus_err(n)));
        }
        out.truncate((n as usize) * (self.channels as usize));
        Ok(out)
    }

    fn decode_plc(&mut self) -> Result<Vec<f32>, AudioDecodeError> {
        if self.st.is_null() {
            return Err(AudioDecodeError::Decode("decoder uninitialized".to_string()));
        }
        let mut out = vec![0.0f32; self.frame_samples * (self.channels as usize)];
        let n = unsafe {
            opus_decode_float(
                self.st,
                ptr::null(),
                0,
                out.as_mut_ptr(),
                self.frame_samples as i32,
                0,
            )
        };
        if n < 0 {
            return Err(AudioDecodeError::Decode(opus_err(n)));
        }
        out.truncate((n as usize) * (self.channels as usize));
        Ok(out)
    }
}

impl Drop for OpusAudioDecoder {
    fn drop(&mut self) {
        if !self.st.is_null() {
            unsafe { opus_decoder_destroy(self.st) };
            self.st = ptr::null_mut();
        }
    }
}

/// Real-time `cpal` audio sink backed by a bounded ring buffer.
pub struct CpalAudioOutput {
    _stream: Stream,
    ring: Arc<Mutex<VecDeque<f32>>>,
    max_ring_floats: usize,
    out_channels: usize,
    out_rate: u32,
}

impl CpalAudioOutput {
    pub fn open_default() -> Result<Self, AudioOutputError> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| AudioOutputError::Init("no default audio output device".to_string()))?;
        let def_cfg = device
            .default_output_config()
            .map_err(|e| AudioOutputError::Init(format!("default_output_config: {e}")))?;

        let sample_fmt = def_cfg.sample_format();
        let cfg: StreamConfig = def_cfg.into();
        let out_channels = usize::from(cfg.channels).max(1);
        let out_rate = cfg.sample_rate;
        let max_ring_floats = ((out_rate as usize) * out_channels * 240) / 1000; // cap ~240 ms
        let ring = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(max_ring_floats)));

        let stream = match sample_fmt {
            SampleFormat::F32 => build_typed_stream::<f32>(&device, &cfg, ring.clone())?,
            SampleFormat::I16 => build_typed_stream::<i16>(&device, &cfg, ring.clone())?,
            SampleFormat::I32 => build_typed_stream::<i32>(&device, &cfg, ring.clone())?,
            SampleFormat::U16 => build_typed_stream::<u16>(&device, &cfg, ring.clone())?,
            other => {
                return Err(AudioOutputError::Init(format!(
                    "unsupported cpal sample format {other:?}"
                )));
            }
        };
        stream
            .play()
            .map_err(|e| AudioOutputError::Init(format!("cpal stream play: {e}")))?;

        Ok(Self {
            _stream: stream,
            ring,
            max_ring_floats,
            out_channels,
            out_rate,
        })
    }

    pub fn push_stereo_48k(&self, stereo_48k: &[f32]) {
        if stereo_48k.is_empty() {
            return;
        }
        let converted = resample_and_remix(stereo_48k, self.out_rate, self.out_channels);
        let mut guard = self.ring.lock().expect("audio output mutex");
        for sample in converted {
            if guard.len() >= self.max_ring_floats {
                guard.pop_front();
            }
            guard.push_back(sample);
        }
    }
}

fn resample_and_remix(stereo_48k: &[f32], out_rate: u32, out_channels: usize) -> Vec<f32> {
    let in_frames = stereo_48k.len() / TARGET_CHANNELS;
    if in_frames == 0 {
        return Vec::new();
    }
    let out_frames = if out_rate == TARGET_SAMPLE_RATE {
        in_frames
    } else {
        ((in_frames as u64 * u64::from(out_rate)) / u64::from(TARGET_SAMPLE_RATE)).max(1) as usize
    };
    let mut out = Vec::with_capacity(out_frames * out_channels);
    for of in 0..out_frames {
        let pos = (of as f64) * (in_frames as f64) / (out_frames as f64);
        let idx0 = (pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = (pos - (idx0 as f64)) as f32;
        let l = stereo_48k[idx0 * 2] * (1.0 - frac) + stereo_48k[idx1 * 2] * frac;
        let r = stereo_48k[idx0 * 2 + 1] * (1.0 - frac) + stereo_48k[idx1 * 2 + 1] * frac;
        match out_channels {
            1 => out.push(0.5 * (l + r)),
            2 => {
                out.push(l);
                out.push(r);
            }
            n => {
                out.push(l);
                out.push(r);
                out.extend(std::iter::repeat_n(0.0, n - 2));
            }
        }
    }
    out
}

fn build_typed_stream<T>(
    device: &cpal::Device,
    cfg: &StreamConfig,
    ring: Arc<Mutex<VecDeque<f32>>>,
) -> Result<Stream, AudioOutputError>
where
    T: SizedSample + FromSample<f32>,
{
    device
        .build_output_stream(
            *cfg,
            move |data: &mut [T], _| {
                let mut guard = ring.lock().expect("audio output mutex");
                for slot in data.iter_mut() {
                    let s = guard.pop_front().unwrap_or(0.0);
                    *slot = T::from_sample(s.clamp(-1.0, 1.0));
                }
            },
            |err| warn!("cpal output stream error: {err}"),
            None,
        )
        .map_err(|e| AudioOutputError::Init(format!("build_output_stream: {e}")))
}

/// Drive one playout step from `jb` through `decoder` (and optional `cpal` sink).
/// Returns `(decoded_samples_count, non_zero_peak)` when a frame was produced.
pub fn step_audio_playout(
    jb: &mut AudioJitterBuffer,
    decoder: &mut OpusAudioDecoder,
    output: Option<&CpalAudioOutput>,
) -> Option<(usize, f32)> {
    let action = jb.pop_next_action()?;
    let pcm = match action {
        AudioPlayoutAction::DecodePacket(payload) => decoder.decode_packet(&payload, false).ok()?,
        AudioPlayoutAction::DecodeInBandFec(payload) => {
            decoder.decode_packet(&payload, true).ok()?
        }
        AudioPlayoutAction::PacketLossConcealment { .. } => decoder.decode_plc().ok()?,
        AudioPlayoutAction::Silence { frame_samples } => {
            vec![0.0f32; usize::from(frame_samples) * TARGET_CHANNELS]
        }
    };
    let peak = pcm.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
    if let Some(sink) = output {
        sink.push_stereo_48k(&pcm);
    }
    Some((pcm.len(), peak))
}
