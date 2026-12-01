//! Session isolation primitives: a private `XDG_RUNTIME_DIR`, Wayland socket,
//! X11 display number, and the exact environment handed to a game process.
//!
//! Every headless CellWarp session gets its own runtime directory so that:
//!
//! * the game's `WAYLAND_DISPLAY` can only ever resolve to *our* compositor,
//! * `DISPLAY` can only resolve to the session's own Xwayland,
//! * native PipeWire/PulseAudio clients connect to the session's dedicated
//!   `cellwarp-audio-*` sink instead of the desktop's default sink,
//! * and the host's interactive Plasma session (`wayland-1`, `DISPLAY=:1`) is
//!   not reachable by name from inside the game, even by accident.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// Monotonic serial so multiple concurrent sessions never collide on disk.
static NEXT_SERIAL: AtomicU32 = AtomicU32::new(0);

/// Name of the Wayland socket created inside the session runtime directory.
pub const WAYLAND_SOCKET_NAME: &str = "wayland-cellwarp-0";

/// Name of the host's isolated virtual PipeWire sink that the session's games
/// are routed into (Phase 3 capture sink; never the desktop's default sink).
pub const SESSION_AUDIO_SINK: &str = "cellwarp-audio-sink";

/// Directory (relative to `/tmp`) that holds X11 unix sockets.
pub const X11_UNIX_DIR: &str = "/tmp/.X11-unix";

/// Environment variables that must never leak from the interactive session into
/// a headless game process.
const SCRUBBED_ENV: &[&str] = &[
    "WAYLAND_SOCKET",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XAUTHORITY",
    "PULSE_SERVER",
    "PIPEWIRE_REMOTE",
    "KDE_FULL_SESSION",
    "XDG_SESSION_DESKTOP",
    "GAMESCOPE_WAYLAND_DISPLAY",
];

/// A live, isolated session runtime directory and its naming.
#[derive(Debug)]
pub struct SessionRuntime {
    root: PathBuf,
    wayland_display: String,
    display: u32,
    serial: u32,
}

