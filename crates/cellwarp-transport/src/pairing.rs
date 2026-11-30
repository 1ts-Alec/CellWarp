//! PIN pairing (Sunshine-style UX, PAKE-secured).
//!
//! The client generates a short numeric PIN and shows it; the host user picks
//! the pending request on the host and types that PIN. Both sides run SPAKE2
//! (Ed25519 group) with the PIN as password and the two certificate
//! fingerprints *as each side observed them in the TLS handshake* as SPAKE2
//! identities, then exchange key confirmations.
//!
//! Properties:
//! * A passive observer or a man-in-the-middle learns nothing it can brute
//!   force offline (unlike "HMAC(PIN, …)" schemes, whose short PIN falls to an
//!   offline search of the transcript).
//! * An active attacker gets one online guess per pairing attempt, and the host
//!   user is in the loop for every attempt.
//! * A MITM that substituted either certificate makes the identities differ
//!   between the two ends, so the derived keys — and confirmations — mismatch.
//!
//! Flow (control messages in `cellwarp_protocol::control`):
//! 1. client → `PairRequest { client_name, spake_msg = A }`
//! 2. host user enters the PIN → host → `PairChallenge { spake_msg = B, confirm = H }`
//! 3. client verifies `H` → `PairConfirm { confirm = C }`
//! 4. host verifies `C`, persists the client fingerprint → `PairResult { accepted }`

use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use thiserror::Error;

use crate::identity::CertFingerprint;

/// Digits in a generated pairing PIN.
pub const PAIRING_PIN_DIGITS: usize = 6;

const LABEL_HOST: &[u8] = b"cellwarp-pair-v1/host-confirm";
const LABEL_CLIENT: &[u8] = b"cellwarp-pair-v1/client-confirm";

/// Pairing failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PairingError {
    #[error("PIN must be 4-12 decimal digits")]
    InvalidPin,
    #[error("malformed SPAKE2 message")]
    BadMessage,
    #[error("key confirmation failed (wrong PIN or certificate substitution)")]
    ConfirmationFailed,
}

/// Generate a uniformly random numeric PIN with [`PAIRING_PIN_DIGITS`] digits.
pub fn generate_pin() -> String {
    use ring::rand::SecureRandom;
    let rng = ring::rand::SystemRandom::new();
    let mut out = String::with_capacity(PAIRING_PIN_DIGITS);
    while out.len() < PAIRING_PIN_DIGITS {
        let mut b = [0u8; 1];
        rng.fill(&mut b).expect("system RNG");
        // Rejection sampling keeps digits uniform.
        if b[0] < 250 {
            out.push(char::from(b'0' + b[0] % 10));
        }
    }
    out
}

/// Strip separators users commonly type (`123 456`, `123-456`) and validate.
pub fn normalize_pin(pin: &str) -> Result<String, PairingError> {
    let digits: String = pin.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if !(4..=12).contains(&digits.len()) || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(PairingError::InvalidPin);
    }
    Ok(digits)
}

fn confirm(label: &[u8], key: &[u8], client_fp: &CertFingerprint, host_fp: &CertFingerprint) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(label);
    h.update(key);
    h.update(client_fp.0);
    h.update(host_fp.0);
    h.finalize().into()
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Client side of a pairing exchange.
pub struct ClientPairing {
    state: Spake2<Ed25519Group>,
    client_fp: CertFingerprint,
    host_fp: CertFingerprint,
}

impl ClientPairing {
    /// Start pairing with `pin` (shown to the user). `host_fp` is the host
    /// certificate fingerprint observed on this connection. Returns the state
    /// and the `PairRequest.spake_msg` to send.
    pub fn start(
        pin: &str,
        client_fp: CertFingerprint,
        host_fp: CertFingerprint,
    ) -> Result<(Self, Vec<u8>), PairingError> {
        let pin = normalize_pin(pin)?;
        let (state, msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(pin.as_bytes()),
            &Identity::new(&client_fp.0),
            &Identity::new(&host_fp.0),
        );
        Ok((
            Self {
                state,
                client_fp,
                host_fp,
            },
            msg,
        ))
    }

    /// Process `PairChallenge`; on success returns the `PairConfirm.confirm`.
    pub fn finish(self, host_msg: &[u8], host_confirm: &[u8; 32]) -> Result<[u8; 32], PairingError> {
        let key = self.state.finish(host_msg).map_err(|_| PairingError::BadMessage)?;
        let expected = confirm(LABEL_HOST, &key, &self.client_fp, &self.host_fp);
        if !ct_eq(&expected, host_confirm) {
            return Err(PairingError::ConfirmationFailed);
        }
        Ok(confirm(LABEL_CLIENT, &key, &self.client_fp, &self.host_fp))
    }
}

