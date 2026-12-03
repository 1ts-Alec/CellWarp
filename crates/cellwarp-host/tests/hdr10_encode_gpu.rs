//! Real-GPU check of the HDR10 encode path: XRGB2101010 (the compositor's HDR
//! swapchain format) → VAAPI VPP (BT.2020 matrix) → HEVC Main10, with
//! BT.2020/PQ VUI and mastering-display / CLL SEI. FFmpeg must decode it
//! cleanly and report the HDR10 colour description.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use cellwarp_host::encode::vaapi::{GbmTestPatternSource, VaapiHevcEncoder};
use cellwarp_host::encode::{FrameParams, RefreshRequest, VideoEncoder};
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig};

const W: u16 = 640;
const H: u16 = 368;

fn have_ffmpeg() -> bool {
    Command::new("ffprobe").arg("-version").stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

#[test]
fn hdr10_xr30_encodes_with_bt2020_pq_metadata() {
    let drm = Path::new("/dev/dri/renderD128");
    if !drm.exists() || !have_ffmpeg() {
        eprintln!("skipping: no render node or ffmpeg");
        return;
    }
    let cfg = VideoStreamConfig {
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Hdr10,
        width: W,
        height: H,
        fps: 60,
        bitrate_kbps: 6000,
        intra_refresh_frames: 0,
        roi_preset: RoiPreset::Off,
    };
    let mut enc = VaapiHevcEncoder::new(drm, cfg).expect("VAAPI HEVC Main10 encoder");
    let mut src = GbmTestPatternSource::with_format(drm, u32::from(W), u32::from(H), true).expect("XR30 pattern");
    let mut stream = Vec::new();
    for fid in 0..30u32 {
        let frame = src.next_frame().expect("frame");
        let e = enc
            .encode_dmabuf(
                &frame,
                FrameParams {
                    frame_id: fid,
                    ack_input_seq: fid,
                    host_encode_ts_us: fid * 16_666,
                    refresh: RefreshRequest::None,
                },
            )
            .expect("encode");
        stream.extend_from_slice(&e.data);
    }

    let dir = std::env::temp_dir().join(format!("cw-hdr10-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hdr10.hevc");
    std::fs::File::create(&path).unwrap().write_all(&stream).unwrap();

    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_frames", "-read_intervals", "%+#1"])
        .args(["-show_entries", "frame=pix_fmt,color_range,color_space,color_primaries,color_transfer:frame_side_data"])
        .arg(&path)
        .output()
        .expect("ffprobe");
    let out = String::from_utf8_lossy(&probe.stdout);

    eprintln!("{out}");
    assert!(out.contains("pix_fmt=yuv420p10le"), "not 10-bit: {out}");
    assert!(out.contains("color_primaries=bt2020"), "{out}");
    assert!(out.contains("color_transfer=smpte2084"), "{out}");
    assert!(out.contains("color_space=bt2020nc"), "{out}");
    assert!(out.contains("color_range=tv"), "{out}");
    assert!(out.contains("Mastering display metadata"), "{out}");
    assert!(out.contains("max_luminance=10000000/10000"), "{out}");
    assert!(out.contains("Content light level metadata"), "{out}");
    assert!(out.contains("max_content=1000"), "{out}");

    // Decode everything with errors fatal, and sample the white crosshair centre.
    let dec = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-i"])
        .arg(&path)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "yuv420p10le", "-"])
        .output()
        .expect("ffmpeg");
    assert!(dec.status.success(), "decode failed: {}", String::from_utf8_lossy(&dec.stderr));
    let y = |x: usize, yy: usize| {
        let i = (yy * usize::from(W) + x) * 2;
        u16::from_le_bytes([dec.stdout[i], dec.stdout[i + 1]])
    };
    let centre = y(usize::from(W) / 2, usize::from(H) / 2);
    // Full-scale white in limited-range 10-bit is Y=940 (codec ringing on the
    // 3 px crosshair allowed). The pixels are already PQ-encoded, so the VPP
    // must not apply any transfer conversion: only the YCbCr matrix.
    assert!((925..=960).contains(&centre), "white crosshair Y={centre}");
    // Slot-0 bar (250,210,40): BT.2020 Y = 64 + 876·0.825 ≈ 787 (BT.709 would be ≈ 772).
    let bar = y(5, 5);
    assert!((780..=795).contains(&bar), "yellow bar Y={bar}");
    // Top-right ≈ pure red: BT.2020 Y ≈ 299 (BT.709 would be ≈ 256).
    let red = y(usize::from(W) - 5, 5);
    assert!((288..=310).contains(&red), "red Y={red} (BT.709 matrix used?)");
    let _ = std::fs::remove_dir_all(&dir);
}
