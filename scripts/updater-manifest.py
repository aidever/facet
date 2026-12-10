#!/usr/bin/env python3
"""latest.json for the manager's updater (tauri-plugin-updater), from the
release files and their .sig files:

    scripts/updater-manifest.py <dir> <version> <owner/repo> [notes.md] [--tag TAG] [--merge EXISTING_JSON]

Besides url and signature, each platform carries sha256 and size (the
updater ignores them; for people and other tools). Writes <dir>/latest.json.
Supports incremental merges when Linux, Windows, and macOS release independently.
"""
import argparse, datetime, hashlib, json, os, sys

p = argparse.ArgumentParser()
p.add_argument("dir")
p.add_argument("version")
p.add_argument("repo")
p.add_argument("notes", nargs="?", default="")
p.add_argument("--tag", default="")
p.add_argument("--merge", default="")
args = p.parse_args()

d, v, repo = args.dir, args.version, args.repo
tag = args.tag or f"v{v}"
notes = open(args.notes, encoding="utf-8").read().strip() if args.notes and os.path.exists(args.notes) else ""

platforms = {}
if args.merge and os.path.exists(args.merge):
    try:
        prev = json.load(open(args.merge, encoding="utf-8"))
        if prev.get("version") == v and isinstance(prev.get("platforms"), dict):
            platforms.update(prev["platforms"])
        if not notes and prev.get("notes"):
            notes = prev["notes"]
    except Exception as e:
        print(f"warning: could not merge {args.merge}: {e}", file=sys.stderr)

files = {
    "linux-x86_64": f"facet-manager-{v}-linux-x86_64.AppImage",
    "windows-x86_64": f"facet-manager-{v}-windows-x86_64-setup.exe",
    "darwin-aarch64": f"facet-manager-{v}-macos-universal.app.tar.gz",
    "darwin-x86_64": f"facet-manager-{v}-macos-universal.app.tar.gz",
}
added = 0
for plat, name in files.items():
    path, sig = os.path.join(d, name), os.path.join(d, name + ".sig")
    if not (os.path.exists(path) and os.path.exists(sig)):
        continue
    h = hashlib.sha256(open(path, "rb").read()).hexdigest()
    platforms[plat] = {
        "url": f"https://github.com/{repo}/releases/download/{tag}/{name}",
        "signature": open(sig, encoding="utf-8").read().strip(),
        "sha256": h,
        "size": os.path.getsize(path),
    }
    added += 1

if not platforms:
    print("no updater files (skipping latest.json)", file=sys.stderr)
    sys.exit(0)

out = {
    "version": v,
    "notes": notes,
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": platforms,
}
json.dump(out, open(os.path.join(d, "latest.json"), "w", encoding="utf-8"), ensure_ascii=False, indent=2)
print(json.dumps({"added": added, "platforms": {k: p["url"] for k, p in platforms.items()}}, indent=2))
