// Facet Manager UI. Everything goes through one Tauri command, `api`, which
// is the same API as the local HTTP API (facet_sdk::controller).
"use strict";

const T = window.__TAURI__;
const invoke = T.core.invoke;

async function api(method, url, body) {
  try {
    return await invoke("api", { method, url, body: body ?? null });
  } catch (e) {
    const err = new Error((e && e.error) || String(e));
    err.kind = e && e.kind;
    throw err;
  }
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
  for (const kid of kids.flat()) {
    if (kid == null || kid === false) continue;
    el.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
  }
  return el;
}

// A two-column key/value grid: kv("键", value, "键", value, ...).
function kv(...items) {
  return h("div", { class: "kv" }, ...items.map(x => (x instanceof Node ? x : h("span", null, x ?? "—"))));
}

function toast(msg, kind = "") {
  const t = h("div", { class: "toast " + kind }, msg);
  $("#toasts").append(t);
  setTimeout(() => t.remove(), kind === "err" ? 7000 : 3500);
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

// A running profile (from the server) for display.
const profName = r => (!r ? "" : r.id === "default" ? "服务器默认指纹" : r.name || r.id);
// The browsers of a server's info/stats (older servers: just "browser").
const browsersOf = i => i?.browsers || (i?.browser ? [i.browser] : []);
const isRunning = b => b && b.state !== "stopped";
function browsersLabel(i) {
  const run = browsersOf(i).filter(isRunning);
  if (run.length === 0) return "浏览器已停止";
  if (run.length === 1) return profName(run[0].profile);
  return `${run.length} 个浏览器运行中`;
}

const OS_NAMES = { windows: "Windows", macos: "macOS", linux: "Linux" };

// A proxy for display: scheme://host:port, no password.
function proxyLabel(p) {
  if (!p) return "";
  const m = /^(?:(\w+):\/\/)?(?:[^@/]*@)?([^/?#]+)/.exec(p.trim());
  return m ? (m[1] ? m[1] + "://" : "") + m[2] : p;
}

function meter(fraction) {
  const f = Math.max(0, Math.min(1, fraction || 0));
  return h("div", { class: "meter" }, h("i", { class: f > 0.9 ? "full" : f > 0.7 ? "hot" : "", style: `width:${(f * 100).toFixed(1)}%` }));
}

async function busy(btn, fn) {
  const label = btn.innerHTML;
  btn.disabled = true;
  btn.innerHTML = '<span class="spinner"></span> ' + label;
  try {
    return await fn();
  } finally {
    btn.disabled = false;
    btn.innerHTML = label;
  }
}

// ---------- modal and menu ----------

function modal(title, body, buttons = [], { wide = false } = {}) {
  const root = $("#modal-root");
  let done;
  const closed = new Promise(r => (done = r));
  const close = v => {
    back.remove();
    document.removeEventListener("keydown", onKey);
    done(v);
  };
  const onKey = e => e.key === "Escape" && close();
  const footer = h("footer", null, ...buttons.map(b => {
    const btn = h("button", { class: "btn " + (b.class || "") }, b.label);
    btn.onclick = async () => {
      if (!b.run) return close(b.value);
      try {
        const v = await busy(btn, () => b.run(close));
        if (v !== false) close(v);
      } catch (e) {
        fail(e);
      }
    };
    return btn;
  }));
  const box = h("div", { class: "modal" + (wide ? " wide" : "") },
    h("header", null, title, h("button", { class: "x", onclick: () => close() }, "×")),
    h("div", { class: "body" }, body),
    buttons.length ? footer : null);
  const back = h("div", { class: "backdrop" }, box);
  back.addEventListener("mousedown", e => e.target === back && close());
  document.addEventListener("keydown", onKey);
  root.append(back);
  const first = $("input:not([type=checkbox]), textarea", box);
  if (first) setTimeout(() => first.focus(), 30);
  return { close, closed, box };
}

function confirmBox(title, text, okLabel = "确定", danger = false) {
  return modal(title, h("div", null, text), [
    { label: "取消" },
    { label: okLabel, class: danger ? "primary danger-fill" : "primary", value: true },
  ]).closed.then(v => v === true);
}

function menu(anchor, items) {
  $$(".menu").forEach(m => m.remove());
  const m = h("div", { class: "menu" }, ...items.filter(Boolean).map(it =>
    h("button", { class: it.danger ? "danger" : "", onclick: () => { m.remove(); it.run(); } }, it.label)));
  document.body.append(m);
  const r = anchor.getBoundingClientRect();
  const mw = m.offsetWidth, mh = m.offsetHeight;
  m.style.left = Math.min(r.right - mw, innerWidth - mw - 8) + "px";
  m.style.top = (r.bottom + 4 + mh > innerHeight ? r.top - mh - 4 : r.bottom + 4) + "px";
  setTimeout(() => document.addEventListener("mousedown", function off(e) {
    if (!m.contains(e.target)) {
      m.remove();
      document.removeEventListener("mousedown", off);
    }
  }), 0);
}

function field(label, input, extra) {
  return h("label", null, label, input, extra);
}

// ---------- state ----------

const state = {
  page: "servers",
  servers: [],
  info: {}, // server id -> ServerInfo or {error}
  current: null, // selected server id
  samples: [],
  stats: null,
  profiles: [],
  selected: new Set(),
  settings: null,
};

// ---------- navigation ----------

function show(page) {
  state.page = page;
  $$("#nav button").forEach(b => b.classList.toggle("active", b.dataset.page === page));
  $$(".page").forEach(p => p.classList.toggle("active", p.id === "page-" + page));
  if (page === "servers") loadServers();
  if (page === "profiles") loadProfiles();
  if (page === "viewers") loadViewers();
  if (page === "settings") loadSettings();
}
$$("#nav button").forEach(b => (b.onclick = () => show(b.dataset.page)));

// ---------- servers ----------

async function loadServers() {
  try {
    state.servers = await api("GET", "/servers");
  } catch (e) {
    return fail(e);
  }
  if (!state.servers.find(s => s.id === state.current)) state.current = state.servers[0]?.id || null;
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
  return i.browser?.state === "running" ? "dot on" : "dot mid";
}

function renderServerList() {
  const list = $("#server-list");
  list.replaceChildren();
  for (const s of state.servers) {
    const i = state.info[s.id];
    const sub = !i ? "连接中…" : i.error ? "无法连接" : `v${i.version} · ${browsersLabel(i)}`;
    const card = h("div", { class: "card" + (s.id === state.current ? " active" : ""), onclick: () => selectServer(s.id) },
      h("div", { class: "title" }, h("span", { class: serverDot(s.id) }), s.name || s.address),
      h("div", { class: "sub" }, s.address),
      h("div", { class: "sub" }, sub));
    list.append(card);
  }
  if (!state.servers.length) list.append(h("div", { class: "muted small" }, "还没有服务器。"));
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

function stopPoll() {
  clearInterval(pollTimer);
  pollTimer = null;
}

async function renderServerDetail() {
  stopPoll();
  const pane = $("#server-detail");
  const s = state.servers.find(x => x.id === state.current);
  if (!s) {
    pane.replaceChildren(h("div", { class: "empty" },
      h("h3", null, "添加一台服务器"),
      h("p", null, "在服务器上运行 ", h("code", null, "facet-server link"), "（Docker：", h("code", null, "docker exec facet facet-entrypoint link"), "）", h("br"), "复制输出的 facet:// 链接，然后添加。"),
      h("button", { class: "btn primary", onclick: addServer }, "＋ 添加服务器")));
    return;
  }
  const id = s.id;
  pane.replaceChildren(h("div", { class: "muted" }, h("span", { class: "spinner" }), " 正在连接 ", s.address, " …"));
  try {
    const [info, hist] = await Promise.all([api("GET", `/servers/${id}/info`), api("GET", `/servers/${id}/history?since=0`)]);
    if (state.current !== id) return;
    state.info[id] = info;
    state.samples = hist;
  } catch (e) {
    if (state.current !== id) return;
    state.info[id] = { error: e.message };
    renderServerList();
    pane.replaceChildren(
      detailHead(s, null),
      h("div", { class: "panel" }, h("h3", { class: "bad" }, "无法连接"), h("div", { class: "small" }, e.message),
        h("p", { class: "small muted" }, "检查服务器是否运行、端口是否放行；服务器需要 2.0.0 或更新版本。"),
        h("button", { class: "btn", onclick: renderServerDetail }, "重试")));
    return;
  }
  renderServerList();
  const info = state.info[id];
  const tiles = h("div", { class: "tiles" });
  const charts = h("div", { class: "charts" },
    chartBox("CPU", "cpu-chart", [["整机", "--c1"], ["浏览器", "--c2"]]),
    chartBox("内存", "mem-chart", [["整机", "--c1"], ["浏览器", "--c2"]]),
    chartBox("网络", "net-chart", [["下行", "--c1"], ["上行", "--c2"]]),
    chartBox("延迟", "rtt-chart", [["往返", "--c1"]]));
  const host = h("div", { class: "panel" }, h("h3", null, "主机"), kv(
    "主机名", info.hostname, "系统", `${info.os} (${info.kernel})`, "CPU", `${info.cpu_model} × ${info.cores}`,
    "服务端", `v${info.version}（运行 ${duration(info.server_uptime)}）`, "指纹生成", info.generator ? "可用" : "不可用（服务器未安装生成器）"));
  const bpanel = h("div", { class: "panel" });
  renderBrowsers(bpanel, s, info);
  pane.replaceChildren(detailHead(s, info), tiles, bpanel, charts, host);
  state.stats = null;
  const tick = async () => {
    if (polling || state.current !== id || state.page !== "servers") return;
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
      tiles.replaceChildren(h("div", { class: "tile" }, h("div", { class: "k bad" }, "连接中断"), h("div", { class: "s" }, e.message)));
    } finally {
      polling = false;
    }
  };
  tick();
  pollTimer = setInterval(tick, 1000);
}

function chartBox(title, id, legend) {
  return h("div", { class: "chart" },
    h("div", { class: "head" }, h("span", null, title, h("span", { class: "muted", id: id + "-now" }, "")),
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
window.addEventListener("resize", () => state.page === "servers" && drawCharts());

function tile(k, v, s, frac) {
  return h("div", { class: "tile" }, h("div", { class: "k" }, k), h("div", { class: "v", title: v }, v), s != null ? h("div", { class: "s", title: s }, s) : null, frac != null ? meter(frac) : null);
}

function fmtMs(ms) {
  return ms >= 1000 ? (ms / 1000).toFixed(1) + " s" : Math.round(ms) + " ms";
}

const STATE_NAMES = { running: "运行中", starting: "启动中", stopped: "已停止" };

// The server's browsers: one per launched profile.
function renderBrowsers(box, s, info) {
  const list = browsersOf(info);
  const max = info?.max_browsers;
  const act = (what, b, msg) => e => serverAction(e.currentTarget, s.id, what, msg, { profile: b.profile?.id });
  const rows = list.map(b => h("tr", null,
    h("td", null, h("div", { class: "name" }, profName(b.profile)), h("div", { class: "sub mono" }, b.profile?.id || "")),
    h("td", null, h("span", { class: isRunning(b) ? "running" : "muted" }, (isRunning(b) ? "● " : "") + (STATE_NAMES[b.state] || b.state)),
      h("div", { class: "sub" }, b.uptime != null ? "已运行 " + duration(b.uptime) : "")),
    h("td", null, b.cpu != null ? pct(b.cpu) : "—", h("div", { class: "sub" }, b.rss ? bytes(b.rss) : "")),
    h("td", null, String(b.viewers ?? "—"), h("div", { class: "sub" }, b.screen ? b.screen.join("×") : "")),
    h("td", { class: "actions" },
      h("button", { class: "btn small primary", onclick: e => busy(e.currentTarget, () => api("POST", `/servers/${s.id}/viewer`, { profile: b.profile?.id })).then(() => { toast("窗口已打开"); updateViewerCount(); }).catch(fail) }, "打开窗口"), " ",
      isRunning(b)
        ? h("button", { class: "btn small", onclick: act("stop", b, "浏览器已停止") }, "停止")
        : h("button", { class: "btn small", onclick: act("start", b, "浏览器正在启动") }, "启动"), " ",
      h("button", { class: "btn small", onclick: e => menu(e.currentTarget, [
        { label: "重启", run: () => serverAction(null, s.id, "restart", "浏览器正在重启", { profile: b.profile?.id }) },
        { label: "打开网址", run: () => openUrl(s.id, b.profile?.id) },
        { label: "分享这个浏览器", run: () => tokensDialog(s, b.profile?.id) },
        { label: "关闭并移出列表", danger: true, run: () => serverAction(null, s.id, "close", "浏览器已关闭", { profile: b.profile?.id }) },
      ]) }, "⋯"))));
  box.replaceChildren(
    h("h3", null, "浏览器", h("span", { class: "muted small" }, max ? `  ${list.filter(isRunning).length} / ${max} 个运行中` : "")),
    list.length
      ? h("div", { class: "table-wrap flat" }, h("table", null,
        h("thead", null, h("tr", null, h("th", null, "配置"), h("th", null, "状态"), h("th", null, "CPU / 内存"), h("th", null, "窗口"), h("th", null, ""))),
        h("tbody", null, ...rows)))
      : h("div", { class: "muted small" }, "没有浏览器。在“指纹配置”里启动一个配置。"),
    h("div", { class: "hint" }, "每个启动的配置在服务器上有自己的浏览器，可以同时运行；在“指纹配置”里启动另一个配置不会关闭这里的浏览器。"));
}

function renderTiles(box, st, info) {
  const b = st.browser || {};
  const all = browsersOf(st.browsers ? st : info);
  const run = all.filter(isRunning);
  const stateName = run.length > 1 ? `${run.length} 个运行中` : STATE_NAMES[b.state] || b.state || "—";
  box.replaceChildren(
    tile("CPU", pct(st.cpu), `浏览器 ${pct(st.browser_cpu)} · ${st.cores} 核 · 负载 ${(st.load || []).map(x => x.toFixed(2)).join(" ")}`, st.cpu / 100),
    tile("内存", bytes(st.mem_used), `共 ${bytes(st.mem_total)} · 浏览器 ${bytes(st.browser_rss)}`, st.mem_used / st.mem_total),
    tile("磁盘", bytes(st.disk_used), `共 ${bytes(st.disk_total)}`, st.disk_used / st.disk_total),
    tile("网络", "↓ " + rate(st.net_rx), "↑ " + rate(st.net_tx)),
    tile("延迟", st.rtt_ms != null ? fmtMs(st.rtt_ms) : "—", "本机到服务器的往返时间", st.rtt_ms != null ? Math.min(st.rtt_ms / 300, 1) : null),
    tile("浏览器", stateName, run.length > 1 ? run.map(x => profName(x.profile)).join("、") : `${profName(b.profile)} · 已运行 ${duration(b.uptime)}`),
    tile("连接的窗口", String(all.reduce((n, x) => n + (x.viewers || 0), 0)), `回放 ${bytes(all.reduce((n, x) => n + (x.log_bytes || 0), 0))}`),
  );
}

function detailHead(s, info) {
  return h("div", { class: "detail-head" },
    h("div", { class: "grow" }, h("h2", null, s.name || s.address), h("div", { class: "sub" }, s.address, s.notes ? " · " + s.notes : "")),
    h("div", { class: "actions-row" },
      h("button", { class: "btn primary", onclick: e => busy(e.currentTarget, () => api("POST", `/servers/${s.id}/viewer`).then(() => { toast("窗口已打开"); updateViewerCount(); })).catch(fail) }, "打开窗口"),
      info && !info.error ? [
        h("button", { class: "btn", onclick: () => tokensDialog(s) }, "分享与令牌"),
        h("button", { class: "btn", onclick: () => showLogs(s) }, "日志"),
      ] : null,
      h("button", { class: "btn", onclick: e => menu(e.currentTarget, [
        info && !info.error && { label: "服务器上的浏览器数据", run: () => remoteProfiles(s) },
        info && !info.error && { label: "检测代理", run: () => checkProxyDialog(s.id, "") },
        { label: "编辑", run: () => editServer(s) },
        { label: "删除", danger: true, run: () => removeServer(s) },
      ]) }, "⋯")));
}

async function serverAction(btn, id, what, msg, body) {
  try {
    const run = () => api("POST", `/servers/${id}/${what}`, body);
    await (btn ? busy(btn, run) : run());
    toast(msg);
    setTimeout(() => state.current === id && renderServerDetail(), 600);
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
    h("div", { class: "hint" }, "在服务器上运行 ", h("code", null, "facet-server link"), " 或 ", h("code", null, "docker exec facet facet-entrypoint link"), " 获取链接。链接包含访问令牌，请勿外传。"),
  ], [
    { label: "取消" },
    { label: "添加", class: "primary", run: async () => {
      const s = await api("POST", "/servers", { name: name.value.trim(), link: link.value.trim() });
      state.current = s.id;
      state.samples = [];
      toast("已添加 " + (s.name || s.address), "ok");
      loadServers();
    } },
  ]);
}

function editServer(s) {
  const name = h("input", { type: "text", value: s.name });
  const notes = h("input", { type: "text", value: s.notes || "" });
  const link = h("textarea", { rows: 3, class: "mono", placeholder: "留空则不修改" });
  modal("编辑服务器", [field("名称", name), field("备注", notes), field("新的连接链接（服务器重装或令牌更换后）", link)], [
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
      toast("已打开");
    } },
  ]);
}

function showLogs(s) {
  const box = h("div", { class: "logbox" });
  const follow = h("input", { type: "checkbox", checked: true });
  let timer;
  const load = async () => {
    try {
      const r = await api("GET", `/servers/${s.id}/logs?n=1000`);
      const atEnd = box.scrollTop + box.clientHeight >= box.scrollHeight - 20;
      box.replaceChildren(...r.map(([t, line]) => h("div", null, h("span", { class: "t" }, new Date(t).toLocaleTimeString() + " "), line)));
      if (follow.checked && atEnd) box.scrollTop = box.scrollHeight;
    } catch (e) {
      box.textContent = e.message;
    }
  };
  const m = modal("日志 · " + (s.name || s.address), [box, h("label", { class: "check" }, follow, "自动刷新")], [
    { label: "复制", run: async () => { await navigator.clipboard.writeText(box.innerText); toast("已复制"); return false; } },
    { label: "关闭" },
  ], { wide: true });
  load().then(() => (box.scrollTop = box.scrollHeight));
  timer = setInterval(() => follow.checked && load(), 2000);
  m.closed.then(() => clearInterval(timer));
}

async function remoteProfiles(s) {
  const body = h("div", null, h("span", { class: "spinner" }));
  const m = modal("服务器上的浏览器数据 · " + (s.name || s.address), body, [{ label: "关闭" }], { wide: true });
  const names = Object.fromEntries(state.profiles.map(p => [p.id, p.name]));
  const load = async () => {
    let list;
    try {
      [list] = await Promise.all([api("GET", `/servers/${s.id}/remote-profiles`), state.profiles.length ? null : loadProfileList()]);
    } catch (e) {
      return body.replaceChildren(h("div", { class: "bad" }, e.message));
    }
    Object.assign(names, Object.fromEntries(state.profiles.map(p => [p.id, p.name])));
    body.replaceChildren(
      h("p", { class: "muted small" }, "每个指纹配置在服务器上有自己的浏览器数据（Cookie、登录状态、缓存）。删除后再次启动该配置会从空白开始。"),
      h("div", { class: "table-wrap" }, h("table", null,
        h("thead", null, h("tr", null, h("th", null, "配置"), h("th", null, "大小"), h("th", null, "修改时间"), h("th", null, ""))),
        h("tbody", null, ...list.map(p => h("tr", null,
          h("td", null, h("div", { class: "name" }, p.id === "default" ? "默认（服务器自带指纹）" : names[p.id] || "（本机没有此配置）"), h("div", { class: "sub mono" }, p.id)),
          h("td", null, bytes(p.size)),
          h("td", null, p.modified ? new Date(p.modified).toLocaleString() : "—"),
          h("td", { class: "actions" }, browsersOf(state.info[s.id]).some(b => b.profile?.id === p.id) ? h("span", { class: "running" }, "● 有浏览器") :
            p.id === "default" ? null :
              h("button", { class: "btn small danger", onclick: async e => {
                if (!(await confirmBox("删除浏览器数据", `删除服务器上“${names[p.id] || p.id}”的浏览器数据（${bytes(p.size)}）？`, "删除", true))) return;
                try {
                  await busy(e.currentTarget, () => api("DELETE", `/servers/${s.id}/remote-profiles/${p.id}`));
                  load();
                } catch (err) {
                  fail(err);
                }
              } }, "删除"))))))));
  };
  load();
  return m;
}

const ACCESS_NAMES = { admin: "完全控制", use: "可操作", view: "只读" };

async function copy(text, msg = "已复制") {
  await navigator.clipboard.writeText(text);
  toast(msg);
}

// Tokens: share a browser (operate or watch only), revoke, rotate the main one.
function tokensDialog(s, profile) {
  const body = h("div", null, h("span", { class: "spinner" }));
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
    // Create
    const name = h("input", { type: "text", placeholder: "例如：小王" });
    const access = h("select", null, h("option", { value: "use" }, "可操作（看和用）"), h("option", { value: "view" }, "只读（只能看）"));
    const ids = [...new Set([...browsersOf(state.info[s.id]).map(b => b.profile?.id), profile].filter(Boolean))];
    const prof = h("select", null, h("option", { value: "" }, "所有浏览器（打开最近启动的）"),
      ...ids.map(id => h("option", { value: id, selected: id === profile }, names(id))));
    const out = h("div");
    const create = h("button", { class: "btn primary", onclick: e => busy(e.currentTarget, async () => {
      const t = await api("POST", `/servers/${s.id}/tokens`, { name: name.value.trim(), access: access.value, profile: prof.value || null });
      out.replaceChildren(h("div", { class: "result" },
        h("div", { class: "small" }, "新链接（", ACCESS_NAMES[t.access], "）：发给对方，对方在客户端里打开即可。随时可以撤销。"),
        h("textarea", { class: "mono", rows: 3, readonly: true }, t.link),
        h("button", { class: "btn small", onclick: () => copy(t.link, "链接已复制") }, "复制链接")));
      await load();
    }).catch(fail) }, "生成链接");
    body.replaceChildren(
      h("h3", null, "分享"),
      h("div", { class: "row wrap" }, field("备注名", name), field("权限", access), field("浏览器", prof), create),
      out,
      h("h3", null, "已分享的链接"),
      shared.length
        ? h("div", { class: "table-wrap flat" }, h("table", null,
          h("thead", null, h("tr", null, h("th", null, "名称"), h("th", null, "权限"), h("th", null, "浏览器"), h("th", null, "创建"), h("th", null, ""))),
          h("tbody", null, ...shared.map(t => h("tr", null,
            h("td", null, h("div", { class: "name" }, t.name || "—"), h("div", { class: "sub mono" }, t.id)),
            h("td", null, ACCESS_NAMES[t.access] || t.access),
            h("td", null, t.profile ? names(t.profile) : "所有"),
            h("td", { class: "small" }, t.created ? ago(t.created) : "—"),
            h("td", { class: "actions" },
              h("button", { class: "btn small", onclick: () => copy(t.link, "链接已复制") }, "复制链接"), " ",
              h("button", { class: "btn small danger", onclick: async e => {
                if (!(await confirmBox("撤销链接", `撤销“${t.name || t.id}”的链接？正在用它的窗口会立即断开。`, "撤销", true))) return;
                try {
                  await busy(e.currentTarget, () => api("DELETE", `/servers/${s.id}/tokens/${t.id}`));
                  toast("已撤销");
                  load();
                } catch (err) {
                  fail(err);
                }
              } }, "撤销")))))))
        : h("div", { class: "muted small" }, "还没有分享过。"),
      h("h3", null, "主令牌"),
      h("p", { class: "small muted" }, "本机保存的服务器链接用的是主令牌，可以管理服务器。怀疑泄露时更换：旧链接立即失效，本机的链接会自动更新，已分享的链接不受影响。"),
      main?.fixed
        ? h("div", { class: "small bad" }, "主令牌由服务器的启动参数（--token / FACET_TOKEN）指定，只能在服务器上修改。")
        : h("button", { class: "btn danger", onclick: async e => {
          if (!(await confirmBox("更换主令牌", "生成新的主令牌？旧的主链接立即失效，其他电脑上用旧链接的管理器和窗口都会断开，需要重新添加。", "更换", true))) return;
          try {
            await busy(e.currentTarget, () => api("POST", `/servers/${s.id}/rotate-token`));
            toast("主令牌已更换，本机链接已更新", "ok");
            load();
          } catch (err) {
            fail(err);
          }
        } }, "更换主令牌"));
  };
  load();
  return m;
}

function checkProxyDialog(serverId, proxy) {
  const servers = h("select", null, ...state.servers.map(s => h("option", { value: s.id, selected: s.id === serverId }, s.name || s.address)));
  const input = h("input", { type: "text", value: proxy, placeholder: "留空检测服务器本身的出口" });
  const out = h("div", { class: "result" });
  modal("检测代理", [
    field("从哪台服务器检测", servers),
    field("代理", input),
    out,
  ], [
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
  return kv( "出口 IP", h("b", null, r.ip), "位置", [r.city, r.region, r.country].filter(Boolean).join(", "),
    "时区", r.timezone || "—", "运营商", r.org || "—", "耗时", r.latency_ms + " ms");
}

$("#add-server").onclick = addServer;

// ---------- profiles ----------

async function loadProfileList() {
  state.profiles = await api("GET", "/profiles");
  return state.profiles;
}

async function loadProfiles() {
  try {
    await Promise.all([loadProfileList(), state.servers.length ? null : api("GET", "/servers").then(s => (state.servers = s))]);
  } catch (e) {
    return fail(e);
  }
  renderProfiles();
  refreshInfos();
}

function runningOn(profileId) {
  return state.servers.filter(s => browsersOf(state.info[s.id]).some(b => b.profile?.id === profileId && isRunning(b)));
}

function renderProfiles() {
  const q = $("#profile-search").value.trim().toLowerCase();
  const group = $("#profile-group").value;
  const groups = [...new Set(state.profiles.map(p => p.group).filter(Boolean))].sort();
  const gsel = $("#profile-group");
  gsel.replaceChildren(h("option", { value: "" }, "全部分组"), ...groups.map(g => h("option", { value: g, selected: g === group }, g)));
  const list = state.profiles.filter(p => {
    if (group && p.group !== group) return false;
    if (!q) return true;
    return [p.name, p.id, p.notes, p.proxy, p.group, ...(p.tags || []), p.summary?.timezone, p.summary?.user_agent].join(" ").toLowerCase().includes(q);
  });
  const servers = Object.fromEntries(state.servers.map(s => [s.id, s.name || s.address]));
  const tbody = $("#profile-table tbody");
  tbody.replaceChildren(...list.map(p => {
    const sm = p.summary || {};
    const on = runningOn(p.id);
    const chk = h("input", { type: "checkbox", checked: state.selected.has(p.id), onchange: e => (e.target.checked ? state.selected.add(p.id) : state.selected.delete(p.id)) });
    return h("tr", { ondblclick: () => editProfile(p.id) },
      h("td", { class: "chk" }, chk),
      h("td", null,
        h("div", { class: "name" }, p.name || p.id),
        h("div", null, p.group ? h("span", { class: "tag group" }, p.group) : null, ...(p.tags || []).map(t => h("span", { class: "tag" }, t))),
        on.length ? h("div", { class: "running" }, "● 运行中 · " + on.map(s => s.name || s.address).join(", ")) : null),
      h("td", null, h("div", null, OS_NAMES[sm.os] || sm.os || "—"), h("div", { class: "sub" }, sm.screen ? sm.screen.join("×") : "")),
      h("td", null, h("div", null, sm.timezone || "跟随 IP"), h("div", { class: "sub" }, sm.locale || "")),
      h("td", null, p.proxy ? h("span", { class: "mono small", title: proxyLabel(p.proxy) }, proxyLabel(p.proxy)) : h("span", { class: "muted" }, "直连")),
      h("td", null, servers[p.server] || h("span", { class: "muted" }, p.server ? "（已删除）" : "—")),
      h("td", { class: "small" }, ago(p.last_launched)),
      h("td", { class: "actions" },
        h("button", { class: "btn small primary", onclick: e => launchProfile(e.currentTarget, p) }, "启动"), " ",
        h("button", { class: "btn small", onclick: () => editProfile(p.id) }, "编辑"), " ",
        h("button", { class: "btn small", onclick: e => menu(e.currentTarget, [
          { label: "复制为新配置", run: () => cloneProfile(p) },
          { label: "重新生成指纹", run: () => regenerateProfile(p) },
          { label: "导出", run: () => exportProfiles([p.id], p.name) },
          p.proxy && { label: "检测代理", run: () => checkProxyDialog(p.server || state.servers[0]?.id, p.proxy) },
          { label: "删除", danger: true, run: () => deleteProfile(p) },
        ]) }, "⋯")));
  }));
  const empty = $("#profile-empty");
  empty.hidden = list.length > 0;
  if (!list.length) {
    empty.replaceChildren(state.profiles.length ? h("div", null, "没有匹配的配置。") : h("div", null,
      h("h3", null, "还没有指纹配置"),
      h("p", null, "指纹配置保存在本机：一套浏览器指纹（UA、屏幕、字体、WebGL……）加上代理和启动页。", h("br"), "启动时发送到服务器，服务器上的浏览器以这个身份重新启动，每个配置有独立的 Cookie 与登录状态。"),
      h("button", { class: "btn primary", onclick: newProfile }, "＋ 新建指纹")));
  }
  $("#profile-all").checked = list.length > 0 && list.every(p => state.selected.has(p.id));
}

$("#profile-search").oninput = renderProfiles;
$("#profile-group").onchange = renderProfiles;
$("#profile-all").onchange = e => {
  const rows = $$("#profile-table tbody input[type=checkbox]");
  const q = $("#profile-search").value.trim(), g = $("#profile-group").value;
  if (!q && !g) state.profiles.forEach(p => (e.target.checked ? state.selected.add(p.id) : state.selected.delete(p.id)));
  rows.forEach(r => {
    r.checked = e.target.checked;
    r.dispatchEvent(new Event("change"));
  });
};

function serverSelect(selected, { allowNone = false } = {}) {
  return h("select", null,
    allowNone ? h("option", { value: "" }, "（启动时选择）") : null,
    ...state.servers.map(s => h("option", { value: s.id, selected: s.id === selected }, s.name || s.address)));
}

function needServers() {
  if (state.servers.length) return true;
  toast("请先在“服务器”页添加一台服务器", "err");
  show("servers");
setTimeout(() => startupUpdates().catch(() => {}), 1500);
  return false;
}

function osSelect(value = "windows") {
  return h("select", null, ...Object.entries(OS_NAMES).map(([k, v]) => h("option", { value: k, selected: k === value }, v)));
}

function proxyField(input, serverSel) {
  const out = h("div", { class: "result" });
  const btn = h("button", { class: "btn small", type: "button" }, "检测");
  btn.onclick = () => busy(btn, async () => {
    out.replaceChildren();
    const sid = serverSel.value || state.servers[0]?.id;
    if (!sid) throw new Error("没有服务器");
    out.replaceChildren(proxyResult(await api("POST", `/servers/${sid}/check-proxy`, { proxy: input.value.trim() })));
  }).catch(e => out.replaceChildren(h("span", { class: "bad" }, e.message)));
  return [h("label", null, "代理（http / https / socks5，可带用户名密码；留空为直连）", h("span", { class: "row" }, input, btn)), out];
}

function newProfile() {
  if (!needServers()) return;
  const name = h("input", { type: "text", placeholder: "例如：店铺 A" });
  const server = serverSelect(state.current || state.servers[0]?.id);
  const os = osSelect();
  const proxy = h("input", { type: "text", placeholder: "http://user:pass@1.2.3.4:8080" });
  const geoip = h("input", { type: "checkbox", checked: true });
  const locale = h("input", { type: "text", placeholder: "自动，如 en-US" });
  const group = h("input", { type: "text", list: "groups" });
  const tags = h("input", { type: "text", placeholder: "用逗号分隔" });
  const url = h("input", { type: "text", placeholder: "https://（可选）" });
  modal("新建指纹配置", [
    h("div", { class: "grid2" }, field("名称", name), field("用哪台服务器生成（默认也在它上面启动）", server)),
    h("div", { class: "grid2" }, field("系统", os), field("语言", locale)),
    ...proxyField(proxy, server),
    h("label", { class: "check" }, geoip, "时区、语言、地理位置按代理（或服务器）的出口 IP 匹配"),
    h("div", { class: "grid2" }, field("分组", group), field("标签", tags)),
    field("启动页", url),
    groupList(),
    h("div", { class: "muted small" }, "指纹由服务器上的指纹库生成（真实设备的数据分布），保存在本机。"),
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
      loadProfiles();
    } },
  ]);
}

function groupList() {
  return h("datalist", { id: "groups" }, ...[...new Set(state.profiles.map(p => p.group).filter(Boolean))].map(g => h("option", { value: g })));
}

const splitTags = s => s.split(/[,，]/).map(x => x.trim()).filter(Boolean);

async function editProfile(id) {
  let p;
  try {
    p = await api("GET", `/profiles/${id}`);
  } catch (e) {
    return fail(e);
  }
  const listed = state.profiles.find(x => x.id === id) || {};
  const sm = listed.summary || {};
  const name = h("input", { type: "text", value: p.name });
  const group = h("input", { type: "text", value: p.group, list: "groups" });
  const tags = h("input", { type: "text", value: (p.tags || []).join(", ") });
  const notes = h("textarea", { rows: 2 }, p.notes || "");
  const server = serverSelect(p.server, { allowNone: true });
  const proxy = h("input", { type: "text", value: p.proxy });
  const url = h("input", { type: "text", value: p.url, placeholder: "https://（可选，留空则恢复上次的标签页）" });
  const raw = h("textarea", { rows: 12, class: "mono" }, JSON.stringify(p.fingerprint, null, 2));
  modal("编辑配置 · " + (p.name || p.id), [
    h("div", { class: "grid2" }, field("名称", name), field("服务器", server)),
    h("div", { class: "grid2" }, field("分组", group), field("标签", tags)),
    ...proxyField(proxy, server),
    field("启动页", url),
    field("备注", notes),
    groupList(),
    h("div", { class: "panel" }, h("h3", null, "指纹"), kv(
      "系统", `${OS_NAMES[sm.os] || sm.os || "—"} · ${sm.platform || ""}`,
      "User-Agent", h("span", { class: "mono small" }, sm.user_agent || "—"),
      "屏幕", sm.screen ? sm.screen.join(" × ") : "—",
      "时区 / 语言", `${sm.timezone || "跟随 IP"} / ${sm.locale || "—"}`,
      "WebGL", `${sm.webgl_vendor || ""} ${sm.webgl_renderer || ""}`.trim() || "—",
      "CPU 核数", sm.cores || "—",
      "字体", sm.fonts ? sm.fonts + " 个" : "—",
      "WebRTC IP", sm.webrtc_ip || "—",
      "配置 ID", h("span", { class: "mono" }, p.id))),
    h("details", null, h("summary", null, "高级：编辑指纹 JSON"), raw),
  ], [
    { label: "取消" },
    { label: "保存", class: "primary", run: async () => {
      let fp;
      try {
        fp = JSON.parse(raw.value);
      } catch (e) {
        throw new Error("指纹 JSON 格式错误：" + e.message);
      }
      Object.assign(p, {
        name: name.value.trim(), group: group.value.trim(), tags: splitTags(tags.value), notes: notes.value.trim(),
        server: server.value, proxy: proxy.value.trim(), url: url.value.trim(), fingerprint: fp,
      });
      await api("PUT", `/profiles/${id}`, p);
      toast("已保存", "ok");
      loadProfiles();
    } },
  ], { wide: true });
}

async function launchProfile(btn, p) {
  if (!needServers()) return;
  let server = p.server && state.servers.find(s => s.id === p.server) ? p.server : null;
  if (!server && state.servers.length === 1) server = state.servers[0].id;
  if (!server) {
    const sel = serverSelect(state.current);
    const remember = h("input", { type: "checkbox", checked: true });
    server = await modal("在哪台服务器上启动", [field("服务器", sel), h("label", { class: "check" }, remember, "记住，以后默认在这台启动")], [
      { label: "取消" },
      { label: "启动", class: "primary", run: async () => {
        if (remember.checked) await api("PATCH", `/profiles/${p.id}`, { server: sel.value });
        return sel.value;
      } },
    ]).closed;
    if (!server) return;
  }
  try {
    await busy(btn, () => api("POST", `/profiles/${p.id}/launch`, { server, viewer: true }));
    toast(`已在 ${state.servers.find(s => s.id === server)?.name || ""} 上启动 ${p.name}`, "ok");
    updateViewerCount();
    setTimeout(() => (state.page === "profiles" ? loadProfiles() : refreshInfos()), 1500);
  } catch (e) {
    fail(e);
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
    h("div", { class: "hint" }, "用一套新的指纹替换当前指纹。配置 ID 不变，服务器上的浏览器数据（Cookie、登录）会保留——网站会看到“同一个用户换了设备”。如需全新身份请用“新建”。"),
    h("div", { class: "grid3" }, field("服务器", server), field("系统", os), field("语言", locale)),
    ...proxyField(proxy, server),
    h("label", { class: "check" }, geoip, "时区、语言、地理位置按出口 IP 匹配"),
  ], [
    { label: "取消" },
    { label: "重新生成", class: "primary", run: async () => {
      await api("POST", `/profiles/${p.id}/regenerate`, { server: server.value, os: os.value, proxy: proxy.value.trim(), geoip: geoip.checked, locale: locale.value.trim() });
      toast("已重新生成", "ok");
      loadProfiles();
    } },
  ]);
}

async function deleteProfile(p) {
  if (!(await confirmBox("删除配置", `删除本机的“${p.name}”？服务器上的浏览器数据不会自动删除（可在服务器页“⋯ → 服务器上的浏览器数据”中删除）。`, "删除", true))) return;
  try {
    await api("DELETE", `/profiles/${p.id}`);
    state.selected.delete(p.id);
    loadProfiles();
  } catch (e) {
    fail(e);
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

$("#profile-new").onclick = newProfile;
$("#profile-export").onclick = () => {
  const ids = [...state.selected].filter(id => state.profiles.some(p => p.id === id));
  exportProfiles(ids, ids.length === 1 ? state.profiles.find(p => p.id === ids[0]).name : "facet-profiles");
};
$("#profile-import").onclick = async () => {
  try {
    const paths = await T.dialog.open({ multiple: true, filters: [{ name: "JSON", extensions: ["json"] }] });
    if (!paths) return;
    let n = 0;
    for (const path of [].concat(paths)) {
      const text = await invoke("read_text", { path });
      let data;
      try {
        data = JSON.parse(text);
      } catch (e) {
        throw new Error(`${path}: 不是 JSON`);
      }
      const base = path.split(/[\\/]/).pop().replace(/\.json$/i, "");
      n += (await api("POST", "/profiles/import?name=" + encodeURIComponent(base), data)).length;
    }
    toast(`已导入 ${n} 个配置`, "ok");
    loadProfiles();
  } catch (e) {
    fail(e);
  }
};

// ---------- viewers ----------

async function updateViewerCount() {
  try {
    const v = await api("GET", "/viewers");
    $("#viewer-count").textContent = v.length || "";
    return v;
  } catch {
    return [];
  }
}

async function loadViewers() {
  const v = await updateViewerCount();
  const list = $("#viewer-list");
  list.replaceChildren(...v.map(x => h("div", { class: "card" },
    h("div", { class: "title" }, h("span", { class: "dot on" }), x.profile ? `${state.profiles.find(p => p.id === x.profile)?.name || x.profile} · ` : "", x.server_name || x.server),
    h("div", { class: "sub" }, `进程 ${x.pid} · 打开于 ${new Date(x.started).toLocaleTimeString()}`),
    h("div", { class: "row", style: "margin-top:8px" },
      h("button", { class: "btn small", onclick: () => { state.current = x.server; show("servers"); } }, "监控"),
      h("button", { class: "btn small danger", onclick: async () => { await api("DELETE", `/viewers/${x.pid}`).catch(fail); loadViewers(); } }, "关闭")))));
  if (!v.length) list.append(h("div", { class: "muted" }, "没有打开的窗口。在“指纹配置”里启动一个配置，或在“服务器”页点“打开窗口”。"));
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
    state.settings = await api("GET", "/settings");
  } catch (e) {
    return fail(e);
  }
  const s = state.settings;
  if (!s.app || typeof s.app !== "object") s.app = {};
  if (s.app.close_viewers_on_exit == null) s.app.close_viewers_on_exit = true;
  if (s.app.check_updates == null) s.app.check_updates = true;
  $$("[data-s]").forEach(el => {
    const v = getPath(s, el.dataset.s);
    if (el.type === "checkbox") el.checked = !!v;
    else el.value = v ?? "";
  });
  renderAbout();
}

async function renderAbout() {
  const info = await invoke("app_info");
  $("#nav-foot").textContent = "v" + info.version;
  $("#about").replaceChildren(...kv(
    "版本", "v" + info.version,
    "数据目录", h("span", { class: "mono small" }, info.data_dir),
    "窗口程序", info.viewer ? h("span", { class: "mono small" }, info.viewer) : h("span", { class: "bad" }, "未找到 facet-client"),
  ).childNodes);
  const st = $("#api-status");
  if (info.api) st.replaceChildren(h("span", { class: "ok" }, "● 正在监听 "), h("code", null, "http://" + info.api), " · 例：",
    h("code", null, `curl -H "Authorization: Bearer 密钥" http://${info.api}/profiles`));
  else if (info.api_error) st.replaceChildren(h("span", { class: "bad" }, "启动失败：" + info.api_error));
  else st.replaceChildren(h("span", { class: "muted" }, "未启用"));
}

$("#settings-save").onclick = e => busy(e.currentTarget, async () => {
  const s = state.settings || {};
  $$("[data-s]").forEach(el => setPath(s, el.dataset.s, el.type === "checkbox" ? el.checked : el.value.trim()));
  if (s.controller.enabled && (s.controller.secret || "").length < 8) {
    s.controller.secret = await invoke("new_secret");
    $("[data-s='controller.secret']").value = s.controller.secret;
  }
  state.settings = await api("PUT", "/settings", s);
  toast("已保存", "ok");
  renderAbout();
}).catch(fail);

$("#secret-new").onclick = async () => ($("[data-s='controller.secret']").value = await invoke("new_secret"));
$("#secret-copy").onclick = async () => {
  await navigator.clipboard.writeText($("[data-s='controller.secret']").value);
  toast("已复制");
};

// ---------- updates ----------

let pendingUpdate = null;

function showUpdate(u) {
  pendingUpdate = u;
  const foot = $("#nav-foot");
  foot.replaceChildren(document.createTextNode("v" + u.current + " · "),
    h("a", { href: "#", class: "ok", onclick: e => { e.preventDefault(); show("settings"); } }, "新版本 v" + u.version));
  const out = $("#update-status");
  if (!out) return;
  const parts = [h("span", { class: "ok" }, `有新版本 v${u.version} `)];
  if (u.installable) {
    parts.push(h("button", { class: "btn small primary", onclick: e => installUpdate(e.currentTarget) }, "下载并安装"));
  } else {
    parts.push(h("button", { class: "btn small link", onclick: () => T.opener.openUrl(`https://github.com/aidever/facet/releases/tag/v${u.version}`) }, "前往下载"));
  }
  if (u.notes) parts.push(h("pre", { class: "small notes" }, u.notes));
  out.replaceChildren(...parts);
}

async function checkUpdate() {
  const u = await invoke("check_update");
  if (u) showUpdate(u);
  return u;
}

function installUpdate(btn) {
  if (!confirm("下载并安装新版本？管理器会重新启动，打开的浏览器窗口会关闭（服务器上的浏览器不受影响）。")) return;
  btn.textContent = "正在下载…";
  busy(btn, () => invoke("install_update")).catch(fail);
}

$("#check-update").onclick = e => busy(e.currentTarget, async () => {
  const u = await checkUpdate();
  if (!u) $("#update-status").replaceChildren(h("span", { class: "muted" }, "已是最新版本"));
}).catch(err => ($("#update-status").textContent = "检查失败：" + (err.message || err)));

/// At start: "updated to" notice, then a quiet check for a newer version.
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

invoke("app_info").then(i => ($("#nav-foot").textContent = "v" + i.version));
updateViewerCount();
show("servers");
