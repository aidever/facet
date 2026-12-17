"""Concurrent control-plane exercise for runtime.py's isolated fixture."""
import json
import os
import secrets
import socket
import threading
import time
from concurrent.futures import ThreadPoolExecutor


def exercise(ctx, port, state, origin, rpc, spaces):
    rounds = int(os.environ["FACET_TEST_PARALLEL"])
    assert rounds > 0
    caps = []
    for key in "CD":
        reply = rpc("create", url=origin + "/" + key)
        assert reply.get("ok"), reply.get("error")
        spaces.append(dict(ws=reply["ws"], epoch=reply["epoch"]))
    time.sleep(1)
    for scope in spaces:
        secret = secrets.token_hex(24)
        reply = rpc("assign", **scope, origin=origin, key=secret)
        assert reply.get("owner") == "agent", reply.get("error")
        caps.append(dict(ws=scope["ws"], epoch=reply["epoch"], agent=secret))

    start = threading.Barrier(len(caps), timeout=20)
    def worker(i):
        with socket.create_connection(("127.0.0.1", port), timeout=20) as sock, \
             ctx.wrap_socket(sock, server_hostname="localhost") as tls, \
             tls.makefile("rb") as reader:
            def send(**msg):
                tls.sendall((json.dumps(msg) + "\n").encode())

            send(role="control", token=(state / "token").read_text().strip())
            def call(op, **args):
                body = dict(caps[i], op=op, **args)
                send(t="workspace", id=1, profile="default", body=body)
                result = json.loads(reader.readline())
                assert result.get("ok"), (i, op, result.get("error"))
                return result

            start.wait()
            samples = []
            view = call("observe")
            for n in range(rounds):
                begin = time.monotonic()
                text = f"并发-{i}-{n}"
                stages = []
                for kind, role in (("fill", "textbox"), ("click", "button")):
                    ref = next(node["ref"] for node in view["nodes"] if node["role"] == role)
                    tick = time.monotonic()
                    result = call("act", rev=view["rev"], ref=ref, kind=kind, text=text)
                    assert result["execution"] == "applied"
                    done = time.monotonic()
                    view = call("observe")
                    stages.extend([round((done-tick)*1000, 2), round((time.monotonic()-done)*1000, 2)])
                assert view["title"] == text, (text, view["title"])
                samples.append(((time.monotonic() - begin) * 1000, i, n, stages))
            return samples

    begin = time.monotonic()
    with ThreadPoolExecutor(max_workers=len(caps)) as pool:
        samples = sorted(v for run in pool.map(worker, range(len(caps))) for v in run)
    elapsed = time.monotonic() - begin
    _, slow_worker, slow_round, slow_stages = samples[-1]
    samples = [s[0] for s in samples]
    for i, cap in enumerate(caps):
        other = caps[(i+1) % len(caps)]
        assert rpc("observe", **dict(other, agent=cap["agent"]))["error"] == "CONTROL_LOST"
        assert rpc("observe", **cap)["title"] == f"并发-{i}-{rounds-1}"
    for cap in caps:
        assert rpc("close", ws=cap["ws"], epoch=cap["epoch"])["closed"]
    assert not rpc("list")["spaces"]
    assert (state / "server.log").read_text().count("browser run ") == 1
    print(json.dumps(dict(workspaces=len(caps), submissions=len(samples), seconds=round(elapsed, 2),
                          p95_submission_ms=round(samples[(95*len(samples)-1)//100], 2),
                          max_submission_ms=round(max(samples), 2), isolation=True, restarts=0,
                          slow_worker=slow_worker, slow_round=slow_round, slow_stages_ms=slow_stages)))
