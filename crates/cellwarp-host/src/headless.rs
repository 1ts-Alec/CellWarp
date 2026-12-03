//! Per-client headless session: isolated runtime directory, embedded Wayland
//! compositor, optional Xwayland, and supervised game launch.
//!
//! One session is created per authenticated client and lives for the whole
//! connection, so a mid-stream resolution change resizes the existing virtual
//! output (and keeps the game running) instead of tearing the desktop down.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cellwarp_protocol::control::{AppRunState, AppStatus, VirtualOutputMode};
use cellwarp_session::compositor::{
    AppliedMode, HeadlessCompositor, HeadlessCompositorConfig, SessionStatusSnapshot,
};
use cellwarp_session::isolation::{user_runtime_dir, SessionRuntime};
use cellwarp_session::launcher::{LaunchSpec, LaunchedGame};
use tracing::{info, warn};

use crate::capture::headless::HeadlessCaptureSink;
use crate::capture::mailbox::SingleSlotMailbox;
use crate::capture::DmaBufFrame;
use crate::HeadlessVideoConfig;

/// Wait up to `duration` unless `stop` becomes `true`; returns `true` when stopped.
fn wait_or_stop(stop: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let (lock, cv) = stop;
    let mut stopped = lock.lock().expect("macro stop mutex");
    if *stopped {
        return true;
    }
    if duration.is_zero() {
        return false;
    }
    let deadline = Instant::now() + duration;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return *stopped;
        };
        if remaining.is_zero() {
            return *stopped;
        }
        let (guard, timeout) = cv.wait_timeout(stopped, remaining).expect("macro stop mutex");
        stopped = guard;
        if *stopped {
            return true;
        }
        if timeout.timed_out() {
            return false;
        }
    }
}

/// A live headless desktop belonging to one streaming client.
pub struct HeadlessSession {
    runtime: SessionRuntime,
    compositor: Arc<HeadlessCompositor>,
    mailbox: Arc<SingleSlotMailbox<DmaBufFrame>>,
    game: Option<LaunchedGame>,
    /// Catalog id of `game` (or of the last app that ran / failed).
    app_id: Option<String>,
    /// Last launch failure, reported as [`AppRunState::Failed`].
    launch_error: Option<String>,
    mode: VirtualOutputMode,
    shut_down: bool,
    macro_stop: Arc<(Mutex<bool>, Condvar)>,
    macro_thread: Option<std::thread::JoinHandle<()>>,
}

impl HeadlessSession {
    /// Start the isolated runtime, compositor, and (optionally) `config.launch`
    /// (reported under [`crate::apps::DEFAULT_APP_ID`]).
    pub fn start(config: &HeadlessVideoConfig, mode: VirtualOutputMode, nominal: (u16, u16)) -> Result<Self> {
        let app = config
            .launch
            .clone()
            .map(|spec| (crate::apps::DEFAULT_APP_ID.to_string(), spec));
        Self::start_with_app(config, mode, nominal, app)
    }

