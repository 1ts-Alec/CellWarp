//! QUIC host and client endpoints supporting RFC 9221 datagrams, reliable
//! control streams, and UDP socket rebinding for cellular handoffs.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cellwarp_protocol::control::{ControlMessage, MAX_CONTROL_PAYLOAD};
use rustls_pki_types::CertificateDer;

use crate::config::{build_endpoint_config, build_quinn_client_config, build_quinn_server_config_with_trust};
use crate::tls::ClientTrust;
use crate::identity::{CertFingerprint, DeviceIdentity};
use crate::TransportError;

#[derive(Debug)]
enum StreamState {
    /// Server defers `accept_bi()` until the first control message is sent or received
    /// so pure-datagram sessions or tests never block on stream setup.
    PendingAccept(quinn::Connection),
    Ready {
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
}

/// Reliable bidirectional QUIC control channel carrying length-prefixed [`ControlMessage`] frames.
#[derive(Debug)]
pub struct ControlChannel {
    state: StreamState,
}

impl ControlChannel {
    async fn ensure_ready(&mut self) -> Result<(&mut quinn::SendStream, &mut quinn::RecvStream), TransportError> {
        if let StreamState::PendingAccept(conn) = &self.state {
            let (send, recv) = conn.accept_bi().await?;
            self.state = StreamState::Ready { send, recv };
        }
        match &mut self.state {
            StreamState::Ready { send, recv } => Ok((send, recv)),
            StreamState::PendingAccept(_) => unreachable!(),
        }
    }

    /// Encode and flush a [`ControlMessage`] over the reliable QUIC control stream.
    pub async fn send(&mut self, msg: &ControlMessage) -> Result<(), TransportError> {
        let frame = msg.encode()?;
        let (send, _) = self.ensure_ready().await?;
        send.write_all(&frame).await?;
        Ok(())
    }

    /// Receive and decode the next [`ControlMessage`] from the reliable QUIC control stream.
    pub async fn recv(&mut self) -> Result<ControlMessage, TransportError> {
        let (_, recv) = self.ensure_ready().await?;
        let mut header = [0u8; 3];
        recv.read_exact(&mut header).await?;
        let msg_type = header[0];
        let len = u16::from_le_bytes([header[1], header[2]]) as usize;
        if len > MAX_CONTROL_PAYLOAD {
            return Err(TransportError::Protocol(
                cellwarp_protocol::ProtocolError::InvalidControlFrame(
                    "incoming control payload exceeds MAX_CONTROL_PAYLOAD",
                ),
            ));
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            recv.read_exact(&mut payload).await?;
        }
        Ok(ControlMessage::decode_frame(msg_type, &payload)?)
    }

    /// Split into independent send and receive halves once the control stream is ready.
    pub async fn into_split(mut self) -> Result<(ControlSender, ControlReceiver), TransportError> {
        self.ensure_ready().await?;
        match self.state {
            StreamState::Ready { send, recv } => Ok((ControlSender { send }, ControlReceiver { recv })),
            StreamState::PendingAccept(_) => unreachable!(),
        }
    }
}

/// Write half of a split [`ControlChannel`].
#[derive(Debug)]
pub struct ControlSender {
    send: quinn::SendStream,
}

impl ControlSender {
    pub async fn send(&mut self, msg: &ControlMessage) -> Result<(), TransportError> {
        let frame = msg.encode()?;
        self.send.write_all(&frame).await?;
        Ok(())
    }
}

/// Read half of a split [`ControlChannel`].
#[derive(Debug)]
pub struct ControlReceiver {
    recv: quinn::RecvStream,
}

impl ControlReceiver {
    pub async fn recv(&mut self) -> Result<ControlMessage, TransportError> {
        let mut header = [0u8; 3];
        self.recv.read_exact(&mut header).await?;
        let msg_type = header[0];
        let len = u16::from_le_bytes([header[1], header[2]]) as usize;
        if len > MAX_CONTROL_PAYLOAD {
            return Err(TransportError::Protocol(
                cellwarp_protocol::ProtocolError::InvalidControlFrame(
                    "incoming control payload exceeds MAX_CONTROL_PAYLOAD",
                ),
            ));
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.recv.read_exact(&mut payload).await?;
        }
        Ok(ControlMessage::decode_frame(msg_type, &payload)?)
    }
}

/// Active CellWarp QUIC session combining unreliable datagrams and a reliable control stream.
#[derive(Debug)]
pub struct CellwarpConnection {
    conn: quinn::Connection,
    control: ControlChannel,
}

impl CellwarpConnection {
    /// Access the underlying `quinn::Connection` (can be cloned across tasks).
    pub fn connection(&self) -> &quinn::Connection {
        &self.conn
    }

