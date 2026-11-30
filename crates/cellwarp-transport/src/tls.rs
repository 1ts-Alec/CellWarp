//! Mutual TLS 1.3 (mTLS) configuration with pinned SHA-256 certificate fingerprints.

use std::collections::HashSet;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring::default_provider, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible, SignatureScheme};

use crate::identity::{CertFingerprint, DeviceIdentity};
use crate::TransportError;

/// ALPN protocol identifier advertised during the QUIC TLS 1.3 handshake.
pub const ALPN_CELLWARP: &[u8] = b"cellwarp/1";

#[derive(Debug)]
struct PinnedServerCertVerifier {
    trusted: HashSet<CertFingerprint>,
    dev_trust_any: bool,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if self.dev_trust_any {
            return Ok(ServerCertVerified::assertion());
        }
        let fp = CertFingerprint::from_der(end_entity.as_ref());
        if self.trusted.contains(&fp) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct PinnedClientCertVerifier {
    trusted: HashSet<CertFingerprint>,
    dev_trust_any: bool,
    provider: Arc<CryptoProvider>,
    hints: Vec<DistinguishedName>,
}

impl ClientCertVerifier for PinnedClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.hints
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if self.dev_trust_any {
            return Ok(ClientCertVerified::assertion());
        }
        let fp = CertFingerprint::from_der(end_entity.as_ref());
        if self.trusted.contains(&fp) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::PeerIncompatible(PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build a TLS 1.3 server config enforcing mandatory mTLS client certificate pinning.
pub fn build_server_tls_config(
    identity: &DeviceIdentity,
    trusted_clients: HashSet<CertFingerprint>,
    dev_trust_any: bool,
) -> Result<rustls::ServerConfig, TransportError> {
    let provider = Arc::new(default_provider());
    let verifier = Arc::new(PinnedClientCertVerifier {
        trusted: trusted_clients,
        dev_trust_any,
        provider: provider.clone(),
        hints: Vec::new(),
    });

    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![identity.cert_der.clone()],
            identity.key_der.clone_key(),
        )?;

    config.alpn_protocols = vec![ALPN_CELLWARP.to_vec()];
    Ok(config)
}

/// Build a TLS 1.3 client config enforcing host certificate pinning and presenting
/// the client's own Ed25519 certificate for mTLS.
pub fn build_client_tls_config(
    identity: &DeviceIdentity,
    trusted_hosts: HashSet<CertFingerprint>,
    dev_trust_any: bool,
) -> Result<rustls::ClientConfig, TransportError> {
    let provider = Arc::new(default_provider());
    let verifier = Arc::new(PinnedServerCertVerifier {
        trusted: trusted_hosts,
        dev_trust_any,
        provider: provider.clone(),
    });

    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![identity.cert_der.clone()],
            identity.key_der.clone_key(),
        )?;

    config.alpn_protocols = vec![ALPN_CELLWARP.to_vec()];
    Ok(config)
}
