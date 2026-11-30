//! Edits to `apps.toml` from the web UI. Uses `toml_edit` so comments and
//! ordering written by hand survive; every write is validated with
//! [`AppCatalog::parse_in`] before it replaces the file.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use cellwarp_protocol::control::ImageFormat;
use toml_edit::{value, ArrayOfTables, DocumentMut, Item, Table};

use crate::apps::{AppCatalog, MAX_COVER_BYTES};

/// Fields the web UI edits.
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct AppFields {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub pre_launch: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

pub fn slugify(name: &str) -> String {
    let lowered: String = name
        .to_lowercase()
        .chars()
        .filter(|c| *c != '\'' && *c != '’')
        .collect();
    let mut out = String::new();
    let mut dash = false;
    for c in lowered.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let out = out.trim_end_matches('-').chars().take(48).collect::<String>();
    if out.is_empty() {
        "app".into()
    } else {
        out.trim_end_matches('-').to_string()
    }
}

fn load_doc(path: &Path) -> Result<DocumentMut> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse::<DocumentMut>().with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn apps_mut(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables> {
    if doc.get("app").is_none() {
        doc.insert("app", Item::ArrayOfTables(ArrayOfTables::new()));
    }
    doc.get_mut("app")
        .and_then(Item::as_array_of_tables_mut)
        .context("`app` in apps.toml is not a list of [[app]] tables")
}

fn find<'a>(apps: &'a mut ArrayOfTables, id: &str) -> Option<&'a mut Table> {
    apps.iter_mut().find(|t| t.get("id").and_then(|v| v.as_str()) == Some(id))
}

fn set_opt(t: &mut Table, key: &str, v: Option<&str>) {
    match v.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            t.insert(key, value(s));
        }
        None => {
            t.remove(key);
        }
    }
}

fn apply(t: &mut Table, f: &AppFields) {
    t.insert("name", value(f.name.trim()));
    t.insert("command", value(f.command.trim()));
    set_opt(t, "pre_launch", f.pre_launch.as_deref());
    set_opt(t, "cwd", f.cwd.as_deref());
}