    /// Split into the clonable datagram-capable `quinn::Connection` and the exclusive [`ControlChannel`].
    pub fn split(self) -> (quinn::Connection, ControlChannel) {
        (self.conn, self.control)
    }

    /// Send an unreliable QUIC datagram (RFC 9221).
    pub fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        self.conn.send_datagram(data)?;
        Ok(())
    }

    /// Receive the next unreliable QUIC datagram (RFC 9221).
    pub async fn read_datagram(&self) -> Result<Bytes, TransportError> {
        Ok(self.conn.read_datagram().await?)
    }

    /// Maximum unreliable datagram payload currently permitted by the peer and 1200-byte MTU cap.
    pub fn max_datagram_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
    }

    /// Current remote UDP socket address observed on this QUIC path.
    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    /// Current smoothed RTT estimate from QUIC.
    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    /// Return the SHA-256 fingerprint of the authenticated peer's leaf certificate.
    pub fn peer_fingerprint(&self) -> Option<CertFingerprint> {
        let identity = self.conn.peer_identity()?;
        let certs = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
        let leaf = certs.first()?;
        Some(CertFingerprint::from_der(leaf.as_ref()))
    }

    /// Send a control message on the reliable stream.
    pub async fn send_control(&mut self, msg: &ControlMessage) -> Result<(), TransportError> {
        self.control.send(msg).await
    }

    /// Receive a control message from the reliable stream.
    pub async fn recv_control(&mut self) -> Result<ControlMessage, TransportError> {
        self.control.recv().await
    }

    /// Gracefully close the QUIC connection.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.conn.close(quinn::VarInt::from_u32(code), reason);
    }
}

/// QUIC server endpoint bound on the streaming host.
#[derive(Clone, Debug)]
pub struct HostEndpoint {
    endpoint: quinn::Endpoint,
    local_addr: SocketAddr,
}

impl HostEndpoint {
    /// Bind a host QUIC endpoint enforcing [`crate::CELLULAR_MAX_UDP_PAYLOAD`] and mTLS pinning.
    pub fn bind(
        bind_addr: SocketAddr,
        identity: &DeviceIdentity,
        trusted_clients: HashSet<CertFingerprint>,
        dev_trust_any: bool,
    ) -> Result<Self, TransportError> {
        Self::bind_with_trust(
            bind_addr,
            identity,
            Arc::new(ClientTrust::new(trusted_clients, false, dev_trust_any)),
        )
    }