/// Host side of a pairing exchange, created once the host user typed the PIN.
pub struct HostPairing {
    /// `PairChallenge.spake_msg`.
    pub spake_msg: Vec<u8>,
    /// `PairChallenge.confirm`.
    pub confirm: [u8; 32],
    expected_client_confirm: [u8; 32],
}

impl HostPairing {
    /// Answer a client's `PairRequest.spake_msg` using the PIN the host user
    /// entered. `client_fp` is the client certificate fingerprint observed on
    /// the connection.
    pub fn respond(
        pin: &str,
        client_fp: CertFingerprint,
        host_fp: CertFingerprint,
        client_msg: &[u8],
    ) -> Result<Self, PairingError> {
        let pin = normalize_pin(pin)?;
        let (state, spake_msg) = Spake2::<Ed25519Group>::start_b(
            &Password::new(pin.as_bytes()),
            &Identity::new(&client_fp.0),
            &Identity::new(&host_fp.0),
        );
        let key = state.finish(client_msg).map_err(|_| PairingError::BadMessage)?;
        Ok(Self {
            spake_msg,
            confirm: confirm(LABEL_HOST, &key, &client_fp, &host_fp),
            expected_client_confirm: confirm(LABEL_CLIENT, &key, &client_fp, &host_fp),
        })
    }

    /// Check the client's `PairConfirm.confirm`.
    pub fn verify_client(&self, client_confirm: &[u8; 32]) -> Result<(), PairingError> {
        if ct_eq(&self.expected_client_confirm, client_confirm) {
            Ok(())
        } else {
            Err(PairingError::ConfirmationFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(b: u8) -> CertFingerprint {
        CertFingerprint([b; 32])
    }

    #[test]
    fn generated_pins_are_numeric_and_vary() {
        let a = generate_pin();
        assert_eq!(a.len(), PAIRING_PIN_DIGITS);
        assert!(a.chars().all(|c| c.is_ascii_digit()));
        let distinct: std::collections::HashSet<_> = (0..20).map(|_| generate_pin()).collect();
        assert!(distinct.len() > 15);
        assert_eq!(normalize_pin(" 123-456 ").unwrap(), "123456");
        assert_eq!(normalize_pin("12a456"), Err(PairingError::InvalidPin));
        assert_eq!(normalize_pin("12"), Err(PairingError::InvalidPin));
    }

    #[test]
    fn matching_pin_pairs() {
        let (client, msg_a) = ClientPairing::start("482913", fp(1), fp(2)).unwrap();
        let host = HostPairing::respond("482 913", fp(1), fp(2), &msg_a).unwrap();
        let c = client.finish(&host.spake_msg, &host.confirm).unwrap();
        host.verify_client(&c).unwrap();
    }

    #[test]
    fn wrong_pin_fails_on_client() {
        let (client, msg_a) = ClientPairing::start("482913", fp(1), fp(2)).unwrap();
        let host = HostPairing::respond("482914", fp(1), fp(2), &msg_a).unwrap();
        assert_eq!(
            client.finish(&host.spake_msg, &host.confirm),
            Err(PairingError::ConfirmationFailed)
        );
    }

    #[test]
    fn substituted_certificate_fails() {
        // Client saw a MITM host cert (fp 9); host sees the real one (fp 2).
        let (client, msg_a) = ClientPairing::start("482913", fp(1), fp(9)).unwrap();
        let host = HostPairing::respond("482913", fp(1), fp(2), &msg_a).unwrap();
        assert!(client.finish(&host.spake_msg, &host.confirm).is_err());
        // Host saw a MITM client cert.
        let (client, msg_a) = ClientPairing::start("482913", fp(1), fp(2)).unwrap();
        let host = HostPairing::respond("482913", fp(8), fp(2), &msg_a).unwrap();
        assert!(client.finish(&host.spake_msg, &host.confirm).is_err());
    }

    #[test]
    fn forged_client_confirm_is_rejected() {
        let (_client, msg_a) = ClientPairing::start("482913", fp(1), fp(2)).unwrap();
        let host = HostPairing::respond("482913", fp(1), fp(2), &msg_a).unwrap();
        assert!(host.verify_client(&[0u8; 32]).is_err());
        assert!(HostPairing::respond("482913", fp(1), fp(2), b"short").is_err());
    }
}
