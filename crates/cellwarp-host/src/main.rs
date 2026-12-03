//! CellWarp streaming host daemon CLI.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cellwarp_host::apps::CatalogSource;
use cellwarp_host::audio::AudioCaptureMode;
use cellwarp_host::capture::CaptureMode;
use cellwarp_host::pairing_host::PairingRegistry;
use cellwarp_host::session_mgr::{SessionManager, SessionManagerConfig};
use cellwarp_host::trust_store::TrustStore;
use cellwarp_host::uinput::{MockVirtualGamepad, VirtualGamepad};
use cellwarp_host::{admin, serve_bound_session, HostVideoOptions, SessionBinding};
use cellwarp_protocol::input::AntiDeadzoneConfig;
use cellwarp_protocol::scream::ScreamConfig;
use cellwarp_protocol::control::VirtualOutputMode;
use cellwarp_protocol::video::{PixelFormat, RoiPreset, VideoCodec, VideoStreamConfig, WarpStreamConfig};
use cellwarp_transport::{CertFingerprint, ClientTrust, DeviceIdentity, HostEndpoint};
use clap::{Parser, Subcommand, ValueEnum};
use tracing::{error, info, warn};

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
#[command(
    name = "cellwarp-host",
    about = "CellWarp low-latency streaming host daemon",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    serve: Args,
}

