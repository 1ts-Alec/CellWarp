//! Host-side isolated PipeWire virtual sink + Opus cellular audio pipeline
//! with dynamic bitrate/loss adaptation and silence keepalive suppression.

#[cfg(target_os = "linux")]
pub mod opus;
#[cfg(target_os = "linux")]
pub mod pipewire_sink;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cellwarp_protocol::control::AudioStreamConfig;
use cellwarp_protocol::wire::{DownlinkAudioHeader, AUDIO_FLAG_SILENCE};
use tracing::{debug, info, warn};

use crate::encode::pipeline::HostAdaptationShared;

pub const DEFAULT_VIRTUAL_SINK_NAME: &str = "cellwarp-audio-sink";

const SILENCE_PEAK_THRESHOLD: f32 = 0.001; // ~ -60 dBFS
const SILENCE_HANGOVER_FRAMES: u32 = 5; // 100 ms before entering silence mode
const SILENCE_KEEPALIVE_EVERY_FRAMES: u32 = 12; // 240 ms heartbeat during quiet sections

/// Host audio capture backend selection.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AudioCaptureMode {
    None,
    PipeWire,
    TestTone,
}

/// Statistics emitted by [`AudioPipelineHandle`].
#[derive(Copy, Clone, Debug, Default)]
pub struct AudioPipelineStats {
    pub frames_encoded: u64,
    pub silence_keepalives_sent: u64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
}

/// Session-lifetime audio capture: the isolated PipeWire sink outlives
/// individual client connections, so the game's audio stream stays routed to
/// it across reconnects (instead of falling back to the desktop speakers when
/// the sink disappears) and exists *before* the app launches.
#[cfg(target_os = "linux")]
pub struct SessionAudioSource {
    mode: AudioCaptureMode,
    _pw_sink: Option<pipewire_sink::PipeWireAudioSink>,
    /// PCM from the sink; the active connection's encoder holds the lock.
    pcm: Option<Arc<Mutex<Receiver<Vec<f32>>>>>,
}

#[cfg(target_os = "linux")]
impl SessionAudioSource {
    /// Start capture for `mode` (`None` → `Ok(None)`).
    pub fn start(mode: AudioCaptureMode) -> anyhow::Result<Option<Arc<Self>>> {
        match mode {
            AudioCaptureMode::None => Ok(None),
            AudioCaptureMode::PipeWire => {
                let (sink, rx) = pipewire_sink::PipeWireAudioSink::start(DEFAULT_VIRTUAL_SINK_NAME)?;
                Ok(Some(Arc::new(Self {
                    mode,
                    _pw_sink: Some(sink),
                    pcm: Some(Arc::new(Mutex::new(rx))),
                })))
            }
            AudioCaptureMode::TestTone => Ok(Some(Arc::new(Self {
                mode,
                _pw_sink: None,
                pcm: None,
            }))),
        }
    }

    pub fn mode(&self) -> AudioCaptureMode {
        self.mode
    }
}

#[cfg(target_os = "linux")]
pub struct AudioPipelineHandle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<AudioPipelineStats>>,
    /// Keeps a per-connection source alive for [`Self::start`].
    _owned_source: Option<Arc<SessionAudioSource>>,
}

#[cfg(target_os = "linux")]
impl AudioPipelineHandle {
    /// Start an encoder with its own capture source (torn down with the handle).
    pub fn start(
        mode: AudioCaptureMode,
        cfg: AudioStreamConfig,
        conn: quinn::Connection,
        adaptation: Arc<HostAdaptationShared>,
        session_start: Instant,
    ) -> anyhow::Result<Self> {
        let source = SessionAudioSource::start(mode)?
            .ok_or_else(|| anyhow::anyhow!("audio capture mode is None"))?;
        let mut handle = Self::start_with_source(&source, cfg, conn, adaptation, session_start)?;
        handle._owned_source = Some(source);
        Ok(handle)
    }

