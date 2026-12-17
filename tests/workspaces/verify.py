"""Verify independently decoded snapshots against the three fixture windows."""
import json
import subprocess
import sys
from pathlib import Path

from PIL import Image

build, dump, report = map(lambda s: Path(s).resolve(), sys.argv[1:])
windows = json.loads(report.read_text())["video_luma"]
split = subprocess.check_output([build / "workspace-split", dump], text=True)
print(split)
metrics = {}
assert len(windows) == 3
for doc, y in windows.items():
    assert len(y) == 1
    channel = [81, 145, 41].index(y[0])
    name = doc + "-baseline"
    out = Path(name)
    subprocess.run(
        [build / "facet-replay", name + ".bin", out], check=True, timeout=15
    )
    with Image.open(out / "last.png") as im:
        bg = list(im.getpixel((500, 500)))
        assert bg[channel] == 223 and sum(bg) == 257
        assert im.getpixel((40, 236)) == (17, 238, 238)
        assert im.getpixel((201, 236)) == (238, 17, 238)
        video = list(im.getpixel((50, 328)))
        assert video[channel] > 220 and sum(video) < 285
        metrics["ABC"[channel]] = dict(doc=doc, background=bg, video=video)
assert sorted(metrics) == list("ABC")
Path("verification.json").write_text(
    json.dumps(dict(pixels=metrics, split=split.splitlines()), indent=2) + "\n"
)
