//! Host side of PIN pairing (see `cellwarp_transport::pairing` for the crypto).
//!
//! An unknown certificate may complete the TLS handshake (when pairing is
//! enabled) but its connection is routed here and can do nothing except send a
//! `PairRequest`: no datagrams are read, no session is attached. The request
//! shows up as *pending*; the host user lists pending requests and types the
//! PIN shown on the device (`cellwarp-host pair`), which runs SPAKE2 and, on
//! success, persists the client certificate.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cellwarp_protocol::control::{ControlMessage, CLOSE_NOT_PAIRED, CLOSE_PAIRING_DONE};
use cellwarp_transport::pairing::HostPairing;
use cellwarp_transport::{CellwarpConnection, CertFingerprint};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::trust_store::TrustStore;

/// Pending requests expire after this long without a host decision.
pub const PAIRING_REQUEST_TTL: Duration = Duration::from_secs(120);
/// At most this many requests wait at once (bounds what a stranger can queue).
pub const MAX_PENDING_PAIRINGS: usize = 4;

enum Decision {
    Accept {
        pin: String,
        result: oneshot::Sender<Result<String, String>>,
    },
    Reject,
}

struct Pending {
    client_name: String,
    client_fp: CertFingerprint,
    peer: SocketAddr,
    created: Instant,
    decide: Option<oneshot::Sender<Decision>>,
}

/// A pending pairing request as shown to the host user.
#[derive(Clone, Debug)]
pub struct PendingInfo {
    pub id: u32,
    pub client_name: String,
    pub fingerprint: CertFingerprint,
    pub peer: SocketAddr,
    pub age: Duration,
}

/// Registry of pending pairing requests.
pub struct PairingRegistry {
    host_fp: CertFingerprint,
    store: Arc<TrustStore>,
    next_id: AtomicU32,
    pending: Mutex<HashMap<u32, Pending>>,
    desktop_notifications: AtomicBool,
}

impl PairingRegistry {
    pub fn new(host_fp: CertFingerprint, store: Arc<TrustStore>) -> Arc<Self> {
        Arc::new(Self {
            host_fp,
            store,
            next_id: AtomicU32::new(1),
            pending: Mutex::new(HashMap::new()),
            desktop_notifications: AtomicBool::new(true),
        })
    }

    /// Enable/disable the desktop notification for new requests (tests turn it off).
    pub fn set_desktop_notifications(&self, enabled: bool) {
        self.desktop_notifications.store(enabled, Ordering::Relaxed);
    }

    pub fn store(&self) -> &Arc<TrustStore> {
        &self.store
    }

    pub fn list(&self) -> Vec<PendingInfo> {
        let mut v: Vec<_> = self
            .pending
            .lock()
            .expect("pairing mutex")
            .iter()
            .filter(|(_, p)| p.decide.is_some())
            .map(|(id, p)| PendingInfo {
                id: *id,
                client_name: p.client_name.clone(),
                fingerprint: p.client_fp,
                peer: p.peer,
                age: p.created.elapsed(),
            })
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }

    /// Accept request `id` with the PIN the device shows. Resolves once the
    /// exchange finished: `Ok(client_name)` or `Err(reason)`.
    pub async fn accept(&self, id: u32, pin: &str) -> Result<String, String> {
        let pin = cellwarp_transport::pairing::normalize_pin(pin).map_err(|e| e.to_string())?;
        let decide = self
            .pending
            .lock()
            .expect("pairing mutex")
            .get_mut(&id)
            .and_then(|p| p.decide.take())
            .ok_or_else(|| format!("no pending pairing request #{id}"))?;
        let (tx, rx) = oneshot::channel();
        decide
            .send(Decision::Accept { pin, result: tx })
            .map_err(|_| "the device disconnected".to_string())?;
        tokio::time::timeout(Duration::from_secs(40), rx)
            .await
            .map_err(|_| "the device did not finish pairing in time".to_string())?
            .map_err(|_| "the device disconnected".to_string())?
    }

    pub fn reject(&self, id: u32) -> bool {
        let decide = self
            .pending
            .lock()
            .expect("pairing mutex")
            .get_mut(&id)
            .and_then(|p| p.decide.take());
        decide.is_some_and(|d| d.send(Decision::Reject).is_ok())
    }

