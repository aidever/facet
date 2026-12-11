// Facet Manager UI. Everything goes through one Tauri command, `api`, which
// is the same API as the local HTTP API (facet_sdk::controller).
"use strict";

const T = window.__TAURI__;
const invoke = T.core.invoke;

async function api(method, url, body) {
  try {
    return await invoke("api", { method, url, body: body ?? null });
  } catch (e) {
    const err = new Error(zh((e && e.error) || String(e)));
    err.kind = e && e.kind;
    throw err;
  }
}

// Library messages are English; the common ones in Chinese.
function zh(msg) {
  const map = [
    [/too old to sync browser data/i, "服务器版本过旧，不支持浏览器数据同步：请把服务端升级到 2.1.3 或更新版本"],
    [/no browser data copy on this computer/i, "本机还没有这个配置的浏览器数据副本，请先同步到本机"],
    [/has no browser data on this server/i, "服务器上还没有这个配置的浏览器数据（还没在这台服务器上启动过）"],
    [/already being synced/i, "这个配置的数据正在同步中，请稍候"],
    [/arrived damaged/i, "数据传输中损坏（校验不一致），请重试"],
    [/restoring the browser data on (.*) failed: (.*)/i, (m, s, e) => `在 ${s} 上恢复浏览器数据失败：${e}`],
    [/the connection to the server was lost/i, "与服务器的连接已断开"],
    [/the server did not answer in time/i, "服务器响应超时"],
    [/add a server first/i, "请先添加一台服务器"],
    [/choose the server to launch on/i, "请选择要在哪台服务器上启动"],
  ];
  for (const [re, to] of map) {
    const m = re.exec(msg);
    if (m) return typeof to === "function" ? to(...m) : to;
  }
  return msg;
}

// ---------- helpers ----------

const $ = (sel, root = document) => root.querySelector(sel);
const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

function h(tag, attrs, ...kids) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v == null || v === false) continue;
    if (k === "class") el.className = v;
    else if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "html") el.innerHTML = v;
    else if (k in el && typeof v !== "string") el[k] = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const kid of kids.flat(Infinity)) {
    if (kid == null || kid === false) continue;
    el.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
  }
  return el;
}

const ICONS = {
  server: '<rect x="3" y="3" width="18" height="8" rx="2"/><rect x="3" y="13" width="18" height="8" rx="2"/><path d="M7 7h.01M7 17h.01"/>',
  layers: '<path d="m12 2 10 5-10 5L2 7z"/><path d="m2 17 10 5 10-5"/><path d="m2 12 10 5 10-5"/>',
  window: '<rect x="2" y="4" width="20" height="16" rx="2.5"/><path d="M2 9h20M6 6.5h.01M9 6.5h.01"/>',
  sliders: '<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  play: '<path d="M7 4.5v15l12.5-7.5z"/>',
  stop: '<rect x="6" y="6" width="12" height="12" rx="2"/>',
  more: '<circle cx="5" cy="12" r="1.2"/><circle cx="12" cy="12" r="1.2"/><circle cx="19" cy="12" r="1.2"/>',
  search: '<circle cx="11" cy="11" r="7"/><path d="m21 21-4.3-4.3"/>',
  refresh: '<path d="M21 12a9 9 0 1 1-2.6-6.4L21 8"/><path d="M21 3v5h-5"/>',
  cloud: '<path d="M17.5 19H7a5 5 0 1 1 .9-9.9A6.5 6.5 0 0 1 20.3 11 4 4 0 0 1 17.5 19z"/>',
  cloudDown: '<path d="M4.2 15.4A5 5 0 0 1 7.9 7.1a6.5 6.5 0 0 1 12.4 2.4 4 4 0 0 1-.6 7.7"/><path d="M12 11v10M8.5 17.5 12 21l3.5-3.5"/>',
  cloudUp: '<path d="M4.2 15.4A5 5 0 0 1 7.9 7.1a6.5 6.5 0 0 1 12.4 2.4 4 4 0 0 1-.6 7.7"/><path d="M12 21V11M8.5 14.5 12 11l3.5 3.5"/>',
  cloudCheck: '<path d="M17.5 19H7a5 5 0 1 1 .9-9.9A6.5 6.5 0 0 1 20.3 11 4 4 0 0 1 17.5 19z"/><path d="m9 13.5 2 2 4-4"/>',
  cloudOff: '<path d="M2 2l20 20"/><path d="M5.8 8.4A5 5 0 0 0 7 19h10.5M20.6 16.4A4 4 0 0 0 20.3 11 6.5 6.5 0 0 0 10 6.3"/>',
  check: '<path d="M20 6 9 17l-5-5"/>',
  x: '<path d="M18 6 6 18M6 6l12 12"/>',
  alert: '<circle cx="12" cy="12" r="9.5"/><path d="M12 7.5v5M12 16h.01"/>',
  info: '<circle cx="12" cy="12" r="9.5"/><path d="M12 11v5.5M12 7.5h.01"/>',
  sun: '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>',
  moon: '<path d="M20.5 14.5A8.5 8.5 0 1 1 9.5 3.5a7 7 0 0 0 11 11z"/>',
  monitor: '<rect x="2" y="3" width="20" height="14" rx="2"/><path d="M8 21h8M12 17v4"/>',
  link: '<path d="M10 13a5 5 0 0 0 7.5.5l3-3a5 5 0 0 0-7-7l-1.7 1.7"/><path d="M14 11a5 5 0 0 0-7.5-.5l-3 3a5 5 0 0 0 7 7l1.7-1.7"/>',
  trash: '<path d="M3 6h18M8 6V4h8v2M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6M10 11v6M14 11v6"/>',
  edit: '<path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/>',
  copy: '<rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>',
  shield: '<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/>',
  globe: '<circle cx="12" cy="12" r="9.5"/><path d="M2.5 12h19M12 2.5a14.5 14.5 0 0 1 0 19M12 2.5a14.5 14.5 0 0 0 0 19"/>',
  folder: '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>',
  download: '<path d="M12 3v12M7 10l5 5 5-5M5 21h14"/>',
  upload: '<path d="M12 15V3M7 8l5-5 5 5M5 21h14"/>',
  key: '<circle cx="7.5" cy="15.5" r="4.5"/><path d="m10.7 12.3 9.8-9.8M17 6l3 3M15 8l2 2"/>',
  share: '<circle cx="18" cy="5" r="3"/><circle cx="6" cy="12" r="3"/><circle cx="18" cy="19" r="3"/><path d="m8.6 13.5 6.8 4M15.4 6.5l-6.8 4"/>',
  terminal: '<rect x="2" y="3" width="20" height="18" rx="2.5"/><path d="m7 9 3 3-3 3M13 15h4"/>',
  clock: '<circle cx="12" cy="12" r="9.5"/><path d="M12 7v5l3 2"/>',
  grid: '<rect x="3" y="3" width="7.5" height="7.5" rx="1.5"/><rect x="13.5" y="3" width="7.5" height="7.5" rx="1.5"/><rect x="3" y="13.5" width="7.5" height="7.5" rx="1.5"/><rect x="13.5" y="13.5" width="7.5" height="7.5" rx="1.5"/>',
  list: '<path d="M8 6h13M8 12h13M8 18h13M3.5 6h.01M3.5 12h.01M3.5 18h.01"/>',
  shuffle: '<path d="M16 3h5v5M4 20 21 3M21 16v5h-5M15 15l6 6M4 4l5 5"/>',
  power: '<path d="M12 2v10"/><path d="M18.4 6.6a9 9 0 1 1-12.8 0"/>',
  database: '<ellipse cx="12" cy="5" rx="8.5" ry="3"/><path d="M3.5 5v14c0 1.7 3.8 3 8.5 3s8.5-1.3 8.5-3V5M3.5 12c0 1.7 3.8 3 8.5 3s8.5-1.3 8.5-3"/>',
  cpu: '<rect x="5" y="5" width="14" height="14" rx="2"/><rect x="9" y="9" width="6" height="6" rx="1"/><path d="M9 2v3M15 2v3M9 19v3M15 19v3M2 9h3M2 15h3M19 9h3M19 15h3"/>',
  memory: '<rect x="2" y="7" width="20" height="10" rx="2"/><path d="M6 11v2M10 11v2M14 11v2M18 11v2M6 17v3M18 17v3"/>',
  disk: '<circle cx="12" cy="12" r="9.5"/><circle cx="12" cy="12" r="2.5"/>',
  activity: '<path d="M22 12h-4l-3 8L9 4l-3 8H2"/>',
  wifi: '<path d="M5 12.5a10 10 0 0 1 14 0M8.5 16a5 5 0 0 1 7 0M2 9a15 15 0 0 1 20 0M12 19.5h.01"/>',
  eye: '<path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/>',
  external: '<path d="M15 3h6v6M10 14 21 3M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>',
  sparkle: '<path d="M12 3l1.9 5.6L19.5 10.5l-5.6 1.9L12 18l-1.9-5.6L4.5 10.5l5.6-1.9z"/><path d="M19 3v4M17 5h4"/>',
  history: '<path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5M12 7v5l4 2"/>',
  arrowRight: '<path d="M5 12h14M13 6l6 6-6 6"/>',
  windows: '<path d="M3 5.6 10.2 4.6v6.9H3zM11.2 4.4 21 3v8.5h-9.8zM3 12.5h7.2v6.9L3 18.4zM11.2 12.5H21V21l-9.8-1.4z" fill="currentColor" stroke="none"/>',
  apple: '<path d="M16.4 12.6c0-2.4 2-3.5 2-3.6-1.1-1.6-2.8-1.8-3.4-1.8-1.4-.2-2.8.8-3.5.8s-1.8-.8-3-.8C7 7.3 5.5 8.2 4.7 9.6c-1.7 2.9-.4 7.2 1.2 9.6.8 1.2 1.7 2.4 3 2.4 1.2-.1 1.6-.8 3-.8s1.8.8 3 .8c1.3 0 2.1-1.2 2.9-2.3.9-1.3 1.3-2.6 1.3-2.7 0 0-2.6-1-2.7-4zM14.1 5.5c.6-.8 1.1-1.9 1-3-.9 0-2.1.6-2.7 1.4-.6.7-1.1 1.8-1 2.9 1 .1 2.1-.5 2.7-1.3z" fill="currentColor" stroke="none"/>',
  linux: '<path d="M12 2.5c-2.2 0-3.3 1.9-3.3 4.4 0 1.4.3 2.3-.8 3.9-1.2 1.7-2.9 4-2.9 6.4 0 .8.2 1.4.5 1.9-.6.5-1.2 1-.9 1.7.4.9 2.7.8 4.1.4.9.4 2 .6 3.3.6s2.4-.2 3.3-.6c1.4.4 3.7.5 4.1-.4.3-.7-.3-1.2-.9-1.7.3-.5.5-1.1.5-1.9 0-2.4-1.7-4.7-2.9-6.4-1.1-1.6-.8-2.5-.8-3.9 0-2.5-1.1-4.4-3.3-4.4z"/><path d="M10.3 7.3h.01M13.7 7.3h.01M10.8 9.2c.7.5 1.7.5 2.4 0"/>',
};

function icon(name, cls = "") {
  const t = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  t.setAttribute("viewBox", "0 0 24 24");
  t.setAttribute("class", "i " + cls);
  t.innerHTML = ICONS[name] || "";
  return t;
}
const iconBtn = (name, title, onclick, cls = "") => h("button", { class: "icon-btn " + cls, title, onclick, type: "button" }, icon(name));
function btn(label, { icon: ic, cls = "", onclick, title, type = "button" } = {}) {
  return h("button", { class: "btn " + cls, onclick, title, type }, ic ? icon(ic, "sm") : null, label);
}

function hydrateIcons(root = document) {
  $$("i[data-icon]", root).forEach(i => i.replaceWith(icon(i.dataset.icon)));
}

function kv(...items) {
  return h("div", { class: "kv" }, ...items.map(x => (x instanceof Node ? x : h("span", null, x ?? "—"))));
}

function toast(msg, kind = "") {
  const t = h("div", { class: "toast " + kind }, icon(kind === "err" ? "alert" : kind === "ok" ? "check" : "info"), h("div", null, msg));
  $("#toasts").append(t);
  setTimeout(() => {
    t.classList.add("out");
    setTimeout(() => t.remove(), 220);
  }, kind === "err" ? 7000 : 3500);
}
const fail = e => toast(e.message || String(e), "err");

function bytes(n, digits = 1) {
  if (n == null) return "—";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) {
    n /= 1024;
    i++;
  }
  return (i ? n.toFixed(n < 10 ? digits : 0) : n) + " " + u[i];
}
const rate = n => bytes(n) + "/s";
const pct = n => (n == null ? "—" : n.toFixed(n < 10 ? 1 : 0) + "%");

function duration(s) {
  if (s == null) return "—";
  const d = Math.floor(s / 86400), hh = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  if (d) return `${d} 天 ${hh} 小时`;
  if (hh) return `${hh} 小时 ${m} 分`;
  if (m) return `${m} 分钟`;
  return `${s} 秒`;
}

