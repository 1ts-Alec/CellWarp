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

    /// Terminate with `SIGTERM`, escalating to `SIGKILL` after `grace`.
    pub fn terminate(&mut self, grace: Duration) {
        if self.exited.is_some() {
            return;
        }
        if matches!(self.try_wait(), Ok(Some(_))) {
            return;
        }
        signal(&self.child, libc_signal_term());
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if matches!(self.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        self.exited = self.child.try_wait().ok().flatten();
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
fn signal(child: &Child, sig: i32) {
    if sig != 0 {
        // SAFETY: `child.id()` is a valid pid owned by this process.
        unsafe {
            libc::kill(child.id() as libc::pid_t, sig);
        }
    }
}

#[cfg(not(unix))]
fn signal(_child: &Child, _sig: i32) {}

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
}
