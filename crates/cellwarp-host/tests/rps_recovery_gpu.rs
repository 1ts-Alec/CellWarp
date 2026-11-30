//! Real-GPU validation of ACK-driven RPS recovery (Phase 7).
//!
//! Encodes a deterministic animated pattern on the VAAPI HEVC encoder while
//! feeding simulated client `REF_CLEAN` ACKs, asks for recovery, then decodes
//! with FFmpeg twice:
//!
//! * **lossy** — the frames between the anchor and the recovery frame are
//!   dropped, exactly as a client that lost them would see the stream;
//! * **reference** — the same source encoded without any recovery.
//!
//! The lossy decode must be error-free (the recovery frame's RPS only names a
//! picture the decoder still holds) and its recovery frame must match the
//! reference decode to codec-noise level. If the hardware encoder ignored the
//! application-chosen reference (e.g. still predicted from `poc - 1`), the
//! bar position and per-frame colour shift would be wrong and PSNR collapses.

#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use cellwarp_host::encode::vaapi::{GbmTestPatternSource, VaapiHevcEncoder};
use cellwarp_host::encode::{FrameParams, RefreshRequest, VideoEncoder};
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig};

const W: u16 = 640;
const H: u16 = 368;
const FRAMES: u32 = 72;
const RECOVER_AT: u32 = 48;
const ACK_LATENCY: u32 = 7;

fn cfg() -> VideoStreamConfig {
    VideoStreamConfig {
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Nv12,
        width: W,
        height: H,
        fps: 60,
        bitrate_kbps: 4000,
        intra_refresh_frames: 45,
        roi_preset: RoiPreset::Off,
    }
}

struct Encoded {
    data: Vec<u8>,
    is_idr: bool,
    recovery: bool,
}

fn encode_sequence(with_recovery: bool) -> Vec<Encoded> {
    let drm = Path::new("/dev/dri/renderD128");
    let mut enc = VaapiHevcEncoder::new(drm, cfg()).expect("VAAPI HEVC encoder");
    enc.set_ack_latency_frames(ACK_LATENCY + 2);
    let mut src = GbmTestPatternSource::new(drm, u32::from(W), u32::from(H)).expect("GBM pattern");
    let mut out = Vec::new();
    for fid in 0..FRAMES {
        let frame = src.next_frame().expect("pattern frame");
        if with_recovery && fid >= ACK_LATENCY {
            enc.on_frame_acked(fid - ACK_LATENCY);
        }
        let refresh = if with_recovery && fid == RECOVER_AT {
            RefreshRequest::Recover
        } else {
            RefreshRequest::None
        };
        let e = enc
            .encode_dmabuf(
                &frame,
                FrameParams {
                    frame_id: fid,
                    ack_input_seq: fid,
                    host_encode_ts_us: fid * 16_666,
                    refresh,
                },
            )
            .expect("encode");
        out.push(Encoded {
            data: e.data,
            is_idr: e.is_idr,
            recovery: e.recovery,
        });
    }
    out
}

/// Decode an Annex-B HEVC stream with the FFmpeg CLI into 8-bit luma planes.
fn ffmpeg_decode_luma(stream: &[u8]) -> (Vec<Vec<u8>>, String) {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner", "-loglevel", "error", "-f", "hevc", "-i", "pipe:0", "-f", "rawvideo",
            "-pix_fmt", "gray", "-fps_mode", "passthrough", "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ffmpeg");
    let mut stdin = child.stdin.take().unwrap();
    let data = stream.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let output = child.wait_with_output().expect("ffmpeg output");
    writer.join().unwrap();
    let plane = usize::from(W) * usize::from(H);
    let frames = output.stdout.chunks_exact(plane).map(<[u8]>::to_vec).collect();
    (frames, String::from_utf8_lossy(&output.stderr).into_owned())
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse: f64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| {
            let d = f64::from(*x) - f64::from(*y);
            d * d
        })
        .sum::<f64>()
        / a.len() as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