    /// Start the session and launch `app` (`(catalog id, spec)`) inside it.
    pub fn start_with_app(
        config: &HeadlessVideoConfig,
        mode: VirtualOutputMode,
        nominal: (u16, u16),
        app: Option<(String, LaunchSpec)>,
    ) -> Result<Self> {
        if user_runtime_dir().is_none() {
            anyhow::bail!("XDG_RUNTIME_DIR is not set; cannot create an isolated session directory");
        }
        let mut runtime = SessionRuntime::create().context("creating isolated session runtime dir")?;

        let mailbox = Arc::new(SingleSlotMailbox::<DmaBufFrame>::new());
        let sink = HeadlessCaptureSink::new(mailbox.clone());
        let compositor = HeadlessCompositor::start(
            HeadlessCompositorConfig {
                mode,
                drm_device: config.drm_device.clone(),
                enable_xwayland: config.enable_xwayland,
                x11_display: config.x11_display,
                swapchain_depth: config.swapchain_depth,
            },
            &runtime,
            sink.as_frame_sink(),
        )
        .map_err(|e| anyhow::anyhow!("failed to start headless compositor: {e}"))?;

        if let Some(display) = compositor.x11_display() {
            runtime.set_display_number(display);
        }
        info!(
            socket = %compositor.wayland_socket().display(),
            runtime_dir = %runtime.root().display(),
            x11_display = ?compositor.x11_display(),
            width = compositor.initial_mode().width,
            height = compositor.initial_mode().height,
            nominal_width = nominal.0,
            nominal_height = nominal.1,
            "headless session started"
        );

        let mut launch_error = None;
        let app_id = app.as_ref().map(|(id, _)| id.clone());
        let game = match &app {
            Some((id, spec)) => match spawn_app(&runtime, id, spec) {
                Ok(game) => Some(game),
                Err(e) => {
                    launch_error = Some(e);
                    None
                }
            },
            None => None,
        };

        let compositor = Arc::new(compositor);
        let macro_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let macro_thread = config.macro_path.as_ref().and_then(|path| {
            let macro_rec = match cellwarp_session::RecordedMacro::from_path(path) {
                Ok(recorded) => recorded,
                Err(e) => {
                    warn!("failed to load input macro {}: {e}", path.display());
                    return None;
                }
            };
            info!(
                macro_summary = %macro_rec.summary(),
                events = macro_rec.events.len(),
                duration_ms = macro_rec.duration.as_millis() as u64,
                settle_ms = config.macro_settle_ms,
                "replaying recorded input macro after the game presents"
            );
            let compositor = compositor.clone();
            let settle = Duration::from_millis(config.macro_settle_ms);
            let stop = macro_stop.clone();
            std::thread::Builder::new()
                .name("cellwarp-macro".to_string())
                .spawn(move || {
                    // Wait until the game actually presents a frame, then settle so
                    // its title screen and input handler are live.
                    let force = std::env::var_os("CELLWARP_MACRO_FORCE").is_some();
                    if !force {
                        let deadline = Instant::now() + Duration::from_secs(180);
                        while Instant::now() < deadline {
                            let status = compositor.status();
                            if !status.running || status.elements > 0 {
                                break;
                            }
                            if wait_or_stop(&stop, Duration::from_millis(100)) {
                                return;
                            }
                        }
                    }
                    if wait_or_stop(&stop, settle) {
                        return;
                    }
                    let started = Instant::now();
                    for event in &macro_rec.events {
                        if let Some(wait) = event.at.checked_sub(started.elapsed()) {
                            if wait_or_stop(&stop, wait) {
                                return;
                            }
                        }
                        if *stop.0.lock().expect("macro stop mutex") || !compositor.status().running {
                            return;
                        }
                        compositor.inject_hid(&[cellwarp_protocol::hid::HidEvent {
                            ev_type: event.ev_type,
                            code: event.code,
                            value: event.value,
                        }]);
                    }
                    info!("input macro replay finished");
                })
                .ok()
        });

        Ok(Self {
            runtime,
            compositor,
            mailbox,
            game,
            app_id,
            launch_error,
            mode,
            shut_down: false,
            macro_stop,
            macro_thread,
        })
    }

    /// Compositor handle (cheap to clone; used for HID injection).
    pub fn compositor(&self) -> Arc<HeadlessCompositor> {
        self.compositor.clone()
    }

    /// Capture mailbox feeding the encoder pipeline.
    pub fn mailbox(&self) -> Arc<SingleSlotMailbox<DmaBufFrame>> {
        self.mailbox.clone()
    }

    /// Session runtime directory and naming.
    pub fn runtime(&self) -> &SessionRuntime {
        &self.runtime
    }

    /// Mode currently applied to the virtual output.
    pub fn mode(&self) -> VirtualOutputMode {
        self.mode
    }

    /// Live counters from the compositor.
    pub fn status(&self) -> SessionStatusSnapshot {
        self.compositor.status()
    }

    /// Whether the compositor can produce HDR10 output.
    pub fn hdr_capable(&self) -> bool {
        self.compositor.hdr_capable()
    }

    /// Switch the virtual output between SDR and HDR10; returns the applied HDR state.
    pub fn set_color_mode(&mut self, hdr: bool, sdr_white_nits: f32, peak_nits: f32) -> Result<bool> {
        self.compositor
            .set_color_mode(hdr, sdr_white_nits, peak_nits)
            .map_err(|e| anyhow::anyhow!("failed to switch virtual output colour mode: {e}"))
    }

    /// Reconfigure the virtual output (mid-session resolution change).
    pub fn set_mode(&mut self, mode: VirtualOutputMode) -> Result<AppliedMode> {
        let applied = self
            .compositor
            .set_mode(mode)
            .map_err(|e| anyhow::anyhow!("failed to resize virtual output: {e}"))?;
        self.mode = mode;
        info!(
            width = applied.width,
            height = applied.height,
            refresh_mhz = applied.refresh_mhz,
            nominal_width = mode.width,
            nominal_height = mode.height,
            "virtual output resized for client offer"
        );
        Ok(applied)
    }