    /// Start an encoder for one connection on a session-lifetime source.
    pub fn start_with_source(
        source: &Arc<SessionAudioSource>,
        cfg: AudioStreamConfig,
        conn: quinn::Connection,
        adaptation: Arc<HostAdaptationShared>,
        session_start: Instant,
    ) -> anyhow::Result<Self> {
        let mode = source.mode;
        let pcm_shared = source.pcm.clone();

        let mut encoder = opus::OpusAudioEncoder::new(cfg.bitrate_kbps, cfg.inband_fec)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = stop.clone();

        let thread = thread::Builder::new()
            .name("cellwarp-audio-enc".to_string())
            .spawn(move || {
                let mut stats = AudioPipelineStats::default();
                let mut opus_buf = [0u8; 512];
                let mut wire_buf = Vec::with_capacity(DownlinkAudioHeader::SIZE + 512);
                let frame_samples = opus::OPUS_FRAME_SAMPLES_20MS;
                let frame_floats = frame_samples * 2;
                let frame_period = Duration::from_millis(20);
                let mut test_pcm = vec![0.0f32; frame_floats];
                let mut seq_id = 1u32;
                let mut sample_cursor = 0u64;
                let mut quiet_streak = 0u32;
                let mut keepalive_counter = 0u32;
                let mut next_tone_tick = Instant::now();
                // One encoder consumes the session PCM at a time; a superseded
                // connection's encoder releases the lock within one 20 ms tick.
                let rx_guard = pcm_shared.as_ref().map(|m| m.lock().unwrap_or_else(|p| p.into_inner()));
                let rx = rx_guard.as_deref();
                if let Some(pcm_rx) = rx {
                    // Drop audio queued while no client was attached.
                    while pcm_rx.try_recv().is_ok() {}
                }

                info!(
                    ?mode,
                    bitrate_kbps = cfg.bitrate_kbps,
                    inband_fec = cfg.inband_fec,
                    silence_suppression = cfg.silence_suppression,
                    "started host Opus audio pipeline"
                );

                while !stop_worker.load(Ordering::Relaxed) {
                    let pcm: Vec<f32> = if let Some(pcm_rx) = rx {
                        match pcm_rx.recv_timeout(Duration::from_millis(20)) {
                            Ok(buf) => buf,
                            Err(RecvTimeoutError::Timeout) => {
                                // Emit periodic silence keepalive when no client audio is routed yet
                                // so client jitter buffer stays synced without PLC bursts.
                                if cfg.silence_suppression {
                                    quiet_streak = SILENCE_HANGOVER_FRAMES;
                                    keepalive_counter += 1;
                                    if keepalive_counter >= SILENCE_KEEPALIVE_EVERY_FRAMES {
                                        keepalive_counter = 0;
                                        let host_ts = session_start.elapsed().as_micros() as u32;
                                        let hdr = DownlinkAudioHeader::new(
                                            seq_id,
                                            host_ts,
                                            48,
                                            2,
                                            frame_samples as u16,
                                            0,
                                            AUDIO_FLAG_SILENCE,
                                        );
                                        if hdr.encode_packet(&[], &mut wire_buf).is_ok()
                                            && conn.send_datagram(Bytes::copy_from_slice(&wire_buf)).is_err()
                                        {
                                            break;
                                        }
                                        seq_id = seq_id.wrapping_add(1);
                                        stats.silence_keepalives_sent += 1;
                                        stats.packets_sent += 1;
                                        stats.bytes_sent += wire_buf.len() as u64;
                                    }
                                }
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        // Deterministic 440 Hz/554 Hz test chime for verification without PipeWire.
                        for i in 0..frame_samples {
                            let t = ((sample_cursor + i as u64) as f32) / 48_000.0;
                            let cycle_pos = (sample_cursor + i as u64) % 96_000; // 2s cycle: 1.5s tone, 0.5s silence
                            let amp = if cycle_pos < 72_000 { 0.25 } else { 0.0 };
                            test_pcm[i * 2] = amp * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                            test_pcm[i * 2 + 1] = amp * (2.0 * std::f32::consts::PI * 554.37 * t).sin();
                        }
                        sample_cursor += frame_samples as u64;
                        next_tone_tick += frame_period;
                        let now = Instant::now();
                        if next_tone_tick > now {
                            thread::sleep(next_tone_tick - now);
                        } else {
                            next_tone_tick = now;
                        }
                        test_pcm.clone()
                    };

                    // Dynamic SCReAM audio bitrate & packet loss hint sync.
                    let target_kbps = adaptation.audio_bitrate_kbps.load(Ordering::Relaxed);
                    let _ = encoder.set_bitrate_bps(i32::from(target_kbps) * 1000);
                    let loss_pct = (i32::from(adaptation.fec_ratio_permille.load(Ordering::Relaxed)) / 10).min(30);
                    let _ = encoder.set_expected_packet_loss_pct(loss_pct);

                    let peak = pcm.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
                    let is_silent = cfg.silence_suppression && peak < SILENCE_PEAK_THRESHOLD;
                    if is_silent {
                        quiet_streak = quiet_streak.saturating_add(1);
                    } else {
                        quiet_streak = 0;
                        keepalive_counter = 0;
                    }

                    let host_ts = session_start.elapsed().as_micros() as u32;
                    if is_silent && quiet_streak > SILENCE_HANGOVER_FRAMES {
                        keepalive_counter += 1;
                        if keepalive_counter >= SILENCE_KEEPALIVE_EVERY_FRAMES {
                            keepalive_counter = 0;
                            let hdr = DownlinkAudioHeader::new(
                                seq_id,
                                host_ts,
                                48,
                                2,
                                frame_samples as u16,
                                0,
                                AUDIO_FLAG_SILENCE,
                            );
                            if hdr.encode_packet(&[], &mut wire_buf).is_ok() {
                                if conn.send_datagram(Bytes::copy_from_slice(&wire_buf)).is_err() {
                                    break;
                                }
                                seq_id = seq_id.wrapping_add(1);
                                stats.silence_keepalives_sent += 1;
                                stats.packets_sent += 1;
                                stats.bytes_sent += wire_buf.len() as u64;
                            }
                        } else {
                            // Still advance seq_id in lockstep with 20 ms slots?
                            // Advance seq_id per sent packet only so client jitter buffer sees clean continuous seqs.
                        }
                        continue;
                    }

                    match encoder.encode_f32(&pcm, &mut opus_buf) {
                        Ok(n) => {
                            let hdr = DownlinkAudioHeader::new(
                                seq_id,
                                host_ts,
                                48,
                                2,
                                frame_samples as u16,
                                n as u16,
                                0,
                            );
                            if hdr.encode_packet(&opus_buf[..n], &mut wire_buf).is_err() {
                                continue;
                            }
                            if let Err(e) = conn.send_datagram(Bytes::copy_from_slice(&wire_buf)) {
                                debug!("stopping Opus audio pipeline on datagram send: {e}");
                                break;
                            }
                            seq_id = seq_id.wrapping_add(1);
                            stats.frames_encoded += 1;
                            stats.packets_sent += 1;
                            stats.bytes_sent += wire_buf.len() as u64;
                        }
                        Err(e) => {
                            warn!("Opus encode failed: {e}");
                        }
                    }
                }
                stats
            })?;

        Ok(Self {
            stop,
            thread: Some(thread),
            _owned_source: None,
        })
    }

    pub fn stop(mut self) -> AudioPipelineStats {
        self.stop.store(true, Ordering::Release);
        let stats = match self.thread.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => AudioPipelineStats::default(),
        };
        drop(self._owned_source.take());
        stats
    }
}

#[cfg(target_os = "linux")]
impl Drop for AudioPipelineHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        drop(self._owned_source.take());
    }
}
