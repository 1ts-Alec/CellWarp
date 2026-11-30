//! Host app catalog (`apps.toml`): what a paired client may launch.
//!
//! Clients only ever send an app *id*; the command line lives on the host, so a
//! paired phone cannot run arbitrary commands.
//!
//! ```toml
//! [[app]]
//! id = "fh6"
//! name = "Forza Horizon 6"
//! command = "/home/alec/cellwarp/scripts/launch-nexus-game.sh 17cf1be720517bcc"
//! # optional:
//! cwd = "/home/alec"
//! env = { DXVK_HUD = "fps" }
//! cover = "covers/fh6.jpg"          # portrait cover served to clients (relative to this file)
//! pre_launch = "/path/to/script"    # run on the host (desktop env) before launching
//!
//! [[app]]
//! id = "steam"
//! name = "Steam Big Picture"
//! command = "steam -gamepadui"
//! ```
//!
//! The command must stay in the foreground for as long as the game runs: the
//! host reports the app as exited when that process exits (its whole process
//! group is stopped on `StopApp`).
//!
//! The file is re-read automatically when it changes ([`CatalogSource`]), so
//! hand edits take effect on the next `ListApps` / `LaunchApp` without a
//! daemon restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use cellwarp_protocol::control::{AppEntry, ImageFormat, MAX_CONTROL_STRING};
use cellwarp_session::launcher::LaunchSpec;
use serde::Deserialize;

/// Id given to the host's `--launch` command when it is not in the catalog.
pub const DEFAULT_APP_ID: &str = "default";

#[derive(Debug, Deserialize)]
struct AppsFile {
    #[serde(default, rename = "app")]
    apps: Vec<AppDef>,
}

/// One launchable application.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct AppDef {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Cover image (portrait), relative to the apps file's directory.
    #[serde(default)]
    pub cover: Option<PathBuf>,
    /// Command run on the host (desktop environment, not the session) before
    /// launching; a non-zero exit aborts the launch. E.g. closing a
    /// single-instance launcher on the desktop so it starts in the stream.
    #[serde(default)]
    pub pre_launch: Option<String>,
}

/// A loaded cover image.
#[derive(Clone, Debug)]
pub struct Cover {
    pub format: ImageFormat,
    pub etag: u64,
    pub bytes: Arc<Vec<u8>>,
}

/// Largest cover served (keeps cellular transfers sane).
pub const MAX_COVER_BYTES: usize = 4 * 1024 * 1024;

/// Stable 64-bit content fingerprint (FNV-1a); never `0`.
fn etag_of(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h.max(1)
}

fn load_cover(base: &Path, rel: &Path, app_id: &str) -> Option<Cover> {
    let path = if rel.is_absolute() { rel.to_path_buf() } else { base.join(rel) };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(app_id, path = %path.display(), "cover unreadable: {e}");
            return None;
        }
    };
    if bytes.len() > MAX_COVER_BYTES {
        tracing::warn!(app_id, path = %path.display(), bytes = bytes.len(), "cover too large; skipped");
        return None;
    }
    let format = ImageFormat::sniff(&bytes);
    if format == ImageFormat::None {
        tracing::warn!(app_id, path = %path.display(), "cover is not JPEG/PNG/WebP; skipped");
        return None;
    }
    Some(Cover {
        format,
        etag: etag_of(&bytes),
        bytes: Arc::new(bytes),
    })
}

impl AppDef {
    /// Build the launch spec for this app.
    pub fn launch_spec(&self) -> Result<LaunchSpec> {
        let mut spec = LaunchSpec::parse(&self.command)
            .map_err(|e| anyhow::anyhow!("app '{}' has an invalid command: {e}", self.id))?;
        spec.cwd = self.cwd.clone();
        for (k, v) in &self.env {
            spec = spec.with_env(k.clone(), v.clone());
        }
        Ok(spec)
    }
}