function ago(ms) {
  if (!ms) return "从未";
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 60) return "刚刚";
  if (s < 3600) return Math.floor(s / 60) + " 分钟前";
  if (s < 86400) return Math.floor(s / 3600) + " 小时前";
  if (s < 86400 * 30) return Math.floor(s / 86400) + " 天前";
  return new Date(ms).toLocaleDateString();
}
const fmtTime = ms => (ms ? new Date(ms).toLocaleString() : "—");
const fmtMs = ms => (ms >= 1000 ? (ms / 1000).toFixed(1) + " s" : Math.round(ms) + " ms");

const profName = r => (!r ? "" : r.id === "default" ? "服务器默认指纹" : r.name || r.id);
const browsersOf = i => i?.browsers || (i?.browser ? [i.browser] : []);
const isRunning = b => b && b.state !== "stopped";
function browsersLabel(i) {
  const run = browsersOf(i).filter(isRunning);
  if (run.length === 0) return "浏览器空闲";
  if (run.length === 1) return profName(run[0].profile);
  return `${run.length} 个浏览器运行中`;
}

const OS_NAMES = { windows: "Windows", macos: "macOS", linux: "Linux" };
const OS_ICONS = { windows: "windows", macos: "apple", linux: "linux" };
const osBadge = os => h("div", { class: "os-badge " + (os || "") }, OS_ICONS[os] ? icon(OS_ICONS[os]) : "?");

function proxyLabel(p) {
  if (!p) return "";
  const m = /^(?:(\w+):\/\/)?(?:[^@/]*@)?([^/?#]+)/.exec(p.trim());
  return m ? (m[1] ? m[1] + "://" : "") + m[2] : p;
}

function meter(fraction) {
  const f = Math.max(0, Math.min(1, fraction || 0));
  return h("div", { class: "meter" }, h("i", { class: f > 0.9 ? "full" : f > 0.7 ? "hot" : "", style: `width:${(f * 100).toFixed(1)}%` }));
}

async function busy(b, fn) {
  if (!b) return fn();
  const kids = [...b.childNodes];
  const w = b.offsetWidth;
  b.disabled = true;
  b.style.minWidth = w + "px";
  b.replaceChildren(h("span", { class: "spinner" }));
  try {
    return await fn();
  } finally {
    b.disabled = false;
    b.style.minWidth = "";
    b.replaceChildren(...kids);
  }
}

const splitTags = s => s.split(/[,，]/).map(x => x.trim()).filter(Boolean);

function field(label, input, help) {
  return h("label", { class: "field" }, h("span", { class: "lbl" }, label), input, help ? h("span", { class: "help" }, help) : null);
}
function sw(input, title, desc) {
  return h("label", { class: "switch" }, h("span", { class: "txt" }, h("b", null, title), desc ? h("span", null, desc) : null), input);
}
function hint(text, kind = "") {
  return h("div", { class: "hint " + kind }, icon(kind === "warn" ? "alert" : "info", "sm"), h("div", null, text));
}

async function copy(text, msg = "已复制") {
  await navigator.clipboard.writeText(text);
  toast(msg, "ok");
}

// ---------- overlays ----------

function modal(title, body, buttons = [], { wide = false } = {}) {
  let done;
  const closed = new Promise(r => (done = r));
  const close = v => {
    back.remove();
    document.removeEventListener("keydown", onKey);
    done(v);
  };
  const onKey = e => e.key === "Escape" && close();
  const footer = h("footer", null, ...buttons.map(b => {
    const el = h("button", { class: "btn " + (b.class || "") }, b.label);
    el.onclick = async () => {
      if (!b.run) return close(b.value);
      try {
        const v = await busy(el, () => b.run(close));
        if (v !== false) close(v);
      } catch (e) {
        fail(e);
      }
    };
    return el;
  }));
  const box = h("div", { class: "modal" + (wide ? " wide" : "") },
    h("header", null, h("h2", null, title), iconBtn("x", "关闭", () => close())),
    h("div", { class: "body" }, body),
    buttons.length ? footer : null);
  const back = h("div", { class: "backdrop" }, box);
  back.addEventListener("mousedown", e => e.target === back && close());
  document.addEventListener("keydown", onKey);
  $("#modal-root").append(back);
  const first = $("input:not([type=checkbox]), textarea", box);
  if (first) setTimeout(() => first.focus(), 40);
  return { close, closed, box };
}

function confirmBox(title, text, okLabel = "确定", danger = false) {
  return modal(title, h("p", { class: "muted" }, text), [
    { label: "取消" },
    { label: okLabel, class: danger ? "danger-fill" : "primary", value: true },
  ]).closed.then(v => v === true);
}

function menu(anchor, items) {
  $$(".menu").forEach(m => m.remove());
  const m = h("div", { class: "menu" }, ...items.filter(Boolean).map(it => it === "-" ? h("hr") :
    h("button", { class: it.danger ? "danger" : "", onclick: () => { m.remove(); it.run(); } }, it.icon ? icon(it.icon) : null, it.label)));
  document.body.append(m);
  const r = anchor.getBoundingClientRect();
  const mw = m.offsetWidth, mh = m.offsetHeight;
  m.style.left = Math.max(8, Math.min(r.right - mw, innerWidth - mw - 8)) + "px";
  m.style.top = (r.bottom + 6 + mh > innerHeight ? r.top - mh - 6 : r.bottom + 6) + "px";
  const off = e => {
    if (!m.contains(e.target)) {
      m.remove();
      document.removeEventListener("mousedown", off);
    }
  };
  setTimeout(() => document.addEventListener("mousedown", off), 0);
}

// A side sheet: { el, close, closed }.
function drawer(header, tabs, footer) {
  let done;
  const closed = new Promise(r => (done = r));
  const close = () => {
    back.remove();
    el.remove();
    document.removeEventListener("keydown", onKey);
    done();
  };
  const onKey = e => e.key === "Escape" && !$(".backdrop") && close();
  const body = h("div", { class: "body" });
  const tabBar = h("div", { class: "tabs" });
  let current = null;
  const select = i => {
    current = i;
    $$("button", tabBar).forEach((b, j) => b.classList.toggle("on", i === j));
    body.replaceChildren(...[].concat(tabs[i].render()).flat(Infinity).filter(x => x != null && x !== false));
  };
  tabs.forEach((t, i) => tabBar.append(h("button", { onclick: () => select(i) }, t.icon ? icon(t.icon, "sm") : null, t.label)));
  const el = h("div", { class: "drawer" }, h("header", null, header, iconBtn("x", "关闭", () => close())), tabBar, body, footer);
  const back = h("div", { class: "drawer-back", onmousedown: close });
  document.body.append(back, el);
  document.addEventListener("keydown", onKey);
  select(0);
  return { el, close, closed, select, rerender: () => select(current) };
}

// ---------- state ----------

const state = {
  page: "profiles",
  servers: [],
  info: {},
  current: null,
  samples: [],
  stats: null,
  profiles: [],
  selected: new Set(),
  settings: null,
  sync: {},
  viewers: [],
  appInfo: null,
  view: lsGet("view") || "grid",
  group: "",
  fastPoll: 0,
};

function lsGet(k) {
  try {
    return localStorage.getItem("facet." + k);
  } catch {
    return null;
  }
}
function lsSet(k, v) {
  try {
    localStorage.setItem("facet." + k, v);
  } catch {}
}

// ---------- navigation ----------

const PAGES = {
  profiles: { title: "指纹配置", render: () => loadProfiles() },
  servers: { title: "服务器", render: () => loadServers() },
  viewers: { title: "浏览器窗口", render: () => loadViewers() },
  settings: { title: "设置", render: () => loadSettings() },
};

function show(page) {
  if (state.page === "servers" && page !== "servers") stopPoll();
  state.page = page;
  $$(".nav-item").forEach(b => b.classList.toggle("active", b.dataset.page === page));
  $$(".page").forEach(p => p.classList.toggle("active", p.id === "page-" + page));
  $("#page-title").textContent = PAGES[page].title;
  $("#page-sub").textContent = "";
  $("#page-actions").replaceChildren();
  PAGES[page].render();
}
$$(".nav-item").forEach(b => (b.onclick = () => show(b.dataset.page)));

function header(sub, ...actions) {
  $("#page-sub").textContent = sub || "";
  $("#page-actions").replaceChildren(...actions.flat().filter(Boolean));
}

// ---------- theme ----------

const THEMES = ["system", "light", "dark"];
const THEME_ICON = { system: "monitor", light: "sun", dark: "moon" };
const THEME_NAME = { system: "跟随系统", light: "浅色", dark: "深色" };
function applyTheme(t) {
  t = THEMES.includes(t) ? t : "system";
  if (t === "system") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = t;
  lsSet("theme", t);
  const b = $("#theme-toggle");
  b.replaceChildren(icon(THEME_ICON[t]));
  b.title = "外观：" + THEME_NAME[t];
  if (typeof Charts !== "undefined" && Charts.invalidateTheme) Charts.invalidateTheme();
  if (state.page === "servers") setTimeout(drawCharts, 50);
}
async function setTheme(t) {
  applyTheme(t);
  try {
    const s = await api("GET", "/settings");
    s.app = s.app && typeof s.app === "object" ? s.app : {};
    s.app.theme = t;
    state.settings = await api("PUT", "/settings", s);
  } catch {}
  if (state.page === "settings") renderSettings();
}
$("#theme-toggle").onclick = () => {
  const cur = lsGet("theme") || "system";
  setTheme(THEMES[(THEMES.indexOf(cur) + 1) % THEMES.length]);
};
applyTheme(lsGet("theme"));

// ---------- data sync (status everywhere) ----------

const syncOf = id => state.sync[id] || null;
const syncActive = id => !!syncOf(id)?.active;

function dataState(p, { long = false } = {}) {
  const st = syncOf(p.id);
  if (st?.active) {
    const f = st.total ? Math.round((st.done / st.total) * 100) : 0;
    const what = st.active === "upload" ? "恢复到服务器" : "同步到本机";
    return h("span", { class: "data-state busy" }, h("span", { class: "spinner" }), `${what} ${st.total ? f + "%" : "…"}`);
  }
  if (st?.error && (!p.data || st.last_attempt > p.data.time)) {
    return h("span", { class: "data-state err", title: zh(st.error) }, icon("cloudOff", "sm"), long ? "上次同步失败：" + zh(st.error) : "同步失败");
  }
  if (p.data) {
    return h("span", { class: "data-state ok", title: `本机副本 ${fmtTime(p.data.time)} · ${bytes(p.data.size)}` }, icon("cloudCheck", "sm"),
      long ? `已备份 ${ago(p.data.time)} · ${bytes(p.data.size)}` : `已备份 ${ago(p.data.time)}`);
  }
  return h("span", { class: "data-state none" }, icon("cloud", "sm"), p.last_launched ? "未备份" : "尚无数据");
}

let syncTimer = null;
async function pollSync() {
  clearTimeout(syncTimer);
  let next = 12000;
  try {
    const before = state.sync;
    state.sync = await api("GET", "/sync");
    const active = Object.values(state.sync).some(s => s.active);
    const finished = Object.entries(before).some(([id, s]) => s.active && !state.sync[id]?.active);
    if (finished) await loadProfileList().catch(() => {});
    if (active || finished) onSyncChange();
    if (active || state.fastPoll > 0) next = 700;
  } catch {}
  renderSyncCard();
  syncTimer = setTimeout(pollSync, next);
}
function kickSync() {
  clearTimeout(syncTimer);
  syncTimer = setTimeout(pollSync, 300);
}
const syncListeners = new Set();
function onSyncChange() {
  if (state.page === "profiles") renderProfiles();
  syncListeners.forEach(f => f());
}

function renderSyncCard() {
  const card = $("#sync-card");
  const s = state.settings?.sync || { auto: true, interval_min: 30 };
  const active = Object.entries(state.sync).filter(([, x]) => x.active);
  const latest = state.profiles.reduce((m, p) => Math.max(m, p.data?.time || 0), 0);
  let line;
  if (active.length) {
    const [id, x] = active[0];
    const name = state.profiles.find(p => p.id === id)?.name || id;
    const f = x.total ? Math.round((x.done / x.total) * 100) + "%" : "";
    line = [h("div", { class: "s" }, `${x.active === "upload" ? "正在恢复" : "正在同步"} ${name} ${f}`), meter(x.total ? x.done / x.total : 0)];
  } else {
    line = h("div", { class: "s" }, s.auto && s.interval_min ? `自动 · 每 ${s.interval_min} 分钟` : "自动同步已关闭", h("br"), latest ? "最近备份 " + ago(latest) : "还没有备份");
  }
  const b = btn("立即同步", { icon: "refresh", cls: "sm" });
  b.onclick = () => syncAll(b);
  b.disabled = active.length > 0;
  card.replaceChildren(h("div", { class: "t" }, icon(active.length ? "cloudDown" : "cloudCheck", "sm"), "浏览器数据同步"), ...[].concat(line), b);
}

async function syncAll(b) {
  state.fastPoll++;
  kickSync();
  try {
    const r = await busy(b, () => api("POST", "/sync"));
    toast(r.synced ? `已同步 ${r.synced} 个配置的浏览器数据到本机` : "没有需要同步的配置（启动过的配置才有浏览器数据）", r.synced ? "ok" : "");
    await loadProfileList();
    onSyncChange();
  } catch (e) {
    fail(e);
  } finally {
    state.fastPoll--;
    kickSync();
  }
}

async function pullData(p, b) {
  state.fastPoll++;
  kickSync();
  try {
    const d = await busy(b, () => api("POST", `/profiles/${p.id}/data/pull`, {}));
    toast(`已把“${p.name}”的浏览器数据同步到本机（${bytes(d.size)}）`, "ok");
    await loadProfileList();
    onSyncChange();
  } catch (e) {
    fail(e);
  } finally {
    state.fastPoll--;
    kickSync();
  }
}

async function pushData(p, server, b) {
  const sname = state.servers.find(s => s.id === server)?.name || "服务器";
  if (!(await confirmBox("恢复浏览器数据到服务器", `用本机副本（${ago(p.data?.time)}，${bytes(p.data?.size)}）替换 ${sname} 上“${p.name}”的浏览器数据？正在运行的浏览器会自动重启。服务器上比副本更新的数据会丢失。`, "恢复", true))) return;
  state.fastPoll++;
  kickSync();
  try {
    await busy(b, () => api("POST", `/profiles/${p.id}/data/push`, { server }));
    toast(`已恢复到 ${sname}`, "ok");
    refreshInfos();
  } catch (e) {
    fail(e);
  } finally {
    state.fastPoll--;
    kickSync();
  }
}

// ---------- command palette ----------

function palette() {
  if ($(".palette")) return;
  const input = h("input", { type: "text", placeholder: "搜索配置、服务器或命令…" });
  const list = h("div", { class: "list" });
  let items = [], sel = 0;
  const all = () => [
    ...state.profiles.map(p => {
      const on = runningOn(p.id).length > 0;
      return { grp: "配置", icon: on ? "window" : "play", label: (on ? "打开窗口 · " : "启动 · ") + (p.name || p.id), s: p.group || "", key: [p.name, p.group, ...(p.tags || [])].join(" "), run: () => (on ? openProfileViewer(p) : launchProfile(null, p)) };
    }),
    ...state.profiles.map(p => ({ grp: "配置", icon: "edit", label: "编辑 · " + (p.name || p.id), key: p.name, run: () => editProfile(p.id) })),
    ...state.servers.map(s => ({ grp: "服务器", icon: "server", label: s.name || s.address, s: s.address, key: s.name + " " + s.address, run: () => { state.current = s.id; show("servers"); } })),
    { grp: "命令", icon: "plus", label: "新建指纹配置", run: newProfile },
    { grp: "命令", icon: "server", label: "添加服务器", run: addServer },
    { grp: "命令", icon: "refresh", label: "立即同步所有浏览器数据", run: () => syncAll(null) },
    { grp: "命令", icon: "upload", label: "导入配置", run: importProfiles },
    { grp: "命令", icon: "download", label: "导出全部配置", run: () => exportProfiles([], "facet-profiles") },
    { grp: "命令", icon: THEME_ICON[lsGet("theme") || "system"], label: "切换外观", run: () => $("#theme-toggle").click() },
    ...Object.entries(PAGES).map(([k, v]) => ({ grp: "前往", icon: "arrowRight", label: v.title, run: () => show(k) })),
  ];
  const render = () => {
    const q = input.value.trim().toLowerCase();
    items = all().filter(i => !q || (i.label + " " + (i.key || "")).toLowerCase().includes(q)).slice(0, 60);
    sel = Math.min(sel, Math.max(0, items.length - 1));
    list.replaceChildren();
    let g = null;
    items.forEach((it, i) => {
      if (it.grp !== g) list.append(h("div", { class: "grp" }, (g = it.grp)));
      list.append(h("div", { class: "it" + (i === sel ? " on" : ""), onmousemove: () => { if (sel !== i) { sel = i; render(); } }, onclick: () => go(i) },
        icon(it.icon), h("span", { class: "ellipsis" }, it.label), it.s ? h("span", { class: "s" }, it.s) : null));
    });
    if (!items.length) list.append(h("div", { class: "none" }, "没有结果"));
    $(".it.on", list)?.scrollIntoView({ block: "nearest" });
  };
  const close = () => {
    back.remove();
    document.removeEventListener("keydown", onKey, true);
  };
  const go = i => {
    const it = items[i];
    close();
    if (it) it.run();
  };
  const onKey = e => {
    if (e.key === "Escape") close();
    else if (e.key === "ArrowDown") { sel = Math.min(sel + 1, items.length - 1); render(); e.preventDefault(); }
    else if (e.key === "ArrowUp") { sel = Math.max(sel - 1, 0); render(); e.preventDefault(); }
    else if (e.key === "Enter") { go(sel); e.preventDefault(); }
  };
  input.oninput = () => { sel = 0; render(); };
  const back = h("div", { class: "backdrop palette-back", onmousedown: e => e.target === back && close() },
    h("div", { class: "palette" }, h("div", { class: "in" }, icon("search", "lg"), input, h("kbd", null, "Esc")), list));
  document.addEventListener("keydown", onKey, true);
  $("#modal-root").append(back);
  render();
  setTimeout(() => input.focus(), 20);
}
$("#open-palette").onclick = palette;
document.addEventListener("keydown", e => {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    palette();
  }
});
if (/Mac/.test(navigator.platform)) $("#kbd-hint").textContent = "⌘ K";

// ---------- servers ----------

async function loadServers() {
  const page = $("#page-servers");
  if (!page.firstChild) page.append(h("div", { class: "servers-layout" }, h("div", { class: "skeleton", style: "height:120px" }), h("div", { class: "skeleton", style: "height:300px" })));
  try {
    state.servers = await api("GET", "/servers");
  } catch (e) {
    return fail(e);
  }
  $("#count-servers").textContent = state.servers.length || "";
  if (!state.servers.find(s => s.id === state.current)) state.current = state.servers[0]?.id || null;
  if (state.page !== "servers") return;
  header(state.servers.length ? `${state.servers.length} 台服务器` : "", btn("添加服务器", { icon: "plus", cls: "primary", onclick: addServer }));
  page.replaceChildren(h("div", { class: "servers-layout" }, h("div", { class: "server-list", id: "server-list" }), h("div", { id: "server-detail" })));
  if (!state.servers.length) {
    page.replaceChildren(h("div", { class: "card" }, h("div", { class: "empty" },
      h("div", { class: "art" }, icon("server", "xl")),
      h("h3", null, "添加第一台服务器"),
      h("p", null, "在服务器上运行 ", h("code", null, "facet-server link"), "（Docker：", h("code", null, "docker exec facet facet-entrypoint link"), "），复制输出的 facet:// 链接后添加。"),
      btn("添加服务器", { icon: "plus", cls: "primary", onclick: addServer }))));
    return;
  }
  renderServerList();
  renderServerDetail();
  refreshInfos();
}

async function refreshInfos() {
  await Promise.all(state.servers.map(async s => {
    try {
      state.info[s.id] = await api("GET", `/servers/${s.id}/info`);
    } catch (e) {
      state.info[s.id] = { error: e.message };
    }
  }));
  if (state.page === "servers") {
    renderServerList();
    if (state.current && !state.stats) renderServerDetail();
  }
  if (state.page === "profiles") renderProfiles();
}

function serverDot(id) {
  const i = state.info[id];
  if (!i) return "dot";
  if (i.error) return "dot off";
  return browsersOf(i).some(isRunning) ? "dot on" : "dot mid";
}

function renderServerList() {
  const list = $("#server-list");
  if (!list) return;
  list.replaceChildren(...state.servers.map(s => {
    const i = state.info[s.id];
    const run = browsersOf(i).filter(isRunning).length;
    return h("div", { class: "server-item" + (s.id === state.current ? " active" : ""), onclick: () => selectServer(s.id) },
      h("div", { class: "t" }, h("span", { class: serverDot(s.id) }), h("span", { class: "ellipsis" }, s.name || s.address)),
      h("div", { class: "a mono ellipsis" }, s.address),
      h("div", { class: "m" }, !i ? h("span", null, "连接中…") : i.error ? h("span", { class: "bad" }, "无法连接") :
        [h("span", null, "v", h("b", null, i.version)), h("span", null, h("b", null, run), " / ", i.max_browsers || 1, " 运行中"), h("span", null, h("b", null, i.cores), " 核")]));
  }));
}

function selectServer(id) {
  if (state.current === id) return;
  state.current = id;
  state.samples = [];
  state.stats = null;
  renderServerList();
  renderServerDetail();
}

let pollTimer = null;
let polling = false;
let pollTick = null;
function stopPoll() {
  clearInterval(pollTimer);
  pollTimer = null;
  pollTick = null;
}
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && pollTick) pollTick();
});

