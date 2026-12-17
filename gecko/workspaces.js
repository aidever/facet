// Installed inside nvrInput. Only enabled by the dedicated server mode.
function startWorkspaces() {
  const spaces = new Map(),
    pending = new Map(),
    tabIds = new WeakMap();
  const knownWindows = new WeakMap(),
    closing = new WeakSet();
  let quitting = false;
  const uid = () => Services.uuid.generateUUID().toString().slice(1, -1);
  const fail = (code) => {
    throw new Error(code);
  };
  const timeout = (win, promise, ms = 6000) =>
    new Promise((resolve, reject) => {
      const timer = C["@mozilla.org/timer;1"].createInstance(I.nsITimer);
      timer.initWithCallback(
        () => reject(new Error("RESULT_UNKNOWN")),
        ms,
        I.nsITimer.TYPE_ONE_SHOT,
      );
      promise.then(
        (value) => {
          timer.cancel();
          resolve(value);
        },
        (error) => {
          timer.cancel();
          reject(error);
        },
      );
    });

  // No selectors, arbitrary scripts, coordinates or chrome input from callers.
  // Keep actual element references in the originating process, not in the page.
  function contentActor() {
    // Headless Gecko has no platform drag loop. Support explicit draggable
    // elements inside one document without sharing data with another frame.
    let drag = null;
    function dragEvent(d, target, type) {
      if (!target?.isConnected || target.ownerDocument !== d.doc) return false;
      const event = new content.DragEvent(type, {
        bubbles:true, cancelable:true, dataTransfer:d.data,
        clientX:d.x, clientY:d.y, button:0, buttons:type === "drop" ? 0 : 1,
      });
      d.dispatching = true;
      try { return !target.dispatchEvent(event); }
      finally { d.dispatching = false; }
    }
    function finishDrag(drop) {
      const d = drag;
      drag = null;
      if (!d?.data || d.doc !== content.document) return;
      const accepted = drop && d.accept && d.over === d.doc.elementFromPoint(d.x,d.y);
      if (accepted) dragEvent(d,d.over,"drop");
      else {
        d.data.dropEffect = "none";
        dragEvent(d,d.over,"dragleave");
      }
      dragEvent(d,d.source,"dragend");
    }
    addMessageListener("FacetCancelDrag", () => finishDrag(false));
    addEventListener("pagehide", () => { drag = null; }, true);
    addEventListener("keydown", e => {
      if (e.isTrusted && e.key === "Escape") finishDrag(false);
    }, true);
    addEventListener("mousedown", e => {
      if (!e.isTrusted || e.button !== 0) return;
      finishDrag(false);
      const source = e.target.closest?.('[draggable="true"]');
      if (!source || source.ownerDocument !== content.document ||
          !/^https?:$/.test(content.location.protocol)) return;
      drag = {source,doc:content.document,x:e.clientX,y:e.clientY};
    }, true);
    addEventListener("dragstart", e => {
      if (drag && !drag.dispatching && e.isTrusted && drag.source.contains(e.target)) {
        e.preventDefault();
        e.stopImmediatePropagation();
      }
    }, true);
    addEventListener("mousemove", e => {
      const d = drag;
      if (!d || !e.isTrusted) return;
      if (!(e.buttons & 1) || !d.source.isConnected || d.doc !== content.document)
        return finishDrag(false);
      if (!d.data) {
        if (Math.hypot(d.x-e.clientX,d.y-e.clientY)<6) return;
        d.data = new content.DataTransfer();
        if (dragEvent(d,d.source,"dragstart")) { drag = null; return; }
      }
      d.x=e.clientX; d.y=e.clientY;
      const target=d.doc.elementFromPoint(d.x,d.y);
      dragEvent(d,d.source,"drag");
      if (target !== d.over) {
        dragEvent(d,d.over,"dragleave");
        d.over=target;
        dragEvent(d,target,"dragenter");
      }
      d.accept=dragEvent(d,target,"dragover");
    }, true);
    addEventListener("mouseup", e => {
      if (!drag || !e.isTrusted || e.button !== 0) return;
      drag.x=e.clientX; drag.y=e.clientY;
      finishDrag(true);
    }, true);
    // Only a playing audio/video element of this top-level origin. Never
    // request microphone, system audio or a browser-wide mix.
    let media = null;
    function stopMedia() {
      const m = media;
      media = null;
      if (!m) return;
      m.node.onaudioprocess = null;
      m.node.disconnect();
      m.source.disconnect();
      for (const t of m.stream.getTracks()) t.stop();
      m.context.close().catch(() => {});
      sendAsyncMessage("FacetMedia", {key:m.key, stopped:true});
    }
    addEventListener("pagehide", stopMedia, true);
    addMessageListener("FacetStopMedia", msg => {
      if (msg.data.key === media?.key) stopMedia();
    });
    function startMedia(m) {
      stopMedia();
      const el = [...content.document.querySelectorAll("audio,video")].find(e =>
        !e.paused && !e.ended && !e.muted && e.volume > 0 && !e.srcObject &&
        e.currentSrc && new content.URL(e.currentSrc).origin === m.origin &&
        /^https?:/.test(e.currentSrc));
      if (!el) return false;
      const stream = el.mozCaptureStream();
      let context;
      try {
        if (!stream.getAudioTracks().length) throw new Error();
        context = new content.AudioContext({sampleRate:48000});
        if (context.sampleRate !== 48000) throw new Error();
        const source = context.createMediaStreamSource(stream);
        const node = context.createScriptProcessor(1024,2,2);
        media = {stream, source, node, context, key:m.key};
        const url = el.currentSrc;
        const pcm = new Int16Array(1920);
        let pos = 0;
        node.onaudioprocess = e => {
          if (media?.key !== m.key) return;
          if (el.srcObject || el.currentSrc !== url || !el.isConnected || el.ended ||
              content.windowGlobalChild.innerWindowId !== m.document) return stopMedia();
          if (el.paused || el.muted || el.volume === 0) {pos=0;return;}
          const a = new Float32Array(e.inputBuffer.getChannelData(0));
          const b = new Float32Array(e.inputBuffer.getChannelData(1));
          for (let i=0;i<a.length;i++) {
            pcm[pos++] = Math.round(32767 * Math.min(1,Math.max(-1,a[i]*el.volume)));
            pcm[pos++] = Math.round(32767 * Math.min(1,Math.max(-1,b[i]*el.volume)));
            if (pos === pcm.length) {
              sendAsyncMessage("FacetMedia", {key:m.key,pcm});
              pos=0;
            }
          }
        };
        source.connect(node);
        node.connect(context.destination);
        context.resume().catch(() => {});
        return true;
      } catch (_) {
        for (const t of stream.getTracks()) t.stop();
        if (context) context.close().catch(() => {});
        media = null;
        return false;
      }
    }
    const edited = new WeakSet();
    for (const name of ["input", "change", "compositionstart"]) {
      addEventListener(name, e => {
        if (e.isTrusted && e.target?.ownerDocument === content.document) edited.add(content.document);
      }, true);
    }
    function protectedPage(d, mayDiscard) {
      if (drag || media || d.fullscreenElement || d.pictureInPictureElement) return "interaction";
      if (d.readyState !== "complete" || d.querySelector("iframe,frame,embed,object,dialog[open]"))
        return "page";
      if (edited.has(d) || d.designMode === "on" || d.querySelector("[contenteditable]")) return "draft";
      for (const el of d.querySelectorAll("input,textarea,select")) {
        if (el.localName === "select") {
          if ([...el.options].some(o => o.defaultSelected !== o.selected)) return "draft";
        } else if (el.files?.length || (el.type === "password" && el.value) ||
            el.value !== el.defaultValue || el.checked !== el.defaultChecked) return "draft";
      }
      for (const el of d.querySelectorAll("audio,video")) {
        if (el.srcObject || (!el.ended && !el.paused)) return "media";
      }
      if (mayDiscard && (d.querySelector("canvas,video,audio") ||
          [...d.querySelectorAll("*")].some(e => e.localName.includes("-") ||
            (e.openOrClosedShadowRoot && !e.openOrClosedShadowRoot.isUAWidget()))))
        return "page";
      return null;
    }
    const snapshots = new Map();
    let watched = null,
      version = 0,
      observer = null;
    const invalidate = () => {
      version++;
    };
    addEventListener(
      "pagehide",
      () => {
        snapshots.clear();
        watched = null;
        observer = null;
      },
      true,
    );
    addEventListener("scroll", invalidate, true);
    addEventListener("resize", invalidate, true);
    addMessageListener("FacetWorkspace", ({ data: m }) => {
      const reply = (data) =>
        sendAsyncMessage("FacetWorkspaceResult", { rid: m.rid, ...data });
      try {
        const d = content.document;
        if (m.op === "power_probe") {
          if (content.windowGlobalChild.innerWindowId !== m.document || content.location.origin !== m.origin)
            return reply({error:"DOCUMENT_CHANGED"});
          return reply({result:{checked:true, protectedBy:protectedPage(d, m.mayDiscard)}});
        }
        if (watched !== d) {
          try {
            observer?.disconnect();
          } catch (_) {
            /* previous document was destroyed */
          }
          snapshots.clear();
          watched = d;
          version++;
          observer = new content.MutationObserver(invalidate);
          observer.observe(d, {
            subtree: true,
            childList: true,
            attributes: true,
            characterData: true,
          });
        }
        if (observer.takeRecords().length) version++;
        if (m.op === "validate") {
          const saved = snapshots.get(m.actor);
          return reply(
            saved &&
              saved.rev === m.rev &&
              saved.version === version &&
              saved.d === d &&
              saved.url === d.URL
              ? { result: { valid: true } }
              : { error: "STALE_VIEW" },
          );
        }
        if (
          content.windowGlobalChild.innerWindowId !== m.document ||
          content.location.origin !== m.origin ||
          !/^https?:$/.test(content.location.protocol)
        )
          return reply({ error: "DOCUMENT_CHANGED" });
        if (m.op === "media_audio")
          return reply({result:{audio:startMedia(m)}});
        const label = (e) =>
          (
            e.getAttribute("aria-label") ||
            e.getAttribute("placeholder") ||
            e.labels?.[0]?.textContent ||
            e.textContent ||
            e.title ||
            ""
          )
            .trim()
            .slice(0, 120);
        const edit = (e) =>
          e.localName === "textarea" ||
          (e.localName === "input" &&
            [
              "text",
              "email",
              "search",
              "url",
              "tel",
              ...(m.actor === "human" ? ["password"] : []),
            ].includes(e.type));
        const visible = (e) => {
          if (
            !e.isConnected ||
            e.ownerDocument !== d ||
            e.matches(":disabled") ||
            e.closest('[inert],[aria-hidden="true"],[aria-disabled="true"]')
          )
            return false;
          const r = e.getBoundingClientRect();
          const x =
            (Math.max(0, r.left) + Math.min(content.innerWidth, r.right)) / 2;
          const y =
            (Math.max(0, r.top) + Math.min(content.innerHeight, r.bottom)) / 2;
          return (
            r.width > 0 && r.height > 0 && e.contains(d.elementFromPoint(x, y))
          );
        };
        if (m.op === "observe") {
          const nodes = [],
            refs = new Map();
          const elements = d.querySelectorAll(
            "button, a[href], input, textarea, [role=button]",
          );
          for (
            let i = 0;
            i < Math.min(elements.length, 2000) && nodes.length < 100;
            i++
          ) {
            const e = elements[i];
            if (
              !visible(e) ||
              (e.localName === "input" &&
                !(m.actor === "human" && e.type === "file") &&
                !edit(e) &&
                !["button", "submit", "checkbox", "radio"].includes(e.type))
            )
              continue;
            const ref = "e" + nodes.length,
              name = label(e);
            const role = e.type === "file" ? "file" : edit(e)
              ? "textbox"
              : e.localName === "a"
                ? "link"
                : "button";
            refs.set(ref, { e, name, href: e.href, type: e.type });
            const r = e.getBoundingClientRect();
            nodes.push({
              ref,
              role,
              name,
              bounds: [r.x, r.y, r.width, r.height],
              secret: e.localName === "input" && e.type === "password",
            });
          }
          snapshots.set(m.actor, { d, rev: m.rev, refs, url: d.URL, version });
          // Do not expose cross-origin frames or password fields to AI screenshots.
          const restricted =
            !!d.querySelector(
              "iframe,frame,object,embed,input[type=password]",
            ) ||
            Array.from(d.querySelectorAll("*")).some(
              (e) =>
                e.localName.includes("-") ||
                e.openOrClosedShadowRoot ||
                e.shadowRoot,
            );
          const text = (d.body?.innerText || "").slice(0, 12000);
          return reply({
            result: { nodes, restricted, text, title: d.title.slice(0, 256) },
          });
        }
        const view = snapshots.get(m.actor);
        snapshots.delete(m.actor);
        if (
          !view ||
          view.rev !== m.rev ||
          view.d !== d ||
          view.url !== d.URL ||
          view.version !== version
        )
          return reply({ error: "STALE_VIEW" });
        if (m.kind === "scroll" && Number.isFinite(m.dy)) {
          content.scrollBy({
            top: Math.max(-2000, Math.min(2000, m.dy)),
            behavior: "instant",
          });
        } else {
          const saved = view.refs.get(m.ref),
            e = saved?.e;
          if (
            !e ||
            !visible(e) ||
            label(e) !== saved.name ||
            e.href !== saved.href ||
            e.type !== saved.type
          )
            return reply({ error: "STALE_VIEW" });
          if (m.kind === "upload" && m.actor === "human" && m.upload && e.type === "file") {
            const file = new content.File([m.upload.data], m.upload.name);
            e.mozSetFileArray([file]);
            e.dispatchEvent(new content.Event("input", {bubbles:true}));
            e.dispatchEvent(new content.Event("change", {bubbles:true}));
          } else if (m.kind === "click" && !edit(e)) {
            if (m.actor === "agent" && e.href && e.origin !== m.origin)
              return reply({ error: "SCOPE_BLOCKED" });
            e.click();
          } else if (
            m.kind === "fill" &&
            edit(e) &&
            !e.readOnly &&
            typeof m.text === "string" &&
            m.text.length <= 4096
          ) {
            e.focus({ preventScroll: true });
            if (!edit(e) || !visible(e) || d.activeElement !== e)
              return reply({ error: "STALE_VIEW" });
            e.select();
            if (!m.text) {
              e.setRangeText("", 0, e.value.length, "end");
              e.dispatchEvent(new content.Event("input", { bubbles: true }));
            } else e.editor.insertText(m.text);
          } else return reply({ error: "UNSUPPORTED_ACTION" });
        }
        reply({ result: { execution: "applied" } });
      } catch (_) {
        reply({ error: "RESULT_UNKNOWN" });
      }
    });
  }

  Services.mm.addMessageListener("FacetWorkspaceResult", (msg) => {
    const p = pending.get(msg.data.rid);
    if (p && msg.target === p.browser) p.resolve(msg.data);
  });
  Services.mm.loadFrameScript(
    "data:application/javascript," +
      encodeURIComponent("(" + contentActor.toString() + ")()"),
    true,
  );

  function stopAudio(s) {
    const source = s.audio;
    s.audio = null;
    if (!source) return;
    try {
      source.browser.messageManager.sendAsyncMessage("FacetStopMedia", {key:source.key});
    } catch (_) {}
  }
  Services.mm.addMessageListener("FacetMedia", msg => {
    for (const s of spaces.values()) {
      const source=s.audio;
      if (!source || source.browser !== msg.target || source.key !== msg.data.key) continue;
      if (msg.data.stopped || source.expires < Date.now() || s.owner !== "human" ||
          s.win.gBrowser.selectedBrowser !== source.browser ||
          source.browser.browsingContext.currentWindowGlobal !== source.global) {
        stopAudio(s);
        return;
      }
      source.frames = (source.frames || 0) + 1;
      if (msg.data.pcm?.byteLength === 3840)
        send({t:"workspace-audio",ws:s.ws,epoch:s.epoch,pcm:toBase64(msg.data.pcm.buffer)});
      return;
    }
  });
  function origin(browser) {
    const uri = browser.currentURI;
    return ["http", "https"].includes(uri.scheme) ? uri.prePath : "";
  }
  function clearPreedit(s, cancel) {
    if (s.cancelIME) s.win.clearTimeout(s.cancelIME);
    s.cancelIME = null;
    if (cancel && s.composing) {
      const processor = inputProcessors.get(s.win);
      if (processor?.hasComposition) processor.cancelComposition();
    }
    s.composing = false;
  }
  function preedit(s, event) {
    if (typeof event.s !== "string" || event.s.length > 4096 ||
        !Number.isInteger(event.caret) || event.caret < 0 ||
        event.caret > event.s.length) fail("INVALID_REQUEST");
    if (!event.s) {
      // Winit sends an empty preedit immediately before a commit.
      if (s.cancelIME) s.win.clearTimeout(s.cancelIME);
      s.cancelIME = s.win.setTimeout(() => clearPreedit(s, true), 80);
      return;
    }
    clearPreedit(s, false);
    s.win.focus();
    const processor = textInput(s.win);
    processor.setPendingCompositionString(event.s);
    processor.appendClauseToPendingComposition(event.s.length, I.nsITextInputProcessor.ATTR_RAW_CLAUSE);
    processor.setCaretInPendingComposition(event.caret);
    processor.flushPendingComposition();
    s.composing = processor.hasComposition;
  }
  const fileLimit = 8 * 1024 * 1024;
  const chunkLimit = 32768;
  function expireFiles(s) {
    const now = Date.now();
    if (s.audio && (s.audio.expires <= now || s.audio.browser !== s.win.gBrowser?.selectedBrowser ||
        s.audio.global !== s.audio.browser.browsingContext?.currentWindowGlobal)) stopAudio(s);
    if (s.upload?.expires <= now) s.upload = null;
    if (s.download?.expires <= now) s.download = null;
  }
  // Only associate newly started downloads with the exact top-level tab.
  // A URL, window title or destination filename cannot establish ownership.
  async function watchWorkspaceDownloads() {
    const { Downloads } = ChromeUtils.importESModule("resource://gre/modules/Downloads.sys.mjs");
    const list = await Downloads.getList(Downloads.ALL);
    const active = new WeakMap();
    const existing = new WeakSet(await list.getAll());
    await list.addView({
      onDownloadAdded(d) {
        if (existing.has(d) || d.succeeded || !d.source?.browsingContextId) return;
        for (const s of spaces.values()) {
          const b = s.win.gBrowser?.selectedBrowser;
          if (s.owner !== "human" || b?.browsingContext?.id !== d.source.browsingContextId) continue;
          s.downloads = (s.downloads || 0) + 1;
          touch(s);
          active.set(d, {s, epoch:s.epoch, b});
          break;
        }
      },
      async onDownloadChanged(d) {
        const item = active.get(d);
        if (!item || !(d.succeeded || d.canceled || d.error)) return;
        active.delete(d);
        const {s, epoch, b} = item;
        s.downloads = Math.max(0, (s.downloads || 0) - 1);
        if (!d.succeeded) return;
        const valid = () => spaces.get(s.ws) === s && s.epoch === epoch &&
          s.owner === "human" && s.win.gBrowser?.selectedBrowser === b;
        if (!valid()) return;
        try {
          const file = localFile(d.target.path);
          if (!file.parent.equals(localFile(downloadDir())) || file.isSymlink() ||
              !file.isFile() || file.fileSize > fileLimit) return;
          const name = file.leafName;
          const data = await s.win.IOUtils.read(file.path, {maxBytes:fileLimit+1});
          if (!valid() || data.length > fileLimit || data.length !== file.fileSize) return;
          s.download = {id:uid(), name, data, expires:Date.now()+120000};
        } catch (_) {}
      },
    });
  }
  watchWorkspaceDownloads().catch(() => {});
  function transfer(s, m, browser) {
    if (s.owner !== "human" || m.agent) fail("CONTROL_LOST");
    expireFiles(s);
    if (m.op === "download_read") {
      const d = s.download;
      if (!d || m.id !== d.id) fail("TARGET_GONE");
      if (!Number.isInteger(m.offset) || m.offset < 0 || m.offset > d.data.length)
        fail("INVALID_REQUEST");
      return {data:toBase64(d.data.slice(m.offset,m.offset+chunkLimit))};
    }
    if (m.op === "upload_begin") {
      if (!Number.isInteger(m.size) || m.size < 0 || m.size > fileLimit ||
          typeof m.name !== "string" || !m.name || m.name.length > 255 ||
          /[\\/\x00-\x1f]/.test(m.name)) fail("INVALID_REQUEST");
      const view = s.views.get("human");
      if (!view || view.rev !== m.rev || view.document !== browser.browsingContext.currentWindowGlobal.innerWindowId)
        fail("STALE_VIEW");
      s.upload = {id:uid(), name:m.name, data:new Uint8Array(m.size), offset:0,
        rev:m.rev, ref:m.ref, expires:Date.now()+120000};
      return {transfer:s.upload.id};
    }
    const u = s.upload;
    if (!u || u.id !== m.id) fail("TARGET_GONE");
    if (m.op === "upload_cancel") {
      s.upload = null;
      return {cancelled:true};
    }
    if (m.offset !== u.offset || typeof m.data !== "string" || m.data.length > 43692)
      fail("INVALID_REQUEST");
    const bytes = new Uint8Array(fromBase64(m.data));
    if (!bytes.length || bytes.length > chunkLimit || u.offset + bytes.length > u.data.length)
      fail("INVALID_REQUEST");
    u.data.set(bytes,u.offset);
    u.offset += bytes.length;
    return {offset:u.offset};
  }
  function resetInput(s) {
    try { s.win.gBrowser.selectedBrowser.messageManager.sendAsyncMessage("FacetCancelDrag", {}); } catch (_) {}
    try { clearPreedit(s, true); } catch (_) {}
    for (const event of s.rawKeys?.values() || []) {
      try { handle({...event, t:"ku", m:0, quiet:true, rep:false}, s.win); } catch (_) {}
    }
    for (const event of s.rawButtons?.values() || []) {
      try { handle({...event, t:"mu", m:0}, s.win); } catch (_) {}
    }
    s.rawKeys?.clear(); s.rawButtons?.clear();
    try { releaseModifiers(s.win); } catch (_) {}
  }
  // One disk writer per browser. Coalesce rapid user and agent edits.
  const dirty = new Set();
  let saveTimer = null, saving = false, lastSave = 0;
  function scheduleSave(s) {
    if (s && spaces.has(s.ws)) dirty.add(s);
    if (quitting || !dirty.size || saveTimer || saving) return;
    saveTimer = C["@mozilla.org/timer;1"].createInstance(I.nsITimer);
    const delay = Math.max(800, Math.min(5000, lastSave + 5000 - Date.now()));
    saveTimer.initWithCallback(async () => {
      saveTimer = null;
      if (quitting) return;
      saving = true;
      const batch = [...dirty];
      dirty.clear();
      try {
        const { TabStateFlusher } = ChromeUtils.importESModule(
          "moz-src:///browser/components/sessionstore/TabStateFlusher.sys.mjs",
        );
        const { SessionSaver } = ChromeUtils.importESModule(
          "moz-src:///browser/components/sessionstore/SessionSaver.sys.mjs",
        );
        await Promise.allSettled(batch.filter(w => spaces.has(w.ws) && !w.win.closed)
          .map(w => timeout(w.win, TabStateFlusher.flushWindow(w.win), 3000)));
        if (!quitting) await SessionSaver.run();
      } catch (_) {
        Services.console.logStringMessage("Facet: workspace session checkpoint unavailable");
      } finally {
        lastSave = Date.now();
        saving = false;
        scheduleSave();
      }
    }, delay, I.nsITimer.TYPE_ONE_SHOT);
  }
  function transition(s, owner) {
    scheduleSave(s);
    resetInput(s);
    stopAudio(s);
    s.upload = s.download = null;
    s.owner = owner;
    s.epoch++;
    s.views.clear();
    publish(s);
  }
  function expire(s) {
    if (s.agent && !s.busy && Date.now() >= s.until) {
      s.agent = null;
      transition(s, "human");
    }
  }
  function tabId(tab) {
    if (!tabIds.has(tab)) tabIds.set(tab, uid());
    return tabIds.get(tab);
  }
  function tabList(s) {
    return [...s.win.gBrowser.tabs].map((t) => ({
      id: tabId(t),
      title: t.label.slice(0, 256),
      active: t === s.win.gBrowser.selectedTab,
      document: t.linkedPanel ? String(t.linkedBrowser.browsingContext?.currentWindowGlobal?.innerWindowId || "") : "",
      dormant: t.hasAttribute("pending"),
      reclaimable: canReclaim(s, t),
      url: t.linkedBrowser.currentURI.spec,
    }));
  }
  function httpUri(url) {
    let uri;
    try {
      uri = Services.io.newURI(url);
    } catch (_) {
      fail("INVALID_URL");
    }
    if (!["http", "https"].includes(uri.scheme) || uri.userPass)
      fail("INVALID_URL");
    return uri;
  }
  // FACET_WORKSPACE_POWER
  function describe(s) {
    expire(s);
    return {
      ws: s.ws,
      epoch: s.epoch,
      owner: s.owner,
      origin: origin(s.win.gBrowser.selectedBrowser),
      has_agent: !!s.agent,
      power: powerState(s),
      download_id: s.owner === "human" ? s.download?.id || null : null,
      audio: !!s.audio,
      audio_frames: s.audio?.frames || 0,
      restored_from: s.restoredFrom || null,
    };
  }
  // Native widget IDs are provided by privileged Gecko, never inferred from size.
  function publish(s) {
    if (s.win.closed || !spaces.has(s.ws)) return;
    const win = s.win;
    try {
      const surfaces = [{kind: "main", pipeline: win.windowUtils.getFacetSurfaceId(null)}];
      const scale = win.devicePixelRatio || 1;
      for (const p of s.popups || []) {
        if (!p.isConnected || !["open","showing"].includes(p.state)) { s.popups.delete(p); continue; }
        let pipeline;
        try { pipeline = win.windowUtils.getFacetSurfaceId(p); } catch (_) { continue; }
        if (pipeline === surfaces[0].pipeline || surfaces.some(s => s.pipeline === pipeline)) continue;
        const r = p.getOuterScreenRect();
        surfaces.push({kind: "popup", pipeline,
          x: Math.round((r.left - win.mozInnerScreenX) * scale),
          y: Math.round((r.top - win.mozInnerScreenY) * scale),
          w: Math.round(r.width * scale), h: Math.round(r.height * scale)});
      }
      const msg = {t: "workspace-surfaces", ws: s.ws, epoch: s.epoch,
        owner: s.owner, title: win.document.title.slice(0,256), surfaces};
      const encoded = JSON.stringify(msg);
      if (encoded !== s.lastManifest) { send(msg); s.lastManifest = encoded; }
      s.streamReady = true;
    } catch (_) { s.streamReady = false; }
  }
  function hook(s) {
    const win = s.win;
    hookWindow(win);
    touch(s);
    for (const event of ["TabOpen", "TabClose", "TabSelect"])
      win.gBrowser.tabContainer.addEventListener(event, () => {
        touch(s);
        scheduleSave(s);
      });
    scheduleSave(s);
    // Only a correlation ID survives SessionStore. Never persist a grant,
    // owner, pending action or page reference.
    try {
      const { SessionStore } = ChromeUtils.importESModule(
        "moz-src:///browser/components/sessionstore/SessionStore.sys.mjs",
      );
      const key = "facet.previousWorkspace";
      const previous = SessionStore.getCustomWindowValue(win, key);
      if (/^[a-f0-9-]{36}$/i.test(previous) && previous !== s.ws)
        s.restoredFrom = previous;
      SessionStore.setCustomWindowValue(win, key, s.ws);
    } catch (_) {
      // A missing session store must not block manual use.
    }
    s.popups = new Set();
    const updatePopup = (e) => {
      const popup=e.originalTarget || e.target;
      if (popup.ownerDocument !== win.document) return;
      if (e.type === "popuphidden") s.popups.delete(popup);
      else s.popups.add(popup);
      publish(s);
    };
    for (const type of ["popupshown", "popuphidden", "popuppositioned"])
      win.addEventListener(type, updatePopup, true);
    const ticker = C["@mozilla.org/timer;1"].createInstance(I.nsITimer);
    ticker.initWithCallback(() => {
      if (s.sleeping && win.performance.now() - s.policyAt > 5000) touch(s);
      expire(s); expireFiles(s); publish(s);
    }, 150, I.nsITimer.TYPE_REPEATING_SLACK);
    publish(s);
    win.addEventListener(
      "unload",
      () => {
        ticker.cancel();
        dirty.delete(s);
        stopAudio(s);
        send({t: "workspace-closed", ws: s.ws});
        spaces.delete(s.ws);
        for (const [key, p] of pending) {
          if (p.browser.ownerDocument === win.document) {
            p.resolve({ error: "TARGET_GONE" });
            pending.delete(key);
          }
        }
      },
      { once: true },
    );
    const rejectBrowser = (browser) => {
      for (const [key, p] of pending) {
        if (p.browser === browser) {
          p.resolve({
            error: p.op === "act" ? "RESULT_UNKNOWN" : "TARGET_GONE",
          });
          pending.delete(key);
        }
      }
    };
    win.gBrowser.tabContainer.addEventListener("TabClose", (e) =>
      rejectBrowser(e.target.linkedBrowser),
    );
    win.addEventListener(
      "oop-browser-crashed",
      (e) => rejectBrowser(e.target),
      true,
    );
  }
  function register(win, busy = false) {
    const s = {
      ws: uid(),
      epoch: 1,
      owner: "human",
      win,
      views: new Map(),
      busy,
      rawKeys: new Map(),
      rawButtons: new Map(),
    };
    spaces.set(s.ws, s);
    knownWindows.set(win, s);
    return s;
  }
  function reconcile() {
    for (const win of Services.wm.getEnumerator("navigator:browser")) {
      if (
        win.closed ||
        closing.has(win) ||
        knownWindows.has(win) ||
        !win.gBrowserInit?.delayedStartupFinished
      )
        continue;
      const tabs = [...win.gBrowser.tabs];
      if (
        tabs.length === 1 &&
        ["about:blank", "about:newtab"].includes(
          tabs[0].linkedBrowser.currentURI.spec,
        )
      )
        continue;
      // Restored or page-created windows become human-owned under fresh IDs.
      hook(register(win));
    }
  }
  async function create(url, limit) {
    const initial = browserWindow();
    if (!initial?.gBrowserInit?.delayedStartupFinished)
      fail("BROWSER_STARTING");
    if (spaces.size >= limit) fail("RESOURCE_BUSY");
    const uri = httpUri(url);
    const win = initial.OpenBrowserWindow();
    const s = register(win, true);
    let obs;
    try {
      await timeout(
        initial,
        new Promise((resolve) => {
          obs = (subject) => {
            if (subject === win) resolve();
          };
          Services.obs.addObserver(obs, "browser-delayed-startup-finished");
        }),
      );
      hook(s);
      const browser = win.gBrowser.selectedBrowser;
      browser.fixupAndLoadURIString(uri.spec, {
        triggeringPrincipal:
          Services.scriptSecurityManager.getSystemPrincipal(),
      });
      s.busy = false;
      return describe(s);
    } catch (e) {
      spaces.delete(s.ws);
      closing.add(win);
      win.close();
      throw e;
    } finally {
      if (obs)
        Services.obs.removeObserver(obs, "browser-delayed-startup-finished");
    }
  }

  async function dispatch(m, rid) {
    if (m.op === "shutdown") {
      quitting = true;
      return { quitting: true };
    }
    if (quitting) fail("BROWSER_STOPPING");
    const limits = m.limits || { pressure: 0, spaces: 4, tabs: 12 };
    if (m.op === "list" || m.op === "create") reconcile();
    if (m.op === "list")
      return {
        protocol: "facet.workspace.v1",
        limits,
        capabilities: ["semantic", "capture", "tabs", "realtime_stream", "human_input",
          "workspace_files", "ime_preedit", "document_drag", "session_restore", "power",
          ...(getenv("FACET_WORKSPACE_AUDIO")==="1" ? ["media_audio"] : [])],
        spaces: [...spaces.values()]
          .filter((s) => s.win.gBrowser && !s.win.closed)
          .map(describe),
      };
    if (m.op === "create") return create(m.url, limits.spaces);
    const s = spaces.get(m.ws);
    if (!s || s.win.closed) fail("TARGET_GONE");
    expire(s);
    const agent = !!m.agent;
    if (agent && m.agent !== s.agent) fail("CONTROL_LOST");
    if (agent && m.op === "status") return { epoch: s.epoch, owner: s.owner };
    if (m.op !== "stream_info" && m.epoch !== s.epoch) fail("CONTROL_LOST");
    // No queued writes. A conflicting request never acknowledges takeover
    // until the previous content process operation is known to be complete.
    if (!agent && m.op === "stream_info") {
      publish(s);
      if (!s.streamReady) fail("STREAM_UNAVAILABLE");
      return {...describe(s), width: s.win.innerWidth, height: s.win.innerHeight,
        surfaces:JSON.parse(s.lastManifest || "{}").surfaces || []};
    }
    if (!["list","status","tabs","stream_info","power"].includes(m.op)) touch(s);
    if (!agent && m.op === "input") {
      if (s.owner !== "human") fail("CONTROL_LOST");
      const event = m.event;
      if (s.unknown) fail("RESULT_UNKNOWN");
      if (s.busy && s.busyOp === "act") fail("RESOURCE_BUSY");
      if (!event || !["mm","md","mu","wh","kd","ku","text","preedit","reset"].includes(event.t))
        fail("UNSUPPORTED_ACTION");
      if (["mm","md","mu","wh"].includes(event.t) &&
          (!Number.isFinite(event.x) || !Number.isFinite(event.y))) fail("INVALID_REQUEST");
      if (event.t === "text" && (typeof event.s !== "string" || event.s.length > 65536)) fail("INVALID_REQUEST");
      if (["kd","ku"].includes(event.t) &&
          (typeof event.key !== "string" || event.key.length > 128 ||
           (event.code != null && (typeof event.code !== "string" || event.code.length > 128)))) fail("INVALID_REQUEST");
      if (["md","mu"].includes(event.t) && (!Number.isInteger(event.b) || event.b < 0 || event.b > 4)) fail("INVALID_REQUEST");
      if (event.t === "preedit") {
        preedit(s, event);
        return {execution:"applied"};
      }
      if (event.t === "text") clearPreedit(s, false);
      if (event.t === "md") clearPreedit(s, true);
      if (event.t === "reset") { resetInput(s); return {execution:"applied"}; }
      if (event.t === "kd" && s.rawKeys.size >= 128 && !s.rawKeys.has(event.code || event.key)) fail("RESOURCE_BUSY");
      if (["md","kd","ku","text"].includes(event.t)) s.win.focus();
      handle(event, s.win);
      if (event.t === "kd") s.rawKeys.set(event.code || event.key, event);
      if (event.t === "ku") s.rawKeys.delete(event.code || event.key);
      if (event.t === "md") s.rawButtons.set(event.b, event);
      if (event.t === "mu") s.rawButtons.delete(event.b);
      return {execution: "applied"};
    }
    if (s.busy) fail("RESOURCE_BUSY");
    if (s.unknown && m.op !== "close" && !(!agent && m.op === "observe"))
      fail("RESULT_UNKNOWN");
    const win = s.win,
      b = win.gBrowser.selectedBrowser,
      site = origin(b);
    if (m.op === "power") return powerCommand(s, m);
    if (m.op === "media_audio") {
      if (agent || s.owner !== "human") fail("CONTROL_LOST");
      if (!m.enabled) {
        if (!m.renew || m.renew === s.audio?.key) stopAudio(s);
        return {audio:!!s.audio};
      }
      if (!site || getenv("FACET_WORKSPACE_AUDIO") !== "1") fail("MEDIA_UNAVAILABLE");
      if (m.renew) {
        if (s.audio && s.audio.key === m.renew) s.audio.expires = Date.now()+75000;
        return {audio:s.audio?.key === m.renew};
      }
      stopAudio(s);
      const global=b.browsingContext.currentWindowGlobal;
      const key=uid();
      s.audio={browser:b,global,key,expires:Date.now()+75000};
      try {
        const response=await timeout(win,new Promise(resolve=>{
          pending.set(rid,{browser:b,resolve});
          b.messageManager.sendAsyncMessage("FacetWorkspace", {
            rid,op:m.op,key,document:global.innerWindowId,origin:site,
          });
        }));
        if (!response.result?.audio || s.audio?.key !== key) fail("MEDIA_UNAVAILABLE");
        return {audio:true,renew:key};
      } catch (e) {
        if (s.audio?.key === key) stopAudio(s);
        fail("MEDIA_UNAVAILABLE");
      } finally { pending.delete(rid); }
    }
    let upload;
    if (["download_read","upload_begin","upload_chunk","upload_cancel"].includes(m.op))
      return transfer(s,m,b);
    if (m.op === "upload_commit") {
      if (agent || s.owner !== "human") fail("CONTROL_LOST");
      expireFiles(s);
      upload = s.upload;
      if (!upload || upload.id !== m.id || upload.offset !== upload.data.length) fail("INVALID_REQUEST");
      s.upload = null;
      m = {op:"act",kind:"upload",ref:upload.ref,rev:upload.rev,epoch:m.epoch};
    }
    if (!agent) {
      if (m.op === "close") {
        spaces.delete(s.ws);
        closing.add(win);
        win.close();
        return { closed: true };
      }
      if (m.op === "revoke") {
        s.agent = null;
        transition(s, "human");
        return describe(s);
      }
      if (m.op === "takeover") {
        transition(s, "human");
        return describe(s);
      }
      if (
        m.op === "assign" &&
        s.owner === "human" &&
        !s.agent &&
        m.key &&
        site &&
        m.origin === site
      ) {
        s.agent = m.key;
        s.site = site;
        s.until = Date.now() + 15 * 60 * 1000;
        transition(s, "agent");
        return describe(s);
      }
      if (
        m.op === "resume" &&
        s.owner === "human" &&
        s.agent &&
        s.site === site
      ) {
        transition(s, "agent");
        return describe(s);
      }
    } else {
      if (m.op === "release" && s.owner === "agent") {
        s.agent = null;
        transition(s, "human");
        return describe(s);
      }
      if (s.owner !== "agent") fail("CONTROL_LOST");
      if (m.op === "yield") {
        transition(s, "human");
        return describe(s);
      }
      if (!(m.op === "act" && m.kind === "tab_select")) {
        if (!site) fail("BROWSER_STARTING");
        if (site !== s.site) fail("SCOPE_BLOCKED");
      }
    }
    if (!site && !(m.op === "act" && m.kind === "tab_select"))
      fail("BROWSER_STARTING");
    if (m.op === "tabs") {
      const tabs = tabList(s);
      return {
        tabs: agent
          ? tabs.filter((t) => {
              try {
                return Services.io.newURI(t.url).prePath === s.site;
              } catch (_) {
                return false;
              }
            })
          : tabs,
      };
    }
    if (!["observe", "act"].includes(m.op)) fail("UNSUPPORTED_ACTION");
    const actor = agent ? "agent" : "human";
    if (m.op === "act" && s.owner !== actor) fail("CONTROL_LOST");
    // Switching to a stable, authorized tab is independent of the old page.
    // This also lets an agent recover when a page redirects out of scope.
    if (m.op === "act" && m.kind === "tab_select") {
      const gb = win.gBrowser;
      const target = [...gb.tabs].find((t) => tabId(t) === m.tab);
      if (!target) fail("TARGET_GONE");
      if (agent && origin(target.linkedBrowser) !== s.site)
        fail("SCOPE_BLOCKED");
      s.views.clear();
      gb.selectedTab = target;
      return { execution: "applied" };
    }

    if (
      m.op === "act" &&
      ["pointer", "navigate", "tab_open", "tab_close"].includes(m.kind)
    ) {
      const view = s.views.get(actor),
        current = b.browsingContext.currentWindowGlobal;
      if (
        !view ||
        view.rev !== m.rev ||
        view.document !== current.innerWindowId
      )
        fail("STALE_VIEW");
      s.busy = true;
      s.busyOp = m.op;
      try {
        const checked = await timeout(
          win,
          new Promise((resolve) => {
            pending.set(rid, { browser: b, resolve, op: m.op });
            b.messageManager.sendAsyncMessage("FacetWorkspace", {
              rid,
              actor,
              rev: m.rev,
              document: view.document,
              origin: site,
              op: "validate",
            });
          }),
        );
        if (checked.error) fail(checked.error);
        if (s.epoch !== m.epoch || s.owner !== actor) fail("CONTROL_LOST");
        if (
          b !== win.gBrowser.selectedBrowser ||
          current !== b.browsingContext.currentWindowGlobal
        )
          fail("STALE_VIEW");
        if (m.op === "act" && m.kind === "pointer") {
          if (agent) fail("UNSUPPORTED_ACTION");
          const r = b.getBoundingClientRect();
          if (
            !Number.isFinite(m.x) ||
            !Number.isFinite(m.y) ||
            m.x < 0 ||
            m.y < 0 ||
            m.x >= r.width ||
            m.y >= r.height
          )
            fail("INVALID_REQUEST");
          s.views.clear();
          for (const t of ["md", "mu"])
            handle(
              {
                t,
                x: r.left + m.x,
                y: r.top + m.y,
                b: 0,
                c: 1,
                bs: t === "md" ? 1 : 0,
              },
              win,
            );
          return { execution: "applied" };
        }
        if (
          m.op === "act" &&
          ["navigate", "tab_open", "tab_close"].includes(m.kind)
        ) {
          const gb = win.gBrowser;
          s.views.clear();
          if (m.kind === "navigate" || m.kind === "tab_open") {
            const uri = httpUri(m.url);
            if (agent && uri.prePath !== s.site) fail("SCOPE_BLOCKED");
            const principal =
              Services.scriptSecurityManager.getSystemPrincipal();
            if (m.kind === "tab_open") {
              if (gb.tabs.length >= limits.tabs) fail("RESOURCE_BUSY");
              gb.selectedTab = gb.addTab(uri.spec, {
                triggeringPrincipal: principal,
              });
            } else
              b.fixupAndLoadURIString(uri.spec, {
                triggeringPrincipal: principal,
              });
          } else {
            const target = [...gb.tabs].find((t) => tabId(t) === m.tab);
            if (!target) fail("TARGET_GONE");
            if (agent && origin(target.linkedBrowser) !== s.site)
              fail("SCOPE_BLOCKED");
            if (gb.tabs.length === 1) fail("LAST_TAB");
            gb.removeTab(target, { animate: false });
          }
          return { execution: "applied" };
        }
      } finally {
        pending.delete(rid);
        s.busy = false;
      }
    }
    const global = b.browsingContext.currentWindowGlobal;
    const document = global.innerWindowId;
    let rev = uid();
    if (m.op === "act") {
      const view = s.views.get(actor);
      if (!view || view.document !== document || view.rev !== m.rev)
        fail("STALE_VIEW");
      rev = view.rev;
      s.views.clear();
    }
    s.busy = true;
    s.busyOp = m.op;
    try {
      const response = await timeout(
        win,
        new Promise((resolve) => {
          pending.set(rid, { browser: b, resolve, op: m.op });
          b.messageManager.sendAsyncMessage("FacetWorkspace", {
            rid,
            actor,
            rev,
            document,
            origin: site,
            op: m.op,
            kind: m.kind,
            dy: m.dy,
            ref: m.ref,
            text: m.text,
            upload,
          });
        }),
      );
      if (response.error) fail(response.error);
      if (m.op === "act") return response.result;
      const data = response.result;
      if (
        agent &&
        (!data.restricted &&
          !b.browsingContext.children.length &&
          m.image === true)
      ) {
        const bitmap = await timeout(
          win,
          global.drawSnapshot(null, 1, "rgb(255,255,255)"),
        );
        try {
          if (bitmap.width * bitmap.height > 10000000) fail("IMAGE_TOO_LARGE");
          const canvas = win.document.createElementNS(
            "http://www.w3.org/1999/xhtml",
            "canvas",
          );
          canvas.width = bitmap.width;
          canvas.height = bitmap.height;
          canvas.getContext("2d").drawImage(bitmap, 0, 0);
          data.png = canvas.toDataURL().split(",")[1];
          if (data.png.length > 6 * 1024 * 1024) fail("IMAGE_TOO_LARGE");
        } finally {
          bitmap.close();
        }
      }
      const checkId = rid + "-validate";
      try {
        const check = await timeout(
          win,
          new Promise((resolve) => {
            pending.set(checkId, { browser: b, resolve });
            b.messageManager.sendAsyncMessage("FacetWorkspace", {
              rid: checkId,
              actor,
              rev,
              document,
              origin: site,
              op: "validate",
            });
          }),
        );
        if (check.error) fail(check.error);
      } finally {
        pending.delete(checkId);
      }
      expire(s);
      if (
        s.epoch !== m.epoch ||
        b !== win.gBrowser.selectedBrowser ||
        b.browsingContext.currentWindowGlobal !== global ||
        origin(b) !== site
      )
        fail("STALE_VIEW");
      s.views.set(actor, { rev, document });
      return {
        ...data,
        download: !agent && s.owner === "human" && s.download ?
          {id:s.download.id, name:s.download.name, size:s.download.data.length} : null,
        url: b.currentURI.spec,
        rev,
        epoch: s.epoch,
        tabs: tabList(s).filter(
          (t) =>
            !agent ||
            (() => {
              try {
                return Services.io.newURI(t.url).prePath === s.site;
              } catch (_) {
                return false;
              }
            })(),
        ),
      };
    } catch (e) {
      if (
        m.op === "act" &&
        ![
          "STALE_VIEW",
          "SCOPE_BLOCKED",
          "UNSUPPORTED_ACTION",
          "DOCUMENT_CHANGED",
        ].includes(e.message)
      ) {
        s.unknown = true;
        fail("RESULT_UNKNOWN");
      }
      throw e;
    } finally {
      pending.delete(rid);
      s.busy = false;
    }
  }
  return async ({ rid, body, policy, wake }) => {
    if (wake || policy) {
      if (wake) {
        const s = spaces.get(wake);
        if (s && !s.win.closed) touch(s);
      } else if (!quitting) {
        const idle = new Set(policy.idle);
        for (const s of spaces.values()) {
          if (s.win.closed || !s.win.gBrowser || s.lastActive === undefined) continue;
          applyPower(s, idle.has(s.ws), policy).catch(() => { s.protectedBy = "unavailable"; });
        }
      }
      return;
    }
    const reply = (data) => send({ t: "workspace-reply", rid, ...data });
    try {
      const result = await dispatch(body, rid);
      if (body.op === "act" || body.op === "upload_commit" ||
          (body.op === "input" && ["ku","mu","text"].includes(body.event?.t)))
        scheduleSave(spaces.get(body.ws));
      if (result.png) {
        for (let i = 0; i < result.png.length; i += 4096)
          reply({ part: result.png.slice(i, i + 4096) });
        delete result.png;
      }
      if (JSON.stringify(result).length > 1024 * 1024)
        fail("RESPONSE_TOO_LARGE");
      reply({ result });
      if (body.op === "shutdown")
        Services.tm.dispatchToMainThread(() =>
          Services.startup.quit(I.nsIAppStartup.eAttemptQuit),
        );
    } catch (e) {
      reply({
        error: /^[A-Z_]+$/.test(e.message) ? e.message : "WORKSPACE_ERROR",
      });
    }
  };
}
