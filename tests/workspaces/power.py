"""Visibility, live-document retention, draft protection and owner-approved unload."""
import json
import time


PROBE = b"""<!doctype html><title>probe</title>
<input aria-label="Draft"><button id="inspect">Inspect</button>
<script>
const stamp = Math.floor(Math.random()*1e9);
let active = 0, background = 0, hiddenAt = 0, elapsed = 0, visible = 0;
document.addEventListener("visibilitychange", () => {
  if (document.hidden) hiddenAt = performance.now();
  else if (hiddenAt) {
    elapsed += performance.now()-hiddenAt;
    hiddenAt = 0;
    visible++;
  }
});
function tick(){
  if(document.hidden) background++;
  else active++;
  requestAnimationFrame(tick);
}
tick();
document.querySelector("#inspect").onclick = () => document.title =
 [stamp,active,background,Math.round(elapsed),visible,document.querySelector("input").value].join("/");
</script>"""


def exercise(rpc, origin, spaces):
    def cmd(op, scope=None, **kw):
        r = rpc(op, **(scope or {}), **kw)
        assert r.get("ok"), (op, r.get("error"))
        return r

    def poll(fn, condition, seconds=10):
        until = time.monotonic() + seconds
        while True:
            value = fn()
            if condition(value):
                return value
            if time.monotonic() > until:
                raise AssertionError(str(value)[:500])
            time.sleep(.125)

    def observe(scope):
        return poll(lambda: rpc("observe", **scope), lambda r: r.get("ok") and r.get("nodes"))

    def act(scope, kind, label=None, **kw):
        snap = observe(scope)
        if label:
            kw["ref"] = next(n["ref"] for n in snap["nodes"] if n["name"] == label)
        assert cmd("act", scope, rev=snap["rev"], kind=kind, **kw)["execution"] == "applied"

    def status(scope):
        return next(s["power"] for s in cmd("list")["spaces"] if s["ws"] == scope["ws"])

    def report(scope):
        act(scope, "click", "Inspect")
        fields = observe(scope)["title"].split("/")
        return [int(v) for v in fields[:-1]] + [fields[-1]]

    def background(scope):
        return next(t for t in cmd("tabs", scope)["tabs"] if not t["active"])

    a, b = spaces
    for scope in (a, b):
        act(scope, "navigate", url=origin+"/power")
        poll(lambda: rpc("observe", **scope), lambda x: x.get("title") == "probe")
    cmd("power", b, mode="keep")
    start = report(a)
    poll(lambda: status(a), lambda x: x["state"] == "sleeping")
    assert status(b)["state"] == "pinned"
    time.sleep(2.1)
    assert status(a)["state"] == "sleeping"
    cmd("power", a, mode="wake")
    time.sleep(.4)
    awake = report(a)
    assert awake[0] == start[0] and awake[1] > start[1]
    assert awake[3] >= 1800 and awake[4] >= 1 and awake[2] <= 5, (start, awake)
    print(json.dumps(dict(sleep_ms=awake[3], hidden_frames=awake[2],
                          foreground_frames=awake[1]-start[1], document_retained=True)), flush=True)
    act(a, "fill", "Draft", text="未提交草稿")
    poll(lambda: status(a), lambda x: x.get("reason") == "draft")
    assert status(a)["state"] == "active"
    act(a, "tab_open", url=origin+"/power")
    poll(lambda: rpc("observe", **a), lambda x: x.get("title") == "probe")
    draft = background(a)
    assert rpc("power", **a, mode="unload", tab=draft["id"],
               document=draft["document"])["error"] == "PAGE_PROTECTED"
    time.sleep(2)
    cmd("act", a, kind="tab_select", tab=draft["id"])
    time.sleep(.5)
    back = report(a)
    assert back[-1] == "未提交草稿" and back[0] == start[0], back
    assert back[3] >= awake[3]+1800 and back[2]-awake[2] <= 5, (awake,back)
    clean = background(a)
    assert rpc("power", **a, mode="allow_reclaim", tab=clean["id"], document="old")["error"] == "STALE_VIEW"
    controls = dict(tab=clean["id"], document=clean["document"])
    cmd("power", a, mode="allow_reclaim", **controls)
    assert background(a)["reclaimable"]
    cmd("power", a, mode="protect", **controls)
    assert not background(a)["reclaimable"]
    cmd("power", a, mode="unload", **controls)
    lazy = background(a)
    assert lazy["dormant"] and not lazy["reclaimable"], lazy
    cmd("act", a, kind="tab_select", tab=clean["id"])
    restored = poll(lambda: rpc("observe", **a), lambda x: x.get("title") == "probe")
    tab = next(t for t in restored["tabs"] if t["active"])
    assert tab["id"] == clean["id"] and tab["document"] != clean["document"], tab
    cmd("act", a, kind="tab_select", tab=draft["id"])
    assert report(a)[-1] == "未提交草稿"
    print(json.dumps(dict(draft_protected=True, tab_hidden_ms=back[3]-awake[3],
                          tab_hidden_frames=back[2]-awake[2], unload_restore=True,
                          kept_tab_id=True, fresh_document=True)), flush=True)