async function renderServerDetail() {
  stopPoll();
  const pane = $("#server-detail");
  if (!pane) return;
  const s = state.servers.find(x => x.id === state.current);
  if (!s) return pane.replaceChildren();
  const id = s.id;
  pane.replaceChildren(detailHead(s, null), h("div", { class: "tiles" }, ...[1, 2, 3, 4].map(() => h("div", { class: "skeleton", style: "height:92px" }))));
  try {
    const [info, hist] = await Promise.all([api("GET", `/servers/${id}/info`), api("GET", `/servers/${id}/history?since=0`)]);
    if (state.current !== id) return;
    state.info[id] = info;
    state.samples = hist;
  } catch (e) {
    if (state.current !== id) return;
    state.info[id] = { error: e.message };
    renderServerList();
    pane.replaceChildren(detailHead(s, null), h("div", { class: "card" }, h("div", { class: "empty" },
      h("div", { class: "art", style: "background:var(--bad-soft);color:var(--bad)" }, icon("cloudOff", "xl")),
      h("h3", null, "无法连接"), h("p", null, e.message), h("p", { class: "small" }, "检查服务器是否运行、端口是否放行；服务器需要 2.0.0 或更新版本。"),
      btn("重试", { icon: "refresh", onclick: renderServerDetail }))));
    return;
  }
  if (state.page !== "servers" || state.current !== id) return;
  renderServerList();
  const info = state.info[id];
  const tiles = h("div", { class: "tiles" });
  const charts = h("div", { class: "charts" },
    chartBox("CPU", "cpu-chart", [["整机", "--c1"], ["浏览器", "--c2"]]),
    chartBox("内存", "mem-chart", [["整机", "--c1"], ["浏览器", "--c2"]]),
    chartBox("网络", "net-chart", [["下行", "--c1"], ["上行", "--c2"]]),
    chartBox("延迟", "rtt-chart", [["往返", "--c1"]]));
  const host = h("div", { class: "card" }, h("div", { class: "card-head" }, h("h3", null, icon("cpu", "sm"), "主机")), h("div", { class: "card-body" }, kv(
    "主机名", info.hostname, "系统", `${info.os} (${info.kernel})`, "CPU", `${info.cpu_model} × ${info.cores}`,
    "服务端", `v${info.version}（运行 ${duration(info.server_uptime)}）`, "指纹生成", info.generator ? "可用" : "不可用（服务器未安装生成器）")));
  const bpanel = h("div", { class: "card section" });
  renderBrowsers(bpanel, s, info);
  pane.replaceChildren(detailHead(s, info), tiles, bpanel, charts, host);
  state.stats = null;
  const tick = async () => {
    if (document.hidden || polling || state.current !== id || state.page !== "servers") return;
    polling = true;
    try {
      const st = await api("GET", `/servers/${id}/stats`);
      if (state.current !== id) return;
      state.stats = st;
      const last = state.samples[state.samples.length - 1];
      if (!last || st.t > last.t) state.samples.push(st);
      if (state.samples.length > 700) state.samples.splice(0, state.samples.length - 600);
      if (st.browser) {
        const key = i => browsersOf(i).map(b => `${b.profile?.id}:${b.state}`).join(",");
        const before = key(state.info[id]);
        state.info[id].browser = st.browser;
        if (st.browsers) state.info[id].browsers = st.browsers;
        if (st.max_browsers) state.info[id].max_browsers = st.max_browsers;
        if (before !== key(state.info[id])) renderServerList();
      }
      renderBrowsers(bpanel, s, state.info[id]);
      renderTiles(tiles, st, state.info[id]);
      drawCharts();
    } catch (e) {
      state.info[id] = { ...state.info[id], error: e.message };
      tiles.replaceChildren(h("div", { class: "tile" }, h("div", { class: "k bad" }, icon("alert"), "连接中断"), h("div", { class: "s" }, e.message)));
    } finally {
      polling = false;
    }
  };
  pollTick = tick;
  tick();
  pollTimer = setInterval(tick, 1000);
}

function chartBox(title, id, legend) {
  return h("div", { class: "chart" },
    h("div", { class: "head" }, h("span", null, title, h("span", { class: "now", id: id + "-now" }, "")),
      h("div", { class: "legend" }, ...legend.map(([n, c]) => h("span", null, h("i", { style: `background:var(${c})` }), n)))),
    h("canvas", { id }));
}

