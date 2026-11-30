//! Web UI access control: password file, cookie sessions, login throttling,
//! client network allowlist, and the HTTPS certificate.

use std::collections::HashMap;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ring::rand::{SecureRandom, SystemRandom};

const PBKDF2_ITERS: u32 = 210_000;
/// Sessions last this long without use.
pub const SESSION_IDLE: Duration = Duration::from_secs(30 * 24 * 3600);
const MAX_FAILURES: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(300);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    SystemRandom::new().fill(&mut b).expect("system RNG");
    b
}

/// `pbkdf2-sha256$<iters>$<salt hex>$<hash hex>`
pub fn hash_password(password: &str) -> String {
    let salt = random_bytes::<16>();
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ITERS).expect("nonzero"),
        &salt,
        password.as_bytes(),
        &mut out,
    );
    format!("pbkdf2-sha256${PBKDF2_ITERS}${}${}", hex(&salt), hex(&out))
}

pub fn verify_password(stored: &str, password: &str) -> bool {
    let parts: Vec<&str> = stored.trim().split('$').collect();
    let [scheme, iters, salt, hash] = parts.as_slice() else {
        return false;
    };
    if *scheme != "pbkdf2-sha256" {
        return false;
    }
    let (Some(iters), Some(salt), Some(hash)) = (
        iters.parse::<u32>().ok().and_then(NonZeroU32::new),
        unhex(salt),
        unhex(hash),
    ) else {
        return false;
    };
    ring::pbkdf2::verify(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        password.as_bytes(),
        &hash,
    )
    .is_ok()
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Path of the password hash file in `data_dir`.
pub fn password_file(data_dir: &Path) -> PathBuf {
    data_dir.join("web_password")
}

/// Set the web UI password (used by `cellwarp-host web-password`).
pub fn set_password(data_dir: &Path, password: &str) -> Result<()> {
    if password.chars().count() < 8 {
        anyhow::bail!("use at least 8 characters");
    }
    write_private(&password_file(data_dir), &(hash_password(password) + "\n"))?;
    // A chosen password replaces the generated first-run one.
    std::fs::remove_file(data_dir.join("web_initial_password.txt")).ok();
    Ok(())
}

/// Make sure a password exists; on first run generate one and store it in
/// `web_initial_password.txt` (0600). Returns that file's path when created.
pub fn ensure_password(data_dir: &Path) -> Result<Option<PathBuf>> {
    if password_file(data_dir).exists() {
        return Ok(None);
    }
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let raw = random_bytes::<15>();
    let pw: String = raw.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
    let pw = format!("{}-{}-{}", &pw[0..5], &pw[5..10], &pw[10..15]);
    write_private(&password_file(data_dir), &(hash_password(&pw) + "\n"))?;
    let note = data_dir.join("web_initial_password.txt");
    write_private(&note, &format!("{pw}\n"))?;
    Ok(Some(note))
}

/// An IPv4/IPv6 network in CIDR form (`192.168.12.0/24`, `127.0.0.1/32`, `::1/128`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl std::str::FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (ip, prefix) = match s.split_once('/') {
            Some((ip, p)) => (ip, Some(p)),
            None => (s, None),
        };
        let net: IpAddr = ip.trim().parse().map_err(|_| format!("bad address in '{s}'"))?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.trim().parse::<u8>().map_err(|_| format!("bad prefix in '{s}'"))?,
            None => max,
        };
        if prefix > max {
            return Err(format!("prefix too long in '{s}'"));
        }
        Ok(Self { net, prefix })
    }
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
            v4 => v4,
        };
        match (self.net, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = if self.prefix == 0 { 0 } else { u32::MAX << (32 - self.prefix) };
                (u32::from(n) & mask) == (u32::from(a) & mask)
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = if self.prefix == 0 { 0 } else { u128::MAX << (128 - self.prefix) };
                (u128::from(n) & mask) == (u128::from(a) & mask)
            }
            _ => false,
        }
    }
}

/// Live auth state.
pub struct Auth {
    data_dir: PathBuf,
    allow: Vec<Cidr>,
    sessions: Mutex<HashMap<String, Instant>>,
    failures: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

pub enum LoginOutcome {
    Ok(String),
    Wrong,
    Throttled,
}

impl Auth {
    /// `allow` always includes loopback.
    pub fn new(data_dir: &Path, mut allow: Vec<Cidr>) -> Self {
        allow.push("127.0.0.0/8".parse().expect("cidr"));
        allow.push("::1/128".parse().expect("cidr"));
        Self {
            data_dir: data_dir.to_path_buf(),
            allow,
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        }
    }

    pub fn ip_allowed(&self, ip: IpAddr) -> bool {
        self.allow.iter().any(|c| c.contains(ip))
    }