fn save_doc(path: &Path, doc: &DocumentMut) -> Result<()> {
    let text = doc.to_string();
    let base = path.parent().unwrap_or(Path::new("."));
    AppCatalog::parse_in(&text, base)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn existing_ids(apps: &ArrayOfTables) -> Vec<String> {
    apps.iter()
        .filter_map(|t| t.get("id").and_then(|v| v.as_str()).map(str::to_string))
        .collect()
}

fn unique_id(base: &str, taken: &[String]) -> String {
    let mut id = base.to_string();
    let mut n = 2;
    while taken.contains(&id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// Append an app; returns its id.
pub fn add(path: &Path, f: &AppFields) -> Result<String> {
    if f.name.trim().is_empty() || f.command.trim().is_empty() {
        bail!("a name and a command are required");
    }
    let mut doc = load_doc(path)?;
    let apps = apps_mut(&mut doc)?;
    let id = unique_id(&slugify(&f.name), &existing_ids(apps));
    let mut t = Table::new();
    t.insert("id", value(id.clone()));
    apply(&mut t, f);
    apps.push(t);
    save_doc(path, &doc)?;
    Ok(id)
}

pub fn update(path: &Path, id: &str, f: &AppFields) -> Result<()> {
    if f.name.trim().is_empty() || f.command.trim().is_empty() {
        bail!("a name and a command are required");
    }
    let mut doc = load_doc(path)?;
    let t = find(apps_mut(&mut doc)?, id).with_context(|| format!("no app '{id}'"))?;
    apply(t, f);
    save_doc(path, &doc)
}

pub fn delete(path: &Path, id: &str) -> Result<()> {
    let mut doc = load_doc(path)?;
    let apps = apps_mut(&mut doc)?;
    let before = apps.len();
    apps.retain(|t| t.get("id").and_then(|v| v.as_str()) != Some(id));
    if apps.len() == before {
        bail!("no app '{id}'");
    }
    save_doc(path, &doc)
}

/// Store `bytes` as the app's cover (`covers/<id>.<ext>` next to apps.toml).
pub fn set_cover(path: &Path, id: &str, bytes: &[u8]) -> Result<()> {
    let format = ImageFormat::sniff(bytes);
    if format == ImageFormat::None {
        bail!("cover must be a JPEG, PNG or WebP image");
    }
    if bytes.len() > MAX_COVER_BYTES {
        bail!("cover is larger than 4 MB");
    }
    let mut doc = load_doc(path)?;
    let t = find(apps_mut(&mut doc)?, id).with_context(|| format!("no app '{id}'"))?;
    let base = path.parent().unwrap_or(Path::new("."));
    let rel = format!("covers/{id}.{}", format.extension());
    std::fs::create_dir_all(base.join("covers"))?;
    for ext in ["jpg", "png", "webp"] {
        if ext != format.extension() {
            std::fs::remove_file(base.join(format!("covers/{id}.{ext}"))).ok();
        }
    }
    std::fs::write(base.join(&rel), bytes)?;
    t.insert("cover", value(rel));
    save_doc(path, &doc)
}

// ---------------------------------------------------------------- Steam import

/// One non-Steam shortcut from Steam's `shortcuts.vdf`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Shortcut {
    pub name: String,
    pub command: String,
    #[serde(skip)]
    pub cover: Option<PathBuf>,
    pub has_cover: bool,
    pub nexus: bool,
    pub imported: bool,
}

#[derive(Debug)]
enum Vdf {
    Map(Vec<(String, Vdf)>),
    Str(String),
    Int(u32),
}

fn parse_vdf(buf: &[u8], i: &mut usize) -> Result<Vec<(String, Vdf)>> {
    let mut out = Vec::new();
    loop {
        let t = *buf.get(*i).context("truncated shortcuts.vdf")?;
        *i += 1;
        if t == 0x08 {
            return Ok(out);
        }
        let key = read_cstr(buf, i)?;
        let v = match t {
            0x00 => Vdf::Map(parse_vdf(buf, i)?),
            0x01 => Vdf::Str(read_cstr(buf, i)?),
            0x02 => {
                let b = buf.get(*i..*i + 4).context("truncated int")?;
                *i += 4;
                Vdf::Int(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            }
            other => bail!("unsupported VDF type {other:#x}"),
        };
        out.push((key, v));
    }
}

fn read_cstr(buf: &[u8], i: &mut usize) -> Result<String> {
    let end = buf[*i..].iter().position(|b| *b == 0).context("unterminated string")? + *i;
    let s = String::from_utf8_lossy(&buf[*i..end]).into_owned();
    *i = end + 1;
    Ok(s)
}

fn get<'a>(m: &'a [(String, Vdf)], key: &str) -> Option<&'a Vdf> {
    m.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
}

fn shortcuts_files() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for root in [".local/share/Steam", ".steam/steam"] {
        let Ok(users) = std::fs::read_dir(home.join(root).join("userdata")) else { continue };
        for u in users.flatten() {
            let p = u.path().join("config/shortcuts.vdf");
            if let Ok(real) = std::fs::canonicalize(&p) {
                if seen.insert(real.clone()) {
                    out.push(real);
                }
            }
        }
    }
    out
}

/// Parse a `shortcuts.vdf` into shortcuts (covers resolved from `grid/<appid>p.*`).
pub fn read_shortcuts(path: &Path) -> Result<Vec<Shortcut>> {
    let buf = std::fs::read(path)?;
    let mut i = 0;
    let root = parse_vdf(&buf, &mut i)?;
    let Some(Vdf::Map(list)) = get(&root, "shortcuts") else {
        return Ok(Vec::new());
    };
    let grid = path.parent().map(|p| p.join("grid")).unwrap_or_default();
    let mut out = Vec::new();
    for (_, entry) in list {
        let Vdf::Map(m) = entry else { continue };
        let s = |k: &str| match get(m, k) {
            Some(Vdf::Str(v)) => v.clone(),
            _ => String::new(),
        };
        let appid = match get(m, "appid") {
            Some(Vdf::Int(v)) => *v,
            _ => 0,
        };
        let joined = format!("{} {}", s("exe"), s("LaunchOptions"));
        let command = match cellwarp_session::launcher::LaunchSpec::parse(&joined) {
            Ok(spec) => crate::apps::spec_command_line(&spec),
            Err(_) => continue,
        };
        let cover = ["jpg", "png", "jpeg", "webp"]
            .iter()
            .map(|e| grid.join(format!("{appid}p.{e}")))
            .find(|p| p.exists());
        let nexus = command.contains("xodus-nexus") && command.contains("launch-game");
        out.push(Shortcut {
            name: s("AppName").replace(['™', '®'], "").trim().to_string(),
            command,
            has_cover: cover.is_some(),
            cover,
            nexus,
            imported: false,
        });
    }
    Ok(out)
}

