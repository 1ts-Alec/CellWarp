#!/usr/bin/env python3
"""Mirror CellWarp's game list (apps.toml) into Sunshine's apps.json.

CellWarp is the source of truth. Every CellWarp app gets a Sunshine entry with
the same name, launch command and cover (converted to PNG, which Sunshine
needs). Entries that exist only in Sunshine (Desktop, Steam Big Picture, ...)
are left alone. A Sunshine entry is "managed" once this script has written it,
or on first run when its name or launch command matches a CellWarp app; managed
entries whose app was removed from CellWarp are removed from Sunshine.

Sunshine reads apps.json at startup, so after a change Sunshine is restarted,
but only once no Sunshine stream is running (its global prep command keeps
`virtual-display` alive for the length of a stream).

Usage: sunshine-sync.py [--dry-run] [--no-restart]
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

HOME = Path.home()
CW_DIR = Path(os.environ.get("CELLWARP_DATA_DIR", HOME / ".config/cellwarp"))
CW_APPS = CW_DIR / "apps.toml"
STATE = CW_DIR / "sunshine-sync-state.json"
SUN_DIR = HOME / ".config/sunshine"
SUN_APPS = SUN_DIR / "apps.json"
SUN_COVERS = SUN_DIR / "covers"
SUN_UNIT = "app-dev.lizardbyte.app.Sunshine.service"
COVER_PREFIX = "cellwarp-"
COVER_MAX = (600, 800)  # Sunshine's recommended box art size
STREAM_MARKERS = ("^/bin/sh /home/[^ ]+/virtual-display ", "^krfb-virtualmonitor ")
IDLE_POLL_SECS = 30


def log(msg: str) -> None:
    print(f"sunshine-sync: {msg}", flush=True)


def norm_cmd(cmd: str) -> str:
    """Compare launch commands without a leading `/bin/sh `."""
    cmd = " ".join(cmd.split())
    return cmd[len("/bin/sh "):] if cmd.startswith("/bin/sh ") else cmd


def load_state() -> dict:
    try:
        return json.loads(STATE.read_text())
    except (OSError, ValueError):
        return {}


def save_state(state: dict, dry: bool) -> None:
    if not dry:
        atomic_write(STATE, json.dumps(state, indent=2) + "\n")


def atomic_write(path: Path, text: str) -> None:
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    try:
        with os.fdopen(fd, "w") as f:
            f.write(text)
        if path.exists():
            os.chmod(tmp, path.stat().st_mode & 0o777)
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def cover_png(app: dict, dry: bool) -> str | None:
    """Convert the app's cover to a PNG under Sunshine's covers dir."""
    cover = app.get("cover")
    if not cover:
        return None
    src = Path(cover)
    if not src.is_absolute():
        src = CW_DIR / src
    if not src.is_file():
        log(f"cover missing for {app['id']}: {src}")
        return None
    dst = SUN_COVERS / f"{COVER_PREFIX}{app['id']}.png"
    if dst.exists() and dst.stat().st_mtime >= src.stat().st_mtime:
        return str(dst)
    if dry:
        log(f"would convert cover {src.name} -> {dst.name}")
        return str(dst)
    from PIL import Image

    SUN_COVERS.mkdir(parents=True, exist_ok=True)
    with Image.open(src) as im:
        im = im.convert("RGBA" if im.mode in ("RGBA", "LA", "P") else "RGB")
        im.thumbnail(COVER_MAX)
        fd, tmp = tempfile.mkstemp(dir=SUN_COVERS, prefix=f".{dst.name}.", suffix=".png")
        os.close(fd)
        try:
            im.save(tmp, "PNG", optimize=True)
            os.replace(tmp, dst)
        except BaseException:
            Path(tmp).unlink(missing_ok=True)
            raise
    log(f"converted cover {src.name} -> {dst.name}")
    return str(dst)


def launch_cmd(app: dict) -> str:
    cmd = app["command"]
    if app.get("args"):
        cmd += " " + " ".join(app["args"])
    env = app.get("env") or {}
    if env:
        # Sunshine has no per-app environment; `env` carries it.
        cmd = "env " + " ".join(f"{k}={v}" for k, v in env.items()) + " " + cmd
    return cmd


def build(cw_apps: list[dict], sun: dict, managed: set[str], dry: bool) -> tuple[dict, set[str]]:
    existing = sun.get("apps", [])
    by_name = {e.get("name", "").casefold(): e for e in existing}
    by_cmd = {norm_cmd(e["cmd"]): e for e in existing if isinstance(e.get("cmd"), str)}

    out, used, new_managed = [], set(), set()
    for app in cw_apps:
        cmd = launch_cmd(app)
        prev = by_name.get(app["name"].casefold()) or by_cmd.get(norm_cmd(cmd))
        entry = dict(prev) if prev else {
            "auto-detach": True,
            "elevated": False,
            "exclude-global-prep-cmd": False,
            "exit-timeout": 5,
            "output": "",
            "wait-all": True,
        }
        if prev is not None:
            used.add(id(prev))
        entry["name"] = app["name"]
        entry["cmd"] = cmd
        entry.pop("detached", None)
        image = cover_png(app, dry)
        if image:
            entry["image-path"] = image
        out.append(entry)
        new_managed.add(app["name"].casefold())

    for e in existing:
        if id(e) in used:
            continue
        if e.get("name", "").casefold() in managed:
            log(f"removing {e.get('name')!r} (no longer a CellWarp app)")
            continue
        out.append(e)  # Sunshine-only entry: keep as is
    return {**sun, "apps": out}, new_managed


def stream_running() -> bool:
    for pattern in STREAM_MARKERS:
        if subprocess.run(["pgrep", "-f", pattern], capture_output=True).returncode == 0:
            return True
    return False


def sync(dry: bool) -> bool:
    """Write apps.json if it changed. Returns True when it changed."""
    with CW_APPS.open("rb") as f:
        cw_apps = tomllib.load(f).get("app", [])
    sun = json.loads(SUN_APPS.read_text())
    state = load_state()
    managed = set(state.get("managed", []))
    new, new_managed = build(cw_apps, sun, managed, dry)

    changed = new != sun
    names = [a["name"] for a in new["apps"]]
    if changed:
        before = {a.get("name") for a in sun.get("apps", [])}
        added = [n for n in names if n not in before]
        log(f"{'would write' if dry else 'writing'} {len(names)} apps"
            + (f"; new: {', '.join(added)}" if added else ""))
        if not dry:
            backup = SUN_APPS.with_name("apps.json.cellwarp-sync.bak")
            backup.write_text(SUN_APPS.read_text())
            atomic_write(SUN_APPS, json.dumps(new, indent=4) + "\n")
    else:
        log(f"Sunshine already matches CellWarp ({len(names)} apps)")
    state["managed"] = sorted(new_managed)
    if changed:
        state["restart_pending"] = True
    save_state(state, dry)
    return changed


def restart_when_idle(dry: bool) -> None:
    state = load_state()
    if not state.get("restart_pending"):
        return
    if dry:
        log("would restart Sunshine once no stream is running")
        return
    if subprocess.run(["systemctl", "--user", "is-active", "--quiet", SUN_UNIT]).returncode != 0:
        log("Sunshine isn't running; it will read the new list when it starts")
    else:
        waited = False
        while stream_running():
            if not waited:
                log("a Sunshine stream is running; restarting Sunshine after it ends")
                waited = True
            time.sleep(IDLE_POLL_SECS)
        if waited:
            sync(dry=False)  # pick up edits made while waiting
        subprocess.run(["systemctl", "--user", "restart", SUN_UNIT], check=True)
        log("restarted Sunshine")
    state = load_state()
    state["restart_pending"] = False
    save_state(state, dry=False)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--dry-run", action="store_true", help="show what would change, write nothing")
    ap.add_argument("--no-restart", action="store_true", help="don't restart Sunshine")
    args = ap.parse_args()
    if not SUN_APPS.exists():
        log(f"{SUN_APPS} not found; is Sunshine set up?")
        return 1
    sync(args.dry_run)
    if not args.no_restart:
        restart_when_idle(args.dry_run)
    return 0


if __name__ == "__main__":
    sys.exit(main())
