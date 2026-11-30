//! Read/write the settings the web UI manages in `host.env`
//! (`CELLWARP_HOST_ARGS=…`, used by the systemd user unit). Flags the UI does
//! not know about are kept as they are.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Result};

const ARGS_KEY: &str = "CELLWARP_HOST_ARGS=";

/// `(ui key, flag, default)` for valued flags the UI edits.
pub const VALUED: &[(&str, &str, &str)] = &[
    ("width", "--width", "1280"),
    ("height", "--height", "720"),
    ("fps", "--fps", "60"),
    ("headless_refresh", "--headless-refresh", "60"),
    ("overscan_pct", "--overscan-pct", "0"),
    ("min_bitrate_kbps", "--min-bitrate-kbps", "900"),
    ("bitrate_kbps", "--bitrate-kbps", "2500"),
    ("max_bitrate_kbps", "--max-bitrate-kbps", "10000"),
    ("audio", "--audio", "none"),
    ("audio_bitrate_kbps", "--audio-bitrate-kbps", "48"),
    ("bind", "--bind", "0.0.0.0:47990"),
    ("web_bind", "--web-bind", "127.0.0.1:47991"),
];

/// Split `CELLWARP_HOST_ARGS` into `(flag, value)` pairs (values never start with `--`).
pub fn parse_args(args: &str) -> Vec<(String, Option<String>)> {
    let toks: Vec<&str> = args.split_whitespace().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let flag = toks[i].to_string();
        let val = toks.get(i + 1).filter(|t| !t.starts_with("--")).map(|t| t.to_string());
        if val.is_some() {
            i += 1;
        }
        out.push((flag, val));
        i += 1;
    }
    out
}

fn render_args(pairs: &[(String, Option<String>)]) -> String {
    pairs
        .iter()
        .map(|(f, v)| match v {
            Some(v) => format!("{f} {v}"),
            None => f.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_args(path: &Path) -> (String, Vec<(String, Option<String>)>) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let args = text
        .lines()
        .find_map(|l| l.strip_prefix(ARGS_KEY))
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .to_string();
    (text, parse_args(&args))
}

/// Current settings as `ui key → value` (defaults filled in), plus
/// `session_linger` (`seconds` or `forever`) and `pairing` (`on`/`off`).
pub fn read(path: &Path) -> BTreeMap<String, String> {
    let (_, pairs) = read_args(path);
    let get = |flag: &str| pairs.iter().find(|(f, _)| f == flag).map(|(_, v)| v.clone());
    let mut out = BTreeMap::new();
    for (key, flag, default) in VALUED {
        out.insert(
            key.to_string(),
            get(flag).flatten().unwrap_or_else(|| default.to_string()),
        );
    }
    let linger = if get("--session-linger-forever").is_some() {
        "forever".to_string()
    } else {
        get("--session-linger-secs").flatten().unwrap_or_else(|| "300".into())
    };
    out.insert("session_linger".into(), linger);
    out.insert(
        "pairing".into(),
        if get("--no-pairing").is_some() { "off" } else { "on" }.into(),
    );
    out
}

fn valid(key: &str, v: &str) -> bool {
    match key {
        "audio" => v == "none" || v == "pipewire",
        "bind" | "web_bind" => v == "off" || v.parse::<std::net::SocketAddr>().is_ok(),
        "session_linger" => v == "forever" || v.parse::<u32>().is_ok(),
        "pairing" => v == "on" || v == "off",
        _ => v.parse::<u32>().is_ok(),
    }
}

/// Apply `updates` (ui keys) to `host.env`, keeping every other line and flag.
pub fn write(path: &Path, updates: &BTreeMap<String, String>) -> Result<()> {
    for (k, v) in updates {
        if !valid(k, v) {
            bail!("invalid value for {k}: {v}");
        }
    }
    let (text, mut pairs) = read_args(path);
    let set = |pairs: &mut Vec<(String, Option<String>)>, flag: &str, val: Option<String>, present: bool| {
        let pos = pairs.iter().position(|(f, _)| f == flag);
        match (pos, present) {
            (Some(i), true) => pairs[i].1 = val,
            (None, true) => pairs.push((flag.to_string(), val)),
            (Some(i), false) => {
                pairs.remove(i);
            }
            (None, false) => {}
        }
    };
    for (key, flag, _) in VALUED {
        if let Some(v) = updates.get(*key) {
            set(&mut pairs, flag, Some(v.clone()), true);
        }
    }
    if let Some(v) = updates.get("session_linger") {
        if v == "forever" {
            set(&mut pairs, "--session-linger-secs", None, false);
            set(&mut pairs, "--session-linger-forever", None, true);
        } else {
            set(&mut pairs, "--session-linger-forever", None, false);
            set(&mut pairs, "--session-linger-secs", Some(v.clone()), true);
        }
    }
    if let Some(v) = updates.get("pairing") {
        set(&mut pairs, "--no-pairing", None, v == "off");
    }
    let line = format!("{ARGS_KEY}{}", render_args(&pairs));
    let mut replaced = false;
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            if l.starts_with(ARGS_KEY) {
                replaced = true;
                line.clone()
            } else {
                l.to_string()
            }
        })
        .collect();
    if !replaced {
        lines.push(line);
    }
    let tmp = path.with_extension("env.tmp");
    std::fs::write(&tmp, lines.join("\n") + "\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_keeps_unknown_flags_and_comments() {
        let d = std::env::temp_dir().join(format!("cw-hostenv-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("host.env");
        std::fs::write(&p, "# comment\nCELLWARP_HOST_ARGS=--capture headless --width 1280 --mock-gamepad --session-linger-secs 120\nRUST_LOG=info\n").unwrap();
        let v = read(&p);
        assert_eq!(v["width"], "1280");
        assert_eq!(v["session_linger"], "120");
        assert_eq!(v["pairing"], "on");
        assert_eq!(v["audio"], "none");
        let mut up = BTreeMap::new();
        up.insert("width".to_string(), "1600".to_string());
        up.insert("audio".to_string(), "pipewire".to_string());
        up.insert("session_linger".to_string(), "forever".to_string());
        up.insert("pairing".to_string(), "off".to_string());
        write(&p, &up).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("# comment\n"));
        assert!(text.contains("RUST_LOG=info"));
        assert!(text.contains("--capture headless"));
        assert!(text.contains("--mock-gamepad"));
        let v = read(&p);
        assert_eq!(v["width"], "1600");
        assert_eq!(v["audio"], "pipewire");
        assert_eq!(v["session_linger"], "forever");
        assert_eq!(v["pairing"], "off");
        up.clear();
        up.insert("width".into(), "abc".into());
        assert!(write(&p, &up).is_err());
        std::fs::remove_dir_all(&d).ok();
    }
}
