#!/usr/bin/env python3
"""latest.json for the manager's updater (tauri-plugin-updater), from the
release files and their .sig files:

    scripts/updater-manifest.py <dir> <version> <owner/repo> [notes.md]

Besides url and signature, each platform carries sha256 and size (the
updater ignores them; for people and other tools). Writes <dir>/latest.json.
"""
import hashlib, json, os, sys, datetime

d, v, repo = sys.argv[1], sys.argv[2], sys.argv[3]
notes = open(sys.argv[4], encoding="utf-8").read().strip() if len(sys.argv) > 4 and os.path.exists(sys.argv[4]) else ""
files = {
    "linux-x86_64": f"facet-manager-{v}-linux-x86_64.AppImage",
    "windows-x86_64": f"facet-manager-{v}-windows-x86_64-setup.exe",
    "darwin-aarch64": f"facet-manager-{v}-macos-universal.app.tar.gz",
    "darwin-x86_64": f"facet-manager-{v}-macos-universal.app.tar.gz",
}
platforms = {}
for plat, name in files.items():
    path, sig = os.path.join(d, name), os.path.join(d, name + ".sig")
    if not (os.path.exists(path) and os.path.exists(sig)):
        print(f"skipping {plat}: {name} or its .sig is missing", file=sys.stderr)
        continue
    h = hashlib.sha256(open(path, "rb").read()).hexdigest()
    platforms[plat] = {
        "url": f"https://github.com/{repo}/releases/download/v{v}/{name}",
        "signature": open(sig).read().strip(),
        "sha256": h,
        "size": os.path.getsize(path),
    }
if not platforms:
    sys.exit("no updater files (is TAURI_SIGNING_PRIVATE_KEY set?)")
out = {
    "version": v,
    "notes": notes,
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": platforms,
}
json.dump(out, open(os.path.join(d, "latest.json"), "w"), ensure_ascii=False, indent=2)
print(json.dumps({k: p["url"] for k, p in platforms.items()}, indent=2))