#[test]
fn recovery_frame_decodes_cleanly_after_dropping_frames_since_anchor() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        eprintln!("ffmpeg CLI not installed; skipping");
        return;
    }
    let recovered = encode_sequence(true);
    let reference = encode_sequence(false);

    assert!(recovered[0].is_idr);
    assert!(
        recovered[RECOVER_AT as usize].recovery && !recovered[RECOVER_AT as usize].is_idr,
        "frame {RECOVER_AT} should be an ACK-anchored recovery P-frame"
    );
    assert_eq!(recovered.iter().filter(|e| e.is_idr).count(), 1, "no IDR fallback expected");
    let idr_bytes = recovered[0].data.len();
    let rec_bytes = recovered[RECOVER_AT as usize].data.len();
    println!("IDR {idr_bytes} B, recovery P-frame {rec_bytes} B");

    // Frames the simulated client never received: everything after the newest
    // possibly-confirmed anchor up to the recovery frame.
    let drop_from = RECOVER_AT - ACK_LATENCY + 1;
    let mut lossy = Vec::new();
    let mut kept_ids = Vec::new();
    for (i, e) in recovered.iter().enumerate() {
        let i = i as u32;
        if (drop_from..RECOVER_AT).contains(&i) {
            continue;
        }
        lossy.extend_from_slice(&e.data);
        kept_ids.push(i);
    }
    let full: Vec<u8> = recovered.iter().flat_map(|e| e.data.clone()).collect();
    let refstream: Vec<u8> = reference.iter().flat_map(|e| e.data.clone()).collect();

    let (lossy_frames, lossy_err) = ffmpeg_decode_luma(&lossy);
    let (full_frames, full_err) = ffmpeg_decode_luma(&full);
    let (ref_frames, ref_err) = ffmpeg_decode_luma(&refstream);
    assert!(full_err.trim().is_empty(), "full stream decode errors: {full_err}");
    assert!(ref_err.trim().is_empty(), "reference decode errors: {ref_err}");
    assert!(
        lossy_err.trim().is_empty(),
        "lossy stream must decode without missing-reference errors: {lossy_err}"
    );
    assert_eq!(lossy_frames.len(), kept_ids.len());
    assert_eq!(full_frames.len(), FRAMES as usize);
    assert_eq!(ref_frames.len(), FRAMES as usize);

    // From the recovery frame on, the lossy decode is bit-identical to the full
    // decode: the decoder DPB kept the anchor across the dropped frames.
    for (pos, &fid) in kept_ids.iter().enumerate() {
        if fid >= RECOVER_AT {
            assert_eq!(
                lossy_frames[pos], full_frames[fid as usize],
                "frame {fid} differs between lossy and full decode"
            );
        }
    }

    // The recovery frame matches an independent clean encode of the same source.
    let rec_pos = kept_ids.iter().position(|&f| f == RECOVER_AT).unwrap();
    let p_rec = psnr(&lossy_frames[rec_pos], &ref_frames[RECOVER_AT as usize]);
    let p_normal = psnr(&full_frames[RECOVER_AT as usize - 1], &ref_frames[RECOVER_AT as usize - 1]);
    let p_after = psnr(&lossy_frames[rec_pos + 5], &ref_frames[RECOVER_AT as usize + 5]);
    // A wrong reference would also show up as a mismatch against the *previous*
    // source frame (the per-frame colour shift and the bar both move every frame).
    let p_wrong = psnr(&ref_frames[RECOVER_AT as usize], &ref_frames[RECOVER_AT as usize - 1]);
    println!(
        "PSNR vs clean encode: recovery {p_rec:.2} dB, frame-before {p_normal:.2} dB, \
         +5 {p_after:.2} dB; adjacent-source baseline {p_wrong:.2} dB"
    );
    assert!(p_rec >= 30.0, "recovery frame PSNR {p_rec:.2} dB too low (wrong reference?)");
    assert!(p_after >= 30.0, "post-recovery PSNR {p_after:.2} dB too low");
    assert!(p_rec > p_wrong + 3.0, "recovery frame indistinguishable from a mis-referenced decode");
}