function drawCharts() {
  const s = state.samples, W = 5 * 60 * 1000;
  const c = $("#cpu-chart");
  if (!c) return;
  Charts.draw(c, s, { window: W, max: 100, fmt: v => v.toFixed(0) + "%", series: [
    { color: "--c1", fill: true, value: x => x.cpu },
    { color: "--c2", value: x => x.browser_cpu },
  ] });
  const memTotal = (s[s.length - 1] || {}).mem_total || 1;
  Charts.draw($("#mem-chart"), s, { window: W, max: memTotal, fmt: v => bytes(v, 0), series: [
    { color: "--c1", fill: true, value: x => x.mem_used },
    { color: "--c2", value: x => x.browser_rss },
  ] });
  Charts.draw($("#net-chart"), s, { window: W, max: null, binary: true, fmt: v => bytes(v, 0), series: [
    { color: "--c1", fill: true, value: x => x.net_rx },
    { color: "--c2", value: x => x.net_tx },
  ] });
  Charts.draw($("#rtt-chart"), s, { window: W, max: null, fmt: v => fmtMs(v), series: [
    { color: "--c1", fill: true, value: x => x.rtt_ms },
  ] });
}
let resizeRaf = 0;
window.addEventListener("resize", () => {
  if (state.page !== "servers" || resizeRaf) return;
  resizeRaf = requestAnimationFrame(() => {
    resizeRaf = 0;
    if (state.page === "servers") drawCharts();
  });
});

function tile(ic, k, v, s, frac) {
  return h("div", { class: "tile" }, h("div", { class: "k" }, icon(ic), k), h("div", { class: "v", title: v }, v), s != null ? h("div", { class: "s", title: s }, s) : null, frac != null ? meter(frac) : null);
}

const STATE_NAMES = { running: "运行中", starting: "启动中", stopped: "已停止" };

function renderBrowsers(box, s, info) {
  const list = browsersOf(info);
  const max = info?.max_browsers;
  const sig = JSON.stringify([
    s.id,
    max || 0,
    list.map(b => [
      b.profile?.id || "",
      profName(b.profile),
      b.state || "",
      b.uptime != null ? Math.floor(b.uptime / 10) : -1,
      b.cpu != null ? Math.round(b.cpu) : -1,
      b.rss ? Math.round(b.rss / 1048576) : 0,
      b.viewers ?? -1,
      b.screen ? b.screen.join("x") : "",
    ]),
  ]);
  if (box._sig === sig) return;
  box._sig = sig;
  const act = (what, b, msg) => e => serverAction(e.currentTarget, s.id, what, msg, { profile: b.profile?.id });
  const rows = list.map(b => h("tr", null,
    h("td", null, h("div", { class: "name" }, profName(b.profile)), h("div", { class: "sub mono" }, b.profile?.id || "")),
    h("td", null, h("span", { class: "status" }, h("span", { class: isRunning(b) ? "dot on" : "dot" }), STATE_NAMES[b.state] || b.state),
      h("div", { class: "sub" }, b.uptime != null ? "已运行 " + duration(b.uptime) : "")),
    h("td", { class: "num" }, b.cpu != null ? pct(b.cpu) : "—", h("div", { class: "sub" }, b.rss ? bytes(b.rss) : "")),
    h("td", { class: "num" }, String(b.viewers ?? "—"), h("div", { class: "sub" }, b.screen ? b.screen.join("×") : "")),
    h("td", { class: "actions" },
      btn("打开窗口", { icon: "window", cls: "sm primary", onclick: e => busy(e.currentTarget, () => api("POST", `/servers/${s.id}/viewer`, { profile: b.profile?.id })).then(() => { toast("窗口已打开", "ok"); updateViewerCount(); }).catch(fail) }),
      isRunning(b) ? btn("停止", { icon: "stop", cls: "sm", onclick: act("stop", b, "浏览器已停止") }) : btn("启动", { icon: "play", cls: "sm", onclick: act("start", b, "浏览器正在启动") }),
      iconBtn("more", "更多", e => menu(e.currentTarget, [
        { icon: "refresh", label: "重启", run: () => serverAction(null, s.id, "restart", "浏览器正在重启", { profile: b.profile?.id }) },
        { icon: "globe", label: "打开网址", run: () => openUrl(s.id, b.profile?.id) },
        { icon: "share", label: "分享这个浏览器", run: () => tokensDialog(s, b.profile?.id) },
        "-",
        { icon: "power", label: "关闭并移出列表", danger: true, run: () => serverAction(null, s.id, "close", "浏览器已关闭", { profile: b.profile?.id }) },
      ])))));
  box.replaceChildren(
    h("div", { class: "card-head" }, h("h3", null, icon("window", "sm"), "浏览器"), h("span", { class: "sub" }, max ? `${list.filter(isRunning).length} / ${max} 个运行中` : ""),
      h("div", { class: "grow" }), h("span", { class: "sub" }, "每个配置在服务器上有独立的浏览器，可同时运行")),
    list.length
      ? h("table", { class: "table" },
        h("thead", null, h("tr", null, h("th", null, "配置"), h("th", null, "状态"), h("th", null, "CPU / 内存"), h("th", null, "窗口"), h("th", null, ""))),
        h("tbody", null, ...rows))
      : h("div", { class: "card-body muted small" }, "没有浏览器。在“指纹配置”里启动一个配置。"));
}

function renderTiles(box, st, info) {
  const all = browsersOf(st.browsers ? st : info);
  const run = all.filter(isRunning);
  const b = st.browser || run[0] || all[0] || {};
  const stateName = run.length > 1 ? `${run.length} 个运行中` : STATE_NAMES[b.state] || b.state || "—";
  box.replaceChildren(
    tile("cpu", "CPU", pct(st.cpu), `浏览器 ${pct(st.browser_cpu)} · ${st.cores} 核 · 负载 ${(st.load || []).map(x => x.toFixed(2)).join(" ")}`, st.cpu / 100),
    tile("memory", "内存", bytes(st.mem_used), `共 ${bytes(st.mem_total)} · 浏览器 ${bytes(st.browser_rss)}`, st.mem_used / st.mem_total),
    tile("disk", "磁盘", bytes(st.disk_used), `共 ${bytes(st.disk_total)}`, st.disk_used / st.disk_total),
    tile("activity", "网络", "↓ " + rate(st.net_rx), "↑ " + rate(st.net_tx)),
    tile("wifi", "延迟", st.rtt_ms != null ? fmtMs(st.rtt_ms) : "—", "本机到服务器的往返时间", st.rtt_ms != null ? Math.min(st.rtt_ms / 300, 1) : null),
    tile("window", "浏览器", stateName, run.length > 1 ? run.map(x => profName(x.profile)).join("、") : `${profName(b.profile)} · 已运行 ${duration(b.uptime)}`),
    tile("eye", "连接的窗口", String(all.reduce((n, x) => n + (x.viewers || 0), 0)), `回放 ${bytes(all.reduce((n, x) => n + (x.log_bytes || 0), 0))}`),
  );
}

function detailHead(s, info) {
  const ok = info && !info.error;
  return h("div", { class: "detail-head" },
    h("div", { class: "icon" }, icon("server")),
    h("div", { class: "grow" }, h("h2", { class: "ellipsis" }, s.name || s.address),
      h("div", { class: "sub" }, h("span", { class: "mono" }, s.address), s.notes ? h("span", null, "· " + s.notes) : null, ok ? h("span", { class: "chip ok" }, "v" + info.version) : null)),
    h("div", { class: "actions" },
      btn("打开窗口", { icon: "window", cls: "primary", onclick: e => busy(e.currentTarget, () => api("POST", `/servers/${s.id}/viewer`).then(() => { toast("窗口已打开", "ok"); updateViewerCount(); })).catch(fail) }),
      ok ? [btn("分享", { icon: "share", onclick: () => tokensDialog(s) }), btn("日志", { icon: "terminal", onclick: () => showLogs(s) })] : null,
      iconBtn("more", "更多", e => menu(e.currentTarget, [
        ok && { icon: "database", label: "服务器上的浏览器数据", run: () => remoteProfiles(s) },
        ok && { icon: "shield", label: "检测代理", run: () => checkProxyDialog(s.id, "") },
        { icon: "edit", label: "编辑", run: () => editServer(s) },
        "-",
        { icon: "trash", label: "删除", danger: true, run: () => removeServer(s) },
      ]))));
}

async function serverAction(b, id, what, msg, body) {
  try {
    await busy(b, () => api("POST", `/servers/${id}/${what}`, body));
    toast(msg, "ok");
    setTimeout(() => state.current === id && state.page === "servers" && renderServerDetail(), 600);
  } catch (e) {
    fail(e);
  }
}

function addServer() {
  const name = h("input", { type: "text", placeholder: "例如：美国-1" });
  const link = h("textarea", { rows: 3, class: "mono", placeholder: "facet://TOKEN@1.2.3.4:7878?cert=..." });
  modal("添加服务器", [
    field("名称", name),
    field("连接链接", link),
    hint(["在服务器上运行 ", h("code", null, "facet-server link"), " 或 ", h("code", null, "docker exec facet facet-entrypoint link"), " 获取链接。链接包含访问令牌，请勿外传。"]),
  ], [
    { label: "取消" },
    { label: "添加", class: "primary", run: async () => {
      const s = await api("POST", "/servers", { name: name.value.trim(), link: link.value.trim() });
      state.current = s.id;
      state.samples = [];
      toast("已添加 " + (s.name || s.address), "ok");
      if (state.page === "servers") loadServers();
      else show("servers");
    } },
  ]);
}

function editServer(s) {
  const name = h("input", { type: "text", value: s.name });
  const notes = h("input", { type: "text", value: s.notes || "" });
  const link = h("textarea", { rows: 3, class: "mono", placeholder: "留空则不修改" });
  modal("编辑服务器", [field("名称", name), field("备注", notes), field("新的连接链接", link, "服务器重装或令牌更换后填写")], [
    { label: "取消" },
    { label: "保存", class: "primary", run: async () => {
      const body = { name: name.value.trim(), notes: notes.value.trim() };
      if (link.value.trim()) body.link = link.value.trim();
      await api("PATCH", `/servers/${s.id}`, body);
      loadServers();
    } },
  ]);
}

async function removeServer(s) {
  if (!(await confirmBox("删除服务器", `从列表中删除“${s.name || s.address}”？服务器本身和上面的数据不受影响。`, "删除", true))) return;
  try {
    await api("DELETE", `/servers/${s.id}`);
    delete state.info[s.id];
    loadServers();
  } catch (e) {
    fail(e);
  }
}

function openUrl(id, profile) {
  const url = h("input", { type: "text", placeholder: "https://" });
  modal("在远程浏览器中打开网址", field("网址", url), [
    { label: "取消" },
    { label: "打开", class: "primary", run: async () => {
      let u = url.value.trim();
      if (u && !/^[a-z][\w+.-]*:/i.test(u)) u = "https://" + u;
      await api("POST", `/servers/${id}/open-url`, { url: u, profile });
      toast("已打开", "ok");
    } },
  ]);
}

function showLogs(s) {
  const box = h("div", { class: "logbox mono" });
  const follow = h("input", { type: "checkbox", checked: true });
  const load = async () => {
    try {
      const r = await api("GET", `/servers/${s.id}/logs?n=1000`);
      const atEnd = box.scrollTop + box.clientHeight >= box.scrollHeight - 20;
      box.replaceChildren(...r.map(([t, line]) => h("div", null, h("span", { class: "t" }, new Date(t).toLocaleTimeString() + "  "), line)));
      if (follow.checked && atEnd) box.scrollTop = box.scrollHeight;
    } catch (e) {
      box.textContent = e.message;
    }
  };
  const m = modal("日志 · " + (s.name || s.address), [box, h("label", { class: "row small muted" }, follow, "自动刷新")], [
    { label: "复制", run: async () => { await copy(box.innerText); return false; } },
    { label: "关闭" },
  ], { wide: true });
  load().then(() => (box.scrollTop = box.scrollHeight));
  const timer = setInterval(() => follow.checked && load(), 2000);
  m.closed.then(() => clearInterval(timer));
}

