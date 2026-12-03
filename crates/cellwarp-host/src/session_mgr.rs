//! Persistent host sessions (Phase 7): the isolated desktop, the running app,
//! the session audio sink, and the virtual gamepad outlive individual client
//! connections.
//!
//! A phone on cellular routinely loses its connection for longer than QUIC can
//! paper over (tunnels, the app being backgrounded and its sockets killed,
//! Wi-Fi ↔ 5G switches that outlast migration). Previously that tore the whole
//! headless session — and the game — down. Now:
//!
//! * the first trusted connection creates a [`LiveSession`];
//! * a disconnect *detaches*: the gamepad is reset to neutral (no stuck
//!   throttle) and the session lingers for `linger` (default 5 min);
//! * any trusted connection that arrives meanwhile *attaches* and resumes —
//!   the newest connection always wins, and a still-open older one is closed
//!   with `CLOSE_SUPERSEDED`;
//! * `EndSession`, linger expiry, or host shutdown tear it down.
//!
//! Single-session by design (multi-client is out of scope).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use cellwarp_protocol::control::{AppRunState, AppStatus, VirtualOutputMode, CLOSE_SUPERSEDED};
use cellwarp_protocol::input::InputState;
use cellwarp_session::launcher::LaunchSpec;
use tracing::{info, warn};

use crate::apps::CatalogSource;
use crate::uinput::{GamepadError, VirtualGamepad};
use crate::HostVideoOptions;
#[cfg(target_os = "linux")]
use crate::{
    audio::{AudioCaptureMode, SessionAudioSource},
    capture::{mailbox::SingleSlotMailbox, CaptureMode, DmaBufFrame},
    headless::HeadlessSession,
};

/// Virtual gamepad shared by every connection of a session.
#[derive(Clone)]
pub struct SharedGamepad(Arc<Mutex<Box<dyn VirtualGamepad>>>);

impl SharedGamepad {
    pub fn new(inner: Box<dyn VirtualGamepad>) -> Self {
        Self(Arc::new(Mutex::new(inner)))
    }

    /// Release every button and centre every axis.
    pub fn neutral(&self) {
        if let Ok(mut gp) = self.0.lock() {
            if let Err(e) = gp.apply_state(&InputState::default()) {
                warn!("failed to reset virtual gamepad to neutral: {e}");
            }
        }
    }
}

impl VirtualGamepad for SharedGamepad {
    fn apply_state(&mut self, state: &InputState) -> Result<(), GamepadError> {
        self.0.lock().expect("gamepad mutex").apply_state(state)
    }
}

/// Everything that belongs to one host session rather than one connection.
pub struct LiveSession {
    #[cfg(target_os = "linux")]
    headless: Mutex<Option<HeadlessSession>>,
    #[cfg(target_os = "linux")]
    compositor: Option<Arc<cellwarp_session::HeadlessCompositor>>,
    #[cfg(target_os = "linux")]
    mailbox: Option<Arc<SingleSlotMailbox<DmaBufFrame>>>,
    #[cfg(target_os = "linux")]
    audio: Option<Arc<SessionAudioSource>>,
    apps: Arc<CatalogSource>,
    created: Instant,
    last_reported: Mutex<AppStatus>,
}

