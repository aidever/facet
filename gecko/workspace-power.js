// Embedded in startWorkspaces by install-cfg.sh. Only the supervisor supplies
// viewer counts. A list/status poll is not user activity. Soft sleep changes
// the docshell's visibility and releases layers, never reloads a document.
const discardable = new WeakMap();
function powerState(s) {
  return {
    state: s.sleeping ? "sleeping" : s.hold ? "pinned" : "active",
    reason: s.sleeping ? "idle" : s.hold ? "pinned" : s.protectedBy || null,
    discarded: [...s.win.gBrowser.tabs].filter(t => t.hasAttribute("pending")).length,
  };
}

function touch(s) {
  s.activity = (s.activity || 0) + 1;
  s.lastActive = s.win.performance.now();
  s.protectedBy = null;
  s.probeAfter = 0;
  if (!s.sleeping) return;
  const current = s.win.gBrowser?.selectedBrowser;
  if (current && current === s.sleeping) current.docShellIsActive = true;
  s.sleeping = null;
  s.views.clear();
}

function guardPower(s, tab) {
  if (s.hold || s.private) return "pinned";
  if (s.agent || s.owner !== "human") return "task";
  if (s.busy || s.unknown || s.composing || s.rawKeys.size || s.rawButtons.size ||
      s.popups?.size || s.transferring) return "interaction";
  if (s.upload || s.download || s.downloads) return "transfer";
  if (s.audio || tab.hasAttribute("soundplaying") || tab.hasAttribute("sharing") ||
      tab.hasAttribute("pictureinpicture")) return "media";
  if (tab.closing || tab.pinned || tab.hasAttribute("busy") ||
      tab.hasAttribute("pending") || tab.hasAttribute("attention") ||
      tab.linkedBrowser?.webProgress?.isLoadingDocument ||
      !tab.linkedBrowser?.browsingContext?.currentWindowGlobal ||
      !origin(tab.linkedBrowser)) return "page";
  return null;
}

// The result carries no page content. Verify all identities again after the
// async round trip, including activity that arrived during the inspection.
async function checkPower(s, tab, mayDiscard = false) {
  const browser = tab.linkedBrowser;
  const document = browser.browsingContext.currentWindowGlobal;
  const serial = s.activity;
  const epoch = s.epoch;
  const rid = uid();
  try {
    const result = await timeout(s.win, new Promise(resolve => {
      pending.set(rid, {browser, resolve});
      browser.messageManager.sendAsyncMessage("FacetWorkspace", {
        rid, op: "power_probe", origin: origin(browser), document: document.innerWindowId,
        mayDiscard,
      });
    }), 1500);
    if (s.activity !== serial || s.epoch !== epoch || s.win.closed ||
        !spaces.has(s.ws) || tab.linkedBrowser !== browser ||
        browser.browsingContext?.currentWindowGlobal !== document ||
        !result.result?.checked) return "changed";
    return guardPower(s, tab) || result.result.protectedBy || null;
  } catch (_) {
    return "unavailable";
  } finally {
    pending.delete(rid);
  }
}

// Only a human may nominate a particular document for unloading. The
// permission cannot follow a navigation, tab handoff, or control change.
function canReclaim(s, tab) {
  const opt = discardable.get(tab);
  return !!opt && opt.space === s && opt.epoch === s.epoch &&
    opt.document === tab.linkedBrowser?.browsingContext?.currentWindowGlobal &&
    opt.uri === tab.linkedBrowser?.currentURI?.spec;
}

async function reclaimTab(s, tab) {
  const gb = s.win.gBrowser;
  const allowed = () => !s.win.closed && spaces.get(s.ws) === s &&
    !guardPower(s, tab) && !tab.selected && tab !== gb.selectedTab &&
    canReclaim(s, tab);
  if (!allowed()) return false;
  const seq = s.activity;
  await gb.prepareDiscardBrowser(tab);
  if (s.activity !== seq || !allowed() || await checkPower(s, tab, true)) return false;
  if (s.activity !== seq || !allowed()) return false;
  discardable.delete(tab);
  // Ask Gecko for its normal veto (beforeunload, dialogs, active tab).
  const ok = gb.discardBrowser(tab, false);
  if (ok) {
    s.views.clear();
    scheduleSave(s);
  }
  return !!ok;
}

async function applyPower(s, idle, policy) {
  const gb = s.win.gBrowser;
  const selected = gb.selectedTab;
  const now = s.win.performance.now();
  s.policyAt = now;
  if (!idle) {
    touch(s);
    return;
  }
  if (s.sleeping && (s.sleeping !== gb.selectedBrowser || s.sleeping.docShellIsActive))
    touch(s);
  const reason = guardPower(s, selected);
  if (reason && s.sleeping) touch(s);
  if (s.probing || now < s.probeAfter || now - s.lastActive < policy.delay_ms) return;
  s.probing = true;
  try {
    if (policy.pressure >= 1 && s.lastReclaim !== undefined && now - s.lastReclaim < 10000)
      return;
    if (policy.pressure >= 1) {
      const tab = [...gb.tabs].find(t => !t.selected && canReclaim(s, t) && !guardPower(s, t));
      if (tab) {
        s.lastReclaim = now;
        await reclaimTab(s, tab);
        return;
      }
    }
    if (s.sleeping || reason) {
      s.protectedBy = reason;
      return;
    }
    const serial = s.activity;
    const protection = await checkPower(s, selected);
    if (s.activity !== serial || s.win.closed || gb.selectedTab !== selected) return;
    if (protection || guardPower(s, selected)) {
      s.protectedBy = protection || "interaction";
      s.probeAfter = now + 15000;
      return;
    }
    const b = gb.selectedBrowser;
    b.docShellIsActive = false;
    if (!b.docShellIsActive) {
      s.sleeping = b;
      s.views.clear();
    }
  } finally {
    s.probing = false;
  }
}

async function powerCommand(s, m) {
  if (m.agent || s.owner !== "human") fail("CONTROL_LOST");
  if (m.mode === "keep" || m.mode === "auto" || m.mode === "wake") {
    if (m.mode !== "wake") s.hold = m.mode === "keep";
    touch(s);
    return describe(s);
  }
  const tab = [...s.win.gBrowser.tabs].find(t => tabId(t) === m.tab);
  if (!tab) fail("TARGET_GONE");
  if (m.mode === "protect") {
    discardable.delete(tab);
    return describe(s);
  }
  if (m.mode !== "allow_reclaim" && m.mode !== "unload") fail("INVALID_REQUEST");
  if (tab.selected || guardPower(s, tab)) fail("PAGE_PROTECTED");
  const captured = tab.linkedBrowser.browsingContext.currentWindowGlobal;
  if (m.document !== String(captured.innerWindowId)) fail("STALE_VIEW");
  const reason = await checkPower(s, tab, true);
  if (reason) {
    s.protectedBy = reason;
    fail("PAGE_PROTECTED");
  }
  if (tab.selected || s.epoch !== m.epoch || tab.linkedBrowser?.browsingContext?.currentWindowGlobal !== captured)
    fail("STALE_VIEW");
  discardable.set(tab, {space:s, document:captured, epoch:s.epoch, uri:tab.linkedBrowser.currentURI.spec});
  if (m.mode === "unload" && !await reclaimTab(s, tab)) {
    discardable.delete(tab);
    fail("PAGE_PROTECTED");
  }
  return describe(s);
}