async function remoteProfiles(s) {
  const body = h("div", null, h("span", { class: "spinner" }));
  const m = modal("服务器上的浏览器数据 · " + (s.name || s.address), body, [{ label: "关闭" }], { wide: true });
  const load = async () => {
    let list;
    try {
      [list] = await Promise.all([api("GET", `/servers/${s.id}/remote-profiles`), state.profiles.length ? null : loadProfileList()]);
    } catch (e) {
      return body.replaceChildren(h("div", { class: "bad" }, e.message));
    }
    const names = Object.fromEntries(state.profiles.map(p => [p.id, p.name]));
    body.replaceChildren(
      hint("每个指纹配置在服务器上有自己的浏览器数据（Cookie、登录状态、网站存储）。删除后再次启动该配置会从空白开始；本机有备份时会自动恢复。"),
      h("div", { class: "card", style: "box-shadow:none" }, h("table", { class: "table" },
        h("thead", null, h("tr", null, h("th", null, "配置"), h("th", null, "大小"), h("th", null, "修改时间"), h("th", null, "本机备份"), h("th", null, ""))),
        h("tbody", null, ...list.map(p => {
          const local = state.profiles.find(x => x.id === p.id);
          return h("tr", null,
            h("td", null, h("div", { class: "name" }, p.id === "default" ? "默认（服务器自带指纹）" : names[p.id] || "（本机没有此配置）"), h("div", { class: "sub mono" }, p.id)),
            h("td", { class: "num" }, bytes(p.size)),
            h("td", { class: "small" }, p.modified ? fmtTime(p.modified) : "—"),
            h("td", { class: "small" }, local ? dataState(local) : "—"),
            h("td", { class: "actions" }, browsersOf(state.info[s.id]).some(b => b.profile?.id === p.id && isRunning(b)) ? h("span", { class: "chip ok" }, "运行中") :
              p.id === "default" ? null :
                btn("删除", { icon: "trash", cls: "sm danger", onclick: async e => {
                  const backup = local?.data ? "本机有备份，下次启动会自动恢复。" : "本机没有备份，删除后无法恢复！";
                  if (!(await confirmBox("删除浏览器数据", `删除服务器上“${names[p.id] || p.id}”的浏览器数据（${bytes(p.size)}）？${backup}`, "删除", true))) return;
                  try {
                    await busy(e.currentTarget, () => api("DELETE", `/servers/${s.id}/remote-profiles/${p.id}`));
                    load();
                  } catch (err) {
                    fail(err);
                  }
                } })));
        })))));
  };
  load();
  return m;
}

const ACCESS_NAMES = { admin: "完全控制", use: "可操作", view: "只读" };

function tokensDialog(s, profile) {
  const body = h("div", { class: "stack" }, h("span", { class: "spinner" }));
  const m = modal("分享与令牌 · " + (s.name || s.address), body, [{ label: "关闭" }], { wide: true });
  const names = id => (id === "default" ? "服务器默认指纹" : state.profiles.find(p => p.id === id)?.name || id);
  const load = async () => {
    let list;
    try {
      [list] = await Promise.all([api("GET", `/servers/${s.id}/tokens`), state.profiles.length ? null : loadProfileList()]);
    } catch (e) {
      return body.replaceChildren(h("div", { class: "bad" }, e.message));
    }
    const main = list.find(t => t.id === "main");
    const shared = list.filter(t => t.id !== "main");
    const name = h("input", { type: "text", placeholder: "例如：小王" });
    const access = h("select", null, h("option", { value: "use" }, "可操作（看和用）"), h("option", { value: "view" }, "只读（只能看）"));
    const ids = [...new Set([...browsersOf(state.info[s.id]).map(b => b.profile?.id), profile].filter(Boolean))];
    const prof = h("select", null, h("option", { value: "" }, "所有浏览器（打开最近启动的）"),
      ...ids.map(id => h("option", { value: id, selected: id === profile }, names(id))));
    const out = h("div");
    const create = btn("生成链接", { icon: "link", cls: "primary", onclick: e => busy(e.currentTarget, async () => {
      const t = await api("POST", `/servers/${s.id}/tokens`, { name: name.value.trim(), access: access.value, profile: prof.value || null });
      out.replaceChildren(h("div", { class: "result card pad", style: "box-shadow:none" },
        h("div", { class: "small" }, "新链接（", ACCESS_NAMES[t.access], "）：发给对方，对方在客户端里打开即可。随时可以撤销。"),
        h("textarea", { class: "mono", rows: 3, readonly: true }, t.link),
        btn("复制链接", { icon: "copy", cls: "sm", onclick: () => copy(t.link, "链接已复制") })));
      await load();
    }).catch(fail) });
    body.replaceChildren(
      h("div", { class: "section-title" }, h("h3", null, "分享浏览器")),
      h("div", { class: "grid3" }, field("备注名", name), field("权限", access), field("浏览器", prof)),
      h("div", { class: "row" }, create),
      out,
      h("div", { class: "section-title" }, h("h3", null, "已分享的链接")),
      shared.length
        ? h("div", { class: "card", style: "box-shadow:none" }, h("table", { class: "table" },
          h("thead", null, h("tr", null, h("th", null, "名称"), h("th", null, "权限"), h("th", null, "浏览器"), h("th", null, "创建"), h("th", null, ""))),
          h("tbody", null, ...shared.map(t => h("tr", null,
            h("td", null, h("div", { class: "name" }, t.name || "—"), h("div", { class: "sub mono" }, t.id)),
            h("td", null, h("span", { class: "chip " + (t.access === "view" ? "" : "accent") }, ACCESS_NAMES[t.access] || t.access)),
            h("td", null, t.profile ? names(t.profile) : "所有"),
            h("td", { class: "small" }, t.created ? ago(t.created) : "—"),
            h("td", { class: "actions" },
              btn("复制", { icon: "copy", cls: "sm", onclick: () => copy(t.link, "链接已复制") }),
              btn("撤销", { cls: "sm danger", onclick: async e => {
                if (!(await confirmBox("撤销链接", `撤销“${t.name || t.id}”的链接？正在用它的窗口会立即断开。`, "撤销", true))) return;
                try {
                  await busy(e.currentTarget, () => api("DELETE", `/servers/${s.id}/tokens/${t.id}`));
                  toast("已撤销", "ok");
                  load();
                } catch (err) {
                  fail(err);
                }
              } })))))))
        : h("div", { class: "muted small" }, "还没有分享过。"),
      h("div", { class: "section-title" }, h("h3", null, "主令牌")),
      h("p", { class: "small muted" }, "本机保存的服务器链接用的是主令牌，可以管理服务器。怀疑泄露时更换：旧链接立即失效，本机的链接会自动更新，已分享的链接不受影响。"),
      main?.fixed
        ? hint("主令牌由服务器的启动参数（--token / FACET_TOKEN）指定，只能在服务器上修改。", "warn")
        : h("div", null, btn("更换主令牌", { icon: "key", cls: "danger", onclick: async e => {
          if (!(await confirmBox("更换主令牌", "生成新的主令牌？旧的主链接立即失效，其他电脑上用旧链接的管理器和窗口都会断开，需要重新添加。", "更换", true))) return;
          try {
            await busy(e.currentTarget, () => api("POST", `/servers/${s.id}/rotate-token`));
            toast("主令牌已更换，本机链接已更新", "ok");
            load();
          } catch (err) {
            fail(err);
          }
        } })));
  };
  load();
  return m;
}

function checkProxyDialog(serverId, proxy) {
  const servers = serverSelect(serverId);
  const input = h("input", { type: "text", value: proxy, placeholder: "留空检测服务器本身的出口" });
  const out = h("div", { class: "result" });
  modal("检测代理", [field("从哪台服务器检测", servers), field("代理", input), out], [
    { label: "关闭" },
    { label: "检测", class: "primary", run: async () => {
      out.replaceChildren();
      const r = await api("POST", `/servers/${servers.value}/check-proxy`, { proxy: input.value.trim() });
      out.replaceChildren(proxyResult(r));
      return false;
    } },
  ]);
}

function proxyResult(r) {
  return h("div", { class: "card pad", style: "box-shadow:none" }, kv("出口 IP", h("b", null, r.ip), "位置", [r.city, r.region, r.country].filter(Boolean).join(", "),
    "时区", r.timezone || "—", "运营商", r.org || "—", "耗时", r.latency_ms + " ms"));
}

// ---------- profiles ----------

async function loadProfileList() {
  state.profiles = await api("GET", "/profiles");
  $("#count-profiles").textContent = state.profiles.length || "";
  return state.profiles;
}

async function loadProfiles() {
  const page = $("#page-profiles");
  if (!state.profiles.length) page.replaceChildren(h("div", { class: "pgrid" }, ...[1, 2, 3].map(() => h("div", { class: "skeleton", style: "height:200px;border-radius:14px" }))));
  try {
    await Promise.all([loadProfileList(), state.servers.length ? null : api("GET", "/servers").then(s => { state.servers = s; $("#count-servers").textContent = s.length || ""; })]);
  } catch (e) {
    return fail(e);
  }
  renderProfiles();
  refreshInfos();
}

function runningOn(profileId) {
  return state.servers.filter(s => browsersOf(state.info[s.id]).some(b => b.profile?.id === profileId && isRunning(b)));
}

const profSearch = h("input", { type: "search", placeholder: "搜索名称、标签、备注、代理…", oninput: () => renderProfiles() });

function profileHeader() {
  const run = state.profiles.filter(p => runningOn(p.id).length).length;
  header(state.profiles.length ? `${state.profiles.length} 个配置${run ? ` · ${run} 个运行中` : ""}` : "",
    btn("导入", { icon: "upload", onclick: importProfiles }),
    btn("导出", { icon: "download", onclick: () => {
      const ids = [...state.selected].filter(id => state.profiles.some(p => p.id === id));
      exportProfiles(ids, ids.length === 1 ? state.profiles.find(p => p.id === ids[0]).name : "facet-profiles");
    } }),
    btn("新建配置", { icon: "plus", cls: "primary", onclick: newProfile }));
}

function renderProfiles() {
  if (state.page !== "profiles") return;
  profileHeader();
  const page = $("#page-profiles");
  const q = profSearch.value.trim().toLowerCase();
  const groups = [...new Set(state.profiles.map(p => p.group).filter(Boolean))].sort();
  if (state.group && !groups.includes(state.group)) state.group = "";
  const list = state.profiles.filter(p => {
    if (state.group && p.group !== state.group) return false;
    if (!q) return true;
    return [p.name, p.id, p.notes, p.proxy, p.group, ...(p.tags || []), p.summary?.timezone, p.summary?.user_agent].join(" ").toLowerCase().includes(q);
  });
  const focused = document.activeElement === profSearch;

  if (!state.profiles.length) {
    page.replaceChildren(h("div", { class: "card" }, h("div", { class: "empty" },
      h("div", { class: "art" }, icon("layers", "xl")),
      h("h3", null, "创建第一个指纹配置"),
      h("p", null, "指纹配置保存在本机：一套浏览器指纹（UA、屏幕、字体、WebGL……）加上代理和启动页。启动时发送到服务器，每个配置有独立的 Cookie 与登录状态，并会自动备份到本机。"),
      h("div", { class: "row" }, btn("新建配置", { icon: "plus", cls: "primary", onclick: newProfile }), btn("导入", { icon: "upload", onclick: importProfiles })))));
    return;
  }

  const toolbar = h("div", { class: "toolbar" },
    h("div", { class: "search" }, icon("search"), profSearch),
    groups.length ? h("div", { class: "filter-chips" },
      h("button", { class: state.group ? "" : "on", onclick: () => { state.group = ""; renderProfiles(); } }, "全部"),
      ...groups.map(g => h("button", { class: state.group === g ? "on" : "", onclick: () => { state.group = g; renderProfiles(); } }, g))) : null,
    h("div", { class: "grow" }),
    h("div", { class: "seg icons" },
      h("button", { class: state.view === "grid" ? "on" : "", title: "卡片", onclick: () => { state.view = "grid"; lsSet("view", "grid"); renderProfiles(); } }, icon("grid", "sm")),
      h("button", { class: state.view === "list" ? "on" : "", title: "列表", onclick: () => { state.view = "list"; lsSet("view", "list"); renderProfiles(); } }, icon("list", "sm"))));

  const body = !list.length
    ? h("div", { class: "card" }, h("div", { class: "empty" }, h("div", { class: "art" }, icon("search", "xl")), h("h3", null, "没有匹配的配置"), h("p", null, "换个关键词或分组试试。")))
    : state.view === "list" ? profileTable(list) : h("div", { class: "pgrid" + (state.selected.size ? " selecting" : "") }, ...list.map(profileCard));

  const sel = [...state.selected].filter(id => state.profiles.some(p => p.id === id));
  const bulk = sel.length ? h("div", { class: "bulkbar" },
    h("b", null, `已选 ${sel.length} 个`),
    btn("导出", { icon: "download", cls: "sm", onclick: () => exportProfiles(sel, sel.length === 1 ? state.profiles.find(p => p.id === sel[0]).name : "facet-profiles") }),
    btn("同步数据", { icon: "cloudDown", cls: "sm", onclick: async () => {
      const targets = sel.map(id => state.profiles.find(x => x.id === id)).filter(p => p?.last_launched);
      if (!targets.length) return;
      const queue = [...targets];
      const workers = Math.min(3, queue.length);
      await Promise.all(Array.from({ length: workers }, async () => {
        while (queue.length) {
          const p = queue.shift();
          await pullData(p, null);
        }
      }));
    } }),
    btn("删除", { icon: "trash", cls: "sm", onclick: () => deleteProfiles(sel) }),
    btn("取消选择", { cls: "sm", onclick: () => { state.selected.clear(); renderProfiles(); } })) : null;

  page.replaceChildren(...[toolbar, body, bulk].filter(Boolean));
  if (focused) {
    profSearch.focus();
  }
}

function toggleSel(id, on) {
  if (on) state.selected.add(id);
  else state.selected.delete(id);
  renderProfiles();
}