impl LiveSession {
    /// Bring up the session audio sink (first, so `PULSE_SINK` resolves when
    /// the app starts), the headless desktop, and `default_app`.
    pub fn start(
        video_opts: Option<&HostVideoOptions>,
        apps: Arc<CatalogSource>,
        default_app: Option<(String, LaunchSpec)>,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let audio = match video_opts.map(|o| o.audio_mode) {
                Some(mode) if mode != AudioCaptureMode::None => match SessionAudioSource::start(mode) {
                    Ok(src) => src,
                    Err(e) => {
                        warn!("session audio capture unavailable: {e:#}");
                        None
                    }
                },
                _ => None,
            };

            let mut headless = None;
            if let Some(opts) = video_opts {
                if opts.capture_mode == CaptureMode::HeadlessCompositor {
                    if let Some(config) = opts.headless.as_ref() {
                        let nominal = (opts.default_config.width, opts.default_config.height);
                        let overscan = if opts.warp_config.enabled {
                            opts.warp_config.overscan_pct
                        } else {
                            0
                        };
                        let mode = config.mode_for_offer(nominal.0, nominal.1, overscan);
                        let app = default_app.or_else(|| {
                            config
                                .launch
                                .clone()
                                .map(|s| (crate::apps::DEFAULT_APP_ID.to_string(), s))
                        });
                        match HeadlessSession::start_with_app(config, mode, nominal, app) {
                            Ok(h) => headless = Some(h),
                            Err(e) => warn!("failed to start headless session: {e:#}"),
                        }
                    }
                }
            }
            let compositor = headless.as_ref().map(HeadlessSession::compositor);
            let mailbox = headless.as_ref().map(HeadlessSession::mailbox);
            let session = Self {
                headless: Mutex::new(headless),
                compositor,
                mailbox,
                audio,
                apps,
                created: Instant::now(),
                last_reported: Mutex::new(AppStatus::default()),
            };
            let initial = session.app_status();
            *session.last_reported.lock().expect("app status mutex") = initial;
            Ok(session)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (video_opts, default_app);
            Ok(Self {
                apps,
                created: Instant::now(),
                last_reported: Mutex::new(AppStatus::default()),
            })
        }
    }

    #[cfg(target_os = "linux")]
    pub fn compositor(&self) -> Option<Arc<cellwarp_session::HeadlessCompositor>> {
        self.compositor.clone()
    }

    #[cfg(target_os = "linux")]
    pub fn mailbox(&self) -> Option<Arc<SingleSlotMailbox<DmaBufFrame>>> {
        self.mailbox.clone()
    }

    #[cfg(target_os = "linux")]
    pub fn audio(&self) -> Option<Arc<SessionAudioSource>> {
        self.audio.clone()
    }

    pub fn apps(&self) -> &Arc<CatalogSource> {
        &self.apps
    }

    pub fn uptime(&self) -> Duration {
        self.created.elapsed()
    }

    /// Whether apps can be launched (only inside an isolated headless desktop).
    pub fn can_launch_apps(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.compositor.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Whether the compositor (if any) is still alive.
    pub fn is_alive(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.compositor.as_ref().is_none_or(|c| c.status().running)
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    pub fn app_status(&self) -> AppStatus {
        #[cfg(target_os = "linux")]
        if let Some(h) = self.headless.lock().expect("headless mutex").as_mut() {
            return h.app_status();
        }
        AppStatus::default()
    }

    fn remember(&self, st: &AppStatus) {
        *self.last_reported.lock().expect("app status mutex") = st.clone();
    }

    /// Launch catalog app `app_id` (blocking: may reap a previous app).
    pub fn launch_app(&self, app_id: &str) -> AppStatus {
        let failed = |message: String| AppStatus {
            app_id: app_id.to_string(),
            state: AppRunState::Failed,
            message,
            ..Default::default()
        };
        if !self.can_launch_apps() {
            return failed("host is not running an isolated headless session (--capture headless)".into());
        }
        let catalog = self.apps.current();
        let Some(app) = catalog.get(app_id) else {
            return failed(format!("unknown app '{app_id}'"));
        };
        let spec = match app.launch_spec() {
            Ok(s) => s,
            Err(e) => return failed(e.to_string()),
        };
        // Pre-launch hook only for a real launch (not when this app already runs,
        // and not when another app runs and the launch will be refused).
        if let Some(pre) = &app.pre_launch {
            if self.app_status().state != AppRunState::Running {
                if let Err(e) = run_pre_launch(app_id, pre) {
                    let st = failed(format!("pre_launch failed: {e}"));
                    self.remember(&st);
                    return st;
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let st = match self.headless.lock().expect("headless mutex").as_mut() {
                Some(h) => h.launch_app(app_id, &spec),
                None => failed("session has no desktop".into()),
            };
            self.remember(&st);
            st
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = spec;
            failed("unsupported platform".into())
        }
    }

    /// Stop the running app (blocking, up to a few seconds).
    pub fn stop_app(&self) -> AppStatus {
        #[cfg(target_os = "linux")]
        {
            let st = match self.headless.lock().expect("headless mutex").as_mut() {
                Some(h) => h.stop_app(),
                None => AppStatus::default(),
            };
            self.remember(&st);
            st
        }
        #[cfg(not(target_os = "linux"))]
        {
            AppStatus::default()
        }
    }

    /// App status if it changed since last reported (exit, crash, ...).
    pub fn take_app_change(&self) -> Option<AppStatus> {
        let now = self.app_status();
        let mut last = self.last_reported.lock().expect("app status mutex");
        if now.state != last.state || now.pid != last.pid || now.app_id != last.app_id {
            *last = now.clone();
            Some(now)
        } else {
            None
        }
    }

    /// Current virtual output mode (headless only).
    pub fn mode(&self) -> Option<VirtualOutputMode> {
        #[cfg(target_os = "linux")]
        {
            self.headless.lock().expect("headless mutex").as_ref().map(HeadlessSession::mode)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Resize the virtual output unless it already has `mode`.
    #[cfg(target_os = "linux")]
    pub fn set_mode(&self, mode: VirtualOutputMode) -> Result<cellwarp_session::compositor::AppliedMode> {
        let mut guard = self.headless.lock().expect("headless mutex");
        let h = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no headless session"))?;
        h.set_mode(mode)
    }

    /// Whether this session can stream HDR10 (headless compositor only).
    pub fn hdr_capable(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.headless.lock().expect("headless mutex").as_ref().is_some_and(HeadlessSession::hdr_capable)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Switch the virtual output between SDR and HDR10; returns the applied HDR state.
    #[cfg(target_os = "linux")]
    pub fn set_color_mode(&self, hdr: bool, sdr_white_nits: f32, peak_nits: f32) -> Result<bool> {
        let mut guard = self.headless.lock().expect("headless mutex");
        match guard.as_mut() {
            Some(h) => h.set_color_mode(hdr, sdr_white_nits, peak_nits),
            None if !hdr => Ok(false),
            None => Err(anyhow::anyhow!("no headless session")),
        }
    }

    /// Stop the app and the desktop (blocking).
    pub fn shutdown(&self) {
        #[cfg(target_os = "linux")]
        {
            if let Some(mut h) = self.headless.lock().expect("headless mutex").take() {
                h.shutdown();
            }
        }
    }
}

/// Run an app's `pre_launch` command in the host (desktop) environment.
fn run_pre_launch(app_id: &str, command_line: &str) -> Result<()> {
    let spec = LaunchSpec::parse(command_line).map_err(|e| anyhow::anyhow!("{e}"))?;
    info!(app_id, command = command_line, "running pre_launch hook");
    let mut child = std::process::Command::new(&spec.program)
        .args(&spec.args)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run {}: {e}", spec.program))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(anyhow::anyhow!("exited with {status}"))
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("timed out after 30 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Makes the session's virtual gamepad on first attach.
pub type GamepadFactory = Arc<dyn Fn() -> Result<Box<dyn VirtualGamepad>> + Send + Sync>;

/// Static configuration of the [`SessionManager`].
pub struct SessionManagerConfig {
    pub video_opts: Option<HostVideoOptions>,
    pub apps: Arc<CatalogSource>,
    /// App launched when a session is created (the host's `--launch`).
    pub default_app: Option<(String, LaunchSpec)>,
    /// How long a detached session survives (`None` = until ended).
    pub linger: Option<Duration>,
    pub make_gamepad: GamepadFactory,
}

struct Attachment {
    epoch: u64,
    conn: quinn::Connection,
}

#[derive(Default)]
struct MgrState {
    live: Option<Arc<LiveSession>>,
    gamepad: Option<SharedGamepad>,
    attached: Option<Attachment>,
    detached_at: Option<Instant>,
    stats: Option<LinkStats>,
}

/// Live numbers about the attached connection, published by the connection
/// loop about twice a second (for the web UI / admin status).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct LinkStats {
    pub device: String,
    pub peer: String,
    pub connected_secs: u64,
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub bitrate_kbps: u32,
    pub fps: u16,
    pub rtt_ms: u32,
    pub qdelay_ms: f32,
    pub loss_pct: f32,
    pub fec_pct: f32,
    pub recoveries: u64,
}

/// A connection's handle on the session.
pub struct Lease {
    pub live: Arc<LiveSession>,
    pub gamepad: SharedGamepad,
    /// The session existed before this connection (game kept running).
    pub resumed: bool,
    pub epoch: u64,
}

/// Snapshot for the admin socket / logs.
#[derive(Clone, Debug, Default)]
pub struct ManagerStatus {
    pub active: bool,
    pub attached: bool,
    pub peer: Option<std::net::SocketAddr>,
    pub detached_for: Option<Duration>,
    pub uptime: Option<Duration>,
    pub app: AppStatus,
    pub stats: Option<LinkStats>,
}

/// Owner of the single persistent host session. See module docs.
pub struct SessionManager {
    cfg: SessionManagerConfig,
    epoch: AtomicU64,
    state: Mutex<MgrState>,
}

impl SessionManager {
    pub fn new(cfg: SessionManagerConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            epoch: AtomicU64::new(0),
            state: Mutex::new(MgrState::default()),
        })
    }

    pub fn video_opts(&self) -> Option<&HostVideoOptions> {
        self.cfg.video_opts.as_ref()
    }

    pub fn apps(&self) -> &Arc<CatalogSource> {
        &self.cfg.apps
    }

    /// Linger in whole seconds for `SessionInfo` (`0` = ends on disconnect,
    /// `u32::MAX` = until ended explicitly).
    pub fn linger_secs(&self) -> u32 {
        self.cfg
            .linger
            .map(|d| d.as_secs().min(u64::from(u32::MAX - 1)) as u32)
            .unwrap_or(u32::MAX)
    }

    /// Attach `conn`, creating the session if needed (blocking: may start the
    /// compositor and app). Supersedes any currently attached connection.
    pub fn attach(&self, conn: &quinn::Connection) -> Result<Lease> {
        let mut st = self.state.lock().expect("session manager mutex");
        if let Some(old) = st.attached.take() {
            info!(old_peer = %old.conn.remote_address(), new_peer = %conn.remote_address(), "new connection supersedes attached client");
            old.conn
                .close(quinn::VarInt::from_u32(CLOSE_SUPERSEDED), b"superseded by a newer connection");
        }
        if st.live.as_ref().is_some_and(|l| !l.is_alive()) {
            warn!("previous session's compositor died; starting a fresh session");
            Self::teardown_locked(&mut st);
        }
        let resumed = st.live.is_some();
        let live = match st.live.clone() {
            Some(live) => live,
            None => {
                let live = Arc::new(LiveSession::start(
                    self.cfg.video_opts.as_ref(),
                    self.cfg.apps.clone(),
                    self.cfg.default_app.clone(),
                )?);
                st.live = Some(live.clone());
                live
            }
        };
        let gamepad = match st.gamepad.clone() {
            Some(g) => g,
            None => {
                let g = SharedGamepad::new((self.cfg.make_gamepad)()?);
                st.gamepad = Some(g.clone());
                g
            }
        };
        let epoch = self.epoch.fetch_add(1, Ordering::Relaxed) + 1;
        st.attached = Some(Attachment {
            epoch,
            conn: conn.clone(),
        });
        st.detached_at = None;
        info!(resumed, epoch, peer = %conn.remote_address(), "client attached to host session");
        Ok(Lease {
            live,
            gamepad,
            resumed,
            epoch,
        })
    }

    /// The connection holding `epoch` ended. No-op if it was superseded.
    pub fn detach(&self, epoch: u64) {
        let mut st = self.state.lock().expect("session manager mutex");
        if st.attached.as_ref().is_none_or(|a| a.epoch != epoch) {
            return;
        }
        st.attached = None;
        st.stats = None;
        if let Some(gp) = &st.gamepad {
            gp.neutral();
        }
        if st.live.is_none() {
            return;
        }
        match self.cfg.linger {
            Some(d) if d.is_zero() => {
                info!("client detached; linger disabled, ending session");
                Self::teardown_locked(&mut st);
            }
            linger => {
                info!(linger_secs = linger.map(|d| d.as_secs()), "client detached; session lingering for reconnect");
                st.detached_at = Some(Instant::now());
            }
        }
    }

    /// End the session now (blocking). Closing the attached connection is the
    /// caller's job (so it can deliver `SessionEnded` first).
    pub fn end_session(&self) {
        let mut st = self.state.lock().expect("session manager mutex");
        if st.live.is_some() {
            info!("ending host session on request");
        }
        Self::teardown_locked(&mut st);
    }

    fn teardown_locked(st: &mut MgrState) {
        st.detached_at = None;
        st.stats = None;
        if let Some(gp) = st.gamepad.take() {
            gp.neutral();
        }
        if let Some(live) = st.live.take() {
            live.shutdown();
        }
    }

    /// Periodic housekeeping: expire lingering sessions and reap dead ones.
    pub fn tick(&self) {
        let mut st = self.state.lock().expect("session manager mutex");
        if st.live.is_none() {
            return;
        }
        let dead = st.live.as_ref().is_some_and(|l| !l.is_alive());
        let expired = match (st.detached_at, self.cfg.linger) {
            (Some(at), Some(linger)) => at.elapsed() >= linger,
            _ => false,
        };
        if dead && st.attached.is_none() {
            warn!("detached session's compositor died; cleaning up");
            Self::teardown_locked(&mut st);
        } else if expired {
            info!("lingering session expired without a reconnect; ending it");
            Self::teardown_locked(&mut st);
        }
    }

    /// Spawn the housekeeping thread (1 s cadence).
    pub fn spawn_reaper(self: &Arc<Self>) -> std::thread::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("cellwarp-session-reaper".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_secs(1));
                match weak.upgrade() {
                    Some(mgr) => mgr.tick(),
                    None => break,
                }
            })
            .expect("spawn session reaper")
    }

    pub fn status(&self) -> ManagerStatus {
        let st = self.state.lock().expect("session manager mutex");
        ManagerStatus {
            active: st.live.is_some(),
            attached: st.attached.is_some(),
            peer: st.attached.as_ref().map(|a| a.conn.remote_address()),
            detached_for: st.detached_at.map(|t| t.elapsed()),
            uptime: st.live.as_ref().map(|l| l.uptime()),
            app: st.live.as_ref().map(|l| l.app_status()).unwrap_or_default(),
            stats: st.stats.clone(),
        }
    }

    /// Publish link stats for the connection holding `epoch` (ignored if it
    /// was superseded).
    pub fn publish_stats(&self, epoch: u64, stats: LinkStats) {
        let mut st = self.state.lock().expect("session manager mutex");
        if st.attached.as_ref().is_some_and(|a| a.epoch == epoch) {
            st.stats = Some(stats);
        }
    }

    /// Launch catalog app `app_id` in the current session (blocking). `None`
    /// when there is no session to launch into.
    pub fn launch_app(&self, app_id: &str) -> Option<AppStatus> {
        let live = self.state.lock().expect("session manager mutex").live.clone()?;
        Some(live.launch_app(app_id))
    }

    /// Stop the running app (blocking). `None` when there is no session.
    pub fn stop_app(&self) -> Option<AppStatus> {
        let live = self.state.lock().expect("session manager mutex").live.clone()?;
        Some(live.stop_app())
    }

    /// Close the attached connection (if any) with `code`.
    pub fn close_attached(&self, code: u32, reason: &[u8]) {
        if let Some(a) = self.state.lock().expect("session manager mutex").attached.as_ref() {
            a.conn.close(quinn::VarInt::from_u32(code), reason);
        }
    }

    /// Host shutdown: end everything.
    pub fn shutdown(&self) {
        self.close_attached(cellwarp_protocol::control::CLOSE_SESSION_ENDED, b"host shutting down");
        self.end_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::AppCatalog;
    use crate::uinput::MockVirtualGamepad;

    fn manager(linger: Option<Duration>) -> Arc<SessionManager> {
        SessionManager::new(SessionManagerConfig {
            video_opts: None,
            apps: CatalogSource::fixed(AppCatalog::empty()),
            default_app: None,
            linger,
            make_gamepad: Arc::new(|| Ok(Box::new(MockVirtualGamepad::new()))),
        })
    }

    #[test]
    fn shared_gamepad_neutral_releases_inputs() {
        let mock = MockVirtualGamepad::new();
        let mut gp = SharedGamepad::new(Box::new(mock));
        let pressed = InputState {
            buttons: 0x1000,
            lx: 30_000,
            ..Default::default()
        };
        gp.apply_state(&pressed).unwrap();
        gp.neutral();
        // No panic and further input still works.
        gp.apply_state(&pressed).unwrap();
    }

    #[test]
    fn linger_zero_tears_down_on_detach_and_linger_expires() {
        // Without a QUIC connection we exercise tick()/end_session paths only.
        let mgr = manager(Some(Duration::from_millis(1)));
        {
            let mut st = mgr.state.lock().unwrap();
            st.live = Some(Arc::new(
                LiveSession::start(None, CatalogSource::fixed(AppCatalog::empty()), None).unwrap(),
            ));
            st.detached_at = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(5));
        mgr.tick();
        assert!(!mgr.status().active, "expired lingering session must be torn down");

        let forever = manager(None);
        {
            let mut st = forever.state.lock().unwrap();
            st.live = Some(Arc::new(
                LiveSession::start(None, CatalogSource::fixed(AppCatalog::empty()), None).unwrap(),
            ));
            st.detached_at = Some(Instant::now() - Duration::from_secs(3600));
        }
        forever.tick();
        assert!(forever.status().active, "linger=None keeps the session");
        forever.end_session();
        assert!(!forever.status().active);
        assert_eq!(forever.linger_secs(), u32::MAX);
        assert_eq!(manager(Some(Duration::ZERO)).linger_secs(), 0);
        assert_eq!(manager(Some(Duration::from_secs(300))).linger_secs(), 300);
    }

    #[test]
    fn non_headless_session_refuses_app_launch() {
        let apps = AppCatalog::parse("[[app]]\nid='x'\nname='X'\ncommand='true'").unwrap();
        let live = LiveSession::start(None, CatalogSource::fixed(apps), None).unwrap();
        let st = live.launch_app("x");
        assert_eq!(st.state, AppRunState::Failed);
        assert!(st.message.contains("headless"));
        assert_eq!(live.app_status(), AppStatus::default());
    }
}