impl SessionRuntime {
    /// Create a session runtime under the current user's `XDG_RUNTIME_DIR`.
    pub fn create() -> io::Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        Self::create_in(&base)
    }

    /// Create a session runtime under an explicit base directory (used by tests).
    pub fn create_in(base: &Path) -> io::Result<Self> {
        prune_stale_sessions(base);
        let serial = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!("cellwarp-{}-{}", std::process::id(), serial));
        fs::create_dir_all(&root)?;
        restrict_permissions(&root)?;

        let display = allocate_display(Path::new(X11_UNIX_DIR), Path::new("/tmp"), &[])?;

        let runtime = Self {
            root,
            wayland_display: WAYLAND_SOCKET_NAME.to_string(),
            display,
            serial,
        };
        runtime.symlink_pipewire(base)?;
        Ok(runtime)
    }

    /// Session serial (distinguishes concurrent sessions).
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// The private runtime directory handed to the game as `XDG_RUNTIME_DIR`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Value for the `WAYLAND_DISPLAY` environment variable.
    pub fn wayland_display(&self) -> &str {
        &self.wayland_display
    }

    /// Absolute path of the compositor's Wayland socket.
    pub fn wayland_socket_path(&self) -> PathBuf {
        self.root.join(&self.wayland_display)
    }

    /// X11 display number currently reserved for this session.
    pub fn display_number(&self) -> u32 {
        self.display
    }

    /// Value for the `DISPLAY` environment variable (e.g. `:2`).
    pub fn x11_display(&self) -> String {
        format!(":{}", self.display)
    }

    /// Update the reserved X11 display number (after Xwayland picks a free one).
    pub fn set_display_number(&mut self, display: u32) {
        self.display = display;
    }

    /// Path of the X11 unix socket for this session's display.
    pub fn x11_socket_path(&self) -> PathBuf {
        Path::new(X11_UNIX_DIR).join(format!("X{}", self.display))
    }

    /// Path of the X11 lock file for this session's display.
    pub fn x11_lock_path(&self) -> PathBuf {
        Path::new("/tmp").join(format!(".X{}-lock", self.display))
    }

    /// Path handed to PulseAudio clients (`PULSE_SERVER`).
    pub fn pulse_server_path(&self) -> PathBuf {
        self.root.join("pulse").join("native")
    }

    /// Create `pulse`, `pipewire-0` and `pipewire-0-manager` symlinks pointing at
    /// the user's real runtime directory so native PipeWire/Pulse clients inside
    /// the isolated `XDG_RUNTIME_DIR` still reach the session's audio sink.
    pub fn symlink_pipewire(&self, real_runtime: &Path) -> io::Result<()> {
        // `xodus.sock` is the Nexus/Xodus licensing service endpoint. Nexus GDK
        // titles resolve it relative to XDG_RUNTIME_DIR, so the isolated session
        // must expose the host's socket (option 1) when a session-local service
        // did not bind one.
        for name in ["pulse", "pipewire-0", "pipewire-0-manager", "xodus.sock"] {
            let target = real_runtime.join(name);
            if !target.exists() {
                continue;
            }
            let link = self.root.join(name);
            match fs::symlink_metadata(&link) {
                Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => continue,
                _ => {}
            }
            symlink(&target, &link)?;
        }
        Ok(())
    }

    /// Build the environment overrides applied to every game/launcher process.
    pub fn env(&self) -> SessionEnv {
        let mut set = vec![
            ("XDG_RUNTIME_DIR".to_string(), self.root.display().to_string()),
            (
                "WAYLAND_DISPLAY".to_string(),
                self.wayland_display.clone(),
            ),
            ("DISPLAY".to_string(), self.x11_display()),
            ("XDG_SESSION_TYPE".to_string(), "wayland".to_string()),
            ("XDG_CURRENT_DESKTOP".to_string(), "cellwarp".to_string()),
            (
                "PULSE_SERVER".to_string(),
                format!("unix:{}", self.pulse_server_path().display()),
            ),
            ("PIPEWIRE_REMOTE".to_string(), "pipewire-0".to_string()),
            // Route the game's audio into the session's dedicated capture sink.
            // `PULSE_SINK` covers PulseAudio/Wine/Proton titles, `PIPEWIRE_NODE`
            // covers native PipeWire clients; neither touches the desktop default.
            (
                "PULSE_SINK".to_string(),
                SESSION_AUDIO_SINK.to_string(),
            ),
            (
                "PIPEWIRE_NODE".to_string(),
                SESSION_AUDIO_SINK.to_string(),
            ),
            // Wine/Proton's PulseAudio driver keeps ~10-20 ms of audio queued,
            // less than the capture sink's locked 20 ms quantum, so heavy titles
            // underrun and crackle (Forza Horizon is the known case). 60 ms is
            // the common Proton fix; an app's own `env` in apps.toml overrides it.
            ("PULSE_LATENCY_MSEC".to_string(), "60".to_string()),
            // Keep SDL/Proton on native Wayland instead of falling back to X11.
            ("SDL_VIDEODRIVER".to_string(), "wayland".to_string()),
            ("PROTON_ENABLE_WAYLAND".to_string(), "1".to_string()),
            // Marker inherited by everything the session launches, including
            // processes that `setsid` or rewrite XDG_RUNTIME_DIR (Nexus's
            // backend does both), so teardown can find and stop them all.
            (SESSION_MARKER_ENV.to_string(), self.marker()),
        ];
        set.sort_by(|a, b| a.0.cmp(&b.0));
        SessionEnv {
            set,
            unset: SCRUBBED_ENV
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
        }
    }

    /// Value of [`SESSION_MARKER_ENV`] for this session (its runtime dir path,
    /// unique per host process and session).
    pub fn marker(&self) -> String {
        self.root.display().to_string()
    }

    /// Processes (owned by this user) that carry this session's marker.
    pub fn marked_processes(&self) -> Vec<u32> {
        marked_processes(&self.marker())
    }

    /// SIGTERM every process carrying this session's marker, SIGKILL whatever
    /// is left after `grace`. Returns how many were signalled.
    pub fn terminate_marked_processes(&self, grace: std::time::Duration) -> usize {
        terminate_marked_processes(&self.marker(), grace)
    }

    /// Remove the runtime directory and any X11 socket/lock left behind.
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Environment overrides for a headless game process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionEnv {
    set: Vec<(String, String)>,
    unset: Vec<String>,
}

impl SessionEnv {
    /// Variables that will be set (sorted by name).
    pub fn set_pairs(&self) -> &[(String, String)] {
        &self.set
    }

    /// Variables that will be scrubbed before the overrides are applied.
    pub fn unset_names(&self) -> &[String] {
        &self.unset
    }

    /// Apply the isolation to a child process command.
    ///
    /// Scrubbing happens *before* the overrides so that a host variable can
    /// never win over the session value.
    pub fn apply(&self, command: &mut Command) {
        for name in &self.unset {
            command.env_remove(name);
        }
        for (name, value) in &self.set {
            command.env(name, value);
        }
    }
}