function profileActions(p) {
  const on = runningOn(p.id);
  return [
    on.length ? { icon: "window", label: "打开窗口", run: () => openProfileViewer(p) } : null,
    on.length ? { icon: "refresh", label: "重新启动（应用配置）", run: () => launchProfile(null, p) } : null,
    on.length ? { icon: "stop", label: "停止浏览器", run: () => serverAction(null, on[0].id, "stop", "浏览器已停止", { profile: p.id }).then(() => setTimeout(refreshInfos, 800)) } : null,
    on.length ? "-" : null,
    { icon: "edit", label: "编辑", run: () => editProfile(p.id) },
    { icon: "cloudDown", label: "同步浏览器数据到本机", run: () => pullData(p, null) },
    { icon: "copy", label: "复制为新配置", run: () => cloneProfile(p) },
    { icon: "shuffle", label: "重新生成指纹", run: () => regenerateProfile(p) },
    { icon: "download", label: "导出配置", run: () => exportProfiles([p.id], p.name) },
    p.proxy ? { icon: "shield", label: "检测代理", run: () => checkProxyDialog(p.server || state.servers[0]?.id, p.proxy) } : null,
    "-",
    { icon: "trash", label: "删除", danger: true, run: () => deleteProfiles([p.id]) },
  ];
}

function launchButton(p, small = true) {
  const on = runningOn(p.id).length > 0;
  const busyNow = syncActive(p.id);
  const b = on
    ? btn("打开", { icon: "window", cls: (small ? "sm " : "") + "primary", onclick: e => { e.stopPropagation(); openProfileViewer(p, e.currentTarget); } })
    : btn("启动", { icon: "play", cls: (small ? "sm " : "") + "primary", onclick: e => { e.stopPropagation(); launchProfile(e.currentTarget, p); } });
  b.disabled = busyNow;
  return b;
}

function profileCard(p) {
  const sm = p.summary || {};
  const on = runningOn(p.id);
  const servers = Object.fromEntries(state.servers.map(s => [s.id, s.name || s.address]));
  const st = syncOf(p.id);
  const chk = h("input", { type: "checkbox", checked: state.selected.has(p.id), onclick: e => e.stopPropagation(), onchange: e => toggleSel(p.id, e.target.checked) });
  return h("div", { class: "pcard" + (state.selected.has(p.id) ? " sel" : "") + (on.length ? " running" : ""), ondblclick: () => editProfile(p.id), onclick: e => { if (state.selected.size && !e.target.closest("button")) toggleSel(p.id, !state.selected.has(p.id)); } },
    h("div", { class: "sel-box" }, chk),
    h("div", { class: "top" }, osBadge(sm.os),
      h("div", { class: "grow" },
        h("div", { class: "title", title: p.name }, p.name || p.id),
        h("div", { class: "meta" }, on.length ? h("span", { class: "status ok" }, h("span", { class: "dot on pulse" }), " 运行中 · " + on.map(s => s.name || s.address).join(", ")) : `${OS_NAMES[sm.os] || sm.os || "—"} · ${sm.screen ? sm.screen.join("×") : "—"}`))),
    (p.group || (p.tags || []).length) ? h("div", { class: "chips" }, p.group ? h("span", { class: "chip" }, p.group) : null, ...(p.tags || []).map(t => h("span", { class: "chip accent" }, t))) : null,
    h("div", { class: "facts" },
      h("div", null, h("div", { class: "k" }, icon("shield", "sm"), "代理"), h("div", { class: "v mono", title: proxyLabel(p.proxy) }, p.proxy ? proxyLabel(p.proxy) : "直连")),
      h("div", null, h("div", { class: "k" }, icon("server", "sm"), "服务器"), h("div", { class: "v" }, servers[p.server] || (p.server ? "（已删除）" : "启动时选择"))),
      h("div", null, h("div", { class: "k" }, icon("globe", "sm"), "时区 / 语言"), h("div", { class: "v" }, `${sm.timezone || "跟随 IP"} · ${sm.locale || "—"}`)),
      h("div", null, h("div", { class: "k" }, icon("clock", "sm"), "上次启动"), h("div", { class: "v" }, ago(p.last_launched)))),
    st?.active ? h("div", { class: "progress" }, h("i", { style: `width:${st.total ? (st.done / st.total) * 100 : 5}%` })) : null,
    h("div", { class: "foot" },
      h("div", { class: "grow" }, dataState(p)),
      iconBtn("edit", "编辑", e => { e.stopPropagation(); editProfile(p.id); }),
      iconBtn("more", "更多", e => { e.stopPropagation(); menu(e.currentTarget, profileActions(p)); }),
      launchButton(p)));
}

function profileTable(list) {
  const servers = Object.fromEntries(state.servers.map(s => [s.id, s.name || s.address]));
  const all = h("input", { type: "checkbox", checked: list.every(p => state.selected.has(p.id)), onchange: e => { list.forEach(p => (e.target.checked ? state.selected.add(p.id) : state.selected.delete(p.id))); renderProfiles(); } });
  return h("div", { class: "card" }, h("table", { class: "table" },
    h("thead", null, h("tr", null, h("th", { class: "chk" }, all), h("th", null, "名称"), h("th", null, "系统"), h("th", null, "时区 / 语言"), h("th", null, "代理"), h("th", null, "服务器"), h("th", null, "浏览器数据"), h("th", null, ""))),
    h("tbody", null, ...list.map(p => {
      const sm = p.summary || {};
      const on = runningOn(p.id);
      return h("tr", { ondblclick: () => editProfile(p.id) },
        h("td", { class: "chk" }, h("input", { type: "checkbox", checked: state.selected.has(p.id), onchange: e => toggleSel(p.id, e.target.checked) })),
        h("td", null, h("div", { class: "row" }, osBadge(sm.os), h("div", { class: "grow" },
          h("div", { class: "name ellipsis" }, p.name || p.id),
          h("div", { class: "sub" }, on.length ? h("span", { class: "ok" }, "● 运行中") : "上次启动 " + ago(p.last_launched), p.group ? " · " + p.group : "")))),
        h("td", null, OS_NAMES[sm.os] || sm.os || "—", h("div", { class: "sub" }, sm.screen ? sm.screen.join("×") : "")),
        h("td", null, sm.timezone || "跟随 IP", h("div", { class: "sub" }, sm.locale || "")),
        h("td", null, p.proxy ? h("span", { class: "mono small" }, proxyLabel(p.proxy)) : h("span", { class: "muted" }, "直连")),
        h("td", null, servers[p.server] || h("span", { class: "muted" }, p.server ? "（已删除）" : "—")),
        h("td", { class: "small" }, dataState(p)),
        h("td", { class: "actions" }, launchButton(p), iconBtn("more", "更多", e => menu(e.currentTarget, profileActions(p)))));
    }))));
}

function serverSelect(selected, { allowNone = false } = {}) {
  return h("select", null,
    allowNone ? h("option", { value: "" }, "（启动时选择）") : null,
    ...state.servers.map(s => h("option", { value: s.id, selected: s.id === selected }, s.name || s.address)));
}

function needServers() {
  if (state.servers.length) return true;
  toast("请先添加一台服务器", "err");
  show("servers");
  return false;
}

function osSelect(value = "windows") {
  return h("select", null, ...Object.entries(OS_NAMES).map(([k, v]) => h("option", { value: k, selected: k === value }, v)));
}

function proxyField(input, serverSel) {
  const out = h("div", { class: "result" });
  const b = btn("检测", { icon: "shield", type: "button" });
  b.onclick = () => busy(b, async () => {
    out.replaceChildren();
    const sid = serverSel.value || state.servers[0]?.id;
    if (!sid) throw new Error("没有服务器");
    out.replaceChildren(proxyResult(await api("POST", `/servers/${sid}/check-proxy`, { proxy: input.value.trim() })));
  }).catch(e => out.replaceChildren(h("span", { class: "bad small" }, e.message)));
  return [field("代理", h("div", { class: "row" }, input, b), "http / https / socks5，可带用户名密码；留空为直连"), out];
}

function groupList() {
  return h("datalist", { id: "groups" }, ...[...new Set(state.profiles.map(p => p.group).filter(Boolean))].map(g => h("option", { value: g })));
}

async function newProfile() {
  if (!state.servers.length) {
    try {
      state.servers = await api("GET", "/servers");
    } catch {}
  }
  if (!needServers()) return;
  const name = h("input", { type: "text", placeholder: "例如：店铺 A" });
  const server = serverSelect(state.current || state.servers[0]?.id);
  const os = osSelect();
  const proxy = h("input", { type: "text", placeholder: "socks5://user:pass@1.2.3.4:1080" });
  const geoip = h("input", { type: "checkbox", checked: true });
  const locale = h("input", { type: "text", placeholder: "自动，如 en-US" });
  const group = h("input", { type: "text", list: "groups" });
  const tags = h("input", { type: "text", placeholder: "用逗号分隔" });
  const url = h("input", { type: "text", placeholder: "https://（可选）" });
  modal("新建指纹配置", [
    h("div", { class: "grid2" }, field("名称", name), field("生成用的服务器", server, "默认也在它上面启动")),
    h("div", { class: "grid2" }, field("系统", os), field("语言", locale)),
    ...proxyField(proxy, server),
    sw(geoip, "按出口 IP 匹配时区和语言", "时区、语言、地理位置与代理（或服务器）的出口 IP 一致"),
    h("div", { class: "grid2" }, field("分组", group), field("标签", tags)),
    field("启动页", url),
    groupList(),
    hint("指纹由服务器上的指纹库生成（真实设备的数据分布），保存在本机。"),
  ], [
    { label: "取消" },
    { label: "生成", class: "primary", run: async () => {
      const p = await api("POST", "/profiles/generate", {
        server: server.value, name: name.value.trim() || `${OS_NAMES[os.value]} ${new Date().toLocaleString()}`,
        url: url.value.trim(), os: os.value, proxy: proxy.value.trim(), geoip: geoip.checked, locale: locale.value.trim(),
      });
      const t = splitTags(tags.value);
      if (group.value.trim() || t.length) await api("PATCH", `/profiles/${p.id}`, { group: group.value.trim(), tags: t });
      toast("已生成 " + p.name, "ok");
      if (state.page !== "profiles") show("profiles");
      else loadProfiles();
    } },
  ]);
}

