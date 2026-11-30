#!/usr/bin/env python3
"""Generate a CellWarp apps.toml from Steam's non-Steam game shortcuts.

Reads <steam>/userdata/<account>/config/shortcuts.vdf (binary VDF), keeps each
shortcut's own launch command (exe + launch options, e.g. Nexus's
`launch-game <id>`), copies its portrait grid cover (`<appid>p.*`) next to the
apps file, and writes one [[app]] per shortcut.

    python3 -I scripts/import-steam-shortcuts.py --out ~/.config/cellwarp/apps.toml
    python3 -I scripts/import-steam-shortcuts.py --list        # just show what would be imported

Nexus shortcuts get `pre_launch = "<repo>/scripts/close-desktop-nexus.sh"` so the
launch happens inside the stream instead of being handed to a desktop Nexus.
"""
import argparse
import glob
import os
import re
import shlex
import shutil
import struct
import sys

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
STEAM_ROOTS = ["~/.local/share/Steam", "~/.steam/steam"]


def parse_vdf(buf, i=0):
    out = {}
    while True:
        t = buf[i]
        i += 1
        if t == 0x08:
            return out, i
        j = buf.index(b"\0", i)
        key = buf[i:j].decode("utf-8", "replace")
        i = j + 1
        if t == 0x00:
            out[key], i = parse_vdf(buf, i)
        elif t == 0x01:
            j = buf.index(b"\0", i)
            out[key] = buf[i:j].decode("utf-8", "replace")
            i = j + 1
        elif t == 0x02:
            out[key] = struct.unpack_from("<I", buf, i)[0]
            i += 4
        else:
            raise ValueError(f"unsupported VDF type {t:#x} at byte {i}")


def find_shortcut_files():
    seen = set()
    for root in STEAM_ROOTS:
        for path in glob.glob(os.path.join(os.path.expanduser(root), "userdata", "*", "config", "shortcuts.vdf")):
            real = os.path.realpath(path)
            if real not in seen:
                seen.add(real)
                yield real


def slug(name, taken):
    base = re.sub(r"[^a-z0-9]+", "-", re.sub(r"['’]", "", name.lower())).strip("-")[:48] or "app"
    sid, n = base, 2
    while sid in taken:
        sid, n = f"{base}-{n}", n + 1
    taken.add(sid)
    return sid


def toml_str(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def command_of(sc):
    exe = shlex.split(sc.get("exe", ""))
    opts = shlex.split(sc.get("launchoptions", "") or "")
    tokens = exe + opts
    # Re-quote for LaunchSpec::parse (simple single/double quotes, no escapes).
    return " ".join(f"'{t}'" if '"' in t else (f'"{t}"' if (not t or re.search(r"\s|'", t)) else t) for t in tokens)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--shortcuts", help="shortcuts.vdf to read (default: the Steam account with the most shortcuts)")
    ap.add_argument("--out", default="~/.config/cellwarp/apps.toml")
    ap.add_argument("--only-nexus", action="store_true", default=True, help="import only Nexus launch-game shortcuts (default)")
    ap.add_argument("--all", dest="only_nexus", action="store_false", help="import every non-Steam shortcut")
    ap.add_argument("--list", action="store_true", help="print the shortcuts and exit")
    ap.add_argument("--force", action="store_true", help="overwrite an existing apps file")
    args = ap.parse_args()

    files = [args.shortcuts] if args.shortcuts else list(find_shortcut_files())
    parsed = []
    for f in files:
        root, _ = parse_vdf(open(f, "rb").read())
        parsed.append((f, list(root.get("shortcuts", {}).values())))
    if not parsed:
        sys.exit("no shortcuts.vdf found")
    path, shortcuts = max(parsed, key=lambda p: len(p[1]))
    grid = os.path.join(os.path.dirname(path), "grid")

    entries, taken = [], set()
    for raw in shortcuts:
        sc = {k.lower(): v for k, v in raw.items()}
        cmd = command_of(sc)
        is_nexus = "xodus-nexus" in cmd and "launch-game" in cmd
        if args.only_nexus and not is_nexus:
            continue
        covers = sorted(glob.glob(os.path.join(grid, f"{sc.get('appid', 0)}p.*")))
        entries.append({
            "id": slug(sc.get("appname", "app"), taken),
            "name": sc.get("appname", "App").replace("™", "").replace("®", "").strip(),
            "command": cmd,
            "cover_src": covers[0] if covers else None,
            "nexus": is_nexus,
        })

    if args.list:
        print(f"{path}: {len(entries)} shortcuts")
        for e in entries:
            print(f"  {e['id']:40} {e['name']}  cover={'yes' if e['cover_src'] else 'no'}")
        return

    out = os.path.expanduser(args.out)
    if os.path.exists(out) and not args.force:
        sys.exit(f"{out} exists; pass --force to overwrite")
    out_dir = os.path.dirname(out)
    cover_dir = os.path.join(out_dir, "covers")
    os.makedirs(cover_dir, mode=0o700, exist_ok=True)

    lines = [
        "# CellWarp app catalog — generated from Steam's non-Steam shortcuts by",
        "# scripts/import-steam-shortcuts.py; safe to hand-edit (the host re-reads it",
        "# automatically when it changes). See docs/host-daemon.md §3.",
        "",
    ]
    for e in entries:
        cover_rel = None
        if e["cover_src"]:
            head = open(e["cover_src"], "rb").read(12)
            ext = "jpg" if head[:3] == b"\xff\xd8\xff" else "png" if head[:8] == b"\x89PNG\r\n\x1a\n" else "webp" if head[8:12] == b"WEBP" else None
            if ext:
                cover_rel = f"covers/{e['id']}.{ext}"
                shutil.copyfile(e["cover_src"], os.path.join(out_dir, cover_rel))
        lines.append("[[app]]")
        lines.append(f"id = {toml_str(e['id'])}")
        lines.append(f"name = {toml_str(e['name'])}")
        lines.append(f"command = {toml_str(e['command'])}")
        if cover_rel:
            lines.append(f"cover = {toml_str(cover_rel)}")
        if e["nexus"]:
            lines.append(f"pre_launch = {toml_str(os.path.join(REPO, 'scripts', 'close-desktop-nexus.sh'))}")
        lines.append("")
    with open(out, "w") as f:
        f.write("\n".join(lines))
    os.chmod(out, 0o600)
    print(f"wrote {len(entries)} apps to {out} ({sum(1 for e in entries if e['cover_src'])} covers in {cover_dir})")


if __name__ == "__main__":
    main()
