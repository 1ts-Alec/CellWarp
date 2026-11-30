//! Best-effort desktop notifications (`org.freedesktop.Notifications`) so the
//! host user notices pairing requests without watching the daemon's log.

use std::collections::HashMap;

use tracing::debug;

/// Show a desktop notification; failures (no session bus, headless box, no
/// notification daemon) are logged at debug level and otherwise ignored.
pub async fn desktop_notify(summary: &str, body: &str) {
    #[cfg(target_os = "linux")]
    {
        let result: zbus::Result<()> = async {
            let conn = zbus::Connection::session().await?;
            let hints: HashMap<&str, zbus::zvariant::Value<'_>> =
                HashMap::from([("urgency", zbus::zvariant::Value::U8(2))]);
            conn.call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "CellWarp",
                    0u32,
                    "input-gaming",
                    summary,
                    body,
                    Vec::<&str>::new(),
                    hints,
                    30_000i32,
                ),
            )
            .await?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            debug!("desktop notification unavailable: {e}");
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (summary, body);
        debug!("desktop notifications are only implemented on Linux");
    }
}