/// Immutable set of launchable apps.
#[derive(Clone, Debug, Default)]
pub struct AppCatalog {
    apps: Vec<AppDef>,
    covers: BTreeMap<String, Cover>,
}

impl AppCatalog {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_apps(apps: Vec<AppDef>) -> Result<Self> {
        let mut seen = std::collections::HashSet::new();
        for app in &apps {
            if app.id.is_empty() || app.id.len() > 64 {
                bail!("app id '{}' must be 1-64 characters", app.id);
            }
            if !app.id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
                bail!("app id '{}' may only contain [A-Za-z0-9-_.]", app.id);
            }
            if app.name.is_empty() || app.name.len() > MAX_CONTROL_STRING {
                bail!("app '{}' needs a name of 1-{MAX_CONTROL_STRING} bytes", app.id);
            }
            if !seen.insert(app.id.clone()) {
                bail!("duplicate app id '{}'", app.id);
            }
            app.launch_spec()?;
            if let Some(pre) = &app.pre_launch {
                LaunchSpec::parse(pre)
                    .map_err(|e| anyhow::anyhow!("app '{}' has an invalid pre_launch: {e}", app.id))?;
            }
        }
        Ok(Self {
            apps,
            covers: BTreeMap::new(),
        })
    }

    pub fn parse(toml_text: &str) -> Result<Self> {
        Self::parse_in(toml_text, Path::new("."))
    }

    /// Parse, resolving relative cover paths against `base_dir`.
    pub fn parse_in(toml_text: &str, base_dir: &Path) -> Result<Self> {
        let file: AppsFile = toml::from_str(toml_text).context("parsing apps file")?;
        let mut cat = Self::from_apps(file.apps)?;
        for app in &cat.apps {
            if let Some(rel) = &app.cover {
                if let Some(c) = load_cover(base_dir, rel, &app.id) {
                    cat.covers.insert(app.id.clone(), c);
                }
            }
        }
        Ok(cat)
    }

    /// Cover for `id`, if configured and readable.
    pub fn cover(&self, id: &str) -> Option<&Cover> {
        self.covers.get(id)
    }

    /// Load `path`; a missing file is an empty catalog.
    pub fn load(path: &Path) -> Result<Self> {
        let base = path.parent().unwrap_or(Path::new("."));
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse_in(&text, base).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::empty()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Add the host's `--launch` command as [`DEFAULT_APP_ID`] (unless an app
    /// with that id already exists). Returns the id clients see for it.
    pub fn with_default_launch(mut self, spec: &LaunchSpec) -> (Self, String) {
        if let Some(existing) = self.apps.iter().find(|a| a.command == spec_command_line(spec)) {
            let id = existing.id.clone();
            return (self, id);
        }
        if !self.apps.iter().any(|a| a.id == DEFAULT_APP_ID) {
            self.apps.insert(
                0,
                AppDef {
                    id: DEFAULT_APP_ID.to_string(),
                    name: format!("Default ({})", short_program(&spec.program)),
                    command: spec_command_line(spec),
                    cwd: spec.cwd.clone(),
                    env: spec.env.iter().cloned().collect(),
                    cover: None,
                    pre_launch: None,
                },
            );
        }
        (self, DEFAULT_APP_ID.to_string())
    }

    /// All apps, in file order.
    pub fn apps(&self) -> &[AppDef] {
        &self.apps
    }

    pub fn get(&self, id: &str) -> Option<&AppDef> {
        self.apps.iter().find(|a| a.id == id)
    }

    pub fn len(&self) -> usize {
        self.apps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.apps.is_empty()
    }

    /// Entries for `AppList`, trimmed to fit one control frame.
    pub fn entries(&self) -> Vec<AppEntry> {
        let mut budget = cellwarp_protocol::control::MAX_CONTROL_PAYLOAD.saturating_sub(16);
        let mut out = Vec::new();
        for app in &self.apps {
            let cost = 4 + app.id.len() + app.name.len();
            if cost > budget {
                break;
            }
            budget -= cost;
            out.push(AppEntry {
                id: app.id.clone(),
                name: app.name.clone(),
                cover_etag: self.covers.get(&app.id).map(|c| c.etag).unwrap_or(0),
            });
        }
        out
    }
}