impl SessionRuntime {
    /// Spawn a command inside this session with the full isolation applied.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        self.env().apply(&mut command);
        command
    }
}

/// Environment variable marking every process launched inside a session.
pub const SESSION_MARKER_ENV: &str = "CELLWARP_SESSION";

/// PIDs of this user's processes whose environment has
/// `CELLWARP_SESSION=<marker>` (never the calling process).
pub fn marked_processes(marker: &str) -> Vec<u32> {
    let needle = format!("{SESSION_MARKER_ENV}={marker}");
    let me = std::process::id();
    #[cfg(unix)]
    let uid = unsafe { libc::getuid() };
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if entry.metadata().map(|m| m.uid()).ok() != Some(uid) {
                continue;
            }
        }
        let Ok(environ) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        if environ
            .split(|b| *b == 0)
            .any(|kv| kv == needle.as_bytes())
        {
            out.push(pid);
        }
    }
    out
}

/// SIGTERM all processes marked with `marker`, then SIGKILL survivors after
/// `grace`. Returns the number of processes initially signalled.
pub fn terminate_marked_processes(marker: &str, grace: std::time::Duration) -> usize {
    let first = marked_processes(marker);
    if first.is_empty() {
        return 0;
    }
    #[cfg(unix)]
    {
        for pid in &first {
            // SAFETY: plain signal delivery to a pid we just enumerated.
            unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGTERM);
            }
        }
        let deadline = std::time::Instant::now() + grace;
        while std::time::Instant::now() < deadline {
            if marked_processes(marker).is_empty() {
                return first.len();
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for pid in marked_processes(marker) {
            // SAFETY: as above.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
    first.len()
}

/// Remove runtime directories left behind by sessions whose host process died.
///
/// Session directories are named `cellwarp-<pid>-<serial>`; a directory whose
/// pid no longer exists (or that belongs to another user) was leaked by a crash
/// or a `SIGKILL` and can be reclaimed safely. Live sessions are never touched.
pub fn prune_stale_sessions(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("cellwarp-") else {
            continue;
        };
        let Some(pid) = rest.split('-').next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        // Our own pid is alive by definition; skip it and any live session.
        if pid == std::process::id() || Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Pick the lowest free X11 display number.
///
/// A display is considered in use when either the unix socket or the lock file
/// exists, or when it appears in `reserved`.
pub fn allocate_display(
    x11_socket_dir: &Path,
    lock_dir: &Path,
    reserved: &[u32],
) -> io::Result<u32> {
    for candidate in 0..=32u32 {
        if reserved.contains(&candidate) {
            continue;
        }
        let socket = x11_socket_dir.join(format!("X{candidate}"));
        let lock = lock_dir.join(format!(".X{candidate}-lock"));
        if socket.exists() || lock.exists() {
            continue;
        }
        return Ok(candidate);
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "no free X11 display number in :0..:32",
    ))
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "session isolation requires a unix host",
    ))
}

/// Helper for tests and the host CLI: resolve the real user runtime directory.
pub fn user_runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
}