    /// Bind a host endpoint whose client pinning follows a live [`ClientTrust`]
    /// (pairing adds clients at runtime; `allow_unpaired` admits unknown
    /// certificates for the pairing exchange only).
    pub fn bind_with_trust(
        bind_addr: SocketAddr,
        identity: &DeviceIdentity,
        trust: Arc<ClientTrust>,
    ) -> Result<Self, TransportError> {
        let server_cfg = build_quinn_server_config_with_trust(identity, trust)?;
        let endpoint_cfg = build_endpoint_config()?;
        let socket = std::net::UdpSocket::bind(bind_addr)?;
        let local_addr = socket.local_addr()?;

        let endpoint = quinn::Endpoint::new(
            endpoint_cfg,
            Some(server_cfg),
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;

        Ok(Self {
            endpoint,
            local_addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Accept the next authenticated client connection. Returns `None` if the endpoint closed.
    pub async fn accept_connection(&self) -> Result<Option<CellwarpConnection>, TransportError> {
        let Some(incoming) = self.endpoint.accept().await else {
            return Ok(None);
        };
        let conn = incoming.await?;
        let control = ControlChannel {
            state: StreamState::PendingAccept(conn.clone()),
        };
        Ok(Some(CellwarpConnection { conn, control }))
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"host shutdown");
    }
}

/// QUIC client endpoint supporting mid-session UDP socket rebinding for cellular handoffs.
#[derive(Clone, Debug)]
pub struct ClientEndpoint {
    endpoint: quinn::Endpoint,
}

impl ClientEndpoint {
    /// Bind a client QUIC endpoint enforcing [`crate::CELLULAR_MAX_UDP_PAYLOAD`] and mTLS pinning.
    pub fn bind(
        bind_addr: SocketAddr,
        identity: &DeviceIdentity,
        trusted_hosts: HashSet<CertFingerprint>,
        dev_trust_any: bool,
    ) -> Result<Self, TransportError> {
        let client_cfg = build_quinn_client_config(identity, trusted_hosts, dev_trust_any)?;
        let endpoint_cfg = build_endpoint_config()?;
        let socket = std::net::UdpSocket::bind(bind_addr)?;

        let mut endpoint = quinn::Endpoint::new(
            endpoint_cfg,
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        endpoint.set_default_client_config(client_cfg);

        Ok(Self { endpoint })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Connect to a CellWarp host and open the primary bidirectional control stream.
    pub async fn connect(
        &self,
        server_addr: SocketAddr,
        server_name: &str,
    ) -> Result<CellwarpConnection, TransportError> {
        let conn = self.endpoint.connect(server_addr, server_name)?.await?;
        let (send, recv) = conn.open_bi().await?;
        let control = ControlChannel {
            state: StreamState::Ready { send, recv },
        };
        Ok(CellwarpConnection { conn, control })
    }

    /// Rebind the underlying QUIC endpoint to a newly allocated UDP socket,
    /// triggering seamless QUIC Connection Migration across cellular/Wi-Fi handoffs.
    pub fn migrate_to_new_socket(
        &self,
        new_bind_addr: SocketAddr,
    ) -> Result<SocketAddr, TransportError> {
        let socket = std::net::UdpSocket::bind(new_bind_addr)?;
        let addr = socket.local_addr()?;
        self.endpoint.rebind(socket)?;
        Ok(addr)
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"client shutdown");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::{IpAddr, Ipv4Addr};

    use cellwarp_protocol::wire::DownlinkVideoSliceHeader;

    use super::*;
    use crate::config::effective_max_video_payload;

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn set_of(fp: CertFingerprint) -> HashSet<CertFingerprint> {
        let mut s = HashSet::new();
        s.insert(fp);
        s
    }

    #[tokio::test]
    async fn mtls_handshake_accepts_pinned_and_rejects_unpinned() {
        let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
        let client_id = DeviceIdentity::generate_ed25519("client").unwrap();
        let rogue_id = DeviceIdentity::generate_ed25519("rogue").unwrap();

        let host = HostEndpoint::bind(
            loopback(0),
            &host_id,
            set_of(client_id.fingerprint),
            false,
        )
        .unwrap();
        let host_addr = host.local_addr();

        // 1. Pinned client connects cleanly and verifies mutual fingerprints.
        let valid_client =
            ClientEndpoint::bind(loopback(0), &client_id, set_of(host_id.fingerprint), false)
                .unwrap();

        let accept_fut = host.accept_connection();
        let connect_fut = valid_client.connect(host_addr, "host");
        let (host_res, client_res) = tokio::join!(accept_fut, connect_fut);
        let host_conn = host_res.unwrap().unwrap();
        let client_conn = client_res.unwrap();

        assert_eq!(host_conn.peer_fingerprint(), Some(client_id.fingerprint));
        assert_eq!(client_conn.peer_fingerprint(), Some(host_id.fingerprint));
        host_conn.close(0, b"ok");
        client_conn.close(0, b"ok");

        // 2. Unpinned client is rejected by the host.
        let rogue_client =
            ClientEndpoint::bind(loopback(0), &rogue_id, set_of(host_id.fingerprint), false)
                .unwrap();
        let accept_fut = async { host.accept_connection().await };
        let rogue_fut = rogue_client.connect(host_addr, "host");
        let (h_res, c_res) = tokio::join!(accept_fut, rogue_fut);
        assert!(
            h_res.is_err() || c_res.is_err(),
            "rogue client must be rejected: host={h_res:?}, client={c_res:?}"
        );

        // 3. Client pinning wrong host cert rejects valid host.
        let picky_client =
            ClientEndpoint::bind(loopback(0), &client_id, set_of(rogue_id.fingerprint), false)
                .unwrap();
        let accept_fut = host.accept_connection();
        let picky_fut = picky_client.connect(host_addr, "host");
        let (h2, c2) = tokio::join!(accept_fut, picky_fut);
        assert!(
            h2.is_err() || c2.is_err(),
            "unpinned host must be rejected: host={h2:?}, client={c2:?}"
        );

        host.close();
        valid_client.close();
        rogue_client.close();
        picky_client.close();
    }

    #[tokio::test]
    async fn mtu_1200_cap_and_video_slice_datagram_transfer() {
        let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
        let client_id = DeviceIdentity::generate_ed25519("client").unwrap();

        let host = HostEndpoint::bind(loopback(0), &host_id, HashSet::new(), true).unwrap();
        let client = ClientEndpoint::bind(loopback(0), &client_id, HashSet::new(), true).unwrap();

        let (h_conn, c_conn) = tokio::join!(
            host.accept_connection(),
            client.connect(host.local_addr(), "host")
        );
        let h_conn = h_conn.unwrap().unwrap();
        let c_conn = c_conn.unwrap();

        let max_dgram = h_conn.max_datagram_size().expect("datagrams enabled");
        // Under a 1200-byte UDP payload cap, QUIC headers + AEAD overhead yield < 1180 bytes.
        assert!(
            max_dgram > 1100 && max_dgram <= 1180,
            "unexpected max_datagram_size={max_dgram}"
        );

        let payload_cap = effective_max_video_payload(h_conn.connection()).unwrap();
        let hdr = DownlinkVideoSliceHeader::new(1, 42, 777, 0, 1, 0, 0);
        let payload = vec![0x5Au8; payload_cap];
        let mut wire = Vec::new();
        hdr.encode_slice(&payload, &mut wire).unwrap();
        h_conn.send_datagram(Bytes::from(wire.clone())).unwrap();

        let received = c_conn.read_datagram().await.unwrap();
        let (rx_hdr, rx_payload) =
            DownlinkVideoSliceHeader::split_from_wire_bytes(&received).unwrap();
        assert_eq!(rx_hdr.frame_id.get(), 1);
        assert_eq!(rx_hdr.ack_input_seq.get(), 42);
        assert_eq!(rx_payload, payload.as_slice());

        // Oversized (> 1200B UDP payload) datagram must be rejected cleanly.
        let oversized = Bytes::from(vec![0u8; 1300]);
        assert!(matches!(
            h_conn.send_datagram(oversized),
            Err(TransportError::SendDatagram(quinn::SendDatagramError::TooLarge))
        ));

        host.close();
        client.close();
    }

    #[tokio::test]
    async fn quic_connection_migration_survives_socket_rebind() {
        let host_id = DeviceIdentity::generate_ed25519("host").unwrap();
        let client_id = DeviceIdentity::generate_ed25519("client").unwrap();

        let host = HostEndpoint::bind(loopback(0), &host_id, HashSet::new(), true).unwrap();
        let client = ClientEndpoint::bind(loopback(0), &client_id, HashSet::new(), true).unwrap();

        let (h_conn, c_conn) = tokio::join!(
            host.accept_connection(),
            client.connect(host.local_addr(), "host")
        );
        let h_conn = h_conn.unwrap().unwrap();
        let c_conn = c_conn.unwrap();

        let before_addr = h_conn.remote_address();
        c_conn.send_datagram(Bytes::from_static(b"before-handoff")).unwrap();
        assert_eq!(
            h_conn.read_datagram().await.unwrap().as_ref(),
            b"before-handoff"
        );

        let new_local_addr = client.migrate_to_new_socket(loopback(0)).unwrap();
        assert_ne!(new_local_addr.port(), before_addr.port());

        for i in 0u8..5 {
            c_conn.send_datagram(Bytes::from(vec![0xAA, i])).unwrap();
        }

        for i in 0u8..5 {
            let pkt = h_conn.read_datagram().await.unwrap();
            assert_eq!(pkt.as_ref(), &[0xAA, i]);
        }

        let after_addr = h_conn.remote_address();
        assert_eq!(after_addr.port(), new_local_addr.port());

        host.close();
        client.close();
    }
}
