"""Opt-in bounded CPU load on an isolated Linux test machine."""
import json
import os
import subprocess
import sys
import time


def verify(ws, agent, human):
    def limits():
        return [ws("stream_info", **scope)["video"]["fps_limit"] for scope in (agent, human)]

    before = limits()
    assert before == [0, 0], before
    load = """
import hashlib, os, time
os.nice(19)
end=time.monotonic()+20
data=bytes(1024*1024)
while time.monotonic()<end:
    hashlib.sha256(data).digest()
"""
    jobs = []
    try:
        for _ in range(min(16, len(os.sched_getaffinity(0)))):
            jobs.append(subprocess.Popen([sys.executable, "-c", load]))
        for _ in range(32):
            time.sleep(.5)
            peak = limits()
            if peak == [8, 15]:
                break
        else:
            raise AssertionError(("CPU limits did not engage", peak))
    finally:
        for job in jobs:
            job.terminate()
        for job in jobs:
            job.wait(timeout=5)
    for _ in range(20):
        time.sleep(.5)
        after = limits()
        if after == before:
            break
    assert after == before, after
    print(json.dumps(dict(cpu_workers=len(jobs), initial=before, peak_agent_human=peak,
                          recovered=after)), flush=True)