    /// Serve a connection whose certificate is not trusted.
    pub async fn handle_unpaired(self: Arc<Self>, conn: CellwarpConnection) {
        let Some(client_fp) = conn.peer_fingerprint() else {
            return;
        };
        let peer = conn.remote_address();
        let (quic, mut ctrl) = conn.split();
        let close = |code: u32, why: &'static [u8]| quic.close(quinn::VarInt::from_u32(code), why);

        let first = match tokio::time::timeout(Duration::from_secs(15), ctrl.recv()).await {
            Ok(Ok(m)) => m,
            _ => {
                close(CLOSE_NOT_PAIRED, b"not paired");
                return;
            }
        };
        let (client_name, spake_msg) = match first {
            ControlMessage::PairRequest {
                client_name,
                spake_msg,
            } => (sanitize_name(&client_name), spake_msg),
            _ => {
                info!(%peer, fingerprint = %client_fp, "rejecting unpaired device (it must pair first)");
                let _ = ctrl
                    .send(&ControlMessage::PairResult {
                        accepted: false,
                        reason: "this device is not paired with the host; start pairing".into(),
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                close(CLOSE_NOT_PAIRED, b"not paired");
                return;
            }
        };

        let (decide_tx, decide_rx) = oneshot::channel();
        let slot = {
            let mut pending = self.pending.lock().expect("pairing mutex");
            pending.retain(|_, p| p.decide.is_some() && p.created.elapsed() < PAIRING_REQUEST_TTL);
            if pending.len() >= MAX_PENDING_PAIRINGS {
                None
            } else {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                pending.insert(
                    id,
                    Pending {
                        client_name: client_name.clone(),
                        client_fp,
                        peer,
                        created: Instant::now(),
                        decide: Some(decide_tx),
                    },
                );
                Some(id)
            }
        };
        let Some(id) = slot else {
            let _ = ctrl
                .send(&ControlMessage::PairResult {
                    accepted: false,
                    reason: "too many pending pairing requests; try again later".into(),
                })
                .await;
            close(CLOSE_PAIRING_DONE, b"busy");
            return;
        };
        info!(id, %peer, client_name = %client_name, fingerprint = %client_fp, "pairing requested; run `cellwarp-host pair`");
        let summary = format!("“{client_name}” wants to pair");
        let notify = self.desktop_notifications.load(Ordering::Relaxed);
        tokio::spawn(async move {
            if !notify {
                return;
            }
            crate::notify::desktop_notify(
                &summary,
                "Run `cellwarp-host pair` and enter the PIN shown on the device.",
            )
            .await;
        });

        let decision = tokio::select! {
            d = decide_rx => d.ok(),
            _ = tokio::time::sleep(PAIRING_REQUEST_TTL) => None,
            _ = quic.closed() => None,
        };
        self.pending.lock().expect("pairing mutex").remove(&id);

        let (pin, result_tx) = match decision {
            Some(Decision::Accept { pin, result }) => (pin, result),
            Some(Decision::Reject) | None => {
                let reason = if matches!(decision, Some(Decision::Reject)) {
                    "pairing was rejected on the host"
                } else {
                    "pairing request timed out"
                };
                info!(id, client_name = %client_name, reason, "pairing not completed");
                let _ = ctrl
                    .send(&ControlMessage::PairResult {
                        accepted: false,
                        reason: reason.into(),
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                close(CLOSE_PAIRING_DONE, b"pairing done");
                return;
            }
        };

        let outcome = self
            .run_exchange(&mut ctrl, &pin, client_fp, &spake_msg)
            .await
            .and_then(|()| {
                self.store
                    .add(client_fp, &client_name)
                    .map_err(|e| format!("failed to persist pairing: {e:#}"))
            });
        let reply = match &outcome {
            Ok(()) => {
                info!(id, client_name = %client_name, fingerprint = %client_fp, "device paired");
                ControlMessage::PairResult {
                    accepted: true,
                    reason: String::new(),
                }
            }
            Err(reason) => {
                warn!(id, client_name = %client_name, %reason, "pairing failed");
                ControlMessage::PairResult {
                    accepted: false,
                    reason: reason.clone(),
                }
            }
        };
        let _ = ctrl.send(&reply).await;
        let _ = result_tx.send(outcome.map(|()| client_name));
        tokio::time::sleep(Duration::from_millis(300)).await;
        close(CLOSE_PAIRING_DONE, b"pairing done");
    }

    async fn run_exchange(
        &self,
        ctrl: &mut cellwarp_transport::ControlChannel,
        pin: &str,
        client_fp: CertFingerprint,
        spake_msg: &[u8],
    ) -> Result<(), String> {
        let host = HostPairing::respond(pin, client_fp, self.host_fp, spake_msg).map_err(|e| e.to_string())?;
        ctrl.send(&ControlMessage::PairChallenge {
            spake_msg: host.spake_msg.clone(),
            confirm: host.confirm,
        })
        .await
        .map_err(|e| format!("device disconnected: {e}"))?;
        match tokio::time::timeout(Duration::from_secs(30), ctrl.recv()).await {
            Ok(Ok(ControlMessage::PairConfirm { confirm })) => host
                .verify_client(&confirm)
                .map_err(|_| "PIN did not match (or the connection was intercepted)".to_string()),
            Ok(Ok(_)) => Err("unexpected message during pairing".into()),
            // A device whose own check fails (wrong PIN) gives up and hangs up,
            // often before its rejection reaches us.
            Ok(Err(_)) => Err("PIN did not match. Start pairing again on the device for a new PIN.".into()),
            Err(_) => Err("device did not confirm in time".into()),
        }
    }
}

/// Printable, bounded client name for logs/notifications/storage.
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Unnamed device".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize_name("  iPhone\u{7}\n "), "iPhone");
        assert_eq!(sanitize_name(""), "Unnamed device");
        assert_eq!(sanitize_name(&"x".repeat(200)).len(), 64);
    }
}
