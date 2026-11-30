//! Persistent set of paired client certificates (`<data_dir>/paired_clients.toml`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cellwarp_transport::{CertFingerprint, ClientTrust};
use serde::{Deserialize, Serialize};

/// One paired device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    /// Lower-case hex SHA-256 of the client certificate.
    pub fingerprint: String,
    pub name: String,
    /// Unix seconds.
    pub paired_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default, rename = "client")]
    clients: Vec<PairedClient>,
}

/// Paired clients on disk, mirrored into the live TLS [`ClientTrust`].
pub struct TrustStore {
    path: PathBuf,
    clients: Mutex<Vec<PairedClient>>,
    trust: Arc<ClientTrust>,
    /// Unix seconds of each device's latest connection (this daemon run).
    last_seen: Mutex<std::collections::HashMap<String, u64>>,
}

impl TrustStore {
    /// Load `path` (missing = empty) and add every entry to `trust`.
    pub fn load(path: &Path, trust: Arc<ClientTrust>) -> Result<Self> {
        let file: StoreFile = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StoreFile::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mut clients = Vec::with_capacity(file.clients.len());
        for c in file.clients {
            match c.fingerprint.parse::<CertFingerprint>() {
                Ok(fp) => {
                    trust.insert(fp);
                    clients.push(PairedClient {
                        fingerprint: fp.to_string(),
                        ..c
                    });
                }
                Err(_) => tracing::warn!(fingerprint = %c.fingerprint, "ignoring malformed paired client entry"),
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            clients: Mutex::new(clients),
            trust,
            last_seen: Mutex::new(std::collections::HashMap::new()),
        })
    }

    pub fn trust(&self) -> &Arc<ClientTrust> {
        &self.trust
    }

    /// Record that `fp` just connected.
    pub fn touch(&self, fp: &CertFingerprint) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if let Ok(mut m) = self.last_seen.lock() {
            m.insert(fp.to_string(), now);
        }
    }

    /// Unix seconds `fingerprint` last connected during this run.
    pub fn last_seen(&self, fingerprint: &str) -> Option<u64> {
        self.last_seen.lock().ok()?.get(fingerprint).copied()
    }

    pub fn list(&self) -> Vec<PairedClient> {
        self.clients.lock().expect("trust store mutex").clone()
    }

    /// Persist and trust `fp` (re-pairing replaces the name).
    pub fn add(&self, fp: CertFingerprint, name: &str) -> Result<()> {
        let mut clients = self.clients.lock().expect("trust store mutex");
        let hex = fp.to_string();
        clients.retain(|c| c.fingerprint != hex);
        clients.push(PairedClient {
            fingerprint: hex,
            name: name.to_string(),
            paired_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        });
        self.save(&clients)?;
        self.trust.insert(fp);
        Ok(())
    }

    /// Remove the single client whose fingerprint starts with `prefix`
    /// (hex, `:` separators ignored). Returns the removed entry.
    pub fn remove(&self, prefix: &str) -> Result<PairedClient> {
        let needle: String = prefix
            .chars()
            .filter(|c| *c != ':')
            .collect::<String>()
            .to_ascii_lowercase();
        if needle.len() < 4 {
            anyhow::bail!("give at least 4 hex characters of the fingerprint");
        }
        let mut clients = self.clients.lock().expect("trust store mutex");
        let matches: Vec<usize> = clients
            .iter()
            .enumerate()
            .filter(|(_, c)| c.fingerprint.starts_with(&needle))
            .map(|(i, _)| i)
            .collect();
        match matches.as_slice() {
            [] => anyhow::bail!("no paired client matches '{prefix}'"),
            [i] => {
                let removed = clients.remove(*i);
                self.save(&clients)?;
                if let Ok(fp) = removed.fingerprint.parse::<CertFingerprint>() {
                    self.trust.remove(&fp);
                }
                Ok(removed)
            }
            _ => anyhow::bail!("'{prefix}' matches {} clients; give more characters", matches.len()),
        }
    }

    fn save(&self, clients: &[PairedClient]) -> Result<()> {
        let text = toml::to_string_pretty(&StoreFile {
            clients: clients.to_vec(),
        })?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("toml.tmp");
        {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut f = opts.open(&tmp)?;
            f.write_all(b"# Managed by cellwarp-host (`cellwarp-host clients`).\n")?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_persist_reload_and_remove() {
        let dir = std::env::temp_dir().join(format!("cw-trust-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("paired_clients.toml");
        let trust = Arc::new(ClientTrust::new(Default::default(), true, false));
        let store = TrustStore::load(&path, trust.clone()).unwrap();
        let fp = CertFingerprint([0xAB; 32]);
        assert!(!trust.is_trusted(&fp));
        store.add(fp, "iPhone").unwrap();
        assert!(trust.is_trusted(&fp));

        let trust2 = Arc::new(ClientTrust::new(Default::default(), true, false));
        let store2 = TrustStore::load(&path, trust2.clone()).unwrap();
        assert!(trust2.is_trusted(&fp));
        assert_eq!(store2.list()[0].name, "iPhone");

        assert!(store2.remove("ab").is_err(), "prefix too short");
        assert!(store2.remove("ffff").is_err());
        let removed = store2.remove("AB:AB:AB").unwrap();
        assert_eq!(removed.name, "iPhone");
        assert!(!trust2.is_trusted(&fp));
        assert!(TrustStore::load(&path, Arc::new(ClientTrust::default())).unwrap().list().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
