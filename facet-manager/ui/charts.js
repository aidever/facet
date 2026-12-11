// Small line charts on <canvas> (no library): a time window of samples,
// one or two series, a fixed or automatic maximum.
"use strict";

const Charts = (() => {
  let cssCache = null;
  function invalidateTheme() {
    cssCache = null;
  }
  function css(name) {
    if (!cssCache) {
      const style = getComputedStyle(document.documentElement);
      cssCache = Object.create(null);
      for (const k of ["--grid", "--muted", "--c1", "--c2"]) {
        cssCache[k] = style.getPropertyValue(k).trim();
      }
    }
    if (name in cssCache) return cssCache[name];
    return (cssCache[name] = getComputedStyle(document.documentElement).getPropertyValue(name).trim());
  }

  // opts: { series: [{key, color, fill}], max: number | null, window: ms, fmt: v => string }
  function draw(canvas, samples, opts) {
    const dpr = window.devicePixelRatio || 1;
    const w = canvas.clientWidth, h = canvas.clientHeight;
    if (!w || !h) return;
    if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
      canvas.width = Math.round(w * dpr);
      canvas.height = Math.round(h * dpr);
    }
    const g = canvas.getContext("2d");
    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    g.clearRect(0, 0, w, h);

    const padL = 50, padB = 4, padT = 6;
    const now = samples.length ? samples[samples.length - 1].t : Date.now();
    const t0 = now - opts.window;
    const vis = samples.filter(s => s.t >= t0);
    let max = opts.max;
    if (max == null) {
      max = 0;
      for (const s of vis) for (const se of opts.series) max = Math.max(max, se.value(s) ?? 0);
      max = opts.binary ? binaryMax(max) : niceMax(max);
    }
    const x = t => padL + ((t - t0) / opts.window) * (w - padL - 2);
    const y = v => padT + (1 - Math.min(v, max) / max) * (h - padT - padB);

    // grid
    g.strokeStyle = css("--grid");
    g.fillStyle = css("--muted");
    g.lineWidth = 1;
    g.font = "10.5px system-ui, sans-serif";
    g.textAlign = "right";
    g.textBaseline = "middle";
    for (let i = 0; i <= 2; i++) {
      const v = (max * i) / 2, yy = Math.round(y(v)) + 0.5;
      g.beginPath();
      g.moveTo(padL, yy);
      g.lineTo(w, yy);
      g.stroke();
      g.fillText(opts.fmt(v), padL - 6, Math.min(Math.max(yy, 7), h - 7));
    }

    for (const se of opts.series) {
      const color = se.color.startsWith("--") ? css(se.color) : se.color;
      // a gap of more than 3 s, or a sample without the value, breaks the line
      const parts = [];
      let cur = [];
      let last = 0;
      for (const s of vis) {
        if (se.value(s) == null) {
          if (cur.length) parts.push(cur);
          cur = [];
          last = 0;
          continue;
        }
        if (last && s.t - last > 3000 && cur.length) {
          parts.push(cur);
          cur = [];
        }
        cur.push(s);
        last = s.t;
      }
      if (cur.length) parts.push(cur);
      for (const p of parts) {
        g.beginPath();
        p.forEach((s, i) => (i ? g.lineTo(x(s.t), y(se.value(s))) : g.moveTo(x(s.t), y(se.value(s)))));
        g.strokeStyle = color;
        g.lineWidth = 1.6;
        g.stroke();
        if (se.fill && p.length > 1) {
          g.lineTo(x(p[p.length - 1].t), y(0));
          g.lineTo(x(p[0].t), y(0));
          g.closePath();
          g.globalAlpha = 0.12;
          g.fillStyle = color;
          g.fill();
          g.globalAlpha = 1;
        }
      }
    }
  }

  function niceMax(v) {
    if (v <= 0) return 1;
    const e = Math.pow(10, Math.floor(Math.log10(v)));
    for (const m of [1, 2, 2.5, 5, 10]) if (v <= m * e) return m * e;
    return 10 * e;
  }

  // For bytes: 1, 2, 4 ... 512 times a power of 1024 (labels stay round).
  function binaryMax(v) {
    if (v <= 0) return 1024;
    let e = 1;
    while (v > e * 1024) e *= 1024;
    for (let m = 1; m <= 1024; m *= 2) if (v <= m * e) return m * e;
    return 1024 * e;
  }

  return { draw, invalidateTheme };
})();
