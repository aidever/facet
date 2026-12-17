"""End-to-end dedicated runtime test with an instrumented disposable browser install."""

import base64
import json, os, secrets, socket, ssl, subprocess, sys, tempfile, threading, time
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


payload=bytes(range(256))*301

class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/download.bin":
            self.send_response(200)
            self.send_header("Content-Disposition", 'attachment; filename="proof.bin"')
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        color = "red" if self.path == "/A" else "blue"
        data = f"""<!doctype html><meta charset=utf-8><title>{self.path}</title>
        <body style="background:{color};height:2000px">
        <label>Message<input></label><button onclick="document.title=document.querySelector('input').value">Save</button>
        <button onclick="setTimeout(()=>document.body.setAttribute('data-changed',Date.now()),500)">Change later</button>
        <button onclick="location.href='http://localhost:{self.server.server_port}/foreign'">Leave site</button>
        <input type=password hidden>
        <x-secret></x-secret>
        <script>
        const host=document.querySelector('x-secret');
        host.attachShadow({{mode:'closed'}}).innerHTML='<input type=password value="secret">';
        </script>""".encode()
        if self.path == "/power":
            from power import PROBE
            data = PROBE
        if self.path == "/files":
            data=b"""<!doctype html><title>Files</title>
            <input type=file aria-label="Attach" onchange="this.files[0].arrayBuffer().then(x=>document.title=this.files[0].name+':'+x.byteLength+':'+new Uint8Array(x)[33001])">
            <a href="/download.bin">Download proof</a>"""
        if self.path == "/Restored":
            data=data.replace(b"Message<input>",b'Message<input id="draft">')
        if self.path == "/B":
            data = data.replace(b"<input type=password hidden>", b"")
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(port, state):
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE  # local ephemeral test server
    for _ in range(100):
        try:
            sock = socket.create_connection(("127.0.0.1", port), timeout=20)
            break
        except OSError:
            time.sleep(0.1)
    else:
        raise RuntimeError("no listener")
    tls = ctx.wrap_socket(sock, server_hostname="localhost")
    reader = tls.makefile("rb")

    def send(v):
        tls.sendall((json.dumps(v) + "\n").encode())

    send(dict(role="control", token=(state / "token").read_text().strip()))

    def rpc(op, **args):
        send(dict(t="workspace", id=1, profile="default", body=dict(op=op, **args)))
        return json.loads(reader.readline())

    for _ in range(60):
        r = rpc("list")
        if r.get("ok"):
            break
        time.sleep(0.15)
    assert r.get("spaces") == [], r
    limits=rpc("list",limits={"spaces":999,"tabs":999})["limits"]
    assert limits["spaces"] <= 4 and limits["tabs"] <= 12, limits
    time.sleep(1.5)
    spaces = []
    for k in "AB":
        r = rpc("create", url=origin + "/" + k)
        assert r.get("ok"), r
        spaces.append(dict(ws=r["ws"], epoch=r["epoch"]))
    time.sleep(1)
    for k, space in zip("AB", spaces):
        r = rpc("observe", **space)
        assert r.get("ok"), str(r)[:120]
        assert r["title"] == "/" + k
        assert "png" not in r, "Human viewing must use the continuous workspace stream"
    a, b = spaces
    if os.getenv("FACET_TEST_PROFILES"):
        from power import profiles
        return profiles(send,reader,rpc,origin,spaces)
    if os.getenv("FACET_TEST_PRESSURE"):
        from power import pressure
        return pressure(rpc, origin, spaces)
    if os.getenv("FACET_TEST_POWER"):
        from power import exercise
        return exercise(rpc, origin, spaces)
    if os.getenv("FACET_TEST_PARALLEL"):
        from parallel import exercise
        return exercise(ctx, port, state, origin, rpc, spaces)
    if os.getenv("FACET_TEST_FILES"):
        f=rpc("create",url=origin+"/files")
        scope=dict(ws=f["ws"],epoch=f["epoch"])
        time.sleep(.8)
        view=rpc("observe",**scope)
        ref=next(n["ref"] for n in view["nodes"] if n["role"]=="file")
        uid=rpc("upload_begin",**scope,rev=view["rev"],ref=ref,name="sample.bin",size=len(payload))["transfer"]
        assert not rpc("upload_chunk",**a,id=uid,offset=0,data="YQ==").get("ok")
        assert not rpc("upload_chunk",**scope,id=uid,offset=1,data="YQ==").get("ok")
        for i in range(0,len(payload),32768):
            part=payload[i:i+32768]
            res=rpc("upload_chunk",**scope,id=uid,offset=i,data=base64.b64encode(part).decode())
            assert res.get("offset")==i+len(part),res
        result=rpc("upload_commit",**scope,id=uid)
        assert result.get("execution")=="applied",result
        time.sleep(.3)
        view=rpc("observe",**scope)
        assert view["title"]==f"sample.bin:{len(payload)}:{payload[33001]}",view["title"]
        link=next(n["ref"] for n in view["nodes"] if n["role"]=="link")
        assert rpc("act",**scope,rev=view["rev"],kind="click",ref=link)["execution"]=="applied"
        for _ in range(40):
            d=rpc("observe",**scope).get("download")
            if d:break
            time.sleep(.2)
        assert d, "missing workspace download"
        assert not rpc("download_read",**a,id=d["id"],offset=0).get("ok")
        data=b"".join(base64.b64decode(rpc("download_read",**scope,id=d["id"],offset=i)["data"]) for i in range(0,d["size"],32768))
        assert data==payload
        view=rpc("observe",**scope)
        begin=dict(rev=view["rev"],ref=ref,name="proof.bin")
        assert not rpc("upload_begin",**scope,**begin,size=8*1024*1024+1).get("ok")
        first=rpc("upload_begin",**scope,**begin,size=0)["transfer"]
        view=rpc("observe",**scope)
        assert rpc("upload_commit",**scope,id=first).get("error")=="STALE_VIEW"
        view=rpc("observe",**scope)
        second=rpc("upload_begin",**scope,rev=view["rev"],ref=ref,name="probe.bin",size=0)["transfer"]
        assigned=rpc("assign",**scope,key="test-files",origin=origin)
        scope["epoch"]=assigned["epoch"]
        assert not rpc("download_read",**scope,id=d["id"],offset=0).get("ok")
        scope["epoch"]=rpc("takeover",**scope)["epoch"]
        assert not rpc("upload_commit",**scope,id=second).get("ok")
        assert not rpc("download_read",**scope,id=d["id"],offset=0).get("ok")
        assert rpc("close",**scope)["closed"]
        print("PASS file upload, download, workspace isolation and chunk ordering",flush=True)
        return
    human = rpc("observe", **a)
    bounds = next(n["bounds"] for n in human["nodes"] if n["name"] == "Save")
    x, y, w, h = bounds
    assert (
        rpc("act", **a, rev=human["rev"], kind="pointer", x=x + w / 2, y=y + h / 2)[
            "execution"
        ]
        == "applied"
    )
    secret = secrets.token_hex(24)
    r = rpc("assign", **a, key=secret, origin=origin)
    assert r["owner"] == "agent"
    cap = dict(ws=a["ws"], agent=secret, epoch=r["epoch"])
    snap = rpc("observe", **cap, image=True)
    assert snap["restricted"] and "png" not in snap
    assert rpc("observe", **{**cap, "ws": b["ws"]})["error"] == "CONTROL_LOST"
    for kind, role in [("fill", "textbox"), ("click", "button")]:
        rev = snap["rev"]
        ref = next(n["ref"] for n in snap["nodes"] if n["role"] == role)
        req = dict(**cap, rev=rev, kind=kind, ref=ref, text="你好 Facet")
        assert rpc("act", **req).get("execution") == "applied"
        assert rpc("act", **req)["error"] == "STALE_VIEW"
        snap = rpc("observe", **cap)
    assert snap["title"] == "你好 Facet", snap["title"]
    assert rpc("observe", **b)["title"] == "/B"
    r = rpc("takeover", ws=a["ws"], epoch=cap["epoch"])
    assert r["owner"] == "human"
    assert rpc("release", **{**cap, "epoch": r["epoch"]})["error"] == "CONTROL_LOST"
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="scroll", dy=100)["error"]
        == "CONTROL_LOST"
    )
    r = rpc("resume", ws=a["ws"], epoch=r["epoch"])
    assert r["owner"] == "agent"
    cap["epoch"] = r["epoch"]
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="scroll", dy=100)["error"]
        == "STALE_VIEW"
    )
    snap = rpc("observe", **cap)
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="tab_open", url=origin + "/tab")[
            "execution"
        ]
        == "applied"
    )
    time.sleep(0.3)
    snap = rpc("observe", **cap)
    assert len(snap["tabs"]) == 2 and snap["title"] == "/tab", snap
    other = next(t["id"] for t in snap["tabs"] if not t["active"])
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="tab_select", tab=other)["execution"]
        == "applied"
    )
    snap = rpc("observe", **cap)
    assert snap["title"] == "你好 Facet"
    assert (
        rpc(
            "act",
            **cap,
            rev=snap["rev"],
            kind="tab_open",
            url=origin.replace("127.0.0.1", "localhost") + "/foreign",
        )["error"]
        == "SCOPE_BLOCKED"
    )
    snap = rpc("observe", **cap)
    other = next(t["id"] for t in snap["tabs"] if not t["active"])
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="tab_close", tab=other)["execution"]
        == "applied"
    )
    snap = rpc("observe", **cap)
    assert len(snap["tabs"]) == 1
    delayed = next(n["ref"] for n in snap["nodes"] if n["name"] == "Change later")
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="click", ref=delayed)["execution"]
        == "applied"
    )
    snap = rpc("observe", **cap)
    time.sleep(0.7)
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="scroll", dy=100)["error"]
        == "STALE_VIEW"
    )
    snap = rpc("observe", **cap)
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="tab_open", url=origin + "/Recovery")[
            "execution"
        ]
        == "applied"
    )
    time.sleep(0.3)
    snap = rpc("observe", **cap)
    safe = next(t["id"] for t in snap["tabs"] if not t["active"])
    leave = next(n["ref"] for n in snap["nodes"] if n["name"] == "Leave site")
    assert (
        rpc("act", **cap, rev=snap["rev"], kind="click", ref=leave)["execution"]
        == "applied"
    )
    time.sleep(0.4)
    assert rpc("observe", **cap)["error"] == "SCOPE_BLOCKED"
    assert rpc("act", **cap, kind="tab_select", tab=safe)["execution"] == "applied"
    assert rpc("observe", **cap)["ok"]
    r = rpc("release", **cap)
    assert r["owner"] == "human" and not r["has_agent"]
    assert rpc("close", ws=a["ws"], epoch=r["epoch"])["closed"]
    # B contains only a password inside a closed shadow root.
    r = rpc("assign", **b, key=secret, origin=origin)
    protected = rpc("observe", ws=b["ws"], agent=secret, epoch=r["epoch"], image=True)
    assert protected["restricted"] and "png" not in protected
    r = rpc("revoke", ws=b["ws"], epoch=r["epoch"])
    assert rpc("close", ws=b["ws"], epoch=r["epoch"])["closed"]
    assert rpc("list")["spaces"] == []
    saved = rpc("create", url=origin + "/Restored")
    time.sleep(0.6)
    grant = rpc(
        "assign", ws=saved["ws"], epoch=saved["epoch"], key=secret, origin=origin
    )
    if os.getenv("FACET_TEST_CRASH"):
        cap=dict(ws=saved["ws"],agent=secret,epoch=grant["epoch"])
        view=rpc("observe",**cap)
        field=next(n["ref"] for n in view["nodes"] if n["role"]=="textbox")
        assert rpc("act",**cap,kind="fill",rev=view["rev"],ref=field,text="Draft 42")["execution"]=="applied"
        # Only terminate the child of this test server, after a fresh session checkpoint.
        import signal
        checkpoint=state/"profile"/"sessionstore-backups"/"recovery.jsonlz4"
        start=time.time()
        import ctypes
        decode=ctypes.CDLL("liblz4.so.1").LZ4_decompress_safe
        last=0
        for _ in range(360):
            if checkpoint.exists() and checkpoint.stat().st_mtime>max(start,last):
                last=checkpoint.stat().st_mtime
                encoded=checkpoint.read_bytes()
                assert encoded[:8]==b"mozLz40\0"
                size=int.from_bytes(encoded[8:12],"little")
                assert 0<size<32*1024*1024
                buf=ctypes.create_string_buffer(size)
                assert decode(encoded[12:],buf,len(encoded)-12,size)==size
                windows=json.loads(buf.raw)["windows"]
                print("checkpoint windows",len(windows),flush=True)
                if any(w.get("extData",{}).get("facet.previousWorkspace")==saved["ws"]
                       and "/Restored" in json.dumps(w["tabs"]) and "Draft 42" in json.dumps(w["tabs"]) for w in windows):break
            time.sleep(.2)
        else:raise AssertionError("missing Firefox recovery checkpoint")
        children=Path(f"/proc/{proc.pid}/task").glob("*/children")
        pids={int(pid) for child in children for pid in child.read_text().split()}
        browsers=[pid for pid in pids if str(state/"profile").encode() in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")]
        assert len(browsers)==1,browsers
        print("Checkpoint delay seconds",round(time.time()-start,2),flush=True)
        assert secret.encode() not in buf.raw
        os.kill(browsers[0], signal.SIGKILL)
        print("Terminated isolated test browser after SessionStore checkpoint",flush=True)
    else:
        send(dict(t="restart", id=1, profile="default"))
        assert json.loads(reader.readline())["ok"]
    restored = None
    seen = []
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        listed = rpc("list")
        if listed.get("ok"):
            for item in listed["spaces"]:
                if item["ws"] == saved["ws"] or item["origin"] != origin:
                    continue
                observed = rpc("observe", ws=item["ws"], epoch=item["epoch"])
                seen.append(
                    (observed.get("title"), observed.get("error"), observed.get("url"))
                )
                if len(seen) % 5 == 0:
                    print("restore observation", seen[-1], flush=True)
                if observed.get("title") == "/Restored":
                    restored = item
                    break
            if restored:
                break
        time.sleep(0.1)
    assert restored, (listed, seen[-6:])
    assert restored.get("restored_from")==saved["ws"], (restored,saved)
    assert restored["owner"] == "human" and not restored["has_agent"]
    if os.getenv("FACET_TEST_CRASH"):
        scope=dict(ws=restored["ws"],epoch=restored["epoch"])
        view=rpc("observe",**scope)
        save=next(n["ref"] for n in view["nodes"] if n["name"]=="Save")
        assert rpc("act",**scope,kind="click",ref=save,rev=view["rev"])["execution"]=="applied"
        assert rpc("observe",**scope)["title"]=="Draft 42"
    assert (
        rpc("observe", ws=saved["ws"], epoch=grant["epoch"], agent=secret)["error"]
        == "TARGET_GONE"
    )
    for s in rpc("list")["spaces"]:
        assert rpc("close", ws=s["ws"], epoch=s["epoch"])["closed"]
    print(
        "PASS windows, PNG, closed-shadow privacy, Chinese fill, click, replay, takeover, resume, tabs, origin, release, close, restart ownership"
    )


if __name__ == "__main__":
    fixture = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    origin = f"http://127.0.0.1:{fixture.server_port}"
    threading.Thread(target=fixture.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as tmp, socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        with open(Path(tmp) / "server.log", "w") as log:
            proc = subprocess.Popen(
                [
                    sys.argv[1],
                    "--workspaces",
                    "--browser",
                    str(Path(sys.argv[2]).resolve()),
                    "--listen",
                    f"127.0.0.1:{port}",
                    "--public-host",
                    "127.0.0.1",
                    "--state",
                    tmp,
                    "--width",
                    "1000",
                    "--height",
                    "800",
                    "about:blank",
                ],
                env=dict(os.environ, XDG_RUNTIME_DIR=tmp),
                stdout=log,
                stderr=log,
            )
            try:
                run(port, Path(tmp))
            except Exception:
                print(
                    "\n".join(
                        x
                        for x in (Path(tmp) / "server.log").read_text().splitlines()
                        if "facet://" not in x
                    )[-1700:]
                )
                raise
            finally:
                proc.terminate()
                proc.wait(20)
                fixture.shutdown()
