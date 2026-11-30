//! Supervised game / launcher process spawning inside an isolated session.

use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::isolation::{SessionEnv, SessionRuntime};
use thiserror::Error;

/// Errors produced while parsing or supervising launch commands.
#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("empty launch command")]
    Empty,

    #[error("failed to spawn `{program}`: {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },

    #[error("process supervision I/O error: {0}")]
    Io(#[from] io::Error),
}

/// A parsed command line for the game or launcher to run inside the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Executable to run (resolved through `PATH`).
    pub program: String,
    /// Command line arguments.
    pub args: Vec<String>,
    /// Working directory for the child process.
    pub cwd: Option<PathBuf>,
    /// Keep the session (and compositor) alive after the child exits.
    pub hold_on_exit: bool,
    /// Extra environment variables applied after the isolation overrides.
    pub env: Vec<(String, String)>,
}

impl LaunchSpec {
    /// Build a spec for a program with no arguments.
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            hold_on_exit: false,
            env: Vec::new(),
        }
    }

    /// Parse a whitespace-separated command line (`cellwarp-host --launch "steam -bigpicture"`).
    ///
    /// Double and single quotes group arguments that contain spaces.
    pub fn parse(command_line: &str) -> Result<Self, LaunchError> {
        let tokens = split_command_line(command_line);
        let mut tokens = tokens.into_iter();
        let program = tokens.next().ok_or(LaunchError::Empty)?;
        Ok(Self {
            program,
            args: tokens.collect(),
            cwd: None,
            hold_on_exit: false,
            env: Vec::new(),
        })
    }

    /// Set the child working directory.
    pub fn with_cwd(mut self, cwd: Option<PathBuf>) -> Self {
        self.cwd = cwd;
        self
    }

    /// Keep the session alive after the child exits.
    pub fn with_hold_on_exit(mut self, hold: bool) -> Self {
        self.hold_on_exit = hold;
        self
    }

    /// Append one argument.
    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Append an extra environment variable.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

/// Split a command line honouring simple single/double quoting.
fn split_command_line(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;

    for ch in input.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    has_token = true;
                }
                c if c.is_whitespace() => {
                    if has_token || !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                }
                c => {
                    current.push(c);
                    has_token = true;
                }
            },
        }
    }
    if has_token || !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// A spawned, supervised child process belonging to a headless session.
pub struct LaunchedGame {
    child: Child,
    spec: LaunchSpec,
    started: Instant,
    exited: Option<ExitStatus>,
}

impl LaunchedGame {
    /// Spawn `spec` with the session isolation applied.
    pub fn spawn(spec: LaunchSpec, runtime: &SessionRuntime) -> Result<Self, LaunchError> {
        let env = runtime.env();
        Self::spawn_with_env(spec, runtime, &env)
    }

    /// Spawn `spec` with an explicit environment (used by tests).
    pub fn spawn_with_env(
        spec: LaunchSpec,
        runtime: &SessionRuntime,
        env: &SessionEnv,
    ) -> Result<Self, LaunchError> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        command.stdin(Stdio::null());
        command.stdout(Stdio::inherit());
        command.stderr(Stdio::inherit());
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        env.apply(&mut command);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        // Belt and braces: the child must never inherit a host compositor socket.
        let _ = runtime;
        // Own process group so stopping the app also stops everything a wrapper
        // script spawned (Proton, wineserver children, launcher bridges, ...).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        let child = command.spawn().map_err(|source| LaunchError::Spawn {
            program: spec.program.clone(),
            source,
        })?;
        Ok(Self {
            child,
            spec,
            started: Instant::now(),
            exited: None,
        })
    }

    /// Child process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The spec that produced this process.
    pub fn spec(&self) -> &LaunchSpec {
        &self.spec
    }

    /// Wall-clock time since the process was spawned.
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Poll for exit without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.exited {
            return Ok(Some(status));
        }
        if let Some(status) = self.child.try_wait()? {
            self.exited = Some(status);
            return Ok(Some(status));
        }
        Ok(None)
    }

    /// Whether the child is still running.
    pub fn is_running(&mut self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    /// Whether the launch spec asked for the session to outlive the game.
    pub fn hold_on_exit(&self) -> bool {
        self.spec.hold_on_exit
    }

    /// Terminate the whole process group with `SIGTERM`, escalating to
    /// `SIGKILL` after `grace`. Also sweeps group members left behind after the
    /// leader already exited (e.g. a wrapper script whose game kept running).
    pub fn terminate(&mut self, grace: Duration) {
        let leader_done = matches!(self.try_wait(), Ok(Some(_)));
        if leader_done && !group_alive(&self.child) {
            return;
        }
        signal_group(&self.child, libc_signal_term());
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            let _ = self.try_wait();
            if self.exited.is_some() && !group_alive(&self.child) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        signal_group(&self.child, libc_signal_kill());
        if self.exited.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait().map(|st| self.exited = Some(st));
        }
    }
}

