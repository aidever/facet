#!/usr/bin/env python3
"""Compares a rendered frame with expectations: size and the colours of a
few sampled pixels (with tolerance), without third-party modules."""
import json, struct, sys, zlib

def read_png(path):
    data = open(path, "rb").read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
    pos, idat, w = 8, b"", 0
    while pos < len(data):
        n, kind = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        if kind == b"IHDR":
            w, h, depth, ctype = struct.unpack(">IIBB", body[:10])
            assert depth == 8 and ctype == 2, "expected 8-bit RGB"
        elif kind == b"IDAT":
            idat += body
        pos += 12 + n
    raw, bpp, stride = zlib.decompress(idat), 3, w * 3
    rows, prev = [], bytearray(stride)
    for y in range(h):
        f, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride):
            a = line[i - bpp] if i >= bpp else 0
            b, c = prev[i], prev[i - bpp] if i >= bpp else 0
            if f == 1: line[i] = (line[i] + a) & 255
            elif f == 2: line[i] = (line[i] + b) & 255
            elif f == 3: line[i] = (line[i] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c; pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(bytes(line)); prev = line
    return w, h, rows

png, expect = sys.argv[1], json.load(open(sys.argv[2]))
w, h, rows = read_png(png)
errors = []
if [w, h] != expect["size"]:
    errors.append(f"size {w}x{h}, expected {expect['size']}")
else:
    for x, y, rgb in expect["pixels"]:
        got = list(rows[y][x * 3:x * 3 + 3])
        if max(abs(g - e) for g, e in zip(got, rgb)) > expect.get("tolerance", 24):
            errors.append(f"pixel {x},{y} is {got}, expected {rgb}")
    distinct = len({rows[y][x * 3:x * 3 + 3] for y in range(0, h, 7) for x in range(0, w, 7)})
    if distinct < expect.get("min_colors", 8):
        errors.append(f"only {distinct} distinct colours: blank frame?")
if errors:
    sys.exit(f"{png}: " + "; ".join(errors))
print(f"{png}: {w}x{h} OK")
