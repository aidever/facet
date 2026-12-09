#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.
"""Builds gecko/branding/ (Facet's icon and wordmark in the shapes of
Firefox's branding images, which scripts/rebrand.py puts in the browser).
Needs Pillow and fontTools. The committed files were made with:

    scripts/make-branding.py facet-manager/icons/icon.png DejaVuSans-Bold.ttf gecko/branding
"""
import base64, io, os, sys
from PIL import Image
from fontTools.ttLib import TTFont
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.boundsPen import BoundsPen

icon, font, out = sys.argv[1:4]
os.makedirs(out, exist_ok=True)
im = Image.open(icon).convert("RGBA")
im = im.crop(im.getbbox())  # the rounded square fills the image
def png(size, name):
    im.resize((size, size), Image.LANCZOS).save(os.path.join(out, name), optimize=True)
for s in (16, 32, 48, 64, 128):
    png(s, f"icon{s}.png")
png(64, "about-logo.png")
png(128, "about-logo@2x.png")
buf = io.BytesIO()
im.resize((512, 512), Image.LANCZOS).save(buf, "PNG", optimize=True)
with open(os.path.join(out, "about-logo.svg"), "w") as f:
    f.write('<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="512" height="512">'
            f'<image width="512" height="512" href="data:image/png;base64,{base64.b64encode(buf.getvalue()).decode()}"/></svg>\n')

# Wordmark: "Facet" as paths in a 290x80 box (the new tab page sizes
# it by width; at 290 the letters are as tall as Firefox's), centred, filled
# like Firefox's (context-fill).
f = TTFont(font)
gs, cmap, hmtx = f.getGlyphSet(), f.getBestCmap(), f["hmtx"]
text = "Facet"
x, glyphs = 0, []
for ch in text:
    g = cmap[ord(ch)]
    glyphs.append((g, x))
    x += hmtx[g][0]
bp = BoundsPen(gs)
for g, gx in glyphs:
    gs[g].draw(TransformPen(bp, (1, 0, 0, 1, gx, 0)))
x0, y0, x1, y1 = bp.bounds
fb = BoundsPen(gs)
gs[cmap[ord("F")]].draw(fb)
cap = fb.bounds[3]
scale = 64 / cap  # cap height 64 of 80, like Firefox's letters
w = (x1 - x0) * scale
dx = (290 - w) / 2 - x0 * scale
dy = 80 - (80 - 64) / 2  # baseline: capitals centred vertically
pen = SVGPathPen(gs)
for g, gx in glyphs:
    gs[g].draw(TransformPen(pen, (scale, 0, 0, -scale, dx + gx * scale, dy)))
d = pen.getCommands()
for name, fill in (("firefox-wordmark.svg", 'fill="context-fill light-dark(#20123a, #fbfbfe)"'),
                   ("about-wordmark.svg", 'fill="context-fill"')):
    with open(os.path.join(out, name), "w") as fh:
        fh.write(f'<svg xmlns="http://www.w3.org/2000/svg" {fill} viewBox="0 0 290 80"><path d="{d}"/></svg>\n')
print("ok", round(w), "wide")
