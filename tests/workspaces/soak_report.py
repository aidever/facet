"""Check lifecycle evidence and print medians over equal time intervals."""
import argparse
import json
from statistics import median


def summarize(rows, seconds, periods):
    if not rows or rows[-1].get("ok") is not True:
        raise ValueError("missing successful final record")
    *samples, end = rows
    duration = end["elapsed_s"]
    if duration < seconds or periods < 1 or not samples:
        raise ValueError("insufficient run duration or invalid sample count")
    if (end["browser_runs"] != 1 or end["joins"] != 2 * end["cycles"]
            or end["cycles"] != samples[-1]["cycle"] or samples[0]["cycle"] != 1):
        raise ValueError("unexpected browser restart, cycle or join count")
    if end["views"] or end["pipelines"] or end["documents"] != end["unowned"]:
        raise ValueError("workspace resources retained after close")
    buckets = [[] for _ in range(periods)]
    prev_cycle = prev_time = 0
    for r in samples:
        if not (prev_cycle < r["cycle"] and prev_time < r["elapsed_s"] <= duration):
            raise ValueError("invalid sample order")
        prev_cycle, prev_time = r["cycle"], r["elapsed_s"]
        if r["views"] != 1 or r["pipelines"] != 1 or r["documents"] != 1 + r["unowned"]:
            raise ValueError(f"unexpected active route counts at cycle {prev_cycle}")
        buckets[min(periods - 1, int(prev_time * periods / duration))].append(r)
    keys = ["pss_kib", "server_pss_kib", "fds", "threads", "pending_bytes", "font_bytes"]
    if "replay" in samples[0]:
        generation = samples[0]["replay"]["generation"]
        for r in samples:
            replay = r["replay"]
            if replay["generation"] != generation:
                raise ValueError(f"anchor stream replaced at cycle {r['cycle']}")
            r["replay_bytes"] = replay["bytes"]
            r["checkpoints"] = replay["checkpoints"]
        keys += ["replay_bytes", "checkpoints"]
    if "by_process" in samples[0]:
        names = sorted({name for r in samples for name in r["by_process"]})
        for r in samples + [end]:
            groups = r["by_process"]
            for k in ("pss_kib", "fds", "threads", "processes"):
                if sum(g[k] for g in groups.values()) != r[k]:
                    raise ValueError(f"inconsistent {k} totals")
            for name in names:
                r[name + "_kib"] = groups.get(name, {}).get("pss_kib", 0)
        keys += [name + "_kib" for name in names if name != "server"]
        keys += ["test_log_bytes", "missed_processes"]
    if not all(buckets):
        raise ValueError("missing time interval, reduce --periods or check sample gaps")
    return [{"period": i, "samples": len(group),
             **{k: median(r[k] for r in group) for k in keys}}
            for i, group in enumerate(buckets, 1)]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("file", type=argparse.FileType())
    parser.add_argument("--seconds", type=int, default=28800)
    parser.add_argument("--periods", type=int, default=8)
    args = parser.parse_args()
    for row in summarize(list(map(json.loads, args.file)), args.seconds, args.periods):
        print(json.dumps(row))
