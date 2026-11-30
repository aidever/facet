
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

  let tip = null;
  let tipWin = null;
  function textInput(win) {
    if (!tip || tipWin !== win) {
      tip = C["@mozilla.org/text-input-processor;1"].createInstance(I.nsITextInputProcessor);
      tip.beginInputTransaction(win, () => true);
      tipWin = win;
    }
    return tip;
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
  function releaseModifiers(win) {
    const t = textInput(win);
    for (const [key, code] of MODIFIERS) {
      try {
        t.keyup(new win.KeyboardEvent("", { key, code }), t.KEY_DONT_DISPATCH_MODIFIER_KEY_EVENT);
      } catch (e) {}
    }
  }

  function mouse(win, type, m) {
    win.windowUtils.jugglerSendMouseEvent(
      type, m.x, m.y, m.b | 0, m.c | 0, m.m | 0,
      false /* ignoreRootScrollFrame */, 0.0 /* pressure */,
      win.MouseEvent.MOZ_SOURCE_MOUSE,
      true /* isDOMEventSynthesized, as Juggler */, false /* isWidgetEventSynthesized */,
      m.bs | 0, win.windowUtils.DEFAULT_MOUSE_POINTER_ID, false /* disablePointerEvent */);
  }

  function handle(m) {
    const win = browserWindow();
    if (!win) {
      return;
    }
    switch (m.t) {
      case "mm": mouse(win, "mousemove", m); break;
      case "md":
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
        const ev = new win.KeyboardEvent("", { key: m.key, code: m.code || "", repeat: !!m.rep });
        if (m.t === "kd") {
          t.keydown(ev);
        } else {
          // "quiet": a release the user did not make (focus loss); for
          // modifiers it only updates the modifier state.
          // (The flag is an error for non-modifier keys.)
          const quiet = m.quiet && MODIFIERS.some(([key]) => key === m.key);
          t.keyup(ev, quiet ? t.KEY_DONT_DISPATCH_MODIFIER_KEY_EVENT : 0);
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
      case "resize":
        // The window follows the client's window. CamoufoxWindow holds the
        // identity's startup size for a few seconds (and may pin the content
        // area); this event is its hook for a driver taking over the size.
        if (!win.nvrSized) {
          win.nvrSized = true;
          win.dispatchEvent(new win.CustomEvent("CamoufoxViewportSized"));
        }
        if (m.w > 0 && m.h > 0 && (win.outerWidth !== m.w || win.outerHeight !== m.h)) {
          win.resizeTo(m.w, m.h);
        }
        break;
      case "nav":
        win.gBrowser.selectedBrowser.fixupAndLoadURIString(m.url, {
          triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(),
        });
        break;
    }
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

  // Popups (menus, panels, <select> dropdowns, tooltips) are separate widgets,
  // each with its own WebRender document. The client draws them over the
  // window at the rects reported here (device pixels, relative to the window).
  const openPopups = new Set();
  let lastPopups = "";
  function reportPopups(force) {
    const win = browserWindow();
    if (!win) {
      return;
    }
    const scale = win.windowUtils.toTopLevelWidgetRect(0, 0, 1, 1).width || 1;
    const list = [];
    for (const p of openPopups) {
      if (!p.isConnected || p.state !== "open") {
        openPopups.delete(p);
        continue;
      }
      const r = p.getOuterScreenRect();
      const pw = (p.ownerDocument && p.ownerDocument.defaultView) || win;
      list.push({
        x: Math.round((r.left - pw.mozInnerScreenX) * scale),
        y: Math.round((r.top - pw.mozInnerScreenY) * scale),
        w: Math.round(r.width * scale),
        h: Math.round(r.height * scale),
      });
    }
    const json = JSON.stringify(list);
    if (force || json !== lastPopups) {
      lastPopups = json;
      send({ t: "popups", list });
    }
  }
  const hooked = new WeakSet();
  function hookWindow(win) {
    if (!win || hooked.has(win)) {
      return;
    }
    hooked.add(win);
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
      // Layout of a just-opened popup settles a tick later.
      reportPopups(false);
      win.setTimeout(() => reportPopups(false), 50);
    };
    for (const type of ["popupshown", "popuphidden", "popuppositioned"]) {
      win.addEventListener(type, track, true);
    }
  }

  let lastTitle = null;
  Services.tm.dispatchToMainThread(() => {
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
              continue;
            }
            try {
              handle(JSON.parse(line));
            } catch (e) {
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
