//! KDE Plasma 6 / Wayland XDG Desktop Portal ScreenCast session client.
//!
//! Acquires an isolated PipeWire remote fd and stream `node_id` without
//! touching physical displays or `seat0`, persisting `restore_token` across runs.

use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use tracing::{debug, info};
use zbus::export::futures_core::Stream;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, Proxy};

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Negotiated PipeWire remote fd and node ID returned by `org.freedesktop.portal.ScreenCast`.
#[derive(Debug)]
pub struct PortalStream {
    pub pw_fd: OwnedFd,
    pub node_id: u32,
}

fn next_token(prefix: &str) -> String {
    let n = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{n}", std::process::id())
}

fn request_object_path(conn: &Connection, token: &str) -> anyhow::Result<OwnedObjectPath> {
    let unique = conn
        .unique_name()
        .context("D-Bus connection missing unique name")?
        .as_str();
    let sanitized = unique.trim_start_matches(':').replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sanitized}/{token}");
    Ok(OwnedObjectPath::try_from(path)?)
}

/// Request a ScreenCast PipeWire stream from the desktop portal, reusing and
/// updating `restore_token_path` so KDE Plasma 6 remembers permission across runs.
pub async fn acquire_screencast_stream(restore_token_path: &Path) -> anyhow::Result<PortalStream> {
    let conn = Connection::session().await?;
    let portal = Proxy::new(&conn, PORTAL_BUS, PORTAL_PATH, SCREENCAST_IFACE).await?;

    // 1. CreateSession
    let req1_token = next_token("cw_req");
    let session_token = next_token("cw_sess");
    let req1_path = request_object_path(&conn, &req1_token)?;
    let req1_proxy = Proxy::new(&conn, PORTAL_BUS, req1_path.as_ref(), REQUEST_IFACE).await?;
    let mut sig1 = req1_proxy.receive_signal("Response").await?;

    let mut opts1: HashMap<&str, Value<'_>> = HashMap::new();
    opts1.insert("handle_token", Value::from(req1_token.as_str()));
    opts1.insert("session_handle_token", Value::from(session_token.as_str()));
    let _: OwnedObjectPath = portal.call("CreateSession", &(opts1)).await?;

    let msg1 = std::future::poll_fn(|cx| Pin::new(&mut sig1).poll_next(cx))
        .await
        .context("CreateSession portal response missing")?;
    let (code1, res1): (u32, HashMap<String, OwnedValue>) = msg1.body().deserialize()?;
    if code1 != 0 {
        anyhow::bail!("ScreenCast CreateSession failed (code={code1})");
    }
    let session_handle_str: String = res1
        .get("session_handle")
        .context("CreateSession response missing session_handle")?
        .try_clone()?
        .try_into()?;
    let session_path = OwnedObjectPath::try_from(session_handle_str)?;
    debug!(%session_path, "created ScreenCast portal session");

    // 2. SelectSources (Monitor = 1, Embedded cursor = 2, Persistent restore_token = 2)
    let saved_token = fs::read_to_string(restore_token_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let req2_token = next_token("cw_sel");
    let req2_path = request_object_path(&conn, &req2_token)?;
    let req2_proxy = Proxy::new(&conn, PORTAL_BUS, req2_path.as_ref(), REQUEST_IFACE).await?;
    let mut sig2 = req2_proxy.receive_signal("Response").await?;

    let mut opts2: HashMap<&str, Value<'_>> = HashMap::new();
    opts2.insert("handle_token", Value::from(req2_token.as_str()));
    opts2.insert("types", Value::from(1u32)); // MONITOR
    opts2.insert("multiple", Value::from(false));
    opts2.insert("cursor_mode", Value::from(2u32)); // EMBEDDED
    opts2.insert("persist_mode", Value::from(2u32)); // PERSISTENT
    if let Some(ref token) = saved_token {
        opts2.insert("restore_token", Value::from(token.as_str()));
    }

    let _: OwnedObjectPath = portal
        .call("SelectSources", &(session_path.as_ref(), opts2))
        .await?;

    let msg2 = std::future::poll_fn(|cx| Pin::new(&mut sig2).poll_next(cx))
        .await
        .context("SelectSources portal response missing")?;
    let (code2, _): (u32, HashMap<String, OwnedValue>) = msg2.body().deserialize()?;
    if code2 != 0 {
        anyhow::bail!("ScreenCast SelectSources failed (code={code2})");
    }

    // 3. Start
    let req3_token = next_token("cw_start");
    let req3_path = request_object_path(&conn, &req3_token)?;
    let req3_proxy = Proxy::new(&conn, PORTAL_BUS, req3_path.as_ref(), REQUEST_IFACE).await?;
    let mut sig3 = req3_proxy.receive_signal("Response").await?;

    let mut opts3: HashMap<&str, Value<'_>> = HashMap::new();
    opts3.insert("handle_token", Value::from(req3_token.as_str()));

    let _: OwnedObjectPath = portal
        .call("Start", &(session_path.as_ref(), "", opts3))
        .await?;

    let msg3 = std::future::poll_fn(|cx| Pin::new(&mut sig3).poll_next(cx))
        .await
        .context("Start portal response missing")?;
    let (code3, res3): (u32, HashMap<String, OwnedValue>) = msg3.body().deserialize()?;
    if code3 != 0 {
        anyhow::bail!("ScreenCast Start failed (code={code3})");
    }

    if let Some(new_token_val) = res3.get("restore_token") {
        if let Ok(new_token) = String::try_from(new_token_val.try_clone()?) {
            if let Some(parent) = restore_token_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(restore_token_path, format!("{new_token}\n"));
            debug!(path = %restore_token_path.display(), "saved ScreenCast restore_token");
        }
    }

    let streams_val = res3
        .get("streams")
        .context("ScreenCast Start missing streams array")?
        .try_clone()?;
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = streams_val.try_into()?;
    let node_id = streams
        .first()
        .map(|(id, _)| *id)
        .context("ScreenCast portal returned zero streams")?;

    // 4. OpenPipeWireRemote
    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let zfd: ZOwnedFd = portal
        .call("OpenPipeWireRemote", &(session_path.as_ref(), empty_opts))
        .await?;
    let pw_fd: OwnedFd = zfd.into();

    info!(node_id, "acquired XDG ScreenCast PipeWire stream");
    Ok(PortalStream { pw_fd, node_id })
}
