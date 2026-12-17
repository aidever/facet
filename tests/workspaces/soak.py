"""Repeated real window creation, mid-stream join and teardown in one profile.

Use an isolated development machine. Each run owns a fresh temporary state,
loopback fixture and X display. Output contains counters only.
"""
import argparse
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import threading
import time
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from PIL import ImageGrab


class Site(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        color = "red" if self.path == "/a" else "blue"
        data = ("""<!doctype html><title>ready</title><body style="background:%s">
        <div style="position:fixed;bottom:0;left:0;height:90px;width:100%%"></div>
        <script>let n=0;setInterval(()=>{document.querySelector("div").style.background=
        (++n%%2?"lime":"white")},120)</script>""" % color).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Content-Type", "text/html")
        self.end_headers()
        self.wfile.write(data)


def system_sample(pid, log):
    children = {}
    for p in Path("/proc").iterdir():
        if p.name.isdecimal():
            try:
                stat = (p / "stat").read_text().rsplit(")", 1)[-1].split()
                children.setdefault(int(stat[1]), []).append(int(p.name))
            except (OSError, ValueError, IndexError):
                pass
    pids = [pid]
    groups = {}
    missed = 0
    for p in pids:
        root = Path("/proc") / str(p)
        try:
            name = (root / "comm").read_text().strip()
            pss = int(next(x.split()[1] for x in (root / "smaps_rollup").read_text().splitlines()
                            if x.startswith("Pss:")))
            fds = len(list((root / "fd").iterdir()))
            threads = len(list((root / "task").iterdir()))
        except (OSError, StopIteration):
            if p == pid:
                raise
            missed += 1
        else:
            group = groups.setdefault("server" if p == pid else name,
                                      dict(pss_kib=0, fds=0, threads=0, processes=0))
            group["pss_kib"] += pss
            group["fds"] += fds
            group["threads"] += threads
            group["processes"] += 1
        pids.extend(children.get(p, []))
    totals = {key: sum(g[key] for g in groups.values()) for key in groups["server"]}
    return dict(**totals, server_pss_kib=groups["server"]["pss_kib"],
                by_process=groups, missed_processes=missed,
                test_log_bytes=os.fstat(log.fileno()).st_size)


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(20)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(10)


def report(**data):
    print(json.dumps(data, separators=(",", ":")), flush=True)


def exercise(args):
    with ExitStack() as cleanup:
        site = ThreadingHTTPServer(("127.0.0.1", 0), Site)
        threading.Thread(target=site.serve_forever, daemon=True).start()
        cleanup.callback(site.server_close)
        cleanup.callback(site.shutdown)
        root = Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix="facet-soak-")))
        env = dict(os.environ, XDG_RUNTIME_DIR=str(root), XDG_CACHE_HOME=str(root / "cache"))
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        log = cleanup.enter_context((root / "server.log").open("w"))
        server = subprocess.Popen([args.server, "--workspaces", "--state", root,
                                   "--browser", args.browser, "--listen", f"127.0.0.1:{port}",
                                   "--public-host", "127.0.0.1", "--width", "1000",
                                   "--height", "800", "about:blank"], env=env, stdout=log, stderr=log)
        cleanup.callback(stop, server)
        with tempfile.TemporaryFile() as f:
            display = subprocess.Popen(["Xvfb", "-displayfd", str(f.fileno()), "-screen", "0",
                                        "1000x800x24", "-nolisten", "tcp"],
                                       env=env, pass_fds=(f.fileno(),), stderr=subprocess.DEVNULL)
            cleanup.callback(stop, display)
            for _ in range(50):
                number = os.pread(f.fileno(), 32, 0)
                if number.endswith(b"\n"):
                    break
                time.sleep(.1)
            env["DISPLAY"] = ":" + str(int(number))
        for _ in range(200):
            if "input link up" in (root / "server.log").read_text():
                break
            assert server.poll() is None, "test server stopped"
            time.sleep(.1)
        else:
            raise TimeoutError("no browser input")
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.check_hostname = False
        context.verify_mode = ssl.CERT_NONE  # disposable local server
        ctrl = cleanup.enter_context(context.wrap_socket(socket.create_connection(
            ("127.0.0.1", port), timeout=25), server_hostname="localhost"))
        reader = cleanup.enter_context(ctrl.makefile("rb"))
        ctrl.sendall((json.dumps(dict(role="control", token=(root / "token").read_text().strip())) + "\n").encode())

        def rpc(t, **fields):
            ctrl.sendall((json.dumps(dict(t=t, id=1, **fields)) + "\n").encode())
            result = json.loads(reader.readline())
            if result.get("error"):
                raise RuntimeError(result["error"])
            return result

        def ws(op, **kw):
            return rpc("workspace", profile="default", body=dict(op=op, **kw))

        def create(path):
            url = f"http://127.0.0.1:{site.server_port}/{path}"
            for _ in range(80):
                try:
                    info = ws("create", url=url)
                    break
                except RuntimeError as e:
                    if str(e) != "BROWSER_STARTING":
                        raise
                    time.sleep(.1)
            else:
                raise TimeoutError("browser not ready")
            return dict(ws=info["ws"], epoch=info["epoch"])

        def view(scope, path):
            token = rpc("create_token", name="soak", access="use", profile="default",
                        workspace=scope["ws"], ttl_sec=90)["token"]
            try:
                client = subprocess.Popen([args.client, token["link"], "--width", "1000",
                    "--height", "800", "--set", "fullscreen=yes", "--set", "hidpi=no",
                    "--set", "audio=no", "--set", "clipboard=no"], env=env,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                try:
                    states = set()
                    target = (255, 0, 0) if path == "a" else (0, 0, 255)
                    for _ in range(160):
                        assert client.poll() is None, "viewer stopped"
                        image = ImageGrab.grab(xdisplay=env["DISPLAY"])
                        main = image.getpixel((400, 400))[:3]
                        if main == target:
                            r, g, b = image.getpixel((400, 775))[:3]
                            if g > 245 and abs(r - b) < 8 and (r < 10 or r > 245):
                                states.add(r > 245)
                            if len(states) == 2:
                                break
                        elif main in [(255, 0, 0), (0, 0, 255)]:
                            raise AssertionError("wrong workspace color")
                        time.sleep(.08)
                    else:
                        raise AssertionError(("viewer never displayed a live page", path, main, states))
                finally:
                    stop(client)
            finally:
                rpc("revoke_token", token=token["id"])

        anchor = create("a")
        ws("stream_info", **anchor)
        begin = time.monotonic()
        ticks = 0
        maximum = 0.
        while True:
            started = time.monotonic()
            target = create("b")
            ws("stream_info", **target)
            view(target, "b")
            res = ws("close", **target)
            assert res["closed"]
            view(anchor, "a")
            for _ in range(80):
                state = ws("list")
                if len(state["spaces"]) == 1 and state["streams"]["views"] == 1:
                    break
                time.sleep(.1)
            else:
                raise AssertionError(state["streams"])
            assert state["spaces"][0]["ws"] == anchor["ws"]
            assert state["streams"]["documents"] <= 12, state["streams"]
            assert state["streams"]["pipelines"] <= 12, state["streams"]
            ticks += 1
            now = time.monotonic()
            maximum = max(maximum, now - started)
            if ticks <= 5 or ticks % args.sample == 0 or now - begin >= args.seconds:
                replay = ws("stream_info", **anchor)["replay"]
                report(replay=replay, cycle=ticks, elapsed_s=round(now-begin, 2),
                       cycle_s=round(now-started, 3), max_cycle_s=round(maximum, 3),
                       **system_sample(server.pid, log), **state["streams"])
            if now - begin >= args.seconds:
                break
            time.sleep(max(0, args.period - (time.monotonic() - started)))
        assert ws("close", **anchor)["closed"]
        for _ in range(100):
            state = ws("list")
            if not state["spaces"] and not state["streams"]["views"]:
                break
            time.sleep(.1)
        else:
            raise AssertionError("last workspace stayed open")
        with (root / "server.log").open("rb") as lines:
            assert sum(line.count(b"browser run ") for line in lines) == 1
        report(ok=True, cycles=ticks, elapsed_s=round(time.monotonic()-begin, 2),
               browser_runs=1, joins=2*ticks, **system_sample(server.pid, log), **state["streams"])


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("server")
    p.add_argument("browser")
    p.add_argument("client")
    p.add_argument("--seconds", type=int, default=60)
    p.add_argument("--period", type=float, default=15)
    p.add_argument("--sample", type=int, default=10)
    exercise(p.parse_args())
