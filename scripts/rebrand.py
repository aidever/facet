#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.
"""Sets the name the browser shows in its own UI (error pages, settings,
dialogs) by rewriting the branding strings in browser/omni.ja, and the logo
and wordmark (new tab page, its tab icon, About) with --images.

    scripts/rebrand.py <browser dir> [--name "Facet"] [--images gecko/branding]

Only the visible brand changes; the program, profile and file names
stay, and web pages cannot read any of them (the user agent and the rest of
the fingerprint come from the profile). Running it again is harmless.
"""
import argparse
import os
import re
import sys
import tempfile
import zipfile

BRAND_FILES = re.compile(r"(^|/)branding/brand\.(ftl|dtd|properties)$")
# chrome://branding/content/, where the images live.
BRAND_IMAGES = "chrome/browser/content/branding/"


def rebrand(text: str, name: str) -> str:
    # Values only: Fluent `-brand-...-name = X`, DTD `<!ENTITY brand... "X">`,
    # properties `brand...=X` / `vendorShortName=X`.
    text = re.sub(r"^(-(?:brand|vendor)[\w-]*-name\s*=\s*).*$", lambda m: m.group(1) + name, text, flags=re.M)
    text = re.sub(r'(<!ENTITY\s+(?:brand|vendor)\w*Name\s+")[^"]*(")', lambda m: m.group(1) + name + m.group(2), text)
    text = re.sub(r"^((?:brand|vendor)\w*Name\s*=\s*).*$", lambda m: m.group(1) + name, text, flags=re.M)
    text = re.sub(r"^(syncBrandShortName\s*=\s*).*$", lambda m: m.group(1) + name + " Sync", text, flags=re.M)
    return text


def open_jar(path: str) -> zipfile.ZipFile:
    """Opens omni.ja, also in Mozilla's optimized layout (central directory
    at the start of the file, which zipfile otherwise takes for data
    prepended to the archive)."""
    real = zipfile._EndRecData

    def end_rec(fp):
        rec = real(fp)
        if rec:
            rec[zipfile._ECD_LOCATION] = rec[zipfile._ECD_OFFSET] + rec[zipfile._ECD_SIZE]
        return rec

    zipfile._EndRecData = end_rec
    try:
        z = zipfile.ZipFile(path)
    finally:
        zipfile._EndRecData = real
    # Its overlap check assumes the central directory follows the entries.
    for info in z.infolist():
        if hasattr(info, "_end_offset"):
            info._end_offset = None
    return z


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("browser", help="directory with the browser program")
    ap.add_argument("--name", default="Facet")
    ap.add_argument("--images", help="directory whose files replace the branding images of the same names")
    a = ap.parse_args()
    if not re.fullmatch(r"[\w .+-]{1,40}", a.name):
        sys.exit("rebrand: --name: letters, digits, spaces and . + - only")
    omni = os.path.join(a.browser, "browser", "omni.ja")
    if not os.path.isfile(omni):
        sys.exit(f"rebrand: {omni} not found")
    images = {}
    if a.images:
        for n in sorted(os.listdir(a.images)):
            with open(os.path.join(a.images, n), "rb") as f:
                images[BRAND_IMAGES + n] = f.read()
        if not images:
            sys.exit(f"rebrand: no images in {a.images}")
    changed = []
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(omni), suffix=".tmp")
    os.close(fd)
    try:
        with open_jar(omni) as src, zipfile.ZipFile(tmp, "w") as dst:
            for info in src.infolist():
                data = src.read(info)
                if BRAND_FILES.search(info.filename):
                    new = rebrand(data.decode("utf-8"), a.name).encode("utf-8")
                    if new != data:
                        changed.append(info.filename)
                        data = new
                elif info.filename in images:
                    new = images.pop(info.filename)
                    if new != data:
                        changed.append(info.filename)
                        data = new
                dst.writestr(info, data, compress_type=info.compress_type)
        if images:
            # The browser asks for names that changed: say so, don't guess.
            sys.exit("rebrand: the browser has no " + ", ".join(sorted(images)))
        if changed:
            st = os.stat(omni)
            os.chmod(tmp, st.st_mode & 0o7777)
            os.replace(tmp, omni)
        else:
            os.unlink(tmp)
    except BaseException:
        if os.path.exists(tmp):
            os.unlink(tmp)
        raise
    if changed:
        print(f"rebrand: {len(changed)} branding files -> {a.name}")
    else:
        print(f"rebrand: already {a.name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