    /// Check a password (the file is re-read so `web-password` applies live).
    pub fn login(&self, ip: IpAddr, password: &str) -> LoginOutcome {
        {
            let mut f = self.failures.lock().expect("auth mutex");
            let list = f.entry(ip).or_default();
            list.retain(|t| t.elapsed() < FAILURE_WINDOW);
            if list.len() >= MAX_FAILURES {
                return LoginOutcome::Throttled;
            }
        }
        let stored = std::fs::read_to_string(password_file(&self.data_dir)).unwrap_or_default();
        if stored.is_empty() || !verify_password(&stored, password) {
            self.failures.lock().expect("auth mutex").entry(ip).or_default().push(Instant::now());
            return LoginOutcome::Wrong;
        }
        self.failures.lock().expect("auth mutex").remove(&ip);
        let token = hex(&random_bytes::<32>());
        self.sessions.lock().expect("auth mutex").insert(token.clone(), Instant::now());
        LoginOutcome::Ok(token)
    }

    pub fn check(&self, token: &str) -> bool {
        let mut s = self.sessions.lock().expect("auth mutex");
        s.retain(|_, t| t.elapsed() < SESSION_IDLE);
        match s.get_mut(token) {
            Some(t) => {
                *t = Instant::now();
                true
            }
            None => false,
        }
    }

    pub fn logout(&self, token: &str) {
        self.sessions.lock().expect("auth mutex").remove(token);
    }
}

/// Load or create the web TLS certificate (ECDSA P-256; browsers do not accept
/// the host's Ed25519 streaming identity for HTTPS). Returns `(cert_pem,
/// key_pem, sha256 fingerprint)`.
pub fn ensure_web_cert(data_dir: &Path) -> Result<(String, String, String)> {
    let cert_path = data_dir.join("web.cert.pem");
    let key_path = data_dir.join("web.key.pem");
    if !(cert_path.exists() && key_path.exists()) {
        let key = rcgen::KeyPair::generate().context("generating web key")?;
        let host = std::fs::read_to_string("/etc/hostname")
            .map(|h| h.trim().to_string())
            .unwrap_or_else(|_| "cellwarp-host".into());
        let mut params = rcgen::CertificateParams::new(vec![host.clone(), "localhost".into()])?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, format!("CellWarp web UI ({host})"));
        params.subject_alt_names.push(rcgen::SanType::IpAddress("127.0.0.1".parse()?));
        params.not_before = rcgen::date_time_ymd(2025, 1, 1);
        params.not_after = rcgen::date_time_ymd(2045, 1, 1);
        let cert = params.self_signed(&key)?;
        write_private(&cert_path, &cert.pem())?;
        write_private(&key_path, &key.serialize_pem())?;
    }
    let cert_pem = std::fs::read_to_string(&cert_path)?;
    let key_pem = std::fs::read_to_string(&key_path)?;
    let der = pem::parse(&cert_pem).map(|p| p.into_contents()).unwrap_or_default();
    let fp = {
        use sha2::Digest;
        let d = sha2::Sha256::digest(&der);
        d.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
    };
    Ok((cert_pem, key_pem, fp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrip() {
        let h = hash_password("correct horse");
        assert!(verify_password(&h, "correct horse"));
        assert!(!verify_password(&h, "correct hors"));
        assert!(!verify_password("garbage", "x"));
    }

    #[test]
    fn cidr_matching() {
        let lan: Cidr = "192.168.12.0/24".parse().unwrap();
        assert!(lan.contains("192.168.12.151".parse().unwrap()));
        assert!(lan.contains("::ffff:192.168.12.9".parse().unwrap()));
        assert!(!lan.contains("192.168.13.1".parse().unwrap()));
        assert!(!lan.contains("10.0.0.1".parse().unwrap()));
        assert!("192.168.12.0/33".parse::<Cidr>().is_err());
        let auth = Auth::new(Path::new("/nonexistent"), vec![lan]);
        assert!(auth.ip_allowed("127.0.0.1".parse().unwrap()));
        assert!(auth.ip_allowed("::1".parse().unwrap()));
        assert!(!auth.ip_allowed("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn login_sessions_and_throttle() {
        let dir = std::env::temp_dir().join(format!("cw-web-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let note = ensure_password(&dir).unwrap().expect("first run creates a password");
        let pw = std::fs::read_to_string(&note).unwrap().trim().to_string();
        assert!(ensure_password(&dir).unwrap().is_none());
        let auth = Auth::new(&dir, vec![]);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let LoginOutcome::Ok(tok) = auth.login(ip, &pw) else { panic!("login") };
        assert!(auth.check(&tok));
        auth.logout(&tok);
        assert!(!auth.check(&tok));
        for _ in 0..MAX_FAILURES {
            assert!(matches!(auth.login(ip, "nope"), LoginOutcome::Wrong));
        }
        assert!(matches!(auth.login(ip, &pw), LoginOutcome::Throttled));
        set_password(&dir, "new password!").unwrap();
        assert!(!note.exists());
        assert!(set_password(&dir, "short").is_err());
        let (cert, key, fp) = ensure_web_cert(&dir).unwrap();
        assert!(cert.contains("BEGIN CERTIFICATE") && key.contains("PRIVATE KEY") && fp.len() == 95);
        std::fs::remove_dir_all(&dir).ok();
    }
}