// The profile sheet: settings, fingerprint, browser data, raw JSON.
async function editProfile(id, tab = 0) {
  let p;
  try {
    p = await api("GET", `/profiles/${id}`);
  } catch (e) {
    return fail(e);
  }
  const listed = () => state.profiles.find(x => x.id === id) || p;
  const sm = listed().summary || {};
  const name = h("input", { type: "text", value: p.name });
  const group = h("input", { type: "text", value: p.group, list: "groups" });
  const tags = h("input", { type: "text", value: (p.tags || []).join(", "), placeholder: "用逗号分隔" });
  const notes = h("textarea", { rows: 3 }, p.notes || "");
  const server = serverSelect(p.server, { allowNone: true });
  const proxy = h("input", { type: "text", value: p.proxy, placeholder: "留空为直连" });
  const url = h("input", { type: "text", value: p.url, placeholder: "留空则恢复上次的标签页" });
  const raw = h("textarea", { rows: 22, class: "mono" }, JSON.stringify(p.fingerprint, null, 2));
  const proxyParts = proxyField(proxy, server);

  const head = h("div", { class: "row grow", style: "gap:12px" }, osBadge(sm.os), h("div", { class: "grow" },
    h("h2", { class: "ellipsis" }, p.name || p.id), h("div", { class: "small muted mono" }, p.id)));

  let remote = null;
  const dataTab = () => {
    const lp = listed();
    const st = syncOf(id);
    const d = lp.data;
    const srv = h("select", null, ...state.servers.map(s => h("option", { value: s.id, selected: s.id === (p.server || state.servers[0]?.id) }, s.name || s.address)));
    const pull = btn("同步到本机", { icon: "cloudDown", cls: "primary" });
    pull.onclick = () => pullData(lp, pull).then(() => sheet.rerender());
    const push = btn("恢复到服务器", { icon: "cloudUp" });
    push.onclick = () => pushData(lp, srv.value, push);
    pull.disabled = push.disabled = !!st?.active;
    if (!d) push.disabled = true;
    const status = st?.active
      ? h("div", { class: "stack", style: "gap:8px" }, h("div", { class: "row" }, h("span", { class: "spinner" }), h("b", null, st.active === "upload" ? "正在恢复到服务器…" : "正在同步到本机…"), h("span", { class: "grow" }), h("span", { class: "num muted" }, `${bytes(st.done)} / ${bytes(st.total)}`)), meter(st.total ? st.done / st.total : 0))
      : d ? h("div", { class: "row", style: "gap:14px" }, h("div", { class: "os-badge", style: "background:var(--ok-soft);color:var(--ok);width:44px;height:44px;border-radius:12px" }, icon("cloudCheck", "lg")),
        h("div", { class: "grow" }, h("b", null, "已备份到本机 · " + ago(d.time)), h("div", { class: "small muted" }, [bytes(d.size), d.files ? d.files + " 个文件" : "", "来自 " + (d.server_name || d.server)].filter(Boolean).join(" · "))))
        : h("div", { class: "row", style: "gap:14px" }, h("div", { class: "os-badge", style: "width:44px;height:44px;border-radius:12px" }, icon("cloud", "lg")),
          h("div", { class: "grow" }, h("b", null, "本机还没有备份"), h("div", { class: "small muted" }, lp.last_launched ? "点“同步到本机”立即备份；开启自动同步后会定时备份。" : "这个配置还没启动过，服务器上没有浏览器数据。")));
    const remoteBox = h("div", { class: "small muted" }, "正在读取服务器上的数据…");
    const sid = p.server || state.servers[0]?.id;
    if (sid) {
      (remote ? Promise.resolve(remote) : api("GET", `/servers/${sid}/remote-profiles`).then(r => (remote = r))).then(r => {
        const x = r.find(e => e.id === id);
        remoteBox.replaceChildren(x ? `服务器上：${bytes(x.size)} · 修改于 ${fmtTime(x.modified)}` : "服务器上：没有这个配置的数据（启动时会用本机备份自动恢复）");
      }).catch(e => remoteBox.replaceChildren("服务器上：" + e.message));
    } else remoteBox.replaceChildren();
    return [
      h("div", { class: "card pad", style: "box-shadow:none" }, status, st?.error && !st.active ? h("div", { class: "small bad", style: "margin-top:10px" }, "上次同步失败：" + zh(st.error)) : null),
      remoteBox,
      h("div", { class: "row" }, pull, h("span", { class: "grow" })),
      h("div", { class: "section-title", style: "margin-top:6px" }, h("h3", null, "恢复到服务器")),
      h("p", { class: "small muted" }, "服务器挂了或换了新实例时：选新服务器，点“恢复到服务器”。启动配置时如果目标服务器上没有数据，也会自动恢复。"),
      h("div", { class: "row" }, srv, push),
      h("div", { class: "section-title", style: "margin-top:6px" }, h("h3", null, "备份文件")),
      h("div", { class: "row" },
        btn("导出备份文件", { icon: "download", onclick: e => exportData(lp, e.currentTarget) }),
        btn("从文件导入", { icon: "upload", onclick: e => importData(lp, e.currentTarget).then(() => sheet.rerender()) }),
        h("span", { class: "grow" }),
        d ? btn("删除本机备份", { icon: "trash", cls: "ghost danger", onclick: async () => {
          if (!(await confirmBox("删除本机备份", "删除本机保存的浏览器数据备份？服务器上的数据不受影响。", "删除", true))) return;
          await api("DELETE", `/profiles/${id}/data`).catch(fail);
          await loadProfileList();
          sheet.rerender();
          onSyncChange();
        } }) : null),
      hint("备份包含 Cookie、登录状态、保存的密码、网站存储（localStorage / IndexedDB）、历史记录和打开的标签页，不含缓存。备份文件含登录凭据，请妥善保管。"),
    ];
  };

  const footer = h("footer", null,
    btn("删除", { icon: "trash", cls: "ghost danger", onclick: () => deleteProfiles([id]).then(ok => ok && sheet.close()) }),
    h("span", { class: "grow" }),
    btn("取消", { onclick: () => sheet.close() }),
    btn("保存", { icon: "check", cls: "primary", onclick: e => busy(e.currentTarget, async () => {
      let fp;
      try {
        fp = JSON.parse(raw.value);
      } catch (err) {
        sheet.select(3);
        throw new Error("指纹 JSON 格式错误：" + err.message);
      }
      Object.assign(p, {
        name: name.value.trim(), group: group.value.trim(), tags: splitTags(tags.value), notes: notes.value.trim(),
        server: server.value, proxy: proxy.value.trim(), url: url.value.trim(), fingerprint: fp,
      });
      await api("PUT", `/profiles/${id}`, p);
      toast("已保存", "ok");
      sheet.close();
      loadProfiles();
    }).catch(fail) }));

  const sheet = drawer(head, [
    { label: "常规", icon: "edit", render: () => [
      h("div", { class: "row" }, launchButton(listed(), false), h("span", { class: "grow" }), h("span", { class: "small" }, dataState(listed()))),
      field("名称", name),
      h("div", { class: "grid2" }, field("服务器", server), field("分组", group)),
      field("标签", tags),
      ...proxyParts,
      field("启动页", url),
      field("备注", notes),
      groupList(),
    ] },
    { label: "指纹", icon: "sparkle", render: () => [
      h("div", { class: "card pad", style: "box-shadow:none" }, kv(
        "系统", `${OS_NAMES[sm.os] || sm.os || "—"} · ${sm.platform || ""}`,
        "User-Agent", h("span", { class: "mono" }, sm.user_agent || "—"),
        "屏幕", sm.screen ? sm.screen.join(" × ") : "—",
        "时区 / 语言", `${sm.timezone || "跟随 IP"} / ${sm.locale || "—"}`,
        "WebGL", `${sm.webgl_vendor || ""} ${sm.webgl_renderer || ""}`.trim() || "—",
        "CPU 核数", sm.cores || "—",
        "字体", sm.fonts ? sm.fonts + " 个" : "—",
        "WebRTC IP", sm.webrtc_ip || "—")),
      h("div", { class: "row" }, btn("重新生成指纹", { icon: "shuffle", onclick: () => { sheet.close(); regenerateProfile(listed()); } }), btn("复制为新配置", { icon: "copy", onclick: () => { sheet.close(); cloneProfile(listed()); } })),
    ] },
    { label: "浏览器数据", icon: "database", render: dataTab },
    { label: "高级", icon: "terminal", render: () => [hint("直接编辑指纹 JSON。格式错误时无法保存。", "warn"), raw] },
  ], footer);
  const onSync = () => {
    if ($(".drawer .tabs button.on")?.textContent.includes("浏览器数据")) sheet.rerender();
  };
  syncListeners.add(onSync);
  sheet.closed.then(() => syncListeners.delete(onSync));
  if (tab) sheet.select(tab);
}