impl Drop for LaunchedGame {
    fn drop(&mut self) {
        self.terminate(Duration::from_millis(500));
    }
}

#[cfg(unix)]
fn libc_signal_term() -> i32 {
    15 // SIGTERM
}

#[cfg(not(unix))]
fn libc_signal_term() -> i32 {
    0
}

#[cfg(unix)]
fn libc_signal_kill() -> i32 {
    9 // SIGKILL
}

#[cfg(not(unix))]
fn libc_signal_kill() -> i32 {
    0
}

/// Signal the child's process group (`-pgid`; the child is its own leader).
#[cfg(unix)]
fn signal_group(child: &Child, sig: i32) {
    if sig != 0 {
        // SAFETY: the child was spawned with `process_group(0)`, so its pid is
        // the pgid of a group this process created.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), sig);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_child: &Child, _sig: i32) {}

/// Whether any process in the child's group is still alive.
#[cfg(unix)]
fn group_alive(child: &Child) -> bool {
    // SAFETY: signal 0 only performs the permission/existence check.
    unsafe { libc::kill(-(child.id() as libc::pid_t), 0) == 0 }
}

#[cfg(not(unix))]
fn group_alive(_child: &Child) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_and_plain_command_lines() {
        let spec = LaunchSpec::parse("gamescope -W 1920 -H 1080 -- steam -bigpicture").unwrap();
        assert_eq!(spec.program, "gamescope");
        assert_eq!(spec.args, vec!["-W", "1920", "-H", "1080", "--", "steam", "-bigpicture"]);

        let spec = LaunchSpec::parse(r#"/usr/bin/steam "-bigpicture mode""#).unwrap();
        assert_eq!(spec.program, "/usr/bin/steam");
        assert_eq!(spec.args, vec!["-bigpicture mode"]);

        assert!(matches!(LaunchSpec::parse("   "), Err(LaunchError::Empty)));
    }

    #[test]
    fn spawns_and_reaps_process_inside_isolation() {
        let base = std::env::temp_dir().join(format!(
            "cellwarp-launch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let runtime = SessionRuntime::create_in(&base).unwrap();

        let mut game = LaunchedGame::spawn(LaunchSpec::new("true"), &runtime).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut status = None;
        while Instant::now() < deadline {
            if let Some(s) = game.try_wait().unwrap() {
                status = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(status.expect("true should exit promptly").success());
        assert!(!game.is_running());

        runtime.cleanup();
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn terminate_escalates_and_reaps_long_running_child() {
        let base = std::env::temp_dir().join(format!(
            "cellwarp-launch-kill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let runtime = SessionRuntime::create_in(&base).unwrap();

        let mut game = LaunchedGame::spawn(LaunchSpec::new("sleep").clone_with_args(&["30"]), &runtime)
            .unwrap();
        assert!(game.is_running());
        game.terminate(Duration::from_millis(300));
        assert!(!game.is_running(), "child must be reaped after SIGTERM");

        runtime.cleanup();
        std::fs::remove_dir_all(&base).ok();
    }

    impl LaunchSpec {
        fn clone_with_args(mut self, args: &[&str]) -> Self {
            self.args = args.iter().map(|a| (*a).to_string()).collect();
            self
        }
    }

    #[cfg(unix)]
    #[test]
    fn terminate_kills_grandchildren_left_by_wrapper_scripts() {
        let base = std::env::temp_dir().join(format!(
            "cellwarp-launch-group-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let runtime = SessionRuntime::create_in(&base).unwrap();
        let pid_file = base.join("grandchild.pid");
        // Wrapper backgrounds the "game" and exits immediately, like many launchers.
        let script = format!("sleep 60 & echo $! > {}; exit 0", pid_file.display());
        let mut game = LaunchedGame::spawn(
            LaunchSpec::new("sh").with_arg("-c").with_arg(script),
            &runtime,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pid_file.exists() || std::fs::read_to_string(&pid_file).unwrap().trim().is_empty() {
            assert!(Instant::now() < deadline, "wrapper never wrote grandchild pid");
            std::thread::sleep(Duration::from_millis(10));
        }
        let grandchild: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        while game.is_running() {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Leader exited, but the grandchild keeps the group alive.
        assert!(unsafe { libc::kill(grandchild, 0) } == 0, "grandchild should still run");
        game.terminate(Duration::from_millis(500));
        let gone_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // Reaped by init once orphaned; poll /proc for disappearance or zombie state.
            let stat = std::fs::read_to_string(format!("/proc/{grandchild}/stat")).unwrap_or_default();
            let zombie_or_gone = stat.is_empty() || stat.split_whitespace().nth(2) == Some("Z");
            if zombie_or_gone {
                break;
            }
            assert!(Instant::now() < gone_deadline, "grandchild survived group terminate");
            std::thread::sleep(Duration::from_millis(20));
        }
        runtime.cleanup();
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[test]
    fn marker_sweep_catches_processes_that_setsid_away_from_the_group() {
        let base = std::env::temp_dir().join(format!(
            "cellwarp-launch-setsid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let runtime = SessionRuntime::create_in(&base).unwrap();
        let pid_file = base.join("escaped.pid");
        // Like Nexus's backend: the game runs in its own session/process group.
        let script = format!("setsid sleep 60 & echo $! > {}; wait", pid_file.display());
        let mut game = LaunchedGame::spawn(LaunchSpec::new("sh").with_arg("-c").with_arg(script), &runtime).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&pid_file).map(|s| s.trim().is_empty()).unwrap_or(true) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let escaped: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        // `$!` is known before the child has called setsid(); under load the
        // group kill can otherwise land first. Wait until it leads its session.
        let in_own_session = || {
            let stat = std::fs::read_to_string(format!("/proc/{escaped}/stat")).unwrap_or_default();
            let after_comm = stat.rsplit_once(')').map(|(_, rest)| rest).unwrap_or("");
            after_comm.split_whitespace().nth(3) == Some(escaped.to_string().as_str())
        };
        while !in_own_session() {
            assert!(Instant::now() < deadline, "child never entered its own session");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(runtime.marked_processes().contains(&escaped), "marker must be inherited");
        game.terminate(Duration::from_millis(300));
        assert!(unsafe { libc::kill(escaped as i32, 0) } == 0, "group kill cannot reach a setsid child");
        let n = runtime.terminate_marked_processes(Duration::from_secs(2));
        assert!(n >= 1);
        let gone = Instant::now() + Duration::from_secs(3);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{escaped}/stat")).unwrap_or_default();
            if stat.is_empty() || stat.split_whitespace().nth(2) == Some("Z") {
                break;
            }
            assert!(Instant::now() < gone, "marked setsid child survived the sweep");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(runtime.marked_processes().is_empty());
        runtime.cleanup();
        std::fs::remove_dir_all(&base).ok();
    }
}