/// Render the applied overrides for logging without dumping the host environment.
pub fn describe_env(env: &SessionEnv) -> OsString {
    let mut out = OsString::new();
    for (name, value) in env.set_pairs() {
        out.push(format!("{name}={value} "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cellwarp-iso-test-{tag}-{}-{}",
            std::process::id(),
            NEXT_SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sessions_get_distinct_private_runtime_dirs() {
        let base = temp_base("distinct");
        let a = SessionRuntime::create_in(&base).unwrap();
        let b = SessionRuntime::create_in(&base).unwrap();
        assert_ne!(a.root(), b.root());
        assert!(a.root().is_dir());
        assert!(b.root().is_dir());
        assert_eq!(a.wayland_socket_path(), a.root().join(WAYLAND_SOCKET_NAME));
        assert!(b.serial() > a.serial(), "serials must advance");
        a.cleanup();
        b.cleanup();
        assert!(!a.root().exists());
        fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_base("perms");
        let rt = SessionRuntime::create_in(&base).unwrap();
        let mode = fs::metadata(rt.root()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        rt.cleanup();
        fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn pipewire_and_pulse_symlinks_follow_real_runtime_dir() {
        let base = temp_base("pipewire");
        fs::create_dir_all(base.join("pulse")).unwrap();
        fs::write(base.join("pipewire-0"), b"").unwrap();
        // `pipewire-0-manager` intentionally absent: it must be skipped silently.
        let rt = SessionRuntime::create_in(&base).unwrap();

        let pulse = rt.root().join("pulse");
        assert!(fs::symlink_metadata(&pulse)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&pulse).unwrap(), base.join("pulse"));
        assert!(rt.root().join("pipewire-0").exists());
        assert_eq!(
            fs::canonicalize(rt.root().join("pipewire-0")).unwrap(),
            fs::canonicalize(base.join("pipewire-0")).unwrap()
        );
        assert!(!rt.root().join("pipewire-0-manager").exists());
        assert_eq!(
            rt.pulse_server_path(),
            rt.root().join("pulse").join("native")
        );

        rt.cleanup();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn env_overrides_host_session_and_scrubs_leaks() {
        let base = temp_base("env");
        let rt = SessionRuntime::create_in(&base).unwrap();
        let env = rt.env();

        let get = |name: &str| {
            env.set_pairs()
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("XDG_RUNTIME_DIR").unwrap(), rt.root().display().to_string());
        assert_eq!(get("WAYLAND_DISPLAY").unwrap(), WAYLAND_SOCKET_NAME);
        assert_eq!(get("DISPLAY").unwrap(), rt.x11_display());
        assert!(get("PULSE_SERVER").unwrap().starts_with("unix:"));
        assert_eq!(get("PULSE_SINK").unwrap(), SESSION_AUDIO_SINK);
        assert_eq!(get("PIPEWIRE_NODE").unwrap(), SESSION_AUDIO_SINK);
        assert!(get("PULSE_SERVER").unwrap().ends_with("pulse/native"));

        // Host values are scrubbed, never merely shadowed.
        for name in ["WAYLAND_SOCKET", "WAYLAND_DISPLAY", "DISPLAY", "PULSE_SERVER"] {
            assert!(env.unset_names().iter().any(|n| n == name));
        }

        // The host's own values must not appear anywhere in the overrides.
        assert!(!env
            .set_pairs()
            .iter()
            .any(|(_, v)| v == ":1" || v == "wayland-1"));

        let mut cmd = Command::new("true");
        env.apply(&mut cmd);
        let applied: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        let wayland = applied
            .iter()
            .find(|(k, _)| k == "WAYLAND_DISPLAY")
            .unwrap();
        assert_eq!(wayland.1.as_deref(), Some(WAYLAND_SOCKET_NAME));
        let host_display = applied.iter().find(|(k, _)| k == "DISPLAY").unwrap();
        assert_eq!(host_display.1.as_deref(), Some(rt.x11_display().as_str()));

        rt.cleanup();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn stale_session_dirs_from_dead_pids_are_pruned() {
        let base = temp_base("prune");
        // A dead pid (this test binary's parent is not guaranteed dead, so use an
        // implausible pid) must be reclaimed.
        let stale = base.join("cellwarp-4294967294-7");
        fs::create_dir_all(&stale).unwrap();
        // A live session must survive pruning.
        let live = SessionRuntime::create_in(&base).unwrap();

        prune_stale_sessions(&base);
        assert!(!stale.exists(), "dead-pid session dir should be pruned");
        assert!(live.root().exists(), "live session dir must be kept");
        // Unrelated entries are untouched.
        let other = base.join("not-a-session");
        fs::create_dir_all(&other).unwrap();
        prune_stale_sessions(&base);
        assert!(other.exists());

        live.cleanup();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn display_allocator_skips_sockets_locks_and_reservations() {
        let base = temp_base("display");
        let x11 = base.join("x11");
        let lock = base.join("lock");
        fs::create_dir_all(&x11).unwrap();
        fs::create_dir_all(&lock).unwrap();

        // Nothing present: lowest number wins.
        assert_eq!(allocate_display(&x11, &lock, &[]).unwrap(), 0);

        // Socket 0 taken, lock 1 taken, 2 reserved.
        fs::write(x11.join("X0"), b"").unwrap();
        fs::write(lock.join(".X1-lock"), b"").unwrap();
        assert_eq!(allocate_display(&x11, &lock, &[2]).unwrap(), 3);

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn x11_paths_track_the_allocated_display() {
        let base = temp_base("x11paths");
        let mut rt = SessionRuntime::create_in(&base).unwrap();
        rt.set_display_number(42);
        assert_eq!(rt.x11_display(), ":42");
        assert_eq!(rt.x11_socket_path(), Path::new("/tmp/.X11-unix/X42"));
        assert_eq!(rt.x11_lock_path(), Path::new("/tmp/.X42-lock"));
        rt.cleanup();
        fs::remove_dir_all(&base).ok();
    }
}
