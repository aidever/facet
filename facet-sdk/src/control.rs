/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! The control connection to an facet-server (see `facet_proto::control`):
//! monitoring (`stats`, `history`, `logs`), launching profiles, making
//! fingerprints, checking proxies.
//!
//! ```no_run
//! let link = facet_sdk::Link::parse("facet://TOKEN@HOST:7878?cert=...").unwrap();
//! let c = facet_sdk::Control::connect(&link)?;
//! let s = c.stats()?;
//! println!("cpu {:.0}%, memory {} of {} MB", s.cpu, s.mem_used >> 20, s.mem_total >> 20);
//! # Ok::<(), facet_sdk::Error>(())
//! ```
//!
//! A `Control` is cheap to share (`Arc`) and can be used from many threads
//! at once; requests run concurrently on the server.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use facet_proto::Link;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::conn;
use crate::fingerprint::Fingerprint;
use crate::{Error, Result};

const PING_EVERY: Duration = Duration::from_secs(30);
/// Added to `stats` and `ping` replies: their round trip in ms.
const RTT_FIELD: &str = "rtt_ms";
/// Default time a request may take (fingerprint generation: longer).
pub const TIMEOUT: Duration = Duration::from_secs(30);

type Reply = Sender<Result<Value>>;

pub struct Control {
    link: Link,
    out: Mutex<Sender<(String, u64, Reply)>>,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
    info: Mutex<Option<ServerInfo>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserState {
    /// running, starting or stopped
    pub state: String,
    pub pid: Option<u32>,
    /// Seconds since this run started.
    pub uptime: Option<u64>,
    /// Counts browser runs (each restart or launch is one).
    pub generation: u64,
    pub viewers: usize,
    /// Bytes of the replay log (what a new viewer downloads, compressed).
    pub log_bytes: u64,
    pub profile: ProfileRef,
    pub screen: [u32; 2],
    /// This browser's processes, percent of the whole machine.
    pub cpu: f32,
    pub rss: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileRef {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerInfo {
    pub version: String,
    pub protocol: u64,
    pub control: u64,
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub cpu_model: String,
    pub cores: usize,
    /// The server can make fingerprints (`generate`).
    pub generator: bool,
    pub server_uptime: u64,
    /// The browser launched last.
    pub browser: BrowserState,
    /// All browsers on the server, the one launched last first.
    pub browsers: Vec<BrowserState>,
    pub max_browsers: usize,
}

/// One sample (`history`) or the current state (`stats`, which also has
/// the fields after `net_tx`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    /// Unix time, ms.
    pub t: u64,
    /// Whole machine, percent.
    pub cpu: f32,
    /// The browser's processes, percent of the whole machine.
    pub browser_cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub browser_rss: u64,
    /// Bytes per second.
    pub net_rx: u64,
    pub net_tx: u64,
    pub disk_used: u64,
    pub disk_total: u64,
    pub load: [f32; 3],
    pub cores: usize,
    /// Machine uptime, seconds.
    pub uptime: u64,
    pub server_uptime: u64,
    pub browser: Option<BrowserState>,
    pub browsers: Vec<BrowserState>,
    pub max_browsers: usize,
    /// Round trip of this request, ms (measured by the SDK, `stats` only).
    pub rtt_ms: Option<f64>,
}

/// A token of the server: the main one (`id` "main", access "admin") or a
/// shared one.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TokenInfo {
    pub id: String,
    pub name: String,
    /// admin, use (view and operate) or view (watch only)
    pub access: String,
    /// Only this profile's browser.
    pub profile: Option<String>,
    /// Unix ms.
    pub created: Option<u64>,
    /// The client link with this token.
    pub link: String,
    /// The main token is set on the server's command line and cannot be rotated.
    pub fixed: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyCheck {
    pub ip: Option<String>,
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    pub org: Option<String>,
    pub timezone: Option<String>,
    pub loc: Option<String>,
    pub latency_ms: u64,
}

/// A browser profile directory on the server.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteProfile {
    pub id: String,
    pub size: u64,
    /// Unix ms.
    pub modified: u64,
    pub active: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GenerateOptions {
    /// windows, macos or linux
    pub os: String,
    /// The proxy the profile will use: with `geoip`, time zone, locale and
    /// location follow its address.
    pub proxy: Option<String>,
    pub geoip: bool,
    /// e.g. en-US; default from `geoip`, else en-US
    pub locale: Option<String>,
}

/// What a launch sends: the profile's fingerprint and settings.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LaunchProfile {
    pub id: String,
    pub name: String,
    pub fingerprint: Fingerprint,
    pub proxy: String,
    pub url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogLine(pub u64, pub String);

/// Snapshot chunks in flight at once, and their size.
const PARALLEL: usize = 4;
const CHUNK: usize = 1 << 20;

/// A browser data archive (see [`Control::download_data`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DataArchive {
    pub size: u64,
    pub sha256: String,
    pub files: u64,
}

/// Servers before 2.1.3 have no `data_*` commands.
fn too_old(e: Error) -> Error {
    match e {
        Error::Server(m) if m.contains("unknown command") => {
            Error::Unsupported("the server is too old to sync browser data; update facet-server to 2.1.3 or newer".into())
        }
        e => e,
    }
}

/// Size and SHA-256 (hex) of a file.
pub fn hash_file(path: &Path) -> Result<(u64, String)> {
    use sha2::Digest;
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 << 10];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((n, h.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

fn decode<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Invalid(format!("unexpected answer: {e}")))
}

impl Control {
    /// Connects and checks that the server has the control connection.
    pub fn connect(link: &Link) -> Result<Control> {
        let tls = conn::connect(link, "control", &format!("facet-sdk {}", env!("CARGO_PKG_VERSION")), Some(Duration::from_millis(50)), json!({}))?;
        let (tx, rx) = mpsc::channel();
        let alive = Arc::new(AtomicBool::new(true));
        let a = alive.clone();
        std::thread::Builder::new().name("facet-control".into()).spawn(move || io_loop(tls, rx, a))?;
        let c = Control { link: link.clone(), out: Mutex::new(tx), next: AtomicU64::new(1), alive, info: Mutex::new(None) };
        match c.request("info", json!({}), Duration::from_secs(15)) {
            Ok(v) => *c.info.lock().unwrap() = Some(decode(v)?),
            Err(Error::Disconnected) => {
                return Err(Error::Unsupported(
                    "the server closed the control connection: the link's token is wrong, or it is a shared link (only the main link can manage a server), or the server is older than 1.3.0".into(),
                ))
            }
            Err(e) => return Err(e),
        }
        Ok(c)
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// The server's answer to `info` when connecting.
    pub fn server_info(&self) -> ServerInfo {
        self.info.lock().unwrap().clone().unwrap_or_default()
    }

    /// Any command: `fields` (an object) are added to the request; returns
    /// the reply without `id` and `ok`.
    pub fn request(&self, t: &str, fields: Value, timeout: Duration) -> Result<Value> {
        if !self.is_alive() {
            return Err(Error::Disconnected);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut req = json!({"t": t});
        if let Value::Object(m) = fields {
            for (k, v) in m {
                req[k] = v;
            }
        }
        // Last: "id" is the request's, not a field's.
        req["id"] = id.into();
        let (tx, rx) = mpsc::channel();
        self.out.lock().unwrap().send((req.to_string(), id, tx)).map_err(|_| Error::Disconnected)?;
        let mut v = match rx.recv_timeout(timeout) {
            Ok(r) => r?,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(Error::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Disconnected),
        };
        if v["ok"].as_bool() != Some(true) {
            return Err(Error::Server(v["error"].as_str().unwrap_or("failed").to_string()));
        }
        if let Value::Object(m) = &mut v {
            m.remove("id");
            m.remove("ok");
            if t != "stats" && t != "ping" {
                m.remove(RTT_FIELD);
            }
        }
        Ok(v)
    }

    /// Round trip to the server over this connection (network and TLS,
    /// excluding the browser).
    pub fn ping(&self) -> Result<Duration> {
        let v = self.request("ping", json!({}), TIMEOUT)?;
        Ok(Duration::from_secs_f64(v[RTT_FIELD].as_f64().unwrap_or(0.0) / 1000.0))
    }

    pub fn info(&self) -> Result<ServerInfo> {
        let i: ServerInfo = decode(self.request("info", json!({}), TIMEOUT)?)?;
        *self.info.lock().unwrap() = Some(i.clone());
        Ok(i)
    }

    pub fn stats(&self) -> Result<Stats> {
        decode(self.request("stats", json!({}), TIMEOUT)?)
    }

    /// One-second samples newer than `since` (Unix ms; 0: all, up to ten
    /// minutes).
    pub fn history(&self, since: u64) -> Result<Vec<Stats>> {
        let v = self.request("history", json!({"since": since}), TIMEOUT)?;
        decode(v["samples"].clone())
    }

    /// Starts a browser for this profile next to the others (or restarts
    /// its browser with these settings).
    pub fn launch(&self, p: &LaunchProfile) -> Result<()> {
        // The server may first make the font configuration of a new OS.
        self.request("launch", json!({"profile": p}), Duration::from_secs(200)).map(|_| ())
    }

    /// `profile`: the browser of that profile id; none: the one launched last.
    pub fn stop(&self, profile: Option<&str>) -> Result<()> {
        self.request("stop", json!({"profile": profile}), TIMEOUT).map(|_| ())
    }

    pub fn start(&self, profile: Option<&str>) -> Result<()> {
        self.request("start", json!({"profile": profile}), TIMEOUT).map(|_| ())
    }

    pub fn restart(&self, profile: Option<&str>) -> Result<()> {
        self.request("restart", json!({"profile": profile}), TIMEOUT).map(|_| ())
    }

    /// Stops a browser and removes it from the server's list.
    pub fn close(&self, profile: Option<&str>) -> Result<()> {
        self.request("close", json!({"profile": profile}), TIMEOUT).map(|_| ())
    }

    pub fn tokens(&self) -> Result<Vec<TokenInfo>> {
        decode(self.request("tokens", json!({}), TIMEOUT)?["tokens"].clone())
    }

    /// A token to share: `access` "use" (view and operate) or "view" (watch
    /// only), optionally only for one profile's browser.
    pub fn create_token(&self, name: &str, access: &str, profile: Option<&str>) -> Result<TokenInfo> {
        decode(self.request("create_token", json!({"name": name, "access": access, "profile": profile}), TIMEOUT)?["token"].clone())
    }

    /// Revokes a shared token; its connections are closed.
    pub fn revoke_token(&self, id: &str) -> Result<()> {
        self.request("revoke_token", json!({"token": id}), TIMEOUT).map(|_| ())
    }

    /// A new main token. The old link stops working and every connection
    /// made with it, this one included, is closed: connect with the new link.
    pub fn rotate_token(&self) -> Result<String> {
        let v = self.request("rotate_token", json!({}), TIMEOUT)?;
        v["link"].as_str().map(str::to_owned).ok_or_else(|| crate::Error::Server("no link in the reply".into()))
    }

    /// A new fingerprint, made by the server (takes a few seconds; longer
    /// the first time, when it downloads its data).
    pub fn generate(&self, o: &GenerateOptions) -> Result<Fingerprint> {
        let mut req = serde_json::to_value(o)?;
        if o.os.is_empty() {
            req["os"] = "windows".into();
        }
        let v = self.request("generate", req, Duration::from_secs(200))?;
        decode(v["fingerprint"].clone())
    }

    /// The address and location the server is seen at through `proxy`
    /// (empty: its own).
    pub fn check_proxy(&self, proxy: &str) -> Result<ProxyCheck> {
        decode(self.request("check_proxy", json!({"proxy": proxy}), Duration::from_secs(30))?)
    }

    pub fn profiles(&self) -> Result<Vec<RemoteProfile>> {
        let v = self.request("profiles", json!({}), Duration::from_secs(60))?;
        decode(v["profiles"].clone())
    }

    /// Deletes a profile's browser data (cookies, history...) on the server.
    pub fn delete_profile(&self, id: &str) -> Result<()> {
        self.request("delete_profile", json!({"profile": id}), Duration::from_secs(60)).map(|_| ())
    }

    /// Downloads a snapshot of a profile's browser data (cookies, logins,
    /// site storage, history, open tabs; tar + zstd) to `dest`, also while
    /// its browser runs. `progress(done, total)` is called as bytes arrive.
    pub fn download_data(&self, profile: &str, dest: &Path, progress: &(dyn Fn(u64, u64) + Sync)) -> Result<DataArchive> {
        let v = self.request("data_export", json!({"profile": profile}), Duration::from_secs(600)).map_err(too_old)?;
        let a = DataArchive {
            size: v["size"].as_u64().unwrap_or(0),
            sha256: v["sha256"].as_str().unwrap_or("").to_string(),
            files: v["files"].as_u64().unwrap_or(0),
        };
        let xfer = v["xfer"].as_str().unwrap_or("").to_string();
        let result = self.read_chunks(&xfer, a.size, dest, progress);
        let _ = self.request("data_done", json!({"xfer": xfer}), TIMEOUT);
        result?;
        let (size, sha) = hash_file(dest)?;
        if size != a.size || sha != a.sha256 {
            return Err(Error::Invalid("the browser data arrived damaged (checksum mismatch)".into()));
        }
        Ok(a)
    }

    fn read_chunks(&self, xfer: &str, size: u64, dest: &Path, progress: &(dyn Fn(u64, u64) + Sync)) -> Result<()> {
        let mut f = std::fs::File::create(dest)?;
        let next = AtomicU64::new(0);
        let done = AtomicU64::new(0);
        let (tx, rx) = mpsc::channel::<Result<(u64, Vec<u8>)>>();
        std::thread::scope(|sc| -> Result<()> {
            for _ in 0..PARALLEL {
                let tx = tx.clone();
                let (next, done) = (&next, &done);
                sc.spawn(move || loop {
                    let off = next.fetch_add(CHUNK as u64, Ordering::SeqCst);
                    if off >= size {
                        return;
                    }
                    let r = self
                        .request("data_read", json!({"xfer": xfer, "offset": off, "len": CHUNK}), Duration::from_secs(120))
                        .and_then(|v| {
                            base64::engine::general_purpose::STANDARD
                                .decode(v["data"].as_str().unwrap_or(""))
                                .map_err(|e| Error::Invalid(format!("bad chunk: {e}")))
                        });
                    let failed = r.is_err();
                    if let Ok(d) = &r {
                        progress(done.fetch_add(d.len() as u64, Ordering::SeqCst) + d.len() as u64, size);
                    }
                    if tx.send(r.map(|d| (off, d))).is_err() || failed {
                        // Stop the others too.
                        next.store(u64::MAX / 2, Ordering::SeqCst);
                        return;
                    }
                });
            }
            drop(tx);
            for r in rx {
                let (off, d) = r?;
                f.seek(SeekFrom::Start(off))?;
                f.write_all(&d)?;
            }
            Ok(())
        })?;
        f.sync_all()?;
        Ok(())
    }

    /// Replaces a profile's browser data on the server with an archive
    /// from [`Control::download_data`] (its browser, if running, is stopped
    /// meanwhile and started again).
    pub fn upload_data(&self, profile: &str, src: &Path, progress: &(dyn Fn(u64, u64) + Sync)) -> Result<()> {
        let (size, sha) = hash_file(src)?;
        let v = self.request("data_import", json!({"profile": profile, "size": size, "sha256": sha}), TIMEOUT).map_err(too_old)?;
        let xfer = v["xfer"].as_str().unwrap_or("").to_string();
        let chunk = v["chunk"].as_u64().unwrap_or(CHUNK as u64).min(CHUNK as u64).max(4096);
        let next = AtomicU64::new(0);
        let done = AtomicU64::new(0);
        let failed: Mutex<Option<Error>> = Mutex::new(None);
        std::thread::scope(|sc| {
            for _ in 0..PARALLEL {
                let (next, done, failed, xfer) = (&next, &done, &failed, &xfer);
                sc.spawn(move || {
                    let mut f = match std::fs::File::open(src) {
                        Ok(f) => f,
                        Err(e) => return *failed.lock().unwrap() = Some(e.into()),
                    };
                    loop {
                        let off = next.fetch_add(chunk, Ordering::SeqCst);
                        if off >= size || failed.lock().unwrap().is_some() {
                            return;
                        }
                        let len = chunk.min(size - off) as usize;
                        let mut buf = vec![0u8; len];
                        let r = f
                            .seek(SeekFrom::Start(off))
                            .and_then(|_| f.read_exact(&mut buf))
                            .map_err(Error::from)
                            .and_then(|_| {
                                let data = base64::engine::general_purpose::STANDARD.encode(&buf);
                                self.request("data_write", json!({"xfer": xfer, "offset": off, "data": data}), Duration::from_secs(120))
                            });
                        match r {
                            Ok(_) => progress(done.fetch_add(len as u64, Ordering::SeqCst) + len as u64, size),
                            Err(e) => return *failed.lock().unwrap() = Some(e),
                        }
                    }
                });
            }
        });
        if let Some(e) = failed.into_inner().unwrap() {
            let _ = self.request("data_done", json!({"xfer": xfer}), TIMEOUT);
            return Err(e);
        }
        self.request("data_commit", json!({"xfer": xfer}), Duration::from_secs(300)).map(|_| ())
    }

    /// The server's last `n` log lines.
    pub fn logs(&self, n: usize) -> Result<Vec<LogLine>> {
        let v = self.request("logs", json!({"n": n}), TIMEOUT)?;
        decode(v["lines"].clone())
    }

    /// Opens `url` in the current tab of a browser (none: the one launched last).
    pub fn open_url(&self, url: &str, profile: Option<&str>) -> Result<()> {
        self.request("open_url", json!({"url": url, "profile": profile}), TIMEOUT).map(|_| ())
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

/// Owns the TLS stream (rustls streams cannot be read and written from two
/// threads): short read timeouts, writes in between.
fn io_loop(mut tls: conn::Tls, rx: Receiver<(String, u64, Reply)>, alive: Arc<AtomicBool>) {
    // Replies waiting, with when their request went out.
    let mut pending: HashMap<u64, (Reply, Instant)> = HashMap::new();
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 << 10];
    let mut last_write = Instant::now();
    let result = (|| -> std::io::Result<()> {
        loop {
            if !alive.load(Ordering::SeqCst) {
                return Ok(());
            }
            let mut wrote = false;
            loop {
                match rx.try_recv() {
                    Ok((line, id, reply)) => {
                        pending.insert(id, (reply, Instant::now()));
                        tls.write_all(line.as_bytes())?;
                        tls.write_all(b"\n")?;
                        wrote = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    // The Control was dropped.
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            if !wrote && last_write.elapsed() > PING_EVERY {
                tls.write_all(b"{\"t\":\"ping\",\"id\":0}\n")?;
                wrote = true;
            }
            if wrote {
                tls.flush()?;
                last_write = Instant::now();
            }
            match tls.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(i) = buf.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = buf.drain(..=i).collect();
                        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
                        if let Some((reply, sent)) = v["id"].as_u64().and_then(|id| pending.remove(&id)) {
                            let mut v = v;
                            v[RTT_FIELD] = (sent.elapsed().as_secs_f64() * 1000.0).into();
                            let _ = reply.send(Ok(v));
                        }
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
    })();
    alive.store(false, Ordering::SeqCst);
    let err = match result {
        Err(e) if e.to_string().contains(conn::CERT_MISMATCH) => Some(e),
        _ => None,
    };
    for (_, (reply, _)) in pending {
        let _ = reply.send(Err(match &err {
            Some(e) => Error::Io(std::io::Error::other(e.to_string())),
            None => Error::Disconnected,
        }));
    }
}
