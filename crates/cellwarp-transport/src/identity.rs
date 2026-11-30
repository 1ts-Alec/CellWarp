//! Persistent Ed25519 identity certificates and SHA-256 fingerprint pinning.

use std::fmt;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

use crate::TransportError;

/// SHA-256 digest of a DER-encoded X.509 certificate used for TOFU mTLS pinning.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct CertFingerprint(pub [u8; 32]);

impl CertFingerprint {
    /// Compute the SHA-256 fingerprint of DER-encoded certificate bytes.
    pub fn from_der(der: &[u8]) -> Self {
        let digest = Sha256::digest(der);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Self(out)
    }

    /// Format as colon-separated uppercase hex (`AA:BB:...`) for pairing display.
    pub fn to_hex_colon(&self) -> String {
        self.0
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }
}

impl fmt::Display for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertFingerprint({self})")
    }
}

impl FromStr for CertFingerprint {
    type Err = TransportError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex: String = s.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
        if hex.len() != 64 {
            return Err(TransportError::InvalidFingerprint(s.to_string()));
        }
        let mut bytes = [0u8; 32];
        for (i, dst) in bytes.iter_mut().enumerate() {
            let chunk = &hex[i * 2..i * 2 + 2];
            *dst = u8::from_str_radix(chunk, 16)
                .map_err(|_| TransportError::InvalidFingerprint(s.to_string()))?;
        }
        Ok(Self(bytes))
    }
}

/// Self-signed Ed25519 certificate and PKCS#8 private key for a host or client.
pub struct DeviceIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivateKeyDer<'static>,
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: CertFingerprint,
}

impl Clone for DeviceIdentity {
    fn clone(&self) -> Self {
        Self {
            cert_der: self.cert_der.clone(),
            key_der: self.key_der.clone_key(),
            cert_pem: self.cert_pem.clone(),
            key_pem: self.key_pem.clone(),
            fingerprint: self.fingerprint,
        }
    }
}

impl DeviceIdentity {
    /// Generate a fresh in-memory self-signed Ed25519 identity.
    pub fn generate_ed25519(common_name: &str) -> Result<Self, TransportError> {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
        let mut params =
            rcgen::CertificateParams::new(vec![common_name.to_string(), "localhost".to_string()])?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, common_name);
        let cert = params.self_signed(&key_pair)?;

        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        let fingerprint = CertFingerprint::from_der(cert_der.as_ref());

        Ok(Self {
            cert_der,
            key_der,
            cert_pem,
            key_pem,
            fingerprint,
        })
    }

    /// Parse an existing PEM-encoded certificate and PKCS#8 private key.
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, TransportError> {
        let parsed_cert = pem::parse(cert_pem)?;
        let parsed_key = pem::parse(key_pem)?;

        let cert_der = CertificateDer::from(parsed_cert.into_contents());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(parsed_key.into_contents()));
        let fingerprint = CertFingerprint::from_der(cert_der.as_ref());

        Ok(Self {
            cert_der,
            key_der,
            cert_pem: cert_pem.to_string(),
            key_pem: key_pem.to_string(),
            fingerprint,
        })
    }

    /// Load `<dir>/<name>.cert.pem` and `<dir>/<name>.key.pem`, or generate and
    /// persist a new Ed25519 identity if not yet present.
    pub fn load_or_generate(dir: &Path, name: &str) -> Result<Self, TransportError> {
        let cert_path = dir.join(format!("{name}.cert.pem"));
        let key_path = dir.join(format!("{name}.key.pem"));

        if cert_path.exists() && key_path.exists() {
            let cert_pem = fs::read_to_string(&cert_path)?;
            let key_pem = fs::read_to_string(&key_path)?;
            return Self::from_pem(&cert_pem, &key_pem);
        }

        fs::create_dir_all(dir)?;
        let identity = Self::generate_ed25519(name)?;
        fs::write(&cert_path, &identity.cert_pem)?;
        fs::write(&key_path, &identity.key_pem)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(&key_path, perms)?;
        }

        Ok(identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_parse_and_display_roundtrip() {
        let id = DeviceIdentity::generate_ed25519("cellwarp-test").unwrap();
        let hex = id.fingerprint.to_string();
        assert_eq!(hex.len(), 64);
        assert_eq!(CertFingerprint::from_str(&hex).unwrap(), id.fingerprint);

        let colon = id.fingerprint.to_hex_colon();
        assert_eq!(CertFingerprint::from_str(&colon).unwrap(), id.fingerprint);
        assert!(CertFingerprint::from_str("deadbeef").is_err());
    }

    #[test]
    fn load_or_generate_persists_identity() {
        let dir = std::env::temp_dir().join(format!("cellwarp-id-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let first = DeviceIdentity::load_or_generate(&dir, "host").unwrap();
        let second = DeviceIdentity::load_or_generate(&dir, "host").unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.cert_der.as_ref(), second.cert_der.as_ref());

        let _ = fs::remove_dir_all(&dir);
    }
}