/// Shortcuts from the Steam account with the most of them, marked `imported`
/// when an app with the same name or command already exists.
pub fn steam_shortcuts(catalog: &AppCatalog) -> Result<Vec<Shortcut>> {
    let best = shortcuts_files()
        .into_iter()
        .filter_map(|p| read_shortcuts(&p).ok())
        .max_by_key(Vec::len)
        .unwrap_or_default();
    Ok(best
        .into_iter()
        .map(|mut s| {
            s.imported = catalog
                .apps()
                .iter()
                .any(|a| a.name == s.name || a.command == s.command);
            s
        })
        .collect())
}

/// Import the named shortcuts (with covers); Nexus titles get `pre_launch`.
pub fn import(path: &Path, catalog: &AppCatalog, names: &[String], nexus_pre_launch: &Path) -> Result<usize> {
    let shortcuts = steam_shortcuts(catalog)?;
    let mut n = 0;
    for s in shortcuts.iter().filter(|s| !s.imported && names.contains(&s.name)) {
        let id = add(
            path,
            &AppFields {
                name: s.name.clone(),
                command: s.command.clone(),
                pre_launch: s.nexus.then(|| nexus_pre_launch.display().to_string()),
                cwd: None,
            },
        )?;
        if let Some(cover) = &s.cover {
            if let Ok(bytes) = std::fs::read(cover) {
                set_cover(path, &id, &bytes).ok();
            }
        }
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cw-appsedit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn edits_keep_comments_and_validate() {
        let d = tmp("edit");
        let path = d.join("apps.toml");
        std::fs::write(&path, "# my games\n\n[[app]]\nid = \"a\"\nname = \"A\" # keep\ncommand = \"true\"\n").unwrap();
        let id = add(&path, &AppFields { name: "No Man's Sky".into(), command: "true".into(), ..Default::default() }).unwrap();
        assert_eq!(id, "no-mans-sky");
        let id2 = add(&path, &AppFields { name: "No Man's Sky".into(), command: "true".into(), ..Default::default() }).unwrap();
        assert_eq!(id2, "no-mans-sky-2");
        update(&path, "a", &AppFields { name: "A2".into(), command: "true".into(), pre_launch: Some("true".into()), cwd: None }).unwrap();
        delete(&path, "no-mans-sky-2").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my games"));
        let cat = AppCatalog::parse_in(&text, &d).unwrap();
        assert_eq!(cat.len(), 2);
        assert_eq!(cat.get("a").unwrap().name, "A2");
        assert_eq!(cat.get("a").unwrap().pre_launch.as_deref(), Some("true"));
        assert!(add(&path, &AppFields { name: "".into(), command: "x".into(), ..Default::default() }).is_err());
        assert!(update(&path, "missing", &AppFields { name: "x".into(), command: "x".into(), ..Default::default() }).is_err());
        set_cover(&path, "a", &[0xFF, 0xD8, 0xFF, 0xE0, 1]).unwrap();
        assert!(set_cover(&path, "a", b"GIF89a").is_err());
        let cat = AppCatalog::load(&path).unwrap();
        assert!(cat.cover("a").is_some());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn parses_binary_shortcuts_vdf() {
        let d = tmp("vdf");
        let mut b = vec![0x00];
        b.extend_from_slice(b"shortcuts\0");
        b.push(0x00);
        b.extend_from_slice(b"0\0");
        b.push(0x02);
        b.extend_from_slice(b"appid\0");
        b.extend_from_slice(&1234u32.to_le_bytes());
        b.push(0x01);
        b.extend_from_slice(b"AppName\0Forza Horizon 6\0");
        b.push(0x01);
        b.extend_from_slice(b"Exe\0\"/bin/sh\"\0");
        b.push(0x01);
        b.extend_from_slice(b"LaunchOptions\0\"/home/u/.config/xodus-nexus/shortcuts/launch-game\" \"17cf\"\0");
        b.extend_from_slice(&[0x08, 0x08, 0x08]);
        std::fs::create_dir_all(d.join("grid")).unwrap();
        std::fs::write(d.join("grid/1234p.jpg"), [0xFF, 0xD8, 0xFF]).unwrap();
        std::fs::write(d.join("shortcuts.vdf"), &b).unwrap();
        let s = read_shortcuts(&d.join("shortcuts.vdf")).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].name, "Forza Horizon 6");
        assert_eq!(s[0].command, "/bin/sh /home/u/.config/xodus-nexus/shortcuts/launch-game 17cf");
        assert!(s[0].nexus && s[0].has_cover);
        std::fs::remove_dir_all(&d).ok();
    }
}