async function exportData(p, b) {
  if (!p.data) return toast("本机还没有备份，请先同步到本机", "err");
  try {
    const safe = (p.name || p.id).replace(/[\\/:*?"<>|]+/g, "_");
    const path = await T.dialog.save({ defaultPath: `${safe}.facet-data.tar.zst`, filters: [{ name: "Facet 浏览器数据", extensions: ["zst"] }] });
    if (!path) return;
    await busy(b, () => api("POST", `/profiles/${p.id}/data/export`, { path }));
    toast("已导出备份文件。文件含登录凭据，请妥善保管。", "ok");
  } catch (e) {
    fail(e);
  }
}

async function importData(p, b) {
  try {
    const path = await T.dialog.open({ multiple: false, filters: [{ name: "Facet 浏览器数据", extensions: ["zst"] }] });
    if (!path) return;
    await busy(b, () => api("POST", `/profiles/${p.id}/data/import`, { path: [].concat(path)[0] }));
    await loadProfileList();
    onSyncChange();
    toast("已导入为本机备份。点“恢复到服务器”把它放到服务器上。", "ok");
  } catch (e) {
    fail(e);
  }
}

async function openProfileViewer(p, b) {
  const s = runningOn(p.id)[0];
  if (!s) return launchProfile(b, p);
  try {
    await busy(b, () => api("POST", `/servers/${s.id}/viewer`, { profile: p.id }));
    toast("窗口已打开", "ok");
    updateViewerCount();
  } catch (e) {
    fail(e);
  }
}

async function launchProfile(b, p) {
  if (!state.servers.length) {
    try {
      state.servers = await api("GET", "/servers");
    } catch {}
  }
  if (!needServers()) return;
  let server = p.server && state.servers.find(s => s.id === p.server) ? p.server : null;
  if (!server && state.servers.length === 1) server = state.servers[0].id;
  if (!server) {
    const sel = serverSelect(state.current);
    const remember = h("input", { type: "checkbox", checked: true });
    server = await modal("在哪台服务器上启动", [field("服务器", sel), sw(remember, "记住选择", "以后默认在这台服务器上启动")], [
      { label: "取消" },
      { label: "启动", class: "primary", run: async () => {
        if (remember.checked) await api("PATCH", `/profiles/${p.id}`, { server: sel.value });
        return sel.value;
      } },
    ]).closed;
    if (!server) return;
  }
  state.fastPoll++;
  kickSync();
  try {
    await busy(b, () => api("POST", `/profiles/${p.id}/launch`, { server, viewer: true }));
    toast(`已在 ${state.servers.find(s => s.id === server)?.name || ""} 上启动 ${p.name}`, "ok");
    updateViewerCount();
    setTimeout(() => (state.page === "profiles" ? loadProfiles() : refreshInfos()), 1500);
  } catch (e) {
    fail(e);
  } finally {
    state.fastPoll--;
  }
}

async function cloneProfile(p) {
  try {
    await api("POST", `/profiles/${p.id}/clone`, { name: p.name + " 副本" });
    toast("已复制（新配置有独立的浏览器数据）", "ok");
    loadProfiles();
  } catch (e) {
    fail(e);
  }
}

function regenerateProfile(p) {
  if (!needServers()) return;
  const sm = p.summary || {};
  const server = serverSelect(p.server || state.servers[0]?.id);
  const os = osSelect(sm.os || "windows");
  const proxy = h("input", { type: "text", value: p.proxy });
  const geoip = h("input", { type: "checkbox", checked: true });
  const locale = h("input", { type: "text", value: "", placeholder: "自动" });
  modal("重新生成指纹 · " + p.name, [
    hint("用一套新的指纹替换当前指纹。配置 ID 不变，浏览器数据（Cookie、登录）会保留——网站会看到“同一个用户换了设备”。如需全新身份请新建配置。", "warn"),
    h("div", { class: "grid3" }, field("服务器", server), field("系统", os), field("语言", locale)),
    ...proxyField(proxy, server),
    sw(geoip, "按出口 IP 匹配时区和语言"),
  ], [
    { label: "取消" },
    { label: "重新生成", class: "primary", run: async () => {
      await api("POST", `/profiles/${p.id}/regenerate`, { server: server.value, os: os.value, proxy: proxy.value.trim(), geoip: geoip.checked, locale: locale.value.trim() });
      toast("已重新生成", "ok");
      loadProfiles();
    } },
  ]);
}

async function deleteProfiles(ids) {
  const names = ids.map(id => state.profiles.find(p => p.id === id)?.name || id);
  const what = ids.length === 1 ? `“${names[0]}”` : `${ids.length} 个配置`;
  if (!(await confirmBox("删除配置", `删除本机的${what}及其本机数据备份？服务器上的浏览器数据不会自动删除（可在服务器页“更多 → 服务器上的浏览器数据”中删除）。`, "删除", true))) return false;
  try {
    for (const id of ids) {
      await api("DELETE", `/profiles/${id}`);
      state.selected.delete(id);
    }
    toast(`已删除 ${what}`, "ok");
    loadProfiles();
    return true;
  } catch (e) {
    fail(e);
    return false;
  }
}

async function exportProfiles(ids, name) {
  try {
    const data = await api("GET", "/profiles/export?ids=" + encodeURIComponent(ids.join(",")));
    const safe = (name || "facet-profiles").replace(/[\\/:*?"<>|]+/g, "_");
    const path = await T.dialog.save({ defaultPath: safe + ".json", filters: [{ name: "JSON", extensions: ["json"] }] });
    if (!path) return;
    await invoke("write_text", { path, text: JSON.stringify(data, null, 2) });
    toast(`已导出 ${data.profiles.length} 个配置。文件包含代理密码，请妥善保管。`, "ok");
  } catch (e) {
    fail(e);
  }
}

async function importProfiles() {
  try {
    const paths = await T.dialog.open({ multiple: true, filters: [{ name: "JSON", extensions: ["json"] }] });
    if (!paths) return;
    let n = 0;
    for (const path of [].concat(paths)) {
      const text = await invoke("read_text", { path });
      let data;
      try {
        data = JSON.parse(text);
      } catch {
        throw new Error(`${path}: 不是 JSON`);
      }
      const base = path.split(/[\\/]/).pop().replace(/\.json$/i, "");
      n += (await api("POST", "/profiles/import?name=" + encodeURIComponent(base), data)).length;
    }
    toast(`已导入 ${n} 个配置`, "ok");
    if (state.page !== "profiles") show("profiles");
    else loadProfiles();
  } catch (e) {
    fail(e);
  }
}

// ---------- viewers ----------

async function updateViewerCount() {
  try {
    state.viewers = await api("GET", "/viewers");
    $("#count-viewers").textContent = state.viewers.length || "";
  } catch {}
  return state.viewers;
}

async function loadViewers() {
  const v = await updateViewerCount();
  if (state.page !== "viewers") return;
  header(v.length ? `${v.length} 个窗口` : "由本程序打开的远程浏览器窗口");
  const page = $("#page-viewers");
  if (!v.length) {
    page.replaceChildren(h("div", { class: "card" }, h("div", { class: "empty" },
      h("div", { class: "art" }, icon("window", "xl")),
      h("h3", null, "没有打开的窗口"),
      h("p", null, "在“指纹配置”里启动一个配置，或在服务器页点“打开窗口”。同一个浏览器可以同时被多个窗口连接。"),
      btn("前往指纹配置", { icon: "arrowRight", cls: "primary", onclick: () => show("profiles") }))));
    return;
  }
  page.replaceChildren(h("div", { class: "vgrid" }, ...v.map(x => {
    const name = x.profile ? state.profiles.find(p => p.id === x.profile)?.name || x.profile : "最近启动的浏览器";
    return h("div", { class: "vcard" },
      h("div", { class: "preview" }, icon("window", "xl")),
      h("div", null, h("div", { class: "t" }, h("span", { class: "dot on" }), h("span", { class: "ellipsis" }, name)),
        h("div", { class: "small muted" }, `${x.server_name || x.server} · 打开于 ${new Date(x.started).toLocaleTimeString()} · 进程 ${x.pid}`)),
      h("div", { class: "row" },
        btn("监控服务器", { icon: "activity", cls: "sm", onclick: () => { state.current = x.server; show("servers"); } }),
        h("span", { class: "grow" }),
        btn("关闭", { icon: "x", cls: "sm danger", onclick: async () => { await api("DELETE", `/viewers/${x.pid}`).catch(fail); loadViewers(); } })));
  })));
}
setInterval(() => (state.page === "viewers" ? loadViewers() : updateViewerCount()), 3000);

// ---------- settings ----------

function getPath(o, path) {
  return path.split(".").reduce((a, k) => (a == null ? a : a[k]), o);
}
function setPath(o, path, v) {
  const ks = path.split(".");
  const last = ks.pop();
  const t = ks.reduce((a, k) => (a[k] = a[k] && typeof a[k] === "object" ? a[k] : {}), o);
  t[last] = v;
}

async function loadSettings() {
  try {
    [state.settings, state.appInfo] = await Promise.all([api("GET", "/settings"), invoke("app_info")]);
  } catch (e) {
    return fail(e);
  }
  const s = state.settings;
  if (!s.app || typeof s.app !== "object") s.app = {};
  if (s.app.close_viewers_on_exit == null) s.app.close_viewers_on_exit = true;
  if (s.app.check_updates == null) s.app.check_updates = true;
  renderSettings();
}

// Inputs bound to a settings path, saved as they change.
function bound(path, kind = "checkbox") {
  const v = getPath(state.settings, path);
  const el = kind === "checkbox" ? h("input", { type: "checkbox", checked: !!v }) : h("input", { type: "text", value: v ?? "" });
  el.dataset.s = path;
  el.addEventListener("change", () => saveSettings());
  return el;
}

let saveTimer = null;
function saveSettings(now = false) {
  clearTimeout(saveTimer);
  const run = async () => {
    const s = state.settings || {};
    $$("[data-s]").forEach(el => setPath(
      s,
      el.dataset.s,
      el.type === "checkbox"
        ? el.checked
        : el.tagName === "SELECT"
          ? (el.dataset.type === "string" ? el.value : Number(el.value))
          : el.value.trim()
    ));
    if (s.controller?.enabled && (s.controller.secret || "").length < 8) {
      s.controller.secret = await invoke("new_secret");
      const el = $("[data-s='controller.secret']");
      if (el) el.value = s.controller.secret;
    }
    try {
      state.settings = await api("PUT", "/settings", s);
      toast("设置已保存", "ok");
      renderSyncCard();
      renderApiStatus();
    } catch (e) {
      fail(e);
    }
  };
  if (now) return run();
  saveTimer = setTimeout(run, 250);
}

function renderSettings() {
  if (state.page !== "settings") return;
  header("修改会自动保存");
  const s = state.settings;
  const info = state.appInfo || {};
  const theme = lsGet("theme") || "system";
  const section = (id, ic, title, sub, body, form = false) =>
    h("div", { class: "card", id: "set-" + id },
      h("div", { class: "card-head" }, h("h3", null, icon(ic, "sm"), title), sub ? h("span", { class: "sub" }, sub) : null),
      h("div", { class: "card-body" + (form ? " form" : "") }, body));

  const interval = h("select", { "data-s": "sync.interval_min", onchange: () => saveSettings() },
    ...[5, 10, 15, 30, 60, 120, 360, 720].map(m => h("option", { value: m, selected: m === (s.sync?.interval_min ?? 30) }, m < 60 ? `${m} 分钟` : `${m / 60} 小时`)));
  const gpuSel = h("select", { "data-s": "viewer.gpu", "data-type": "string", onchange: () => saveSettings() },
    ...[["auto", "自动（推荐）"], ["on", "强制 GPU 硬件加速"], ["off", "纯软件渲染（SWGL）"]]
      .map(([v, label]) => h("option", { value: v, selected: v === (s.viewer?.gpu || "auto") }, label)));
  const secret = bound("controller.secret", "text");
  secret.classList.add("mono");
  secret.autocomplete = "off";
  const listen = bound("controller.listen", "text");
  listen.placeholder = "127.0.0.1:9095";
  const dataDir = info.data_dir ? info.data_dir + (/\\/.test(info.data_dir) ? "\\data" : "/data") : "";

  const nav = h("nav", { class: "settings-nav" },
    ...[["appearance", "sun", "外观"], ["sync", "cloud", "数据同步"], ["viewer", "window", "浏览器窗口"], ["api", "terminal", "外部调用接口"], ["about", "info", "关于与更新"]]
      .map(([id, ic, t]) => h("a", { href: "#", onclick: e => { e.preventDefault(); $("#set-" + id).scrollIntoView({ behavior: "smooth" }); } }, icon(ic, "sm"), t)));

  const content = h("div", null,
    section("appearance", "sun", "外观", null, h("div", { class: "row", style: "padding:12px 0" },
      h("div", { class: "grow" }, h("b", null, "主题"), h("div", { class: "small muted" }, "跟随系统或固定浅色 / 深色")),
      h("div", { class: "seg" }, ...THEMES.map(t => h("button", { class: t === theme ? "on" : "", onclick: () => setTheme(t) }, icon(THEME_ICON[t], "sm"), THEME_NAME[t]))))),
    section("sync", "cloud", "浏览器数据同步", "Cookie、登录状态等保存在服务器上，这里把它们备份到本机", [
      sw(bound("sync.auto"), "自动同步到本机", "定时把用过的配置的浏览器数据备份到本机：服务器挂了，换一台也能接着用"),
      h("div", { class: "switch" }, h("span", { class: "txt" }, h("b", null, "同步间隔"), h("span", null, "只同步运行中或有变化的配置")), interval),
      sw(bound("sync.restore_on_launch"), "启动时自动恢复", "在没有该配置数据的服务器（如新实例）上启动时，先用本机备份恢复"),
      h("div", { class: "switch" }, h("span", { class: "txt" }, h("b", null, "备份位置"), h("span", { class: "mono" }, dataDir || "—")),
        dataDir ? btn("打开", { icon: "folder", cls: "sm", onclick: () => T.opener.revealItemInDir(dataDir).catch(() => copy(dataDir, "路径已复制")) }) : null),
    ]),
    section("viewer", "window", "浏览器窗口", null, [
      h("div", { class: "switch" }, h("span", { class: "txt" }, h("b", null, "渲染后端"), h("span", null, "自动检测硬件 GPU，或在软件驱动下回退 SWGL")), gpuSel),
      sw(bound("viewer.hidpi"), "高分屏清晰显示", "HiDPI / Retina 屏幕按实际像素渲染"),
      sw(bound("viewer.cleartype"), "ClearType 字体渲染", "仅 Windows"),
      sw(bound("viewer.audio"), "播放声音"),
      sw(bound("viewer.clipboard"), "同步剪贴板"),
      sw(bound("viewer.fullscreen"), "全屏打开"),
      sw(bound("viewer.latency"), "在窗口标题显示延迟"),
      sw(bound("app.close_viewers_on_exit"), "退出管理器时关闭它打开的窗口"),
      sw(bound("app.check_updates"), "启动时检查新版本"),
    ]),
    section("api", "terminal", "外部调用接口（HTTP API）", null, [
      h("p", { class: "small muted" }, "类似 Clash 的 external-controller：其他程序可以通过本机 HTTP 接口管理服务器、指纹配置、浏览器数据并打开窗口。也可以不打开本程序，直接运行 ", h("code", null, "facet-client core"), "。"),
      sw(bound("controller.enabled"), "启用"),
      h("div", { class: "grid2" }, field("监听地址", listen), field("密钥", h("div", { class: "row" }, secret,
        iconBtn("refresh", "生成新密钥", async () => { secret.value = await invoke("new_secret"); saveSettings(); }),
        iconBtn("copy", "复制", () => copy(secret.value))), "请求头 Authorization: Bearer 密钥")),
      h("div", { id: "api-status", class: "small", style: "padding:6px 0 4px" }),
    ], true),
    section("about", "info", "关于与更新", null, [
      kv("版本", "v" + (info.version || ""), "数据目录", h("span", { class: "mono" }, info.data_dir || "—"),
        "窗口程序", info.viewer ? h("span", { class: "mono" }, info.viewer) : h("span", { class: "bad" }, "未找到 facet-client")),
      h("div", { class: "row", style: "margin-top:14px" }, btn("检查更新", { icon: "refresh", onclick: e => busy(e.currentTarget, async () => {
        const u = await checkUpdate();
        if (!u) $("#update-status").replaceChildren(h("span", { class: "muted" }, "已是最新版本"));
      }).catch(err => ($("#update-status").textContent = "检查失败：" + (err.message || err))) }), h("span", { id: "update-status", class: "small row", style: "flex-wrap:wrap" })),
    ], true));
  $("#page-settings").replaceChildren(h("div", { class: "settings" }, nav, content));
  renderApiStatus();
  if (pendingUpdate) showUpdate(pendingUpdate);
}

async function renderApiStatus() {
  const st = $("#api-status");
  if (!st) return;
  const info = (state.appInfo = await invoke("app_info"));
  if (info.api) st.replaceChildren(h("span", { class: "status ok" }, h("span", { class: "dot on" }), "正在监听 "), h("code", null, "http://" + info.api), "  例：",
    h("code", null, `curl -H "Authorization: Bearer 密钥" http://${info.api}/profiles`));
  else if (info.api_error) st.replaceChildren(h("span", { class: "bad" }, "启动失败：" + info.api_error));
  else st.replaceChildren(h("span", { class: "muted" }, "未启用"));
}

// ---------- updates ----------

let pendingUpdate = null;

function showUpdate(u) {
  pendingUpdate = u;
  $("#version").replaceChildren(document.createTextNode("v" + u.current + " "),
    h("button", { class: "update-pill", onclick: () => { show("settings"); setTimeout(() => $("#set-about")?.scrollIntoView({ behavior: "smooth" }), 80); } }, icon("sparkle", "sm"), "v" + u.version));
  const out = $("#update-status");
  if (!out) return;
  const parts = [h("span", { class: "chip ok" }, `新版本 v${u.version}`)];
  if (u.installable) parts.push(btn("下载并安装", { icon: "download", cls: "sm primary", onclick: e => installUpdate(e.currentTarget) }));
  else parts.push(btn("前往下载", { icon: "external", cls: "sm", onclick: () => T.opener.openUrl(`https://github.com/aidever/facet/releases/tag/v${u.version}`) }));
  if (u.notes) parts.push(h("pre", { class: "notes" }, u.notes));
  out.replaceChildren(...parts);
}

async function checkUpdate() {
  const u = await invoke("check_update");
  if (u) showUpdate(u);
  return u;
}

async function installUpdate(b) {
  if (!(await confirmBox("安装新版本", "下载并安装新版本？管理器会重新启动，打开的浏览器窗口会关闭（服务器上的浏览器不受影响）。", "安装"))) return;
  busy(b, () => invoke("install_update")).catch(fail);
}

// At start: "updated to" notice, then a quiet check for a newer version.
async function startupUpdates() {
  const info = await invoke("app_info");
  const s = await api("GET", "/settings");
  if (!s.app || typeof s.app !== "object") s.app = {};
  if (s.app.last_version !== info.version) {
    if (s.app.last_version) toast(`已更新到 v${info.version}`, "ok");
    s.app.last_version = info.version;
    await api("PUT", "/settings", s);
  }
  if (s.app.check_updates !== false) await checkUpdate().catch(() => {});
}

// ---------- start ----------

hydrateIcons();
(async () => {
  try {
    const [info, settings] = await Promise.all([invoke("app_info"), api("GET", "/settings")]);
    state.appInfo = info;
    state.settings = settings;
    $("#version").textContent = "v" + info.version;
    if (settings.app?.theme) applyTheme(settings.app.theme);
  } catch {}
  try {
    state.servers = await api("GET", "/servers");
    $("#count-servers").textContent = state.servers.length || "";
  } catch {}
  show(state.servers.length ? "profiles" : "servers");
  updateViewerCount();
  pollSync();
  setTimeout(() => startupUpdates().catch(() => {}), 1500);
})();
