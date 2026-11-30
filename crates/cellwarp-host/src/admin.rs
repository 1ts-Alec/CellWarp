//! Local admin socket for the running daemon (`$XDG_RUNTIME_DIR/cellwarp-host.sock`,
//! mode `0600`). Used by `cellwarp-host pair|clients|status|end-session`.
//!
//! Protocol: one UTF-8 command line per connection, answered with lines and a
//! final `ok …` or `err …` line.
//!
//! | command               | reply lines                                         |
//! |-----------------------|-----------------------------------------------------|
//! | `pending`             | `<id>\t<name>\t<fingerprint>\t<peer>\t<age_s>`      |
//! | `accept <id> <pin>`   | — (`ok <name>` once the device confirmed)           |
//! | `reject <id>`         | —                                                   |
//! | `clients`             | `<fingerprint>\t<name>\t<paired_at_unix>`           |
//! | `unpair <fp-prefix>`  | —                                                   |
//! | `status`              | `key=value`                                         |
//! | `end-session`         | —                                                   |

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, info, warn};

use crate::pairing_host::PairingRegistry;
use crate::session_mgr::SessionManager;

/// Default admin socket path.
pub fn default_socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("cellwarp-host.sock")
}

/// Serve admin commands until the task is dropped.
#[cfg(unix)]
pub async fn serve(
    path: PathBuf,
    pairing: Arc<PairingRegistry>,
    sessions: Arc<SessionManager>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if path.exists() {
        // A live daemon answers; a stale socket from a crash does not.
        if std::os::unix::net::UnixStream::connect(&path).is_ok() {
            anyhow::bail!("another cellwarp-host is already running (admin socket {})", path.display());
        }
        std::fs::remove_file(&path).ok();
    }
    let listener = tokio::net::UnixListener::bind(&path)
        .with_context(|| format!("binding admin socket {}", path.display()))?;
    // Removed when this future is dropped (task abort on shutdown) — and only
    // because we bound it, so a second host never deletes a live daemon's socket.
    struct Unlink(PathBuf);
    impl Drop for Unlink {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
        }
    }
    let _unlink = Unlink(path.clone());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    info!(socket = %path.display(), "admin socket listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let pairing = pairing.clone();
        let sessions = sessions.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(stream, pairing, sessions).await {
                debug!("admin connection error: {e:#}");
            }
        });
    }
}

#[cfg(unix)]
async fn handle(
    stream: tokio::net::UnixStream,
    pairing: Arc<PairingRegistry>,
    sessions: Arc<SessionManager>,
) -> Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut line = String::new();
    BufReader::new(rd).read_line(&mut line).await?;
    let mut words = line.split_whitespace();
    let cmd = words.next().unwrap_or("");
    let mut out = String::new();
    match cmd {
        "pending" => {
            for p in pairing.list() {
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\n",
                    p.id,
                    p.client_name,
                    p.fingerprint,
                    p.peer,
                    p.age.as_secs()
                ));
            }
            out.push_str("ok\n");
        }
        "accept" => {
            let id = words.next().and_then(|w| w.parse::<u32>().ok());
            let pin: String = words.collect::<Vec<_>>().join("");
            match id {
                Some(id) if !pin.is_empty() => match pairing.accept(id, &pin).await {
                    Ok(name) => out.push_str(&format!("ok {name}\n")),
                    Err(e) => out.push_str(&format!("err {e}\n")),
                },
                _ => out.push_str("err usage: accept <id> <pin>\n"),
            }
        }
        "reject" => match words.next().and_then(|w| w.parse::<u32>().ok()) {
            Some(id) if pairing.reject(id) => out.push_str("ok\n"),
            Some(id) => out.push_str(&format!("err no pending pairing request #{id}\n")),
            None => out.push_str("err usage: reject <id>\n"),
        },
        "clients" => {
            for c in pairing.store().list() {
                out.push_str(&format!("{}\t{}\t{}\n", c.fingerprint, c.name, c.paired_at));
            }
            out.push_str("ok\n");
        }
        "unpair" => match words.next() {
            Some(prefix) => match pairing.store().remove(prefix) {
                Ok(c) => {
                    warn!(name = %c.name, fingerprint = %c.fingerprint, "client unpaired");
                    out.push_str(&format!("ok {}\n", c.name));
                }
                Err(e) => out.push_str(&format!("err {e:#}\n")),
            },
            None => out.push_str("err usage: unpair <fingerprint-prefix>\n"),
        },
        "status" => {
            let st = sessions.status();
            out.push_str(&format!("session_active={}\n", st.active));
            out.push_str(&format!("client_attached={}\n", st.attached));
            if let Some(peer) = st.peer {
                out.push_str(&format!("client_addr={peer}\n"));
            }
            if let Some(d) = st.detached_for {
                out.push_str(&format!("detached_for_s={}\n", d.as_secs()));
            }
            if let Some(d) = st.uptime {
                out.push_str(&format!("session_uptime_s={}\n", d.as_secs()));
            }
            out.push_str(&format!("linger_s={}\n", sessions.linger_secs()));
            out.push_str(&format!(
                "app={} state={:?} pid={}\n",
                if st.app.app_id.is_empty() { "-" } else { &st.app.app_id },
                st.app.state,
                st.app.pid
            ));
            out.push_str(&format!("pending_pairings={}\n", pairing.list().len()));
            out.push_str("ok\n");
        }
        "end-session" => {
            let mgr = sessions.clone();
            tokio::task::spawn_blocking(move || {
                mgr.close_attached(
                    cellwarp_protocol::control::CLOSE_SESSION_ENDED,
                    b"session ended on host",
                );
                mgr.end_session();
            })
            .await?;
            out.push_str("ok\n");
        }
        _ => out.push_str("err unknown command\n"),
    }
    wr.write_all(out.as_bytes()).await?;
    wr.shutdown().await?;
    Ok(())
}

/// Send one admin command to a running daemon and return its reply lines
/// (without the final `ok`). `err …` replies become `Err`.
pub fn request(socket: &Path, command: &str) -> Result<Vec<String>> {
    use std::io::{BufRead, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket).with_context(|| {
        format!(
            "cannot reach the cellwarp-host daemon at {} (is it running?)",
            socket.display()
        )
    })?;
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    let mut lines = Vec::new();
    for line in std::io::BufReader::new(stream).lines() {
        let line = line?;
        if let Some(rest) = line.strip_prefix("err") {
            anyhow::bail!("{}", rest.trim());
        }
        if line == "ok" || line.starts_with("ok ") {
            if let Some(rest) = line.strip_prefix("ok ") {
                lines.push(rest.to_string());
            }
            return Ok(lines);
        }
        lines.push(line);
    }
    anyhow::bail!("daemon closed the admin connection without a reply")
}
