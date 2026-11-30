//! QUIC transport and endpoint configuration tuned for cellular networks.

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cellwarp_protocol::wire::{DownlinkVideoSliceHeader, MAX_VIDEO_SLICE_PAYLOAD};

use crate::identity::{CertFingerprint, DeviceIdentity};
use crate::tls::{build_client_tls_config, build_server_tls_config_with_trust, ClientTrust};
use crate::TransportError;

/// Strict cellular-safe QUIC UDP payload / MTU cap (bytes).
///
/// Prevents IP fragmentation over cellular 464XLAT (CLAT), IPv6-in-IPv4, or
/// WireGuard/Tailscale tunnels while leaving room for 20-byte headers + <=1180B payloads.
pub const CELLULAR_MAX_UDP_PAYLOAD: u16 = 1200;

/// Fixed upper safety ceiling (2 MiB / ~16 Mbit) for QUIC in-flight packets.
///
/// Replaces loss-based Cubic (`CubicConfig`) so cellular packet loss never halves
/// QUIC's congestion window or fights the host SCReAM controller + packet pacer,
/// while bounding in-flight buffers during sudden link blackouts.
pub const CELLULAR_UNBLOCKED_WINDOW: u64 = 2 * 1024 * 1024;

/// Tight QUIC datagram send queue cap (~64 KiB / ~1-2 video frames) so
/// `send_datagram` fails fast rather than buffering stale frames.
pub const CELLULAR_DATAGRAM_SEND_BUFFER_BYTES: usize = 64 * 1024;

/// No-loss-collapse QUIC congestion controller paired with host SCReAM OWD
/// rate control and application-layer packet pacing.
#[derive(Copy, Clone, Debug, Default)]
pub struct UnblockedCellularController;

impl quinn::congestion::Controller for UnblockedCellularController {
    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
        // Deliberate no-op: loss-based cwnd halving stalls unreliable media datagrams
        // and fights FEC; bandwidth throttling is governed by SCReAM OWD gradient feedback.
    }

    fn on_mtu_update(&mut self, _new_mtu: u16) {}

    #[inline]
    fn window(&self) -> u64 {
        CELLULAR_UNBLOCKED_WINDOW
    }

    fn clone_box(&self) -> Box<dyn quinn::congestion::Controller> {
        Box::new(*self)
    }

    #[inline]
    fn initial_window(&self) -> u64 {
        CELLULAR_UNBLOCKED_WINDOW
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Factory constructing [`UnblockedCellularController`] instances for `quinn`.
#[derive(Copy, Clone, Debug, Default)]
pub struct UnblockedCellularControllerFactory;

impl quinn::congestion::ControllerFactory for UnblockedCellularControllerFactory {
    fn build(
        self: Arc<Self>,
        _now: Instant,
        _current_mtu: u16,
    ) -> Box<dyn quinn::congestion::Controller> {
        Box::new(UnblockedCellularController)
    }
}

/// Build an [`quinn::EndpointConfig`] capping outgoing UDP payloads to [`CELLULAR_MAX_UDP_PAYLOAD`].
pub fn build_endpoint_config() -> Result<quinn::EndpointConfig, TransportError> {
    let mut cfg = quinn::EndpointConfig::default();
    cfg.max_udp_payload_size(CELLULAR_MAX_UDP_PAYLOAD)?;
    Ok(cfg)
}

/// Build a [`quinn::TransportConfig`] pinned to a 1200-byte MTU with RFC 9221 datagrams enabled
/// and non-loss-collapsing congestion window bounds.
pub fn build_transport_config() -> quinn::TransportConfig {
    let mut cfg = quinn::TransportConfig::default();
    cfg.initial_mtu(CELLULAR_MAX_UDP_PAYLOAD);
    cfg.min_mtu(CELLULAR_MAX_UDP_PAYLOAD);
    // Explicitly disable PLPMTUD probing above 1200 bytes so tunnels/464XLAT never fragment.
    cfg.mtu_discovery_config(None);

    cfg.congestion_controller_factory(Arc::new(UnblockedCellularControllerFactory));
    cfg.datagram_receive_buffer_size(Some(256 * 1024));
    cfg.datagram_send_buffer_size(CELLULAR_DATAGRAM_SEND_BUFFER_BYTES);
    cfg.keep_alive_interval(Some(Duration::from_secs(5)));
    cfg.max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()));
    cfg.initial_rtt(Duration::from_millis(120));
    cfg
}

/// Build a [`quinn::ServerConfig`] with mTLS pinning, 1200-byte MTU cap, and connection migration enabled.
pub fn build_quinn_server_config(
    identity: &DeviceIdentity,
    trusted_clients: HashSet<CertFingerprint>,
    dev_trust_any: bool,
) -> Result<quinn::ServerConfig, TransportError> {
    build_quinn_server_config_with_trust(
        identity,
        Arc::new(ClientTrust::new(trusted_clients, false, dev_trust_any)),
    )
}

/// Like [`build_quinn_server_config`] but pinning against a live [`ClientTrust`].
pub fn build_quinn_server_config_with_trust(
    identity: &DeviceIdentity,
    trust: Arc<ClientTrust>,
) -> Result<quinn::ServerConfig, TransportError> {
    let tls = build_server_tls_config_with_trust(identity, trust)?;
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    server_config.transport_config(Arc::new(build_transport_config()));
    server_config.migration(true);
    Ok(server_config)
}

/// Build a [`quinn::ClientConfig`] with mTLS pinning and 1200-byte MTU cap.
pub fn build_quinn_client_config(
    identity: &DeviceIdentity,
    trusted_hosts: HashSet<CertFingerprint>,
    dev_trust_any: bool,
) -> Result<quinn::ClientConfig, TransportError> {
    let tls = build_client_tls_config(identity, trusted_hosts, dev_trust_any)?;
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_config.transport_config(Arc::new(build_transport_config()));
    Ok(client_config)
}

/// Compute the maximum video slice payload that fits inside an active QUIC datagram
/// on `conn` while respecting [`MAX_VIDEO_SLICE_PAYLOAD`] and [`DownlinkVideoSliceHeader::SIZE`].
pub fn effective_max_video_payload(conn: &quinn::Connection) -> Option<usize> {
    let max_dgram = conn.max_datagram_size()?;
    let after_hdr = max_dgram.checked_sub(DownlinkVideoSliceHeader::SIZE)?;
    Some(after_hdr.min(MAX_VIDEO_SLICE_PAYLOAD))
}

#[cfg(test)]
mod tests {
    use quinn::congestion::Controller;

    use super::*;

    #[test]
    fn unblocked_cellular_controller_resists_loss_collapse_with_safety_cap() {
        let mut cc = UnblockedCellularController;
        let now = Instant::now();
        assert_eq!(cc.initial_window(), CELLULAR_UNBLOCKED_WINDOW);
        assert_eq!(cc.window(), CELLULAR_UNBLOCKED_WINDOW);

        for i in 0..20 {
            cc.on_congestion_event(now, now, i % 5 == 0, 128_000);
        }
        assert_eq!(cc.window(), CELLULAR_UNBLOCKED_WINDOW);
    }
}
