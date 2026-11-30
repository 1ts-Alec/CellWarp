//! QUIC datagram transport, Ed25519 mTLS TOFU certificate pinning,
//! cellular 1200-byte MTU capping, and connection migration for CellWarp.

pub mod config;
pub mod endpoint;
pub mod identity;
pub mod pairing;
pub mod tls;

use thiserror::Error;

pub use config::{
    build_endpoint_config, build_quinn_client_config, build_quinn_server_config,
    build_quinn_server_config_with_trust, build_transport_config, effective_max_video_payload, UnblockedCellularController,
    UnblockedCellularControllerFactory, CELLULAR_DATAGRAM_SEND_BUFFER_BYTES,
    CELLULAR_MAX_UDP_PAYLOAD, CELLULAR_UNBLOCKED_WINDOW,
};
pub use endpoint::{
    CellwarpConnection, ClientEndpoint, ControlChannel, ControlReceiver, ControlSender,
    HostEndpoint,
};
pub use identity::{CertFingerprint, DeviceIdentity};
pub use pairing::{ClientPairing, HostPairing, PairingError};
pub use tls::{ClientTrust, ALPN_CELLWARP};

/// Errors produced by CellWarp's QUIC / mTLS transport layer.
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("protocol error: {0}")]
    Protocol(#[from] cellwarp_protocol::ProtocolError),

    #[error("certificate generation error: {0}")]
    CertGen(#[from] rcgen::Error),

    #[error("PEM parsing error: {0}")]
    Pem(#[from] pem::PemError),

    #[error("TLS error: {0}")]
    Tls(#[from] rustls::Error),

    #[error("QUIC configuration error: {0}")]
    QuinnConfig(#[from] quinn::ConfigError),

    #[error("QUIC no initial cipher suite: {0}")]
    NoInitialCipherSuite(#[from] quinn::crypto::rustls::NoInitialCipherSuite),

    #[error("QUIC connect error: {0}")]
    Connect(#[from] quinn::ConnectError),

    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),

    #[error("QUIC datagram send error: {0}")]
    SendDatagram(#[from] quinn::SendDatagramError),

    #[error("QUIC stream write error: {0}")]
    Write(#[from] quinn::WriteError),

    #[error("QUIC stream read error: {0}")]
    ReadExact(#[from] quinn::ReadExactError),

    #[error("invalid SHA-256 certificate fingerprint: {0}")]
    InvalidFingerprint(String),

    #[error("invalid server name '{0}': {1}")]
    InvalidServerName(String, String),
}
