/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The control connection (role `control`): requests and replies, one JSON
//! object per line each way. A request has a `"t"` (the command) and an
//! `"id"` the reply repeats; replies carry `"ok": true` and the command's
//! fields, or `"ok": false, "error": "..."`. Requests are handled
//! concurrently (fingerprint generation takes seconds), so replies may come
//! in another order. See `facet_proto::control` for the commands.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::browser::{Browser, Config};
use crate::profile::{self, Generator};
use crate::sysstats::{now_ms, Stats};

/// A request line longer than this ends the connection.
const MAX_LINE: usize = 4 << 20;
/// Clients send something (at least a ping) more often than this.
const IDLE: Duration = Duration::from_secs(120);

pub struct Control {
    pub browser: Arc<Browser>,
    pub stats: Arc<Stats>,
    pub state: PathBuf,
    /// The command-line profile.
    pub default_cfg: Config,
    pub generator: Generator,
    pub started: Instant,
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

impl Control {
    pub fn serve(self: &Arc<Self>, mut tls: Tls) -> std::io::Result<()> {
        tls.sock.set_read_timeout(Some(Duration::from_millis(50)))?;
        let (tx, rx) = mpsc::channel::<String>();
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 64 << 10];
        let mut last_read = Instant::now();
        loop {
            match tls.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    last_read = Instant::now();
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(i) = buf.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = buf.drain(..=i).collect();
                        let Ok(req) = serde_json::from_slice::<Value>(&line) else { continue };
                        let (me, tx) = (self.clone(), tx.clone());
                        std::thread::spawn(move || {
                            let mut reply = match me.handle(&req) {
                                Ok(v) => v,
                                Err(e) => json!({"ok": false, "error": e}),
                            };
                            reply["id"] = req["id"].clone();
                            if reply.get("ok").is_none() {
                                reply["ok"] = true.into();
                            }
                            let _ = tx.send(reply.to_string());
                        });
                    }
                    if buf.len() > MAX_LINE {
                        return Err(std::io::Error::other("control request too long"));
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if last_read.elapsed() > IDLE {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
            let mut wrote = false;
            while let Ok(line) = rx.try_recv() {
                tls.write_all(line.as_bytes())?;
                tls.write_all(b"\n")?;
                wrote = true;
            }
            if wrote {
                tls.flush()?;
            }
        }
    }

    fn handle(&self, req: &Value) -> Result<Value, String> {
        let b = &self.browser;
        match req["t"].as_str().unwrap_or("") {
            "ping" => Ok(json!({})),
            "info" => Ok(self.info()),
            "stats" => Ok(self.stats_now()),
            "history" => {
                let since = req["since"].as_u64().unwrap_or(0);
                Ok(json!({"samples": self.stats.history(since).iter().map(|s| s.to_json()).collect::<Vec<_>>()}))
            }
            "launch" => {
                let p = &req["profile"];
                let id = p["id"].as_str().unwrap_or("");
                let cfg = if id == profile::DEFAULT_ID {
                    profile::clear_active(&self.state);
                    self.default_cfg.clone()
                } else {
                    let cfg = profile::config_for(&self.default_cfg, &self.state, &self.generator, p)?;
                    profile::save_active(&self.state, p);
                    cfg
                };
                eprintln!("facet-server: a client launched profile {} \"{}\"", cfg.profile_id, cfg.profile_name);
                b.reconfigure(cfg);
                Ok(json!({}))
            }
            "stop" => {
                b.pause();
                Ok(json!({}))
            }
            "start" => {
                b.resume();
                Ok(json!({}))
            }
            "restart" => {
                b.resume();
                b.request_restart();
                Ok(json!({}))
            }
            "generate" => {
                let fp = self.generator.generate(
                    req["os"].as_str().unwrap_or("windows"),
                    req["proxy"].as_str(),
                    req["geoip"].as_bool().unwrap_or(false),
                    req["locale"].as_str(),
                )?;
                Ok(json!({"fingerprint": fp}))
            }
            "check_proxy" => check_proxy(req["proxy"].as_str().unwrap_or("")),
            "profiles" => {
                let active = b.config().profile_id;
                Ok(json!({"profiles": profile::list(&self.state, &self.default_cfg, &active)}))
            }
            "delete_profile" => {
                let id = req["profile"].as_str().unwrap_or("");
                if !profile::valid_id(id) || id == profile::DEFAULT_ID {
                    return Err(format!("cannot delete profile {id:?}"));
                }
                if b.config().profile_id == id {
                    return Err("the profile is running; launch another one first".into());
                }
                let dir = profile::profile_dir(&self.state, &self.default_cfg, id);
                match std::fs::remove_dir_all(&dir) {
                    Ok(()) => Ok(json!({})),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
                    Err(e) => Err(e.to_string()),
                }
            }
            "logs" => {
                let n = req["n"].as_u64().unwrap_or(200).min(3000) as usize;
                Ok(json!({"lines": crate::logbuf::tail(n)}))
            }
            "open_url" => {
                let url = req["url"].as_str().unwrap_or("").trim();
                if url.is_empty() {
                    return Err("no url".into());
                }
                b.send_input(&json!({"t": "nav", "url": url}));
                Ok(json!({}))
            }
            other => Err(format!("unknown command {other:?} (server {})", env!("CARGO_PKG_VERSION"))),
        }
    }

