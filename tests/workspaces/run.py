"""Run in a private disposable directory with the Facet Linux release extracted."""

import base64, json, os, secrets, socket, subprocess, threading, time, sys, tempfile
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

root = Path(__file__).resolve().parent
colors = dict(A="#df1111", B="#11df11", C="#1111df")


class Page(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        key = self.path[-1]
        if self.path.startswith("/clip"):
            body = Path("clip" + key + ".webm").read_bytes()
            mime = "video/webm"
        elif self.path.startswith("/frame"):
            body = b'<body style="background:#ee11ee">'
            mime = "text/html"
        elif self.path.startswith("/dl"):
            body = b"test fixture" * 500
            mime = "application/octet-stream"
        elif key in colors:
            body = f"""<!doctype html><title>{key}</title>
<style>body{{background:{colors[key]};height:2200px;margin:0}}
input,button,video,iframe,canvas{{position:absolute;width:120px;height:60px;top:20px;left:20px}}
button{{left:180px}}canvas{{top:120px}}iframe{{left:180px;top:120px}}video{{top:220px}}</style>
<a style="position:absolute;top:20px;left:330px;width:80px;height:50px" download="note{key}.txt" href="/dl{key}">download</a><input><button onclick="this.textContent=Number(this.textContent)+1">0</button><output hidden></output>
<input type=file style="left:460px;width:240px"><canvas width=120 height=60></canvas><iframe src="http://localhost:{self.server.server_port}/frame{key}"></iframe>
<video src=/clip{key} autoplay muted loop></video>
<script>let ctx=document.querySelector('canvas').getContext('2d');
ctx.fillStyle='#11eeee';ctx.fillRect(0,0,120,60);
for(let t of ['input','keydown','click','focus','blur','wheel'])addEventListener(t,e=>{{
document.querySelector('output').textContent+=t+':'+(e.key||'')+',';
}},true);</script>""".encode()
            mime = "text/html"
        else:
            return self.send_error(404)
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


server = ThreadingHTTPServer(("127.0.0.1", 0), Page)
threading.Thread(target=server.serve_forever, daemon=True).start()
base = f"http://127.0.0.1:{server.server_port}/"
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
token = secrets.token_hex(24)
cfg = Path("browser/camoufox.cfg")
old = Path("original.cfg").read_text().split("// NVR REMOTE INPUT")[0]
src = Path("nvr-input.cfg.js").read_text()
for oldpart, newpart in [
    (
        "onDownloadAdded(d) {",
        'onDownloadAdded(d) {send({t:"source",url:d.source.url,bc:d.source.browsingContextId,owner:([...lab].find(([,w])=>w.gBrowser.selectedBrowser.browsingContext.id===d.source.browsingContextId)||[])[0]});',
    ),
    (
        "const p = e.originalTarget;",
        'const p = e.originalTarget; send({t:"popup-lab",kind:e.type,name:p.id,owner:which(win.gBrowser.selectedBrowser),target:which(p.ownerDocument.defaultView.gBrowser.selectedBrowser)});',
    ),
    ('this.title = title || "";', 'this.labId=bc?.top?.id; this.title=title||"";'),
    ('t: "pick",', 't:"pick", bc:this.labId,'),
    ("mergeWindow(win);", "/* independent windows */"),
    ("handle(JSON.parse(line));", "labCall(JSON.parse(line));"),
    (
        "  const clients = new Set();",
        "  const clients = new Set();\n" + (root / "probe.js").read_text(),
    ),
]:
    assert src.count(oldpart) == 1, oldpart
    src = src.replace(oldpart, newpart)
cfg.write_text(old + src)
prof = tempfile.TemporaryDirectory(dir=".")
p = Path(prof.name).resolve()
(p / "user.js").write_text(
    'user_pref("browser.shell.checkDefaultBrowser",false);\nuser_pref("media.autoplay.default",0);\n'
)
(p / "user.js").open("a").write(
    'user_pref("browser.download.dir",'
    + json.dumps(str(p))
    + ');\nuser_pref("browser.download.folderList",2);\nuser_pref("browser.download.alwaysOpenPanel",false);\n'
)
env = dict(
    os.environ,
    XDG_RUNTIME_DIR=str(p),
    MOZ_NVR_INPUT_PORT=str(port),
    MOZ_NVR_INPUT_TOKEN=token,
    MOZ_HEADLESS_WIDTH="1000",
    MOZ_HEADLESS_HEIGHT="800",
    MOZ_CRASHREPORTER_DISABLE="1",
    MOZ_NVR_DUMP_DIR=str(p),
    MOZ_FACET_CANVAS_SEED=secrets.token_hex(16),
)
if "--no-stream" in sys.argv:
    env.pop("MOZ_NVR_DUMP_DIR")
proc = subprocess.Popen(
    [
        "browser/camoufox-bin",
        "--headless",
        "--no-remote",
        "-profile",
        str(p),
        base + "A",
    ],
    env=env,
    stdout=open("browser.log", "w"),
    stderr=subprocess.STDOUT,
    start_new_session=True,
)
seq = 0
picks = []
events = open("events.jsonl", "w")


def call(ws, op, **args):
    global seq
    seq += 1
    sock.sendall((json.dumps(dict(ws=ws, op=op, id=seq, **args)) + "\n").encode())
    png = ""
    while True:
        line = reader.readline()
        if not line:
            raise RuntimeError("disconnected")
        d = json.loads(line)
        if d["t"] == "pick":
            picks.append(d)
        if d["t"] == "part":
            png += d["p"]
            continue
        print(json.dumps(d), file=events, flush=True)
        if d["t"] not in ("lab", "report") or d.get("id") != seq:
            continue
        if "error" in d:
            raise RuntimeError(d)
        if png:
            Path(f"{ws}.png").write_bytes(base64.b64decode(png))
        return d


def inp(ws, t, **args):
    return call(ws, "input", data=dict(t=t, **args))


from PIL import Image, ImageColor
import collections, struct

result = {}


def snap(k, changed=False):
    t = time.monotonic()
    meta = call(k, "shot")
    latency = round((time.monotonic() - t) * 1000, 2)
    with Image.open(k + ".png") as im:
        rgb = lambda x, y: im.getpixel((x, y))[:3]
        assert rgb(480, 310) == ImageColor.getrgb("#ccddaa" if changed else colors[k])
        assert rgb(45, 155) == (17, 238, 238)
        assert rgb(205, 150) == (238, 17, 238)
        v = rgb(40, 245)
        assert v["ABC".index(k)] > 220 and sum(v) < 285, v
    return latency


def read_all():
    rows = [call(k, "read") for k in colors]
    assert all(d["owner"] == d["page"] == k for d, k in zip(rows, colors))
    return rows


def record():
    for x in p.glob("nvr*.bin"):
        docs = collections.defaultdict(set)
        counts = collections.Counter()
        with x.open("rb") as f:
            assert f.read(8) == b"WRNVR\0\0\x03"
            end = x.stat().st_size
            if "--dump" in sys.argv:
                with open("session.bin", "wb") as out:
                    out.write(b"WRNVR\0\0\x03")
                    out.write(f.read(end - 8))
                f.seek(8)
            while f.tell() + 4 <= end:
                (n,) = struct.unpack("<I", f.read(4))
                if f.tell() + (n & 0x3FFFFFFF) > end:
                    break
                dat = f.read(n & 0x3FFFFFFF)
                if n >> 31 and dat[16] == 0:
                    docs[doc].add(dat[28])
                if n >> 30:
                    counts["video" if n >> 31 else "input"] += 1
                else:
                    doc = "%d.%d" % struct.unpack_from("<II", dat, 16)
                    counts[doc] += 1
        result["records"] = counts
        result["video_luma"] = {k: sorted(v) for k, v in docs.items()}


def run():
    time.sleep(1.5)
    call("A", "init")
    for ws in "BC":
        call(ws, "new")
        inp(ws, "nav", url=base + ws)
    time.sleep(2)
    for k in colors:
        call(k, "watch")
    result["contexts"] = {k: call(k, "status")["bc"] for k in colors}
    assert len(set(result["contexts"].values())) == 3
    read_all()
    samples = []
    for _ in range(10):
        for k in colors:
            samples.append(snap(k))
    result["snapshot"] = {
        "n": len(samples),
        "p50_ms": sorted(samples)[14],
        "p95_ms": sorted(samples)[28],
    }
    call("A", "read", action="paint", text="#ccddaa")
    time.sleep(0.35)
    snap("A", True)
    call("A", "read", action="paint", text=colors["A"])
    time.sleep(0.35)
    snap("A")
    result["resnapshot"] = True
    # Test a visible user's edit field while working in two untouched windows.
    call("C", "click", x=40, y=40)
    time.sleep(0.2)
    for k in colors:
        call(k, "read", action="reset")
    for k in "AB":
        call(k, "read", action="focus")
        call(k, "read", action="tip", text=k + "中文")
        call(k, "read", action="hit")
        call(k, "read", action="scroll", y=400 if k == "A" else 200)
    time.sleep(0.2)
    rows = read_all()
    result["cold"] = [
        [d["field"], d["active"], d["events"], d["clicked"], d["y"]] for d in rows
    ]
    for k in colors:
        call(k, "read", action="scroll", y=0)
        call(k, "read", action="reset")
    time.sleep(0.2)
    for ws in colors:
        call(ws, "click", x=205, y=40)
    for ws in colors:
        call(ws, "click", x=40, y=40)
    time.sleep(0.3)
    for ws in colors:
        inp(ws, "text", s=ws + "中文")
    time.sleep(0.3)
    rows = read_all()
    result["parent_fields"] = [d["field"] for d in rows]
    result["parent_buttons"] = [d["clicked"] for d in rows]
    for mode in ["tip", "key", "semantic", "mouse"]:
        for ws in colors:
            call(ws, "read", action="reset")
        for ws in colors:
            call(
                ws,
                "read",
                action=mode,
                text=ws.lower() if mode == "key" else ws + "中文",
            )
        time.sleep(0.12)
        rows = read_all()
        result[mode] = [
            [d["field"], d["clicked"], d["active"], d["events"].count("blur:")]
            for d in rows
        ]
    for ws in colors:
        call(ws, "click", x=40, y=40)
    time.sleep(0.3)
    iterations = 10000 if "--stress" in sys.argv else 120
    print("starting interleaved input", iterations)
    for i in range(iterations):
        if i % 30 == 0:
            for k in colors:
                call(k, "read", action="reset")
            expected = dict.fromkeys(colors, "")
        k = "ABC"[i % 3]
        mode = ["tip", "key", "semantic"][i // 3 % 3]
        value = k.lower() if mode == "key" else k + "中"
        expected[k] += value
        d = call(k, "read", action=mode, text=value)
        assert (
            d["field"] == expected[k]
            and d["owner"] == k
            and d["page"] == k
            and "blur:" not in d["events"]
        ), (i, d)
        if i % 30 == 29 or i == iterations - 1:
            for k, d in zip(colors, read_all()):
                assert (
                    d["field"] == expected[k]
                    and d["active"] == (k == "C")
                    and "blur:" not in d["events"]
                ), (i, d)
    result["interleaved"] = iterations
    for ws in colors:
        call(ws, "menu")
        time.sleep(0.28)
        call(ws, "menu", close=True)
        time.sleep(0.15)
    for ws in colors:
        n = len(picks)
        call(ws, "click", x=490, y=43)
        for _ in range(10):
            time.sleep(0.05)
            call(ws, "status")
            if len(picks) > n:
                inp(ws, "picked", id=picks[-1]["id"], paths=[])
                break
    result["picker_contexts"] = [d.get("bc") for d in picks]
    for ws in colors:
        call(ws, "click", x=360, y=45)
        time.sleep(0.55)
    for i in range(25):
        time.sleep(0.15)
        call("C", "status")
        msgs = [
            json.loads(x)
            for x in Path("events.jsonl").read_text().splitlines()
            if '"t": "source"' in x or '"t": "popup-lab"' in x
        ]
        downloads = [(d["url"][-1], d.get("owner")) for d in msgs if d["t"] == "source"]
        if len(downloads) >= 3:
            break
    result["download_source"] = downloads
    result["popups"] = sorted(
        set(
            (d["owner"], d["target"])
            for d in msgs
            if d["t"] == "popup-lab" and d["name"] == "contentAreaContextMenu"
        )
    )
    record()
    print(json.dumps(result, ensure_ascii=False))
    Path("results.json").write_text(
        json.dumps(result, indent=2, ensure_ascii=False) + "\n"
    )


try:
    for _ in range(150):
        if proc.poll() is not None:
            raise RuntimeError("see browser.log")
        try:
            sock = socket.create_connection(("127.0.0.1", port), timeout=8)
            break
        except OSError:
            time.sleep(0.1)
    else:
        raise RuntimeError("no connection")
    sock.sendall((token + "\n").encode())
    reader = sock.makefile("rb")
    run()
finally:
    import signal

    if proc.poll() is None:
        os.killpg(proc.pid, signal.SIGTERM)
        proc.wait(10)
    server.shutdown()
    cfg.write_bytes(Path("original.cfg").read_bytes())