def pressure(rpc, origin, spaces):
    """Run only in the bounded transient cgroup created by pressure.sh."""
    from pathlib import Path
    import mmap
    import os
    group = Path("/sys/fs/cgroup") / Path("/proc/self/cgroup").read_text().strip().split("::/")[1]
    assert group.name.startswith("facet-pressure-") and os.getuid() != 0
    mib = 1 << 20
    assert int((group / "memory.max").read_text()) == 2048*mib
    high = int((group / "memory.high").read_text())
    assert high == 1400*mib

    def cmd(op, scope=None, **kw):
        v = rpc(op, **(scope or {}), **kw)
        assert v.get("ok"), (op, v.get("error"))
        return v

    def status(phase, condition):
        for _ in range(160):
            view = cmd("list")
            resources = view["resources"]
            if condition(view):
                print(json.dumps(dict(phase=phase, pressure=view["limits"]["pressure"],
                        spaces=view["limits"]["spaces"], pss_mib=round(resources["pss_bytes"]/mib,1),
                        headroom_mib=round(resources["headroom_bytes"]/mib,1),
                        pending=resources["pending"], refusals=resources["refusals"])),flush=True)
                return view
            time.sleep(.1)
        raise AssertionError((phase,view["limits"],resources, [s["power"] for s in view["spaces"]]))

    def navigate(scope):
        snap=cmd("observe", scope)
        cmd("act", scope, rev=snap["rev"], kind="navigate",url=origin+"/power")
        for _ in range(50):
            v=rpc("observe",**scope)
            if v.get("title")=="probe":
                return v
            time.sleep(.1)
        raise AssertionError("page did not load")

    a,b=spaces
    snap=navigate(a)
    cmd("act",a,rev=snap["rev"],kind="tab_open",url=origin+"/power")
    time.sleep(.8)
    tab=next(t for t in cmd("tabs",a)["tabs"] if not t["active"])
    cmd("power",a,mode="allow_reclaim",tab=tab["id"],document=tab["document"])
    cmd("power",b,mode="keep")
    normal=status("normal",lambda v:v["limits"]["pressure"]==0 and v["resources"].get("pending")==0)
    assert normal["resources"]["budget_bytes"]==980*mib, normal["resources"]
    assert normal["resources"]["pss_bytes"]>100*mib
    # Stay well below the hard limit. Only touch our private transient cgroup.
    def usage():
        current=int((group/"memory.current").read_text())
        inactive=int(next(x.split()[1] for x in (group/"memory.stat").read_text().splitlines()
                          if x.startswith("inactive_file ")))
        return current-inactive

    held=[]
    try:
        for phase,ratio,expected in [("elevated",.826,1),("critical",.928,2)]:
            amount=int(high*ratio)-usage()
            assert 0<amount<1024*mib, amount
            region=mmap.mmap(-1,amount)
            region[::4096]=b"1"*((amount+4095)//4096)
            held.append(region)
            status(phase,lambda v:v["limits"]["pressure"]>=expected)
        denied=rpc("create",url=origin+"/B")
        assert denied["error"]=="RESOURCE_BUSY",denied
        new=cmd("takeover",b)
        assert new["epoch"]>b["epoch"] and new["owner"]=="human"
        b["epoch"]=new["epoch"]
        state=status("reclaimed",lambda v:any(x["ws"]==a["ws"] and x["power"]["discarded"]==1
                                             for x in v["spaces"]))
        assert next(s for s in state["spaces"] if s["ws"]==b["ws"])["power"]["state"]=="pinned"
        assert next(t for t in cmd("tabs", a)["tabs"] if t["id"]==tab["id"])["dormant"]
    finally:
        for region in held:
            region.close()
    status("recovered",lambda v:v["limits"]["pressure"]==0 and v["resources"]["available_bytes"]>=v["resources"]["window_cost"])
    c=cmd("create",url=origin+"/power")
    cmd("close",dict(ws=c["ws"],epoch=c["epoch"]))
    cmd("act",a,kind="tab_select",tab=tab["id"])
    for _ in range(80):
        snap=rpc("observe",**a)
        if snap.get("title")=="probe":
            break
        time.sleep(.1)
    else:
        raise AssertionError("discarded tab failed to restore")
    print(json.dumps(dict(ok=True,admission_recovered=True,takeover_during_pressure=True,
                          restored_background_tab=True)),flush=True)


def profiles(send, reader, rpc, origin, spaces):
    """Two running profiles. Idle windows must not multiply a profile's share."""
    def control(kind, **kw):
        send(dict(t=kind, id=1, **kw))
        return json.loads(reader.readline())

    def remote(op, **kw):
        return control("workspace", profile="other", body=dict(op=op, **kw))

    def check(expected, third=None):
        for _ in range(100):
            budgets = [rpc("stream_info", **scope)["replay"]["target_bytes"] for scope in spaces]
            if third:
                budgets.append(remote("stream_info",**third)["replay"]["target_bytes"])
            if budgets == [x*1024 for x in expected]:
                print(json.dumps(dict(profile_window_kib=expected)), flush=True)
                return
            time.sleep(.1)
        raise AssertionError((expected,budgets))

    check([608,608])
    result=control("launch",profile=dict(id="other",name="Second",fingerprint={},url="about:blank"))
    assert result.get("ok"), result
    try:
        for _ in range(100):
            if remote("list").get("ok"):
                break
            time.sleep(.1)
        for _ in range(100):
            created=remote("create",url=origin+"/power")
            if created.get("ok"):
                break
            assert created.get("error")=="BROWSER_STARTING", created
            time.sleep(.1)
        assert created.get("ok"),created
        third=dict(ws=created["ws"],epoch=created["epoch"])
        time.sleep(.6)
        assert remote("observe",**third)["title"]=="probe"
        assert rpc("observe",**third)["error"]=="TARGET_GONE"
        assert remote("observe",**spaces[0])["error"]=="TARGET_GONE"
        check([320,320,576],third)
        assert remote("close",**third).get("closed")
        check([608,608])
    finally:
        control("close",profile="other")
    assert rpc("observe",**spaces[1])["title"]=="/B"
    print(json.dumps(dict(ok=True,profiles=2,independent_documents=True)), flush=True)
