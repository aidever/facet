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
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::access::Access;
use crate::browsers::Browsers;
use crate::profile;
use crate::sysstats::{now_ms, Stats};

/// A request line longer than this ends the connection.
const MAX_LINE: usize = 4 << 20;
/// Clients send something (at least a ping) more often than this.
const IDLE: Duration = Duration::from_secs(120);

pub struct Control {
    pub browsers: Arc<Browsers>,
    pub access: Arc<Access>,
    pub stats: Arc<Stats>,
    pub started: Instant,
    pub transfers: crate::profiledata::Transfers,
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
        let bs = &self.browsers;
        // The browser a command is about: `profile`, else the primary one.
        let target = || req["profile"].as_str().filter(|p| !p.is_empty());
        match req["t"].as_str().unwrap_or("") {
            "ping" => Ok(json!({})),
            "info" => Ok(self.info()),
            "stats" => Ok(self.stats_now()),
            "history" => {
                let since = req["since"].as_u64().unwrap_or(0);
                Ok(json!({"samples": self.stats.history(since).iter().map(|s| s.to_json()).collect::<Vec<_>>()}))
            }
            "launch" => {
                crate::workspace::resources::run(Some(crate::workspace::resources::Kind::Browser),
                    || bs.launch(&req["profile"]))?;
                Ok(json!({}))
            }
            "stop" => bs.stop(target()).map(|_| json!({})),
            "start" => {
                let new = bs.find(target())?.paused();
                crate::workspace::resources::run(new.then_some(crate::workspace::resources::Kind::Browser),
                    || bs.start(target())).map(|_| json!({}))
            }
            "restart" => {
                bs.start(target())?;
                bs.find(target())?.request_restart();
                Ok(json!({}))
            }
            "close" => bs.close(target()).map(|_| json!({})),
            "generate" => {
                let fp = bs.generator.generate(
                    req["os"].as_str().unwrap_or("windows"),
                    req["proxy"].as_str(),
                    req["geoip"].as_bool().unwrap_or(false),
                    req["locale"].as_str(),
                )?;
                Ok(json!({"fingerprint": fp}))
            }
            "check_proxy" => check_proxy(req["proxy"].as_str().unwrap_or("")),
            "profiles" => {
                let active = bs.primary_id();
                Ok(json!({"profiles": profile::list(&bs.state, &bs.default_cfg, &active)}))
            }
            "delete_profile" => {
                let id = req["profile"].as_str().unwrap_or("");
                if !profile::valid_id(id) || id == profile::DEFAULT_ID {
                    return Err(format!("cannot delete profile {id:?}"));
                }
                bs.release(id)?;
                let dir = profile::profile_dir(&bs.state, &bs.default_cfg, id);
                match std::fs::remove_dir_all(&dir) {
                    Ok(()) => Ok(json!({})),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
                    Err(e) => Err(e.to_string()),
                }
            }
            t @ ("data_export" | "data_read" | "data_done" | "data_import" | "data_write" | "data_commit") => {
                self.transfers.handle(bs, t, req)
            }
            "logs" => {
                let n = req["n"].as_u64().unwrap_or(200).min(3000) as usize;
                Ok(json!({"lines": crate::logbuf::tail(n)}))
            }
            "workspace" => {
                let id = target().ok_or("PROFILE_REQUIRED")?;
                let browser = bs.find(Some(id))?;
                let mut result = crate::workspace::resources::request(&req["body"], ||
                    browser.mailbox.request(&req["body"], |v| browser.send_input(v)))?;
                if req["body"]["op"] == "list" {
                    result["streams"] = browser.streams.lock().unwrap().metrics();
                    result["resources"] = crate::workspace::resources::report();
                }
                if req["body"]["op"] == "stream_info" {
                    let ws=req["body"]["ws"].as_str().ok_or("INVALID_WORKSPACE")?;
                    let deadline=std::time::Instant::now()+std::time::Duration::from_secs(3);
                    loop {
                        if let Some(stream)=browser.streams.lock().unwrap().get(ws){
                            let hub=stream.shared.lock();
                            let order = std::sync::atomic::Ordering::Relaxed;
                            result["video"] = json!({
                                "encoders":stream.shared.video_encoders.load(order),
                                "fps_limit":stream.shared.video_fps_limit.load(order)
                            });
                            result["replay"]=json!({"generation":hub.generation,"bytes":hub.bytes,"checkpoints":hub.checkpoints,"forced":hub.forced_checkpoints,
                                "reserve_bytes":hub.reserve_bytes(),"baseline_bytes":hub.segments.first().map_or(0, |s| s.data.len()),
                                "tail_base":hub.tail_base,"viewers":hub.viewers.len(),"target_bytes":stream.shared.target()});
                            break;
                        }
                        if std::time::Instant::now()>=deadline{return Err("STREAM_UNAVAILABLE".into());}
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                Ok(result)
            }
            "open_url" if crate::workspace::enabled() => Err("WORKSPACE_REQUIRED".into()),
            "open_url" => {
                let url = req["url"].as_str().unwrap_or("").trim();
                if url.is_empty() {
                    return Err("no url".into());
                }
                bs.find(target())?.send_input(&json!({"t": "nav", "url": url}));
                Ok(json!({}))
            }
            "tokens" => Ok(json!({"tokens": self.access.list()})),
            "create_token" => {
                let t = self.access.create_expiring(req["name"].as_str().unwrap_or(""), req["access"].as_str().unwrap_or(""), target(),req["workspace"].as_str(),req["ttl_sec"].as_u64())?;
                Ok(json!({"token": t}))
            }
            "revoke_token" => self.access.revoke(req["token"].as_str().unwrap_or("")).map(|_| json!({})),
            "rotate_token" => {
                let link = self.access.rotate(Duration::from_millis(1500))?;
                Ok(json!({"link": link.to_url()}))
            }
            other => Err(format!("unknown command {other:?} (server {})", env!("CARGO_PKG_VERSION"))),
        }
    }

    /// The primary browser, and all of them.
    fn browsers_json(&self) -> (Value, Value) {
        let all = self.browsers.json(&self.stats);
        let primary = all.first().cloned().unwrap_or_else(|| {
            json!({"state": "stopped", "pid": null, "viewers": 0, "profile": {"id": self.browsers.primary_id(), "name": ""}})
        });
        (primary, Value::Array(all))
    }

    fn info(&self) -> Value {
        let s = &self.stats;
        let (primary, all) = self.browsers_json();
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": facet_proto::PROTOCOL,
            "control": facet_proto::CONTROL_VERSION,
            "hostname": s.hostname,
            "os": s.os,
            "kernel": s.kernel,
            "cpu_model": s.cpu_model,
            "cores": s.cores,
            "generator": self.browsers.generator.available(),
            "server_uptime": self.started.elapsed().as_secs(),
            "browser": primary,
            "browsers": all,
            "max_browsers": self.browsers.max,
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
        let (primary, all) = self.browsers_json();
        v["browser"] = primary;
        v["browsers"] = all;
        v["max_browsers"] = self.browsers.max.into();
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
