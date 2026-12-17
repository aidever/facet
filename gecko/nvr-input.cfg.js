
// =================================================================
// NVR REMOTE INPUT (only when MOZ_NVR_INPUT_PORT is set by nvr-server)
// =================================================================
// Listens on 127.0.0.1:$MOZ_NVR_INPUT_PORT for newline-delimited JSON from
// nvr-server. The first line must be $MOZ_NVR_INPUT_TOKEN. Input is injected
// into the most recent browser window the way Juggler does it (trusted events
// through the widget), so pages see ordinary user input. Events the client
// cares about (window title) are written back on the same connection.
(function nvrInput() {
  const port = parseInt(getenv("MOZ_NVR_INPUT_PORT") || "0", 10);
  if (!port) {
    return;
  }
  const token = getenv("MOZ_NVR_INPUT_TOKEN") || "";
  // Input is injected at the top of the window, past APZ hit testing, which
  // is what routes events into out-of-process (cross-origin) iframes: they
  // went to the <iframe> element of the parent document instead, so nothing
  // inside e.g. a captcha frame could be clicked or dragged. Keep iframes in
  // their parent's process, as Juggler does whenever a driver is attached
  // (the configuration Camoufox normally runs in); fission.autostart stays
  // on, so top-level sites are still isolated per process.
  defaultPref("fission.webContentIsolationStrategy", 0);
  // Camoufox turns the password manager off (it is made for automation);
  // people using Facet expect the browser to offer to save logins and fill
  // them in. The passwords are kept in the browser profile on the server.
  defaultPref("signon.rememberSignons", true);
  defaultPref("signon.autofillForms", true);
  defaultPref("signon.formlessCapture.enabled", true);
  // More of what Camoufox turns off for automation and people miss, back to
  // Firefox's defaults. All of it is browser UI that pages cannot see, and
  // none of it makes requests of its own.
  // Address bar: suggest history, bookmarks and open tabs; complete URLs.
  defaultPref("browser.urlbar.suggest.history", true);
  defaultPref("browser.urlbar.suggest.bookmark", true);
  defaultPref("browser.urlbar.suggest.openpage", true);
  defaultPref("browser.urlbar.autoFill", true);
  // Reopen closed tabs and windows (Ctrl+Shift+T, History > Recently closed).
  defaultPref("browser.sessionstore.max_tabs_undo", 25);
  defaultPref("browser.sessionstore.max_windows_undo", 3);
  // Text fields remember what was typed in them.
  defaultPref("browser.formfill.enable", true);
  // Bookmarks are backed up (bookmarkbackups/ in the profile).
  defaultPref("browser.bookmarks.max_backups", 15);
  // Reader view, the screenshot tool and the JSON viewer.
  defaultPref("reader.parse-on-load.enabled", true);
  defaultPref("screenshots.browser.component.enabled", true);
  defaultPref("devtools.jsonview.enabled", true);
  // New tab page with the most visited sites; its sponsored, news and weather
  // feeds stay off (Camoufox's settings).
  defaultPref("browser.newtabpage.enabled", true);
  defaultPref("browser.newtabpage.activity-stream.feeds.topsites", true);
  // Headless mode has no desktop theme, and the stand-ins for system colors
  // that nsXPLookAndFeel has no entry for are white: the toolbars
  // (-moz-headerbar*: menu bar, inactive tab titles, toolbar buttons), the
  // sidebar (-moz-sidebar*) and tree column headers (-moz-colheader*) were
  // white on white. Every such color the browser UI uses is set here, to
  // Firefox's light theme on Windows. They are chrome-only (pages cannot
  // read them). The highlight colors come from all.js and need nothing.
  for (const [name, value] of [
    ["ui.-moz-headerbar", "#f0f0f4"],
    ["ui.-moz-headerbarinactive", "#f0f0f4"],
    ["ui.-moz-headerbartext", "#15141a"],
    ["ui.-moz-headerbarinactivetext", "#15141a"],
    ["ui.-moz-sidebar", "#f9f9fb"],
    ["ui.-moz-sidebartext", "#15141a"],
    ["ui.-moz-sidebarborder", "#cfcfd8"],
    ["ui.-moz-colheader", "#f0f0f4"],
    ["ui.-moz-colheaderhover", "#e0e0e6"],
    ["ui.-moz-colheaderactive", "#cfcfd8"],
    ["ui.-moz-colheaderactivetext", "#15141a"],
  ]) {
    defaultPref(name, value);
  }
  const C = Components.classes;
  const I = Components.interfaces;

  function browserWindow() {
    return Services.wm.getMostRecentWindow("navigator:browser");
  }

  // The text input processor injects keys and text, and is the browser
  // window's IME: it hears when an editable gets focus and where its caret
  // moves, which the client needs to place its input method's candidate
  // window (see reportCaret).
  let tip = null;
  let tipWin = null;
  const inputProcessors = new WeakMap();
  function textInput(win) {
    const previous = tipWin;
    tip = inputProcessors.get(win);
    const fresh = !tip;
    if (fresh) {
      tip = C["@mozilla.org/text-input-processor;1"].createInstance(I.nsITextInputProcessor);
      inputProcessors.set(win, tip);
    }
    tipWin = win;
    if (fresh || previous !== win) {
      tip.beginInputTransaction(win, (_tip, n) => {
        switch (n.type) {
          case "notify-focus":
          case "notify-text-change":
          case "notify-selection-change":
          case "notify-position-change":
            caretChanged(win, true);
            break;
          case "notify-blur":
            caretChanged(win, false);
            break;
        }
        return true;
      });
    }
    return tip;
  }

  // ---- Caret -----------------------------------------------------------
  // Where the focused editable's caret is (device pixels, relative to the
  // window, like popups), sent when it moves: the client puts its input
  // method's candidate window there. Queried in this process from the IME
  // content cache; pages see nothing of it.
  let caretFocus = false;
  let caretPending = false;
  let lastCaret = "";
  let caretWin = null;
  // The focused text field's font, for the client's local echo of typing
  // (it draws typed characters with the page's own font file until the
  // page shows them). Read by a frame script in the content process (from
  // a data: URI, so nothing is read from disk there): its listener is on
  // the frame's chrome event handler and it sees the page through Xrays,
  // so pages cannot notice it.
  let caretFont = null;
  // The next report follows the frame script's: its line goes with the
  // caret position (other reports may be ahead of the text).
  let caretLine = false;
  let fontSeen = false;
  const FONT_SCRIPT = `let last = "";
let pending = false;
// Fields are numbered (the client pauses its guesses per field).
const fields = new WeakMap();
let fieldCount = 0;
// The solid color the text is drawn on: the first one up the tree (the
// canvas is white), or null (an image, or a dark color scheme's canvas).
function background(w, el) {
  for (let e = el; e; e = e.parentElement) {
    const cs = w.getComputedStyle(e);
    if (cs.backgroundImage !== "none") {
      return null;
    }
    const m = /^rgba\\((.*),\\s*([\\d.]+)\\)$/.exec(cs.backgroundColor);
    if (!m || +m[2] > 0) {
      return cs.backgroundColor;
    }
  }
  return /dark/.test(w.getComputedStyle(el.ownerDocument.documentElement).colorScheme) ? null : "rgb(255, 255, 255)";
}
// The caret's line in a text field (all of it, as fields wrap or scroll
// whole lines).
function controlLine(w, el, cs) {
  const v = el.value, a = el.selectionStart;
  if (typeof a !== "number" || el.scrollLeft !== 0) {
    return null;
  }
  const from = v.lastIndexOf("\\n", a - 1) + 1;
  let to = v.indexOf("\\n", a);
  if (to < 0) {
    to = v.length;
  }
  if (to - from > 400) {
    return null;
  }
  const pad = parseFloat(cs.paddingLeft) + parseFloat(cs.paddingRight);
  return { b: v.slice(from, a), a: v.slice(a, to), w: (el.clientWidth - pad) * w.devicePixelRatio };
}
// In a rich text editor: the part of the caret's text node on the caret's
// visual line, when the node ends on that line and nothing follows it
// there (so an edit changes only what is drawn from the node).
function richLine(w, doc, node, off, cs) {
  const text = node.data;
  if (text.length > 4000 || (!/^(pre|break-spaces)/.test(cs.whiteSpace) && /[\\n\\t]| {2}/.test(text))) {
    return null;
  }
  const range = doc.createRange();
  const rect = (a, b) => {
    range.setStart(node, a);
    range.setEnd(node, b);
    return range.getBoundingClientRect();
  };
  const ref = off > 0 ? rect(off - 1, off) : off < text.length ? rect(off, off + 1) : null;
  if (!ref || !ref.height) {
    return null;
  }
  const same = r => r.width >= 0 && r.top < ref.bottom - 1 && r.bottom > ref.top + 1;
  // The first character on the caret's line.
  let lo = 0, hi = off;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (rect(mid, mid + 1).bottom <= ref.top + 1) {
      lo = mid + 1;
    } else {
      hi = mid;
    }
  }
  if (off < text.length && !same(rect(text.length - 1, text.length))) {
    return null;
  }
  let block = node.parentElement;
  while (block.parentElement && /^(inline|contents)/.test(w.getComputedStyle(block).display)) {
    block = block.parentElement;
  }
  range.selectNodeContents(block);
  range.setStart(node, text.length);
  for (const r of range.getClientRects()) {
    if (r.width > 0 && same(r)) {
      return null;
    }
  }
  const b = block.getBoundingClientRect();
  const bs = w.getComputedStyle(block);
  const right = b.right - parseFloat(bs.paddingRight) - parseFloat(bs.borderRightWidth);
  const start = lo < text.length ? rect(lo, lo + 1).left : ref.right;
  return { b: text.slice(lo, off), a: text.slice(off), w: (right - start) * w.devicePixelRatio };
}
function report(e) {
  const t = e.target;
  const doc = t && (t.ownerDocument || t);
  const w = doc && doc.defaultView;
  // The focused element (selectionchange comes from the document).
  let el = doc && doc.activeElement;
  while (el && el.openOrClosedShadowRoot && el.openOrClosedShadowRoot.activeElement) {
    el = el.openOrClosedShadowRoot.activeElement;
  }
  if (!w || !el) {
    return;
  }
  const field = el.localName === "textarea" ||
    (el.localName === "input" && /^(text|search|url|email|tel|number|)$/.test(el.type || "")) ||
    el.isContentEditable;
  let font = null;
  try {
    // Rich text: the style where the caret is (bold, a link, ...).
    let at = el, node = null, off = 0, selected = false;
    if (field && el.isContentEditable) {
      const sel = w.getSelection();
      selected = !sel.isCollapsed;
      if (sel.focusNode && sel.focusNode.nodeType === 3 && el.contains(sel.focusNode)) {
        node = sel.focusNode;
        off = sel.focusOffset;
        at = node.parentElement;
      }
    } else if (field) {
      selected = el.selectionStart !== el.selectionEnd;
    }
    const cs = field && !selected && w.getComputedStyle(at);
    // Typing replaces a selection, and these draw text differently:
    // nothing is guessed there.
    if (cs && cs.textTransform === "none" && (cs.letterSpacing === "normal" || cs.letterSpacing === "0px") &&
      cs.direction === "ltr" && cs.writingMode.startsWith("horizontal") && cs.webkitTextSecurity !== "disc") {
      // The face the text is drawn with, which names the font file (the
      // family may be generic, such as monospace).
      let family = cs.fontFamily;
      const root = node || (el.isContentEditable ? el : el.editor && el.editor.rootElement);
      if (root) {
        const r = doc.createRange();
        r.selectNodeContents(root);
        const used = InspectorUtils.getUsedFontFaces(r, 1);
        if (used.length) {
          family = JSON.stringify(used[0].CSSFamilyName) + ", " + family;
        }
      }
      if (!fields.has(el)) {
        fields.set(el, ++fieldCount);
      }
      font = {
        family, size: parseFloat(cs.fontSize), weight: parseInt(cs.fontWeight, 10) || 400,
        italic: cs.fontStyle !== "normal", color: cs.color, background: background(w, at),
        dpr: w.devicePixelRatio, field: fields.get(el),
      };
      // The caret's line, for guessing edits.
      const line = el.isContentEditable ? node && richLine(w, doc, node, off, cs) : controlLine(w, el, cs);
      if (line) {
        font.line = line;
      }
    }
  } catch (x) {
    font = null;
  }
  const json = JSON.stringify(font);
  if (e.type === "focusin" || json !== last) {
    last = json;
    // After the browser's caret position caught up with this change (it
    // comes to the parent ahead of this message).
    if (!pending) {
      pending = true;
      Services.tm.dispatchToMainThread(() => {
        pending = false;
        sendAsyncMessage("FacetFont", JSON.parse(last));
      });
    }
  }
}
for (const type of ["focusin", "input", "selectionchange", "keyup", "mouseup"]) {
  addEventListener(type, report, true);
}
addMessageListener("FacetDrop", msg => {
  try {
    const { x, y, files } = msg.data || {};
    if (!files || !files.length || !content || !content.document) {
      return;
    }
    const doc = content.document;
    const win = content;
    const dt = new win.DataTransfer();
    for (const f of files) {
      dt.items.add(f);
    }
    const target = doc.elementFromPoint(x, y) || doc.body || doc.documentElement;
    if (!target) {
      return;
    }
    if (target.tagName === "INPUT" && String(target.type).toLowerCase() === "file") {
      target.files = dt.files;
      target.dispatchEvent(new win.Event("input", { bubbles: true }));
      target.dispatchEvent(new win.Event("change", { bubbles: true }));
      return;
    }
    const opts = { bubbles: true, cancelable: true, clientX: x, clientY: y, dataTransfer: dt };
    target.dispatchEvent(new win.DragEvent("dragenter", opts));
    target.dispatchEvent(new win.DragEvent("dragover", opts));
    target.dispatchEvent(new win.DragEvent("drop", opts));
  } catch (e) {}
});
const EXT_SCHEMES = /^(mailto|tel|zoommtg|zoomus|tg|slack|vscode|vscode-insiders|cursor|feishu|lark|dingtalk|weixin|wechat|msteams|discord|obsidian|notion|spotify|figma):/i;
addEventListener("click", e => {
  try {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    let el = e.target;
    while (el && el.tagName !== "A") el = el.parentElement;
    if (!el || !el.href) return;
    if (EXT_SCHEMES.test(el.href)) {
      e.preventDefault();
      sendAsyncMessage("FacetExternalUrl", { url: el.href });
    }
  } catch (err) {}
}, true);`;
  let fontScript = false;
  function loadFontScript() {
    if (fontScript) {
      return;
    }
    fontScript = true;
    Services.mm.addMessageListener("FacetFont", m => {
      caretFont = m.data || null;
      if (caretFont && !fontSeen) {
        fontSeen = true;
        send({ t: "log", s: "font script: text field font " + caretFont.family + " " + caretFont.size + "px" });
      }
      if (caretWin) {
        caretLine = true;
        caretChanged(caretWin, caretFocus);
      }
    });
    Services.mm.addMessageListener("FacetExternalUrl", m => {
      if (m.data && typeof m.data.url === "string") {
        send({ t: "external-url", url: m.data.url });
      }
    });
    // Forward web desktop notifications (Notification API) to the local client OS.
    try {
      Services.obs.addObserver({
        observe(subject, topic) {
          if (topic !== "alertshow" || !subject) return;
          try {
            const a = subject.QueryInterface(I.nsIAlertNotification);
            send({ t: "notify", title: String(a.title || ""), body: String(a.text || "") });
          } catch (e) {}
        },
      }, "alertshow");
    } catch (e) {}
    Services.mm.loadFrameScript("data:application/javascript;charset=utf-8," + encodeURIComponent(FONT_SCRIPT), true);
  }
  function caretChanged(win, focused) {
    caretFocus = focused;
    caretWin = win;
    if (caretPending) {
      return;
    }
    caretPending = true;
    // After the change is laid out; several notifications come together.
    Services.tm.dispatchToMainThread(() => {
      caretPending = false;
      try {
        reportCaret(win);
      } catch (e) {
        send({ t: "log", s: "caret: " + e });
      }
    });
  }
  function reportCaret(win) {
    let rect = null;
    if (caretFocus) {
      const U = win.windowUtils;
      const sel = U.sendQueryContentEvent(U.QUERY_SELECTED_TEXT, 0, 0, 0, 0);
      if (sel.succeeded && !sel.notFound) {
        const at = sel.reversed ? sel.offset : sel.offset + sel.text.length;
        const r = U.sendQueryContentEvent(U.QUERY_CARET_RECT, at, 0, 0, 0);
        if (r.succeeded) {
          rect = { x: r.left, y: r.top, w: Math.max(1, r.width), h: Math.max(1, r.height) };
        }
      }
    }
    let font, line;
    if (rect && caretFont) {
      ({ line, ...font } = caretFont);
    }
    if (!caretLine) {
      line = undefined;
    }
    caretLine = false;
    const ev = rect ? { t: "caret", ...rect, font, line } : { t: "caret" };
    const json = JSON.stringify(ev);
    if (json !== lastCaret) {
      lastCaret = json;
      send(ev);
    }
  }

  // Modifier keys the client may have left down (window lost focus, client
  // closed or crashed). Releasing them without dispatching key events keeps
  // e.g. a lone Alt release from toggling the menu bar.
  const MODIFIERS = [
    ["Alt", "AltLeft"], ["Alt", "AltRight"], ["AltGraph", "AltRight"],
    ["Control", "ControlLeft"], ["Control", "ControlRight"],
    ["Shift", "ShiftLeft"], ["Shift", "ShiftRight"],
    ["Meta", "MetaLeft"], ["Meta", "MetaRight"],
  ];
  const MOD_BITS = [
    [1, "Alt", "AltLeft"],
    [2, "Control", "ControlLeft"],
    [4, "Shift", "ShiftLeft"],
    [8, "Meta", "MetaLeft"],
  ];
  let modDown = 0;
  const modifierStates = new WeakMap();
  function modBitForKey(key) {
    if (key === "Alt" || key === "AltGraph") return 1;
    if (key === "Control") return 2;
    if (key === "Shift") return 4;
    if (key === "Meta") return 8;
    return 0;
  }
  function syncModifiers(win, t, want) {
    for (const [bit, key, code] of MOD_BITS) {
      const has = (modDown & bit) !== 0;
      const need = (want & bit) !== 0;
      if (need && !has) {
        try {
          t.keydown(new win.KeyboardEvent("", { key, code }), t.KEY_DONT_DISPATCH_MODIFIER_KEY_EVENT);
          modDown |= bit;
        } catch (e) {}
      } else if (!need && has) {
        try {
          t.keyup(new win.KeyboardEvent("", { key, code }), t.KEY_DONT_DISPATCH_MODIFIER_KEY_EVENT);
          modDown &= ~bit;
        } catch (e) {}
      }
    }
  }
  function releaseModifiers(win) {
    const t = textInput(win);
    for (const [key, code] of MODIFIERS) {
      try {
        t.keyup(new win.KeyboardEvent("", { key, code }), t.KEY_DONT_DISPATCH_MODIFIER_KEY_EVENT);
      } catch (e) {}
    }
    modDown = 0;
    modifierStates.set(win, 0);
  }

  function dismissPopupsOutside(win, x, y) {
    if (!openPopups.size) {
      return false;
    }
    const active = [];
    for (const p of openPopups) {
      if (!p.isConnected || p.state !== "open") {
        openPopups.delete(p);
        continue;
      }
      if (p.ownerDocument !== win.document) continue;
      if (p.localName === "tooltip") {
        continue;
      }
      active.push(p);
    }
    if (!active.length) {
      return false;
    }
    for (const p of active) {
      try {
        const r = p.getOuterScreenRect();
        const pw = (p.ownerDocument && p.ownerDocument.defaultView) || win;
        const left = r.left - pw.mozInnerScreenX;
        const top = r.top - pw.mozInnerScreenY;
        if (x >= left && x <= left + r.width && y >= top && y <= top + r.height) {
          return false;
        }
      } catch (e) {}
    }
    let dismissed = false;
    for (const p of active) {
      try {
        if (typeof p.hidePopup === "function") {
          p.hidePopup();
          openPopups.delete(p);
          dismissed = true;
        }
      } catch (e) {}
    }
    if (dismissed) {
      reportPopups(false);
    }
    return dismissed;
  }

  function mouse(win, type, m) {
    win.windowUtils.jugglerSendMouseEvent(
      type, m.x, m.y, m.b | 0, m.c | 0, m.m | 0,
      false /* ignoreRootScrollFrame */, 0.0 /* pressure */,
      win.MouseEvent.MOZ_SOURCE_MOUSE,
      true /* isDOMEventSynthesized, as Juggler */, false /* isWidgetEventSynthesized */,
      m.bs | 0, win.windowUtils.DEFAULT_MOUSE_POINTER_ID, false /* disablePointerEvent */);
  }

  function handle(m, win = browserWindow()) {
    if (!win) {
      return;
    }
    modDown = modifierStates.get(win) || 0;
    try { switch (m.t) {
      case "mm": mouse(win, "mousemove", m); break;
      case "md":
        if (dismissPopupsOutside(win, m.x, m.y) && (m.b | 0) !== 2) {
          break;
        }
        mouse(win, "mousedown", m);
        // The OS widget layer normally turns a right press into a context
        // menu event; synthesized input has to ask for it (as Juggler does).
        if ((m.b | 0) === 2) {
          mouse(win, "contextmenu", m);
        }
        break;
      case "mu": mouse(win, "mouseup", m); break;
      case "wh":
        // deltaMode 0 = pixels, 1 = lines. Pixel deltas are device pixels.
        win.windowUtils.sendWheelEvent(m.x, m.y, m.dx, m.dy, 0, m.mode | 0, m.m | 0,
          m.mode === 1 ? Math.round(m.dx) : 0, m.mode === 1 ? Math.round(m.dy) : 0, 0);
        break;
      case "kd":
      case "ku": {
        const t = textInput(win);
        const mbit = modBitForKey(m.key);
        if (mbit) {
          if (m.t === "kd") {
            modDown |= mbit;
          } else {
            modDown &= ~mbit;
          }
        } else if (m.t === "kd" && typeof m.m === "number") {
          syncModifiers(win, t, m.m | 0);
        }
        // "quiet": a release the user did not make (focus loss); for
        // modifiers it only updates the modifier state.
        // (The flag is an error for non-modifier keys.)
        const quiet = m.t === "ku" && m.quiet && MODIFIERS.some(([key]) => key === m.key);
        const dispatch = (key, code) => {
          const ev = new win.KeyboardEvent("", { key, code, repeat: !!m.rep });
          if (m.t === "kd") {
            t.keydown(ev);
          } else {
            t.keyup(ev, quiet ? t.KEY_DONT_DISPATCH_MODIFIER_KEY_EVENT : 0);
          }
        };
        // Gecko rejects a `code` it does not know and a multi-character
        // `key` it cannot name (some keyboards and IMEs report such keys):
        // retry without the code, then as an unidentified key.
        const tries = [[m.key, m.code || ""], [m.key, ""], ["Unidentified", ""]];
        for (let i = 0; i < tries.length; i++) {
          try {
            dispatch(...tries[i]);
            if (i > 0) {
              keyNote(`key ${JSON.stringify(m.key)} code ${JSON.stringify(m.code)} rejected; sent as ${JSON.stringify(tries[i])}`);
            }
            break;
          } catch (e) {
            if (i === tries.length - 1) {
              keyNote(`key ${JSON.stringify(m.key)} code ${JSON.stringify(m.code)} dropped: ${e.name || e}`);
            }
          }
        }
        break;
      }
      case "reset":
        releaseModifiers(win);
        send({ t: "log", s: "input reset: modifiers released" });
        break;
      case "text":
        textInput(win).commitCompositionWith(m.s);
        break;
      case "resize": {
        // The window follows the client's window. CamoufoxWindow holds the
        // identity's startup size for a few seconds (and may pin the content
        // area); this event is its hook for a driver taking over the size.
        if (!win.nvrSized) {
          win.nvrSized = true;
          win.dispatchEvent(new win.CustomEvent("CamoufoxViewportSized"));
        }
        // HiDPI clients: the browser renders at the client's scale factor
        // (sizes and coordinates stay in CSS pixels), so text is sharp.
        let scaleChanged = false;
        if (m.scale > 0 && m.scale <= 4) {
          const want = String(Math.round(m.scale * 100) / 100);
          if (Services.prefs.getCharPref("layout.css.devPixelsPerPx", "-1.0") !== want) {
            Services.prefs.setCharPref("layout.css.devPixelsPerPx", want);
            scaleChanged = true;
          }
        }
        if (m.w > 0 && m.h > 0) {
          const targetW = m.w | 0;
          const targetH = m.h | 0;
          const seq = (win._nvrResizeSeq = (win._nvrResizeSeq || 0) + 1);
          const applyResize = () => {
            const cur = browserWindow();
            if (!cur || cur._nvrResizeSeq !== seq) {
              return;
            }
            if (cur.outerWidth !== targetW || cur.outerHeight !== targetH) {
              cur.resizeTo(targetW, targetH);
            }
          };
          applyResize();
          // Changing devPixelsPerPx recalculates headless widget bounds asynchronously;
          // re-apply resizeTo after Gecko settles so the viewport doesn't shrink.
          if (scaleChanged) {
            win.setTimeout(applyResize, 0);
            win.setTimeout(applyResize, 60);
          }
        }
        break;
      }
      case "clip":
        setClipboard(m);
        break;
      case "picked": {
        const done = pendingPicks.get(m.id);
        if (done) {
          pendingPicks.delete(m.id);
          done(m.paths || []);
        }
        break;
      }
      case "drop-files": {
        const paths = m.paths || [];
        const browser = win.gBrowser && win.gBrowser.selectedBrowser;
        if (!browser || !paths.length) {
          break;
        }
        const rect = browser.getBoundingClientRect();
        const cx = Math.max(0, (m.x || 0) - rect.left);
        const cy = Math.max(0, (m.y || 0) - rect.top);
        Promise.all(paths.map(p => File.createFromFileName(p).catch(() => null))).then(list => {
          const files = list.filter(Boolean);
          if (files.length && browser.messageManager) {
            browser.messageManager.sendAsyncMessage("FacetDrop", { x: cx, y: cy, files });
          }
        });
        break;
      }
      case "nav":
        win.gBrowser.selectedBrowser.fixupAndLoadURIString(m.url, {
          triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(),
        });
        break;
    } } finally { modifierStates.set(win, modDown); }
  }

  const clients = new Set();
  function send(obj) {
    const line = JSON.stringify(obj).replace(/[\u0080-￿]/g,
      c => "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0")) + "\n";
    for (const out of clients) {
      try {
        out.write(line, line.length);
      } catch (e) {
        clients.delete(out);
      }
    }
  }

  // Notes about keys the browser would not take (first few only).
  let keyNotes = 0;
  function keyNote(s) {
    if (keyNotes++ < 20) {
      send({ t: "log", s });
    }
  }

  // ---- Clipboard -------------------------------------------------------
  // The headless clipboard lives in this process and holds text, HTML and a
  // PNG image. What the client copies is put on it; what is copied in the
  // browser is sent to the clients (polled with the title, as headless has
  // no clipboard-change notification): {"t":"clip","s":text,"html":...,
  // "png":base64}, the last two only when there.
  const MAX_CLIP = 1 << 20; // characters of text
  const MAX_HTML = 4 << 20; // characters of HTML
  const MAX_PNG = 16 << 20; // bytes of image
  let lastClip = null;
  let clipErrorShown = false;
  function readFlavor(flavor) {
    const trans = C["@mozilla.org/widget/transferable;1"].createInstance(I.nsITransferable);
    trans.init(null);
    trans.addDataFlavor(flavor);
    Services.clipboard.getData(trans, Services.clipboard.kGlobalClipboard);
    const data = {};
    try {
      trans.getTransferData(flavor, data);
    } catch (e) {
      return null; // not on the clipboard
    }
    return data.value;
  }
  // What is on the clipboard: text, HTML and the image's size (`pngSize`).
  // The image itself (`png`, base64) only with `withImage`: it is read
  // only when the rest says the clipboard changed.
  function readClipboard(withImage) {
    const text = readFlavor("text/plain");
    const html = readFlavor("text/html");
    const png = readFlavor("image/png");
    const clip = { s: text ? text.QueryInterface(I.nsISupportsString).data : "", pngSize: 0 };
    if (html) {
      clip.html = html.QueryInterface(I.nsISupportsString).data;
    }
    if (png) {
      const stream = png.QueryInterface(I.nsIInputStream);
      clip.pngSize = stream.available();
      if (withImage && clip.pngSize > 0 && clip.pngSize <= MAX_PNG) {
        const bin = C["@mozilla.org/binaryinputstream;1"].createInstance(I.nsIBinaryInputStream);
        bin.setInputStream(stream);
        clip.png = toBase64(new Uint8Array(bin.readByteArray(clip.pngSize)));
      }
    }
    return clip;
  }
  // Standard base64 (the autoconfig sandbox has no atob / btoa).
  function toBase64(bytes) {
    return ChromeUtils.base64URLEncode(bytes, { pad: true }).replace(/-/g, "+").replace(/_/g, "/");
  }
  function fromBase64(s) {
    return ChromeUtils.base64URLDecode(s.replace(/\+/g, "-").replace(/\//g, "_"), { padding: "ignore" });
  }
  function sameClip(a, b) {
    return a && b && a.s === b.s && a.html === b.html && a.pngSize === b.pngSize;
  }
  function setClipboard(m) {
    const clip = { s: typeof m.s === "string" ? m.s : "" };
    if (typeof m.html === "string" && m.html.length <= MAX_HTML) {
      clip.html = m.html;
    }
    if (typeof m.png === "string" && m.png.length <= MAX_PNG * 4 / 3 + 4) {
      clip.png = m.png;
    }
    if (clip.s.length > MAX_CLIP || (!clip.s && !clip.html && !clip.png)) {
      return;
    }
    try {
      const trans = C["@mozilla.org/widget/transferable;1"].createInstance(I.nsITransferable);
      trans.init(null);
      const str = value => {
        const w = C["@mozilla.org/supports-string;1"].createInstance(I.nsISupportsString);
        w.data = value;
        return w;
      };
      if (clip.s) {
        trans.addDataFlavor("text/plain");
        trans.setTransferData("text/plain", str(clip.s));
      }
      if (clip.html) {
        trans.addDataFlavor("text/html");
        trans.setTransferData("text/html", str(clip.html));
      }
      if (clip.png) {
        const image = C["@mozilla.org/image/tools;1"].getService(I.imgITools)
          .decodeImageFromArrayBuffer(fromBase64(clip.png), "image/png");
        trans.addDataFlavor("application/x-moz-nativeimage");
        trans.setTransferData("application/x-moz-nativeimage", image);
      }
      Services.clipboard.setData(trans, null, Services.clipboard.kGlobalClipboard);
      // What is on it now (the image is stored re-encoded), so the poll
      // does not send it back.
      lastClip = readClipboard(false);
    } catch (e) {
      send({ t: "log", s: "clipboard write: " + e });
    }
  }
  function pollClipboard() {
    let clip;
    try {
      clip = readClipboard(false);
    } catch (e) {
      if (!clipErrorShown) {
        clipErrorShown = true;
        send({ t: "log", s: "clipboard read: " + e });
      }
      return;
    }
    if (lastClip === null) {
      lastClip = clip; // what was there at startup is not news
    } else if (!sameClip(clip, lastClip)) {
      lastClip = clip;
      if (clip.s.length > MAX_CLIP) {
        return;
      }
      const out = { t: "clip", s: clip.s };
      if (clip.html && clip.html.length <= MAX_HTML) {
        out.html = clip.html;
      }
      if (clip.pngSize > 0) {
        try {
          const full = readClipboard(true);
          if (full.png) {
            out.png = full.png;
          }
        } catch (e) {
          send({ t: "log", s: "clipboard image: " + e });
        }
      }
      send(out);
    }
  }

  // ---- Cursor -----------------------------------------------------------
  // The headless widget reports the cursor a page asks for (gecko patch) as
  // an nsCursor number; the client shows the matching system cursor.
  let cursor = 0;
  Services.obs.addObserver({
    observe(_subject, _topic, data) {
      cursor = parseInt(data, 10) || 0;
      send({ t: "cursor", c: cursor });
    },
  }, "nvr-cursor");

  // ---- File picker ------------------------------------------------------
  // <input type=file> and "Save as" ask the client: it shows its own file
  // dialog, uploads the files to the server, and the server answers with
  // their paths here. Saving goes to the download directory, from where
  // finished downloads are sent to the client.
  const pendingPicks = new Map();
  let nextPick = 1;
  const FILTERS = [
    [0x002, "HTML", "*.html; *.htm; *.shtml; *.xhtml"],
    [0x004, "Text", "*.txt; *.text"],
    [0x008, "Images", "*.jpe; *.jpg; *.jpeg; *.gif; *.png; *.bmp; *.ico; *.svg; *.svgz; *.tif; *.tiff; *.ai; *.drw; *.pct; *.psp; *.xcf; *.psd; *.raw; *.webp; *.heic; *.avif; *.jxl"],
    [0x010, "XML", "*.xml"],
    [0x100, "Audio", "*.aac; *.aif; *.flac; *.iff; *.m4a; *.m4b; *.mid; *.midi; *.mp3; *.mpa; *.mpc; *.oga; *.ogg; *.opus; *.ra; *.ram; *.snd; *.wav; *.wma"],
    [0x200, "Video", "*.avi; *.divx; *.flv; *.m4v; *.mkv; *.mov; *.mp4; *.mpeg; *.mpg; *.ogm; *.ogv; *.ogx; *.rm; *.rmvb; *.smil; *.webm; *.wmv; *.xvid"],
    [0x400, "PDF", "*.pdf"],
  ];
  function downloadDir() {
    try {
      return Services.prefs.getStringPref("browser.download.dir");
    } catch (e) {
      return Services.dirsvc.get("TmpD", I.nsIFile).path;
    }
  }
  function localFile(path) {
    const f = C["@mozilla.org/file/local;1"].createInstance(I.nsILocalFile || I.nsIFile);
    f.initWithPath(path);
    return f;
  }
  function NvrFilePicker() {
    this.filters = [];
    this.results = [];
    this.domResults = [];
  }
  NvrFilePicker.prototype = {
    QueryInterface(iid) {
      if (iid.equals(I.nsIFilePicker) || iid.equals(I.nsISupports)) {
        return this;
      }
      throw Components.results.NS_ERROR_NO_INTERFACE;
    },
    init(bc, title, mode) {
      this.title = title || "";
      this.mode = mode;
      this.window = (bc && bc.window) || null;
    },
    isModeSupported(_mode) {
      return Promise.resolve(true);
    },
    appendFilters(mask) {
      for (const [bit, name, patterns] of FILTERS) {
        if (mask & bit) {
          this.appendFilter(name, patterns);
        }
      }
    },
    appendFilter(title, filter) {
      this.filters.push({ name: title || filter, patterns: String(filter).split(";").map(x => x.trim()).filter(Boolean) });
    },
    appendRawFilter(filter) {
      this.appendFilter(filter, filter);
    },
    defaultString: "",
    defaultExtension: "",
    filterIndex: 0,
    displayDirectory: null,
    displaySpecialDirectory: "",
    addToRecentDocs: false,
    okButtonLabel: "",
    capture: 0,
    get file() {
      return this.results[0] || null;
    },
    get fileURL() {
      return this.results[0] ? Services.io.newFileURI(this.results[0]) : null;
    },
    *_iter(list) {
      for (const x of list) {
        yield x;
      }
    },
    get files() {
      return this._iter(this.results);
    },
    get domFileOrDirectory() {
      return this.domResults[0] || null;
    },
    get domFileOrDirectoryEnumerator() {
      return this._iter(this.domResults);
    },
    get domFilesInWebKitDirectory() {
      throw Components.results.NS_ERROR_FAILURE;
    },
    open(callback) {
      if (getenv("FACET_WORKSPACES") === "1") {
        if (callback) Services.tm.dispatchToMainThread(() => callback.done(I.nsIFilePicker.returnCancel));
        return;
      }
      try {
        this._open(callback);
      } catch (e) {
        send({ t: "log", s: "file picker: " + e });
        if (callback) {
          Services.tm.dispatchToMainThread(() => callback.done(I.nsIFilePicker.returnCancel));
        }
      }
    },
    _open(callback) {
      send({ t: "log", s: `file picker: mode ${this.mode}, ${clients.size} client(s)` });
      const finish = result => {
        if (callback) {
          try {
            callback.done(result);
          } catch (e) {}
        }
      };
      const FP = I.nsIFilePicker;
      if (this.mode === FP.modeSave) {
        // Saved files land in the download directory and reach the client
        // as a download.
        let name = (this.defaultString || "download").replace(/[\/\\:*?"<>|\x00-\x1f]/g, "_");
        if (this.defaultExtension && !/\.[^.]+$/.test(name)) {
          name += "." + this.defaultExtension;
        }
        const f = localFile(downloadDir());
        f.append(name);
        try {
          f.createUnique(I.nsIFile.NORMAL_FILE_TYPE, 0o644);
          f.remove(false);
        } catch (e) {}
        this.results = [f];
        Services.tm.dispatchToMainThread(() => finish(FP.returnOK));
        return;
      }
      if (clients.size === 0) {
        Services.tm.dispatchToMainThread(() => finish(FP.returnCancel));
        return;
      }
      const id = nextPick++;
      pendingPicks.set(id, async paths => {
        this.results = [];
        this.domResults = [];
        for (const p of paths) {
          try {
            const f = localFile(p);
            this.results.push(f);
            if (this.window && this.window.File) {
              this.domResults.push(await this.window.File.createFromNsIFile(f, { existenceCheck: false }));
            }
          } catch (e) {
            send({ t: "log", s: "picked file " + p + ": " + e });
          }
        }
        finish(this.results.length ? FP.returnOK : FP.returnCancel);
      });
      send({
        t: "pick",
        id,
        title: this.title,
        multiple: this.mode === FP.modeOpenMultiple,
        folder: this.mode === FP.modeGetFolder,
        filters: this.filters,
      });
    },
  };
  try {
    const registrar = Components.manager.QueryInterface(I.nsIComponentRegistrar);
    const cid = Components.ID("{6a3c5e5e-2b8e-4c7c-9f0e-9d1b2a7e4f10}");
    registrar.registerFactory(cid, "NVR file picker", "@mozilla.org/filepicker;1", {
      createInstance(iid) {
        return new NvrFilePicker().QueryInterface(iid);
      },
      QueryInterface(iid) {
        if (iid.equals(I.nsIFactory) || iid.equals(I.nsISupports)) {
          return this;
        }
        throw Components.results.NS_ERROR_NO_INTERFACE;
      },
    });
  } catch (e) {
    Services.console.logStringMessage("NVR: file picker: " + e);
  }

  // ---- Downloads --------------------------------------------------------
  // Stream downloads to connected clients as they are written to disk so
  // large files arrive at the client concurrently with the browser download.
  function watchDownloads() {
    // Forward "Show in Folder" from Firefox's Downloads panel / Library to the client.
    try {
      const { DownloadIntegration } = ChromeUtils.importESModule("resource://gre/modules/DownloadIntegration.sys.mjs");
      if (DownloadIntegration && typeof DownloadIntegration.showContainingDirectory === "function") {
        DownloadIntegration.showContainingDirectory = async function(path) {
          const name = String(path || "").split(/[\/\\]/).pop() || "";
          if (name) {
            send({ t: "reveal-download", name });
          }
        };
      }
    } catch (e) {
      Services.console.logStringMessage("NVR: DownloadIntegration hook: " + e);
    }
    const { Downloads } = ChromeUtils.importESModule("resource://gre/modules/Downloads.sys.mjs");
    Downloads.getList(Downloads.ALL).then(list => {
      const done = new WeakSet();
      const started = new WeakMap();
      let nextId = 1;
      list.addView({
        onDownloadAdded(d) {
          if (d.succeeded) {
            done.add(d); // finished in an earlier session
          }
        },
        onDownloadChanged(d) {
          if (done.has(d)) {
            return;
          }
          if (!started.has(d) && !d.succeeded && !d.canceled && !d.error && d.target && d.target.path) {
            if (d.currentBytes > 0 || d.totalBytes > 0) {
              const id = nextId++;
              started.set(d, id);
              send({
                t: "download-start",
                id,
                path: d.target.path,
                part: d.target.partFilePath || "",
                size: d.totalBytes > 0 ? d.totalBytes : 0,
              });
            }
          }
          if (d.succeeded) {
            done.add(d);
            const id = started.get(d);
            if (id) {
              send({ t: "download-done", id, path: d.target.path });
            } else {
              send({ t: "download", path: d.target.path });
            }
          } else if (d.canceled || d.error) {
            done.add(d);
            const id = started.get(d);
            if (id) {
              send({ t: "download-cancel", id });
            }
          }
        },
      });
    });
  }

  // FACET_WORKSPACE_IMPLEMENTATION
  const workspaceRPC = getenv("FACET_WORKSPACES") === "1" ? startWorkspaces() : null;

  // ---- One window -------------------------------------------------------
  // The client shows one window. Anything that would open another browser
  // window (Ctrl+N, a link's target, "open in new window") becomes a tab of
  // the first one instead.
  function mergeWindow(win) {
    if (workspaceRPC) return;
    const main = Services.wm.getEnumerator("navigator:browser").getNext();
    if (!main || main === win || !win.gBrowser || !main.gBrowser) {
      return;
    }
    for (const tab of [...win.gBrowser.tabs]) {
      main.gBrowser.adoptTab(tab, { selectTab: true });
    }
    win.close();
    main.focus();
  }
  Services.wm.addListener({
    onOpenWindow(xulWin) {
      const win = xulWin.docShell.domWindow;
      win.addEventListener("load", () => {
        if (win.document.documentElement.getAttribute("windowtype") !== "navigator:browser") {
          return;
        }
        // Tabs exist once the browser window finished its startup.
        const merge = () => {
          try {
            mergeWindow(win);
          } catch (e) {
            send({ t: "log", s: "merge window: " + e });
          }
        };
        if (win.gBrowserInit && win.gBrowserInit.delayedStartupFinished) {
          merge();
        } else {
          const obs = (subject, topic) => {
            if (subject === win) {
              Services.obs.removeObserver(obs, "browser-delayed-startup-finished");
              merge();
            }
          };
          Services.obs.addObserver(obs, "browser-delayed-startup-finished");
        }
      }, { once: true });
    },
    onCloseWindow() {},
  });

  // ---- Fullscreen -------------------------------------------------------
  // A page going fullscreen (video) asks the client to go fullscreen too.
  let fullscreen = false;
  function checkFullscreen(win) {
    const on = !!(win && win.fullScreen);
    if (on !== fullscreen) {
      fullscreen = on;
      send({ t: "fullscreen", on });
    }
  }

  // Popups (menus, panels, <select> dropdowns, tooltips) are separate widgets,
  // each with its own WebRender document. The client draws them over the
  // window at the rects reported here (device pixels, relative to the window).
  const openPopups = new Set();
  let lastPopups = "";
  let lastMenuItems = "";
  function reportPopups(force) {
    const win = browserWindow();
    if (!win) {
      return;
    }
    let scale = win.devicePixelRatio || 1;
    try {
      scale = win.windowUtils.toTopLevelWidgetRect(0, 0, 1, 1).width || scale;
    } catch (e) {}
    const list = [];
    const menuItems = [];
    for (const p of openPopups) {
      if (!p.isConnected || p.state !== "open") {
        openPopups.delete(p);
        continue;
      }
      const r = p.getOuterScreenRect();
      const pw = (p.ownerDocument && p.ownerDocument.defaultView) || win;
      const px = Math.round((r.left - pw.mozInnerScreenX) * scale);
      const py = Math.round((r.top - pw.mozInnerScreenY) * scale);
      const pwid = Math.round(r.width * scale);
      const ph = Math.round(r.height * scale);
      list.push({ x: px, y: py, w: pwid, h: ph });
      // Report visible enabled <menuitem> hit rects for <select> dropdowns and
      // context menus so the client can highlight hovered items locally in 0 ms.
      if (p.localName === "menupopup") {
        try {
          const items = p.querySelectorAll("menuitem");
          for (const item of items) {
            if (item.hidden || item.disabled || menuItems.length >= 256) {
              continue;
            }
            const ir = item.getBoundingClientRect();
            const iw = Math.round(ir.width * scale);
            const ih = Math.round(ir.height * scale);
            if (iw > 4 && ih > 4) {
              menuItems.push([
                px + Math.round(ir.left * scale),
                py + Math.round(ir.top * scale),
                iw,
                ih,
              ]);
            }
          }
        } catch (e) {}
      }
    }
    const json = JSON.stringify(list);
    if (force || json !== lastPopups) {
      lastPopups = json;
      send({ t: "popups", list });
    }
    const mjson = JSON.stringify(menuItems);
    if (force || mjson !== lastMenuItems) {
      lastMenuItems = mjson;
      send({ t: "menu-items", items: menuItems });
    }
  }
  const hooked = new WeakSet();
  function hookWindow(win) {
    if (!win || hooked.has(win)) {
      return;
    }
    hooked.add(win);
    try {
      loadFontScript();
    } catch (e) {
      send({ t: "log", s: "font script: " + e });
    }
    // Be the window's IME from the start (focus notifications).
    try {
      textInput(win);
    } catch (e) {
      send({ t: "log", s: "text input: " + e });
    }
    const track = e => {
      try {
        trackEvent(e);
      } catch (err) {
        send({ t: "log", s: "popup tracking: " + err });
      }
    };
    const trackEvent = e => {
      const p = e.originalTarget;
      if (e.type === "popuphidden") {
        openPopups.delete(p);
      } else {
        openPopups.add(p);
      }
      // Layout of a just-opened popup settles across the first few frames.
      reportPopups(false);
      win.setTimeout(() => reportPopups(false), 16);
      win.setTimeout(() => reportPopups(false), 80);
    };
    for (const type of ["popupshown", "popuphidden", "popuppositioned"]) {
      win.addEventListener(type, track, true);
    }
    // A headless browser has no drag service, so no drag of the browser's
    // own UI can complete. A tab drag used to switch the tab strip into
    // moving-tab mode and never leave it (its recovery asks the missing drag
    // service and throws every second): the strip then covered the toolbar
    // with pointer-events: none and the reload button, address bar ... no
    // longer took clicks. Do not let such drags start. (Page content is in
    // other processes; its drags never reach this window.)
    win.addEventListener("dragstart", e => {
      e.preventDefault();
      e.stopPropagation();
    }, true);
    win.addEventListener("sizemodechange", () => checkFullscreen(win));
    win.addEventListener("fullscreen", () => win.setTimeout(() => checkFullscreen(win), 0));
  }

  let lastTitle = null;
  Services.tm.dispatchToMainThread(() => {
    try {
      if (workspaceRPC) return;
      watchDownloads();
    } catch (e) {
      Services.console.logStringMessage("NVR: downloads: " + e);
    }
    const timer = C["@mozilla.org/timer;1"].createInstance(I.nsITimer);
    timer.initWithCallback({
      notify() {
        const win = browserWindow();
        try {
          hookWindow(win);
          reportPopups(false);
        } catch (err) {
          send({ t: "log", s: "popups: " + err });
        }
        pollClipboard();
        const title = win ? win.document.title : "";
        if (title !== lastTitle) {
          lastTitle = title;
          send({ t: "title", s: title });
        }
      },
    }, 500, I.nsITimer.TYPE_REPEATING_SLACK);
    nvrInput.timer = timer; // keep alive
  });

  const server = C["@mozilla.org/network/server-socket;1"].createInstance(I.nsIServerSocket);
  server.init(port, true /* loopback only */, -1);
  server.asyncListen({
    onSocketAccepted(_srv, transport) {
      const input = transport.openInputStream(0, 0, 0);
      const out = transport.openOutputStream(I.nsITransport.OPEN_UNBUFFERED, 0, 0);
      const bin = C["@mozilla.org/binaryinputstream;1"].createInstance(I.nsIBinaryInputStream);
      bin.setInputStream(input);
      const pump = C["@mozilla.org/network/input-stream-pump;1"].createInstance(I.nsIInputStreamPump);
      pump.init(input, 0, 0, true);
      let buf = "";
      let authed = false;
      pump.asyncRead({
        onStartRequest() {},
        onStopRequest() {
          clients.delete(out);
        },
        onDataAvailable(_req, _stream, _off, count) {
          buf += bin.readBytes(count);
          let nl;
          while ((nl = buf.indexOf("\n")) >= 0) {
            const line = buf.slice(0, nl);
            buf = buf.slice(nl + 1);
            if (!authed) {
              if (line !== token) {
                transport.close(Components.results.NS_ERROR_ABORT);
                return;
              }
              authed = true;
              clients.add(out);
              lastTitle = null;
              lastPopups = "";
              send({ t: "cursor", c: cursor });
              lastCaret = "";
              if (caretFocus && tipWin) {
                caretChanged(tipWin, true);
              }
              if (fullscreen) {
                send({ t: "fullscreen", on: true });
              }
              continue;
            }
            try {
              if (workspaceRPC) {
                const msg = JSON.parse(line);
                if (msg.t === "workspace") workspaceRPC(msg);
              } else {
                handle(JSON.parse(line));
              }
            } catch (e) {
              if (workspaceRPC) continue;
              send({ t: "log", s: "input: " + e + " in " + line });
              Services.console.logStringMessage("NVR input: " + e + " in " + line);
            }
          }
        },
      });
    },
    onStopListening() {},
  });
  nvrInput.server = server; // keep alive
})();