/// The app catalog as the daemon sees it: re-read from disk when the file's
/// modification time changes (checked at most once per second). A file that
/// fails to parse keeps the previous catalog and logs a warning.
pub struct CatalogSource {
    path: Option<PathBuf>,
    default_launch: Option<LaunchSpec>,
    state: RwLock<SourceState>,
}

struct SourceState {
    mtime: Option<SystemTime>,
    checked: std::time::Instant,
    catalog: Arc<AppCatalog>,
}

impl CatalogSource {
    /// A catalog that never changes (tests, ephemeral sessions).
    pub fn fixed(catalog: AppCatalog) -> Arc<Self> {
        Arc::new(Self {
            path: None,
            default_launch: None,
            state: RwLock::new(SourceState {
                mtime: None,
                checked: std::time::Instant::now(),
                catalog: Arc::new(catalog),
            }),
        })
    }

    /// Load `path` (missing = empty) and track it. `default_launch` (the
    /// host's `--launch`) is merged in on every load; returns the id clients
    /// see for it.
    pub fn watch(path: &Path, default_launch: Option<LaunchSpec>) -> Result<(Arc<Self>, Option<String>)> {
        let (catalog, default_id) = Self::build(path, default_launch.as_ref())?;
        let src = Arc::new(Self {
            path: Some(path.to_path_buf()),
            default_launch,
            state: RwLock::new(SourceState {
                mtime: mtime_of(path),
                checked: std::time::Instant::now(),
                catalog: Arc::new(catalog),
            }),
        });
        Ok((src, default_id))
    }

    fn build(path: &Path, default_launch: Option<&LaunchSpec>) -> Result<(AppCatalog, Option<String>)> {
        let cat = AppCatalog::load(path)?;
        Ok(match default_launch {
            Some(spec) => {
                let (cat, id) = cat.with_default_launch(spec);
                (cat, Some(id))
            }
            None => (cat, None),
        })
    }

    /// The current catalog (reloaded if the file changed).
    pub fn current(&self) -> Arc<AppCatalog> {
        if let Some(path) = &self.path {
            let stale = self
                .state
                .read()
                .map(|s| s.checked.elapsed() >= Duration::from_secs(1))
                .unwrap_or(false);
            if stale {
                let mut st = self.state.write().expect("catalog lock");
                st.checked = std::time::Instant::now();
                let now = mtime_of(path);
                if now != st.mtime {
                    st.mtime = now;
                    match Self::build(path, self.default_launch.as_ref()) {
                        Ok((cat, _)) => {
                            tracing::info!(apps = cat.len(), path = %path.display(), "reloaded app catalog");
                            st.catalog = Arc::new(cat);
                        }
                        Err(e) => tracing::warn!("keeping previous app catalog; {e:#}"),
                    }
                }
            }
        }
        self.state.read().expect("catalog lock").catalog.clone()
    }
}