/// Commands that talk to a running daemon over its admin socket.
#[derive(Subcommand, Debug)]
enum Command {
    /// Approve a device that asked to pair: pick the request and type the PIN
    /// the device shows. Interactive unless `--id` and `--pin` are given.
    Pair {
        /// Pending request id (from the list).
        #[arg(long)]
        id: Option<u32>,
        /// PIN shown on the device.
        #[arg(long)]
        pin: Option<String>,
        /// Reject the request instead of accepting it.
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// List paired devices, or unpair one.
    Clients {
        /// Unpair the device whose fingerprint starts with this hex prefix.
        #[arg(long)]
        remove: Option<String>,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Show the daemon's session state.
    Status {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Stop the running app and end the session (the device is disconnected).
    EndSession {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Set the web UI password (asks twice; takes effect immediately).
    WebPassword {
        /// The daemon's data directory (the systemd service uses ~/.config/cellwarp).
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

#[derive(clap::Args, Debug)]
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

    /// Trusted client SHA-256 certificate fingerprint (repeatable, not persisted;
    /// paired devices live in `<data-dir>/paired_clients.toml`).
    #[arg(long = "trust-client")]
    trusted_clients: Vec<CertFingerprint>,

    /// Refuse pairing requests from unknown devices (only already-paired or
    /// `--trust-client` certificates can connect).
    #[arg(long)]
    no_pairing: bool,

    /// App catalog clients can launch from (default `<data-dir>/apps.toml`).
    #[arg(long)]
    apps: Option<PathBuf>,

    /// Keep the session (and game) alive this long after the client disconnects,
    /// so it can reconnect and resume. `0` ends the session on disconnect.
    #[arg(long, default_value_t = 300)]
    session_linger_secs: u64,

    /// Keep a disconnected session alive until `end-session` / host shutdown.
    #[arg(long)]
    session_linger_forever: bool,

    /// Admin socket for `cellwarp-host pair|clients|status|end-session`
    /// (default `$XDG_RUNTIME_DIR/cellwarp-host.sock`).
    #[arg(long)]
    admin_socket: Option<PathBuf>,

    /// HTTPS address of the web UI (`off` disables it). Use `0.0.0.0:47991`
    /// together with `--web-allow` to reach it from the LAN.
    #[arg(long, default_value = "127.0.0.1:47991")]
    web_bind: String,

    /// Networks allowed to open the web UI besides loopback, e.g.
    /// `192.168.12.0/24` (repeatable).
    #[arg(long = "web-allow")]
    web_allow: Vec<cellwarp_host::web::auth::Cidr>,

    /// Settings file the web UI's Configuration page edits
    /// (default `<data-dir>/host.env`, the systemd unit's EnvironmentFile).
    #[arg(long)]
    host_env: Option<PathBuf>,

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

    /// Queuing delay (ms) the phone may report before SCReAM starts backing
    /// off. Higher values ride through normal cellular delay jitter instead of
    /// cutting the bitrate; the standing-queue and crash thresholds scale with it.
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u32).range(5..=200))]
    qdelay_target_ms: u32,

    /// Refuse HDR10 requests from clients (stream SDR only).
    #[arg(long)]
    disable_hdr: bool,

    /// HDR10 streams: luminance (cd/m²) SDR white maps to (desktop, X11 games,
    /// untagged surfaces). 203 is the BT.2408 reference.
    #[arg(long, default_value_t = 203.0)]
    hdr_sdr_white_nits: f32,

    /// HDR10 streams: peak luminance (cd/m²) advertised to games and written
    /// into the stream's mastering-display / MaxCLL metadata.
    #[arg(long, default_value_t = 1000.0)]
    hdr_peak_nits: f32,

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

    /// Highest stereo Opus bitrate in kbps (`32` to `128`); the rate adapts
    /// below this to the link (32 kbps under 0.6 Mbps up to 96 kbps from 2 Mbps).
    #[arg(long, default_value_t = 96)]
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

fn run_admin_command(cmd: Command) -> anyhow::Result<()> {
    use std::io::{BufRead, Write};
    let sock = |s: Option<PathBuf>| s.unwrap_or_else(admin::default_socket_path);
    match cmd {
        Command::Pair {
            id,
            pin,
            reject,
            socket,
        } => {
            let socket = sock(socket);
            let pending = admin::request(&socket, "pending")?;
            if pending.is_empty() {
                println!("No pending pairing requests. Start pairing on the device first.");
                return Ok(());
            }
            let rows: Vec<Vec<&str>> = pending.iter().map(|l| l.split('\t').collect()).collect();
            let id = match id {
                Some(id) => id,
                None => {
                    println!("Pending pairing requests:");
                    for r in &rows {
                        let fp = r.get(2).copied().unwrap_or("");
                        println!(
                            "  [{}] {}  from {}  (cert {}…, {} s ago)",
                            r.first().copied().unwrap_or("?"),
                            r.get(1).copied().unwrap_or("?"),
                            r.get(3).copied().unwrap_or("?"),
                            &fp[..fp.len().min(16)],
                            r.get(4).copied().unwrap_or("?"),
                        );
                    }
                    if rows.len() == 1 {
                        rows[0][0].parse()?
                    } else {
                        print!("Request id: ");
                        std::io::stdout().flush()?;
                        let mut line = String::new();
                        std::io::stdin().lock().read_line(&mut line)?;
                        line.trim().parse()?
                    }
                }
            };
            if reject {
                admin::request(&socket, &format!("reject {id}"))?;
                println!("Rejected request {id}.");
                return Ok(());
            }
            let pin = match pin {
                Some(p) => p,
                None => {
                    print!("PIN shown on the device: ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().lock().read_line(&mut line)?;
                    line.trim().to_string()
                }
            };
            if pin.trim().is_empty() {
                anyhow::bail!("no PIN entered; nothing was paired");
            }
            let reply = admin::request(&socket, &format!("accept {id} {pin}"))?;
            println!("Paired “{}”.", reply.first().map(String::as_str).unwrap_or("device"));
        }
        Command::Clients { remove, socket } => {
            let socket = sock(socket);
            if let Some(prefix) = remove {
                let reply = admin::request(&socket, &format!("unpair {prefix}"))?;
                println!("Unpaired “{}”.", reply.first().map(String::as_str).unwrap_or("device"));
                return Ok(());
            }
            let rows = admin::request(&socket, "clients")?;
            if rows.is_empty() {
                println!("No paired devices.");
            }
            for r in rows {
                let f: Vec<&str> = r.split('\t').collect();
                println!("{}  {}", f.first().copied().unwrap_or(""), f.get(1).copied().unwrap_or(""));
            }
        }
        Command::Status { socket } => {
            for line in admin::request(&sock(socket), "status")? {
                println!("{line}");
            }
        }
        Command::EndSession { socket } => {
            admin::request(&sock(socket), "end-session")?;
            println!("Session ended.");
        }
        Command::WebPassword { data_dir } => {
            let dir = data_dir.unwrap_or_else(|| {
                std::env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
                    .join("cellwarp")
            });
            let first = read_secret("New web UI password: ")?;
            let second = read_secret("Again: ")?;
            if first != second {
                anyhow::bail!("the two passwords differ; nothing changed");
            }
            cellwarp_host::web::auth::set_password(&dir, &first)?;
            println!("Web UI password set in {}.", dir.display());
        }
    }
    Ok(())
}

/// Read a line from the terminal without echo (falls back to plain stdin).
fn read_secret(prompt: &str) -> anyhow::Result<String> {
    use std::io::{BufRead, Write};
    print!("{prompt}");
    std::io::stdout().flush()?;
    #[cfg(unix)]
    let saved = unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) == 0 {
            let saved = t;
            t.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &t);
            Some(saved)
        } else {
            None
        }
    };
    let mut line = String::new();
    let res = std::io::stdin().lock().read_line(&mut line);
    #[cfg(unix)]
    if let Some(t) = saved {
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &t);
        }
        println!();
    }
    res?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use tracing_subscriber::prelude::*;
    let log_ring = cellwarp_host::logbuf::LogRing::new();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,cellwarp_host=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(log_ring.clone()))
        .init();

    let cli = Cli::parse();
    if let Some(cmd) = cli.command {
        return tokio::task::spawn_blocking(move || run_admin_command(cmd)).await?;
    }
    let args = cli.serve;
    cellwarp_host::encode::vaapi::set_hdr_peak_nits(args.hdr_peak_nits.round() as u32);
    let identity = DeviceIdentity::load_or_generate(&args.data_dir, "host")?;
    println!("Host certificate fingerprint: {}", identity.fingerprint);
    if args.print_fingerprint {
        return Ok(());
    }

    let trusted: HashSet<CertFingerprint> = args.trusted_clients.iter().copied().collect();
    let trust = Arc::new(ClientTrust::new(trusted, !args.no_pairing, args.dev_pair));
    let trust_store = Arc::new(TrustStore::load(&args.data_dir.join("paired_clients.toml"), trust.clone())?);
    if !args.dev_pair && args.no_pairing && trust.snapshot().is_empty() {
        anyhow::bail!(
            "no trusted clients and pairing disabled; pair a device, pass --trust-client <SHA256>, or --dev-pair"
        );
    }
    let apps_path = args.apps.clone().unwrap_or_else(|| args.data_dir.join("apps.toml"));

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
    let headless_launch = launch.clone().filter(|_| capture_mode == CaptureMode::HeadlessCompositor);
    let (catalog, default_id) = CatalogSource::watch(&apps_path, headless_launch.clone())?;
    let default_app = default_id.zip(headless_launch);
    info!(
        apps = catalog.current().len(),
        path = %apps_path.display(),
        "loaded app catalog (re-read automatically when the file changes)"
    );

    let headless = if capture_mode == CaptureMode::HeadlessCompositor {
        let launch = launch.clone();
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
                qdelay_target_us: args.qdelay_target_ms * 1_000,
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
            audio_bitrate_kbps: args.audio_bitrate_kbps.clamp(32, 128),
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
            hdr: cellwarp_host::HdrOptions {
                enabled: !args.disable_hdr,
                sdr_white_nits: args.hdr_sdr_white_nits.clamp(80.0, 1000.0),
                peak_nits: args.hdr_peak_nits.clamp(100.0, 10_000.0),
            },
        })
    };

    let endpoint = HostEndpoint::bind_with_trust(args.bind, &identity, trust.clone())?;
    info!(
        bind = %endpoint.local_addr(),
        dev_pair = args.dev_pair,
        pairing = !args.no_pairing,
        paired_clients = trust_store.list().len(),
        "CellWarp host listening"
    );

    let anti_deadzone = AntiDeadzoneConfig {
        inner_deadzone: args.anti_deadzone,
        response_exponent: args.response_exponent,
        ..Default::default()
    };

    let mock_gamepad = args.mock_gamepad;
    let linger = if args.session_linger_forever {
        None
    } else {
        Some(Duration::from_secs(args.session_linger_secs))
    };
    let sessions = SessionManager::new(SessionManagerConfig {
        video_opts: video_opts.clone(),
        apps: catalog.clone(),
        default_app,
        linger,
        make_gamepad: Arc::new(move || build_gamepad(mock_gamepad)),
    });
    let _reaper = sessions.spawn_reaper();
    let pairing = PairingRegistry::new(identity.fingerprint, trust_store.clone());

    let admin_path = args.admin_socket.clone().unwrap_or_else(admin::default_socket_path);
    let admin_task = {
        let (pairing, sessions, path) = (pairing.clone(), sessions.clone(), admin_path.clone());
        tokio::spawn(async move {
            if let Err(e) = admin::serve(path, pairing, sessions).await {
                error!("admin socket unavailable: {e:#}");
            }
        })
    };
    if !args.no_pairing {
        println!("Pairing enabled: when a device asks to pair, run `cellwarp-host pair` and enter its PIN.");
    }
    let web_task = if args.web_bind == "off" {
        None
    } else {
        let bind: SocketAddr = args
            .web_bind
            .parse()
            .map_err(|_| anyhow::anyhow!("--web-bind must be ADDRESS:PORT or off"))?;
        let cfg = cellwarp_host::web::WebConfig {
            bind,
            allow: args.web_allow.clone(),
            data_dir: args.data_dir.clone(),
            apps_path: apps_path.clone(),
            host_env: args.host_env.clone().unwrap_or_else(|| args.data_dir.join("host.env")),
        };
        let (s, p, c, l) = (sessions.clone(), pairing.clone(), catalog.clone(), log_ring.clone());
        Some(tokio::spawn(async move {
            if let Err(e) = cellwarp_host::web::serve(cfg, s, p, c, l).await {
                error!("web UI unavailable: {e:#}");
            }
        }))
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
                        let Some(peer_fp) = conn.peer_fingerprint() else {
                            warn!(%peer_addr, "connection without a client certificate");
                            continue;
                        };
                        if !trust.is_trusted(&peer_fp) {
                            info!(%peer_addr, fingerprint = %peer_fp, "unpaired device connected; pairing only");
                            tokio::spawn(pairing.clone().handle_unpaired(conn));
                            continue;
                        }
                        info!(%peer_addr, fingerprint = %peer_fp, "client authenticated");
                        trust_store.touch(&peer_fp);
                        let sessions = sessions.clone();
                        tokio::spawn(async move {
                            let quic = conn.connection().clone();
                            let mgr = sessions.clone();
                            let lease = match tokio::task::spawn_blocking(move || mgr.attach(&quic)).await {
                                Ok(Ok(lease)) => lease,
                                Ok(Err(e)) => {
                                    error!("failed to attach client to a session: {e:#}");
                                    conn.close(cellwarp_protocol::control::CLOSE_SESSION_ENDED, b"session start failed");
                                    return;
                                }
                                Err(e) => {
                                    error!("session attach task failed: {e}");
                                    return;
                                }
                            };
                            let epoch = lease.epoch;
                            let result = serve_bound_session(
                                conn,
                                anti_deadzone,
                                lease.gamepad,
                                sessions.video_opts().cloned(),
                                SessionBinding {
                                    live: lease.live,
                                    resumed: lease.resumed,
                                    manager: Some(sessions.clone()),
                                    linger_secs: sessions.linger_secs(),
                                    epoch,
                                },
                            )
                            .await;
                            match result {
                                Ok(rx) => info!(stats = ?rx.stats(), "client connection finished"),
                                Err(e) => error!("session error: {e:#}"),
                            }
                            let _ = tokio::task::spawn_blocking(move || sessions.detach(epoch)).await;
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("failed accepting connection: {e}");
                    }
                }
            }
        }
    }

    admin_task.abort();
    let _ = admin_task.await;
    if let Some(t) = web_task {
        t.abort();
    }
    let mgr = sessions.clone();
    let _ = tokio::task::spawn_blocking(move || mgr.shutdown()).await;
    endpoint.close();
    Ok(())
}