    fn browser_json(&self) -> Value {
        let b = &self.browser;
        let cfg = b.config();
        let hub = b.shared.lock();
        json!({
            "state": if b.paused() { "stopped" } else if b.pid().is_some() { "running" } else { "starting" },
            "pid": b.pid(),
            "uptime": b.run_time().map(|d| d.as_secs()),
            "generation": hub.generation,
            "viewers": hub.viewers.len(),
            "log_bytes": hub.bytes,
            "profile": {"id": cfg.profile_id, "name": cfg.profile_name},
            "screen": [cfg.screen.0, cfg.screen.1],
        })
    }

    fn info(&self) -> Value {
        let s = &self.stats;
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": facet_proto::PROTOCOL,
            "control": facet_proto::CONTROL_VERSION,
            "hostname": s.hostname,
            "os": s.os,
            "kernel": s.kernel,
            "cpu_model": s.cpu_model,
            "cores": s.cores,
            "generator": self.generator.available(),
            "server_uptime": self.started.elapsed().as_secs(),
            "browser": self.browser_json(),
        })
    }

    fn stats_now(&self) -> Value {
        let s = &self.stats;
        let mut v = s.latest().to_json();
        let (disk_used, disk_total) = s.disk();
        v["disk_used"] = disk_used.into();
        v["disk_total"] = disk_total.into();
        v["load"] = json!(s.load());
        v["cores"] = s.cores.into();
        v["uptime"] = s.uptime().into();
        v["server_uptime"] = self.started.elapsed().as_secs().into();
        v["browser"] = self.browser_json();
        if v["t"] == 0 {
            v["t"] = now_ms().into();
        }
        v
    }
}

/// The public address seen through `proxy` (the server's own with none).
fn check_proxy(proxy: &str) -> Result<Value, String> {
    let mut c = Command::new("curl");
    c.args(["-sS", "--max-time", "15", "-H", "Accept: application/json"]);
    let proxy = proxy.trim();
    if !proxy.is_empty() {
        profile::proxy_prefs(proxy)?;
        // socks5h: names are resolved by the proxy, as the browser does.
        let p = match proxy.split_once("://") {
            Some((s, rest)) if s.eq_ignore_ascii_case("socks5") => format!("socks5h://{rest}"),
            Some(_) => proxy.to_string(),
            None => format!("http://{proxy}"),
        };
        c.arg("--proxy").arg(p);
    }
    c.arg("https://ipinfo.io/json");
    let start = Instant::now();
    let out = c.output().map_err(|e| format!("curl: {e}"))?;
    let ms = start.elapsed().as_millis() as u64;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("curl: ").to_string());
    }
    let info: Value = serde_json::from_slice(&out.stdout).map_err(|_| "unexpected answer from ipinfo.io".to_string())?;
    Ok(json!({
        "ip": info["ip"], "city": info["city"], "region": info["region"], "country": info["country"],
        "org": info["org"], "timezone": info["timezone"], "loc": info["loc"], "latency_ms": ms,
    }))
}