fn mtime_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn short_program(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// Re-quote a spec into a command line `LaunchSpec::parse` round-trips.
pub fn spec_command_line(spec: &LaunchSpec) -> String {
    std::iter::once(&spec.program)
        .chain(spec.args.iter())
        .map(|t| {
            // `split_command_line` has no escapes: pick the quote the token lacks.
            if t.contains('"') {
                format!("'{t}'")
            } else if t.is_empty() || t.chars().any(|c| c.is_whitespace() || c == '\'') {
                format!("\"{t}\"")
            } else {
                t.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catalog_and_builds_specs() {
        let cat = AppCatalog::parse(
            r#"
            [[app]]
            id = "fh6"
            name = "Forza Horizon 6"
            command = "/opt/launch.sh 17cf1be720517bcc"
            env = { DXVK_HUD = "fps" }

            [[app]]
            id = "steam"
            name = "Steam"
            command = "steam -gamepadui"
            cwd = "/tmp"
            "#,
        )
        .unwrap();
        assert_eq!(cat.len(), 2);
        let spec = cat.get("fh6").unwrap().launch_spec().unwrap();
        assert_eq!(spec.program, "/opt/launch.sh");
        assert_eq!(spec.args, vec!["17cf1be720517bcc"]);
        assert!(spec.env.iter().any(|(k, v)| k == "DXVK_HUD" && v == "fps"));
        assert_eq!(cat.get("steam").unwrap().launch_spec().unwrap().cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(cat.entries().len(), 2);
    }

    #[test]
    fn rejects_bad_catalogs() {
        assert!(AppCatalog::parse("[[app]]\nid='a b'\nname='x'\ncommand='true'").is_err());
        assert!(AppCatalog::parse("[[app]]\nid='a'\nname='x'\ncommand='true'\n[[app]]\nid='a'\nname='y'\ncommand='true'").is_err());
        assert!(AppCatalog::parse("[[app]]\nid='a'\nname='x'\ncommand='   '").is_err());
        assert!(AppCatalog::parse("").unwrap().is_empty());
        assert!(AppCatalog::load(Path::new("/nonexistent/apps.toml")).unwrap().is_empty());
    }

    #[test]
    fn default_launch_becomes_an_app() {
        let spec = LaunchSpec::parse(r#"/usr/bin/steam "-bigpicture mode""#).unwrap();
        let (cat, id) = AppCatalog::empty().with_default_launch(&spec);
        assert_eq!(id, DEFAULT_APP_ID);
        let round = cat.get(DEFAULT_APP_ID).unwrap().launch_spec().unwrap();
        assert_eq!(round.program, spec.program);
        assert_eq!(round.args, spec.args);
        // An identical catalog entry is reused instead of duplicated.
        let cat2 = AppCatalog::parse(&format!(
            "[[app]]\nid='steam'\nname='Steam'\ncommand='{}'",
            spec_command_line(&spec).replace('\'', "")
        ))
        .unwrap();
        let (cat2, id2) = cat2.with_default_launch(&spec);
        assert_eq!(id2, "steam");
        assert_eq!(cat2.len(), 1);
    }

    #[test]
    fn covers_load_relative_and_catalog_hot_reloads() {
        let dir = std::env::temp_dir().join(format!("cw-apps-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("covers")).unwrap();
        let jpeg = [0xFFu8, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];
        std::fs::write(dir.join("covers/a.jpg"), jpeg).unwrap();
        let path = dir.join("apps.toml");
        std::fs::write(
            &path,
            "[[app]]\nid='a'\nname='A'\ncommand='true'\ncover='covers/a.jpg'\npre_launch='true'\n\
             [[app]]\nid='b'\nname='B'\ncommand='true'\ncover='covers/missing.jpg'\n",
        )
        .unwrap();
        let (src, default_id) = CatalogSource::watch(&path, None).unwrap();
        assert!(default_id.is_none());
        let cat = src.current();
        let cover = cat.cover("a").expect("cover a");
        assert_eq!(cover.format, ImageFormat::Jpeg);
        assert_eq!(*cover.bytes, jpeg);
        assert!(cat.cover("b").is_none(), "missing file is skipped, not fatal");
        let entries = cat.entries();
        assert_eq!(entries[0].cover_etag, cover.etag);
        assert_eq!(entries[1].cover_etag, 0);

        // Edit the file: picked up after the 1 s check interval.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(&path, "[[app]]\nid='c'\nname='C'\ncommand='true'\n").unwrap();
        let cat = src.current();
        assert_eq!(cat.len(), 1);
        assert!(cat.get("c").is_some());
        // A broken edit keeps the last good catalog.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(&path, "[[app]]\nid='bad id'\n").unwrap();
        assert!(src.current().get("c").is_some());
        std::fs::remove_dir_all(&dir).ok();
    }
}
