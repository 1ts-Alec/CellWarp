//! CellWarp streaming host daemon CLI.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;

use cellwarp_host::audio::AudioCaptureMode;
use cellwarp_host::capture::CaptureMode;
use cellwarp_host::uinput::{MockVirtualGamepad, VirtualGamepad};
use cellwarp_host::{serve_session_with_video, HostVideoOptions};
use cellwarp_protocol::input::AntiDeadzoneConfig;
use cellwarp_protocol::scream::ScreamConfig;
use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig, WarpStreamConfig};
use cellwarp_transport::{CertFingerprint, DeviceIdentity, HostEndpoint};
use clap::{Parser, ValueEnum};
use tracing::{error, info};

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliCaptureMode {
    None,
    Portal,
    PwNode,
    TestPattern,
    InteractiveTest,
    /// Embedded headless Wayland compositor with isolated Xwayland + game launch.
    Headless,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliCodec {
    Hevc,
    Av1,
    H264,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliPixelFormat {
    Nv12,
    P010,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliRoiPreset {
    Off,
    DefaultGameplay,
    SubtitlesHeavy,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliAudioMode {
    None,
    Pipewire,
    TestTone,
}

#[derive(Parser, Debug)]
#[command(name = "cellwarp-host", about = "CellWarp low-latency streaming host daemon")]
struct Args {
    /// UDP address to bind the QUIC host endpoint.
    #[arg(long, default_value = "0.0.0.0:47990")]
    bind: SocketAddr,

    /// Directory where host Ed25519 certificate and private key are persisted.
    #[arg(long, default_value = ".cellwarp-host")]
    data_dir: PathBuf,

    /// Development mode: accept any client certificate without pinning.
    #[arg(long)]
    dev_pair: bool,

    /// Trusted client SHA-256 certificate fingerprint (repeatable).
    #[arg(long = "trust-client")]
    trusted_clients: Vec<CertFingerprint>,

    /// Target game inner deadzone radius [0.0..=0.5] for anti-deadzone compensation.
    #[arg(long, default_value_t = 0.0)]
    anti_deadzone: f32,

    /// Stick response curve exponent [0.25..=4.0] (1.0 = linear).
    #[arg(long, default_value_t = 1.0)]
    response_exponent: f32,

    /// Use an in-memory mock gamepad instead of opening `/dev/uinput`.
    #[arg(long)]
    mock_gamepad: bool,

    /// Print the host SHA-256 certificate fingerprint and exit.
    #[arg(long)]
    print_fingerprint: bool,

    /// Video capture source (`none` disables video streaming, `portal` uses KDE/Wayland ScreenCast).
    #[arg(long, value_enum, default_value_t = CliCaptureMode::None)]
    capture: CliCaptureMode,

    /// PipeWire stream node ID when `--capture pw-node` is selected.
    #[arg(long)]
    pw_node_id: Option<u32>,

    /// DRM render node path for zero-copy VAAPI VPP & hardware encoding.
    #[arg(long, default_value = "/dev/dri/renderD128")]
    drm_device: PathBuf,

    /// Hardware video codec.
    #[arg(long, value_enum, default_value_t = CliCodec::Hevc)]
    codec: CliCodec,

    /// Encoder YUV pixel format (`nv12` = 8-bit, `p010` = 10-bit).
    #[arg(long, value_enum, default_value_t = CliPixelFormat::Nv12)]
    pixel_format: CliPixelFormat,

    /// Target stream width in pixels.
    #[arg(long, default_value_t = 1280)]
    width: u16,

    /// Target stream height in pixels.
    #[arg(long, default_value_t = 720)]
    height: u16,

    /// Target capture/encode framerate.
    #[arg(long, default_value_t = 60)]
    fps: u16,

    /// Target CBR cellular video bitrate in kbps.
    #[arg(long, default_value_t = 2500)]
    bitrate_kbps: u32,

    /// Rolling intra-refresh cycle length in frames (0 disables rolling IR).
    #[arg(long, default_value_t = 45)]
    intra_refresh_frames: u16,

    /// ROI QP delta map preset.
    #[arg(long, value_enum, default_value_t = CliRoiPreset::DefaultGameplay)]
    roi_preset: CliRoiPreset,

    /// Minimum SCReAM cellular video bitrate ceiling (kbps).
    #[arg(long, default_value_t = 900)]
    min_bitrate_kbps: u32,

    /// Maximum SCReAM cellular video bitrate ceiling (kbps).
    #[arg(long, default_value_t = 10_000)]
    max_bitrate_kbps: u32,

    /// Disable dynamic 60 -> 40 -> 30 fps stepping under bandwidth drops.
    #[arg(long)]
    disable_dynamic_fps: bool,

    /// Disable adaptive XOR/Reed-Solomon video FEC parity.
    #[arg(long)]
    disable_fec: bool,

    /// Disable host packet pacing across the frame interval.
    #[arg(long)]
    disable_pacing: bool,

    /// Audio capture backend (`pipewire` registers an isolated `cellwarp-audio-sink`).
    #[arg(long, value_enum, default_value_t = CliAudioMode::None)]
    audio: CliAudioMode,

    /// Stereo Opus target bitrate in kbps (`32` to `64`).
    #[arg(long, default_value_t = 48)]
    audio_bitrate_kbps: u16,

    /// Disable silence keepalive suppression during quiet periods.
    #[arg(long)]
    disable_silence_suppression: bool,

    /// Extra overscan border percentage per edge (`0..=10`; `0` for desktop monitor, `8` for panning tests).
    #[arg(long, default_value_t = 0)]
    overscan_pct: u8,

    /// Default horizontal camera FOV in degrees for client perspective reprojection.
    #[arg(long, default_value_t = 90)]
    fov_deg: u16,

    /// Disable host GPU optical-flow camera calibration & telemetry.
    #[arg(long)]
    disable_warp: bool,

    /// Disable GPU stationary HUD masking detection & RLE datagrams.
    #[arg(long)]
    disable_hud_mask: bool,

    /// Refresh rate advertised by the headless virtual output (Hz, 24-240).
    #[arg(long, default_value_t = 60)]
    headless_refresh: u16,

    /// Command to run inside the headless session (e.g. `--launch "steam -bigpicture"`).
    #[arg(long)]
    launch: Option<String>,

    /// Working directory for the launched command.
    #[arg(long)]
    launch_cwd: Option<PathBuf>,

    /// Keep the headless session alive after the launched command exits.
    #[arg(long)]
    launch_hold_on_exit: bool,

    /// Number of compositor swapchain buffers (2-4).
    #[arg(long, default_value_t = 3)]
    headless_swapchain: usize,

    /// Disable the per-session Xwayland server (Wayland-only session).
    #[arg(long)]
    no_xwayland: bool,

    /// Recorded `.evemu` input macro replayed into the session seat (fixture driving).
    #[arg(long)]
    macro_path: Option<PathBuf>,

    /// Delay after the game first presents before replaying the macro.
    #[arg(long, default_value_t = 12_000)]
    macro_settle_ms: u64,

    /// Write per-frame host attribution CSV trace to this path.
    #[arg(long)]
    trace_out: Option<PathBuf>,

    /// Emit one CSV trace row every N encoded frames.
    #[arg(long, default_value_t = 1)]
    trace_every: u32,

    /// Periodic host pipeline stats log interval in milliseconds (0 = off).
    #[arg(long, default_value_t = 0)]
    stats_interval: u64,
}

fn build_gamepad(mock_gamepad: bool) -> anyhow::Result<Box<dyn VirtualGamepad>> {
    if mock_gamepad {
        return Ok(Box::new(MockVirtualGamepad::new()));
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(cellwarp_host::uinput::UinputXboxGamepad::new()?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        anyhow::bail!("real virtual gamepad requires Linux /dev/uinput; pass --mock-gamepad")
    }
}

struct BoxedGamepad(Box<dyn VirtualGamepad>);

impl VirtualGamepad for BoxedGamepad {
    fn apply_state(
        &mut self,
        state: &cellwarp_protocol::input::InputState,
    ) -> Result<(), cellwarp_host::uinput::GamepadError> {
        self.0.apply_state(state)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,cellwarp_host=debug".into()),
        )
        .init();

    let args = Args::parse();
    let identity = DeviceIdentity::load_or_generate(&args.data_dir, "host")?;
    println!("Host certificate fingerprint: {}", identity.fingerprint);
    if args.print_fingerprint {
        return Ok(());
    }

    let trusted: HashSet<CertFingerprint> = args.trusted_clients.into_iter().collect();
    if !args.dev_pair && trusted.is_empty() {
        anyhow::bail!("no trusted clients configured; pass --trust-client <SHA256> or --dev-pair");
    }

    let capture_mode = match args.capture {
        CliCaptureMode::None => CaptureMode::None,
        CliCaptureMode::Portal => CaptureMode::Portal,
        CliCaptureMode::PwNode => {
            let id = args
                .pw_node_id
                .ok_or_else(|| anyhow::anyhow!("--pw-node-id is required when --capture pw-node"))?;
            CaptureMode::PipeWireNode(id)
        }
        CliCaptureMode::TestPattern => CaptureMode::TestPattern,
        CliCaptureMode::InteractiveTest => CaptureMode::InteractiveTestPattern,
        CliCaptureMode::Headless => CaptureMode::HeadlessCompositor,
    };

    let headless = if capture_mode == CaptureMode::HeadlessCompositor {
        let launch = match args.launch.as_deref() {
            Some(command_line) => {
                let mut spec = cellwarp_session::launcher::LaunchSpec::parse(command_line)
                    .map_err(|e| anyhow::anyhow!("invalid --launch command: {e}"))?;
                spec.cwd = args.launch_cwd.clone();
                spec.hold_on_exit = args.launch_hold_on_exit;
                Some(spec)
            }
            None => None,
        };
        let overscan = if args.disable_warp {
            0
        } else {
            args.overscan_pct.min(10)
        };
        Some(cellwarp_host::HeadlessVideoConfig {
            mode: VirtualOutputMode {
                width: args.width.max(320),
                height: args.height.max(200),
                refresh_mhz: u32::from(args.headless_refresh.clamp(24, 240)) * 1_000,
                overscan_pct: overscan,
            },
            drm_device: args.drm_device.clone(),
            enable_xwayland: !args.no_xwayland,
            x11_display: None,
            swapchain_depth: args.headless_swapchain.clamp(2, 4),
            launch,
            macro_path: args.macro_path.clone(),
            macro_settle_ms: args.macro_settle_ms,
        })
    } else {
        None
    };

    let video_opts = if capture_mode == CaptureMode::None {
        None
    } else {
        #[cfg(target_os = "linux")]
        if let Ok(caps) = cellwarp_host::encode::probe_gpu_capabilities(&args.drm_device) {
            info!(?caps, "probed host GPU encoder capabilities");
        }
        Some(HostVideoOptions {
            capture_mode,
            drm_device: args.drm_device.clone(),
            restore_token_path: args.data_dir.join("portal_restore_token.txt"),
            default_config: VideoStreamConfig {
                codec: match args.codec {
                    CliCodec::Hevc => VideoCodec::Hevc,
                    CliCodec::Av1 => VideoCodec::Av1,
                    CliCodec::H264 => VideoCodec::H264,
                },
                pixel_format: match args.pixel_format {
                    CliPixelFormat::Nv12 => PixelFormat::Nv12,
                    CliPixelFormat::P010 => PixelFormat::P010,
                },
                width: args.width,
                height: args.height,
                fps: args.fps,
                bitrate_kbps: args.bitrate_kbps,
                intra_refresh_frames: args.intra_refresh_frames,
                roi_preset: match args.roi_preset {
                    CliRoiPreset::Off => RoiPreset::Off,
                    CliRoiPreset::DefaultGameplay => RoiPreset::DefaultGameplay,
                    CliRoiPreset::SubtitlesHeavy => RoiPreset::SubtitlesHeavy,
                },
            },
            enable_pacing: !args.disable_pacing,
            enable_fec: !args.disable_fec,
            scream_config: ScreamConfig {
                min_bitrate_kbps: args.min_bitrate_kbps,
                max_bitrate_kbps: args.max_bitrate_kbps,
                initial_bitrate_kbps: args.bitrate_kbps,
                initial_fps: args.fps,
                enable_dynamic_fps: !args.disable_dynamic_fps,
                ..Default::default()
            },
            audio_mode: match args.audio {
                CliAudioMode::None => AudioCaptureMode::None,
                CliAudioMode::Pipewire => AudioCaptureMode::PipeWire,
                CliAudioMode::TestTone => AudioCaptureMode::TestTone,
            },
            audio_bitrate_kbps: args.audio_bitrate_kbps.clamp(32, 64),
            silence_suppression: !args.disable_silence_suppression,
            warp_config: WarpStreamConfig {
                enabled: !args.disable_warp,
                overscan_pct: args.overscan_pct.min(10),
                fov_deg: args.fov_deg.clamp(50, 120),
                hud_mask_enabled: !args.disable_hud_mask,
                nominal_width: args.width,
                nominal_height: args.height,
                ..Default::default()
            },
            interactive_scene_freeze: None,
            headless,
            trace_out: args.trace_out.clone(),
            trace_every: args.trace_every.max(1),
            stats_interval_ms: args.stats_interval,
        })
    };

    let endpoint = HostEndpoint::bind(args.bind, &identity, trusted, args.dev_pair)?;
    info!(bind = %endpoint.local_addr(), dev_pair = args.dev_pair, "CellWarp host listening");

    let anti_deadzone = AntiDeadzoneConfig {
        inner_deadzone: args.anti_deadzone,
        response_exponent: args.response_exponent,
        ..Default::default()
    };

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received Ctrl-C, shutting down host");
                break;
            }
            accepted = endpoint.accept_connection() => {
                match accepted {
                    Ok(Some(conn)) => {
                        let peer_addr = conn.remote_address();
                        let peer_fp = conn.peer_fingerprint();
                        let gamepad = match build_gamepad(args.mock_gamepad) {
                            Ok(gp) => BoxedGamepad(gp),
                            Err(e) => {
                                error!("failed to initialize virtual gamepad: {e}");
                                continue;
                            }
                        };
                        let session_video_opts = video_opts.clone();
                        info!(%peer_addr, ?peer_fp, "client authenticated");
                        tokio::spawn(async move {
                            match serve_session_with_video(
                                conn,
                                anti_deadzone,
                                gamepad,
                                session_video_opts,
                            )
                            .await
                            {
                                Ok(rx) => {
                                    let stats = rx.stats();
                                    info!(?stats, "client session finished");
                                }
                                Err(e) => {
                                    error!("session error: {e}");
                                }
                            }
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        error!("failed accepting connection: {e}");
                    }
                }
            }
        }
    }

    endpoint.close();
    Ok(())
}