    /// Current app lifecycle state.
    pub fn app_status(&mut self) -> AppStatus {
        let app_id = self.app_id.clone().unwrap_or_default();
        if let Some(game) = self.game.as_mut() {
            return match game.try_wait() {
                Ok(None) => AppStatus {
                    app_id,
                    state: AppRunState::Running,
                    pid: game.pid(),
                    ..Default::default()
                },
                Ok(Some(status)) => AppStatus {
                    app_id,
                    state: AppRunState::Exited,
                    exit_code: exit_code_of(status),
                    ..Default::default()
                },
                Err(e) => AppStatus {
                    app_id,
                    state: AppRunState::Failed,
                    message: format!("waiting for app failed: {e}"),
                    ..Default::default()
                },
            };
        }
        match &self.launch_error {
            Some(msg) => AppStatus {
                app_id,
                state: AppRunState::Failed,
                message: msg.clone(),
                ..Default::default()
            },
            None => AppStatus::default(),
        }
    }

    /// Launch `spec` as catalog app `app_id`. Refuses while another app runs.
    pub fn launch_app(&mut self, app_id: &str, spec: &LaunchSpec) -> AppStatus {
        let current = self.app_status();
        if current.state == AppRunState::Running {
            if current.app_id == app_id {
                return current;
            }
            return AppStatus {
                message: format!("'{}' is running; stop it first", current.app_id),
                state: AppRunState::Failed,
                ..current
            };
        }
        // Reap a previously exited app (sweeps leftover group members and
        // marked stragglers too).
        if let Some(mut old) = self.game.take() {
            old.terminate(Duration::from_millis(500));
            self.sweep_marked_processes();
        }
        self.app_id = Some(app_id.to_string());
        match spawn_app(&self.runtime, app_id, spec) {
            Ok(game) => {
                self.launch_error = None;
                self.game = Some(game);
            }
            Err(e) => self.launch_error = Some(e),
        }
        self.app_status()
    }

    /// Stop the running app (its process group, then every process carrying
    /// the session marker — launchers like Nexus `setsid` the game away from
    /// the group); the session stays up.
    pub fn stop_app(&mut self) -> AppStatus {
        if let Some(game) = self.game.as_mut() {
            game.terminate(Duration::from_millis(3000));
            info!(pid = game.pid(), app_id = ?self.app_id, "stopped session app on request");
        }
        self.sweep_marked_processes();
        self.app_status()
    }

    fn sweep_marked_processes(&self) {
        let n = self.runtime.terminate_marked_processes(Duration::from_secs(3));
        if n > 0 {
            info!(processes = n, "stopped remaining session processes (detached from the app's group)");
        }
    }

    /// Terminate the game first, then shut the compositor down.
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        {
            let (lock, cv) = &*self.macro_stop;
            *lock.lock().expect("macro stop mutex") = true;
            cv.notify_all();
        }
        if let Some(thread) = self.macro_thread.take() {
            let _ = thread.join();
        }
        if let Some(mut game) = self.game.take() {
            let status = game.try_wait().ok().flatten();
            game.terminate(std::time::Duration::from_millis(1500));
            info!(
                pid = game.pid(),
                exited = status.is_some(),
                uptime_ms = game.uptime().as_millis() as u64,
                "stopped session game process"
            );
        }
        self.sweep_marked_processes();
        let status = self.compositor.status();
        self.compositor.shutdown();
        info!(
            frames = status.frames_rendered,
            dropped = status.frames_dropped,
            clients_connected = status.clients_connected,
            elements = status.elements,
            mode_changes = status.mode_changes,
            hid_events = status.hid_events,
            render_p50_us = status.render_p50_us,
            render_p95_us = status.render_p95_us,
            render_p99_us = status.render_p99_us,
            render_max_us = status.render_max_us,
            "headless compositor stopped"
        );
        // `SessionRuntime` removes the runtime directory on drop.
    }
}

fn spawn_app(runtime: &SessionRuntime, app_id: &str, spec: &LaunchSpec) -> Result<LaunchedGame, String> {
    match LaunchedGame::spawn_with_env(spec.clone(), runtime, &runtime.env()) {
        Ok(game) => {
            info!(
                pid = game.pid(),
                app_id,
                program = %spec.program,
                wayland_display = runtime.wayland_display(),
                display = %runtime.x11_display(),
                "launched app inside headless session"
            );
            Ok(game)
        }
        Err(e) => {
            warn!(app_id, "failed to launch app in headless session: {e}");
            Err(e.to_string())
        }
    }
}

/// Exit code, or `-signal` for signal deaths.
fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| -status.signal().unwrap_or(0))
}

impl Drop for HeadlessSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}
