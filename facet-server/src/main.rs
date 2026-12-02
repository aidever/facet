/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! facet-server: runs a headless Camoufox whose WebRender transactions are
//! recorded (gecko patch `webrender::nvr`) and streams them to facet-client
//! over TLS, together with the browser's sound, downloads and clipboard.
//!
//! ```text
//! facet-server --browser <browser-bin> [--fingerprint fp.json] [--listen 0.0.0.0:7878]
//!            [--state /var/lib/facet] [--public-host HOST] [--token T | $FACET_TOKEN]
//!            [--width W --height H] [--max-log-mb N] [--max-browsers N] [--no-audio] [URL]
//! facet-server link [--state DIR]        print the client link of an installed server
//! ```
//!
//! See `facet_proto` for the wire protocol.

mod access;
mod audio;
mod browser;
mod browsers;
mod compact;
mod control;
mod files;
mod hub;
mod images;
mod logbuf;
mod profile;
mod profiledata;
mod sysstats;
mod tls;
mod video;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use facet_proto::{frame, Link, KIND_EVENT, KIND_FONT, PROTOCOL};

use access::{Access, Grant, Level};
use browser::{Browser, MAGIC};
use browsers::Browsers;
use hub::{Frame, Out, Viewer};

/// A viewer that has received nothing for this long gets a ping, so NAT
/// routers keep the connection and the client knows the server is alive.
const PING_EVERY: Duration = Duration::from_secs(15);
/// Clients ping their input connection at the same rate.
const INPUT_TIMEOUT: Duration = Duration::from_secs(60);

static NEXT_VIEWER: AtomicU64 = AtomicU64::new(1);

pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data)
}

/// The process ends when this server does, even if it is killed (SIGKILL).
pub fn die_with_server(c: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    }
}

static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_terminate(_: libc::c_int) {
    TERMINATE.store(true, Ordering::SeqCst);
}

/// SIGTERM / SIGINT (systemctl stop, docker stop, Ctrl+C): the browsers
/// quit first (saving their sessions), then the server.
fn exit_on_signal(browsers: Arc<Browsers>) {
    unsafe {
        libc::signal(libc::SIGTERM, on_terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_terminate as *const () as libc::sighandler_t);
    }
    thread::spawn(move || {
        while !TERMINATE.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(200));
        }
        eprintln!("facet-server: stopping");
        browsers.shutdown(Duration::from_secs(15));
        std::process::exit(0);
    });
}

pub fn random_token() -> String {
    let mut b = [0u8; 18];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("read /dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 64 hex digits.
fn parse_hash(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut h = [0u8; 32];
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(h)
}

/// The address other machines most likely reach this one at: the source
/// address of the default route (no packet is sent).
fn guess_public_host() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("1.1.1.1:53").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

/// Reads one line (the hello) without buffering past it.
fn read_line(r: &mut impl Read, max: usize) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while line.len() < max {
        r.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        line.push(b[0]);
    }
    Err(std::io::Error::other("hello too long"))
}

struct Server {
    browsers: Arc<Browsers>,
    control: Arc<control::Control>,
    uploads: files::Uploads,
    access: Arc<Access>,
    tls: Arc<rustls::ServerConfig>,
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// Ends a view stream with an error the client shows.
fn view_error(tls: Tls, msg: &str) -> std::io::Result<()> {
    let mut z = zstd::stream::write::Encoder::new(tls, 3)?;
    z.write_all(MAGIC)?;
    z.write_all(&frame(KIND_EVENT, serde_json::json!({"t": "error", "s": msg}).to_string().as_bytes()))?;
    z.finish()?.flush()
}

impl Server {
    fn serve(&self, tcp: TcpStream) -> std::io::Result<()> {
        let peer = tcp.peer_addr()?;
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
        let conn = rustls::ServerConnection::new(self.tls.clone()).map_err(std::io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let hello: serde_json::Value = serde_json::from_str(&read_line(&mut tls, 64 << 10)?).unwrap_or_default();
        let Some(grant) = self.access.check(hello["token"].as_str().unwrap_or("")) else {
            eprintln!("facet-server: {peer}: bad token");
            return Ok(());
        };
        // Revoking the token closes this connection.
        let _conn = self.access.register(&grant.id, &tls.sock);
        let version = hello["v"].as_u64().unwrap_or(0);
        // The browser: the one asked for, else the token's, else the primary.
        let asked = hello["profile"].as_str().filter(|p| !p.is_empty());
        let profile = match (&grant.profile, asked) {
            (Some(g), Some(a)) if g != a => None,
            (Some(g), _) => Some(Some(g.as_str())),
            (None, a) => Some(a),
        };
        let who = if grant.id == access::MAIN_ID { String::new() } else { format!(", token {}", grant.id) };
        match hello["role"].as_str() {
            Some("view") if version == PROTOCOL => {
                let browser = match profile.map(|p| self.browsers.find(p)) {
                    None => return view_error(tls, "This link is for another browser."),
                    Some(Err(e)) => return view_error(tls, &e),
                    Some(Ok(b)) => b,
                };
                eprintln!(
                    "facet-server: {peer}: viewer connected ({}, profile {}{who})",
                    hello["client"].as_str().unwrap_or("?"),
                    browser.config().profile_id
                );
                tls.sock.set_read_timeout(None)?;
                // Font files the client has cached (see KIND_FONT_DATA).
                let have: HashSet<[u8; 32]> = hello["fonts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|h| parse_hash(h.as_str()?))
                    .collect();
                let r = self.serve_view(&browser, &grant, tls, have);
                eprintln!("facet-server: {peer}: viewer disconnected");
                r
            }
            Some("view") => {
                let msg = format!(
                    "This client speaks protocol {version}, the server {PROTOCOL}. Install the client from the same release as the server ({}).",
                    env!("CARGO_PKG_VERSION")
                );
                eprintln!("facet-server: {peer}: {msg}");
                view_error(tls, &msg)
            }
            Some("control") if grant.level != Level::Admin => {
                eprintln!("facet-server: {peer}: control connection refused (token {} is not the main one)", grant.id);
                Ok(())
            }
            Some("control") => {
                eprintln!("facet-server: {peer}: control connection ({})", hello["client"].as_str().unwrap_or("?"));
                let r = self.control.serve(tls);
                eprintln!("facet-server: {peer}: control connection closed");
                r
            }
            Some("input") if version == PROTOCOL => {
                let Some(Ok(browser)) = profile.map(|p| self.browsers.find(p)) else { return Ok(()) };
                tls.sock.set_read_timeout(Some(INPUT_TIMEOUT))?;
                self.serve_input(&browser, grant.level, tls);
                // Keys the client still held (it crashed or was closed
                // mid-shortcut) must not stay down in the browser.
                if grant.level != Level::View {
                    browser.send_input(&serde_json::json!({"t": "reset"}));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn serve_view(&self, browser: &Browser, grant: &Grant, tls: Tls, mut sent_fonts: HashSet<[u8; 32]>) -> std::io::Result<()> {
        let shared = &browser.shared;
        let mut hub = shared.lock();
        if hub.truncated {
            // The log no longer holds the whole scene: start a fresh run (the
            // session is restored), which also reconnects the other viewers.
            let old = hub.generation;
            drop(hub);
            eprintln!("facet-server: a client joined after the replay log was dropped; restarting the browser");
            browser.request_restart();
            let deadline = Instant::now() + Duration::from_secs(60);
            hub = shared.lock();
            while hub.generation == old && Instant::now() < deadline {
                hub = shared.wait(hub, Duration::from_millis(200));
            }
        }
        let id = NEXT_VIEWER.fetch_add(1, Ordering::Relaxed);
        let mut next = hub.base;
        hub.viewers.insert(id, Viewer { next, ..Default::default() });
        // The font files of the log so far; later ones go out with the
        // KIND_FONT frame that announces them.
        let mut font_data: Vec<Frame> = Vec::new();
        for (h, f) in &hub.fonts {
            if sent_fonts.insert(*h) {
                font_data.push(f.clone());
            }
        }
        // A new viewer needs a keyframe (and the current picture) of each video.
        shared.want_keyframe.store(true, Ordering::Relaxed);
        let generation = hub.generation;
        drop(hub);

        let result = (|| -> std::io::Result<()> {
            let mut w = ViewWriter::new(BufWriter::with_capacity(1 << 16, tls))?;
            w.raw(MAGIC)?;
            let access = serde_json::json!({"t": "access", "access": grant.level.name(), "profile": browser.config().profile_id});
            w.raw(&frame(KIND_EVENT, access.to_string().as_bytes()))?;
            // The client renders nothing between "replay" and "live": the
            // first batch below is the whole stored log, i.e. the past.
            w.raw(&frame(KIND_EVENT, br#"{"t":"replay"}"#))?;
            for f in font_data.drain(..) {
                w.raw(&f)?;
            }
            w.flush()?;
            let ping = Arc::new(frame(KIND_EVENT, br#"{"t":"ping"}"#));
            let mut live_sent = false;
            loop {
                let mut out: Vec<Out> = Vec::new();
                {
                    let mut hub = shared.lock();
                    let deadline = Instant::now() + PING_EVERY;
                    loop {
                        if hub.generation != generation {
                            return Ok(()); // the browser restarted; the client reconnects
                        }
                        let mut log = Vec::new();
                        match hub.read_from(next, &mut log) {
                            Some(end) => next = end,
                            None => {
                                eprintln!("facet-server: viewer {id} fell behind the replay log; disconnecting");
                                return Ok(());
                            }
                        }
                        for o in log {
                            if let Out::Raw(f) = &o {
                                if f[0] == KIND_FONT && f.len() >= 45 {
                                    let h: [u8; 32] = f[13..45].try_into().unwrap();
                                    if sent_fonts.insert(h) {
                                        if let Some(d) = hub.fonts.get(&h) {
                                            out.push(Out::Raw(d.clone()));
                                        }
                                    }
                                }
                            }
                            out.push(o);
                        }
                        if let Some(v) = hub.viewers.get_mut(&id) {
                            v.next = next;
                            out.extend(v.queue.drain(..).map(Out::Raw));
                            out.extend(v.live.drain(..).map(Out::Raw));
                            out.extend(v.video.drain(..).map(Out::Raw));
                        }
                        if !out.is_empty() {
                            break;
                        }
                        if Instant::now() >= deadline {
                            out.push(Out::Raw(ping.clone()));
                            break;
                        }
                        hub = shared.wait(hub, deadline - Instant::now());
                    }
                }
                for o in &out {
                    match o {
                        Out::Raw(f) => w.raw(f)?,
                        Out::Sealed(z) => w.sealed(z)?,
                    }
                }
                if !live_sent {
                    live_sent = true;
                    w.raw(&frame(KIND_EVENT, br#"{"t":"live"}"#))?;
                }
                w.flush()?;
                // Viewers' queues shrank: a waiting file transfer may go on.
                shared.notify();
            }
        })();
        shared.lock().viewers.remove(&id);
        shared.notify();
        result
    }

    fn serve_input(&self, browser: &Browser, level: Level, tls: Tls) {
        for line in BufReader::new(tls).lines() {
            // A client that crashes resets the connection; that must still
            // reach the cleanup in the caller.
            let Ok(line) = line else { break };
            let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            match v["t"].as_str() {
                None => {}
                // Watch-only tokens: latency probes and keyframes only.
                Some(t) if level == Level::View && !matches!(t, "ping" | "keyframe") => {}
                Some("ping") => {
                    // Latency probe: answered on the view stream, behind
                    // whatever the viewers still have to receive, so the
                    // client measures input -> picture, not just the network.
                    if let Some(id) = v["id"].as_u64() {
                        let pong = serde_json::json!({"t": "pong", "id": id}).to_string();
                        browser.shared.broadcast(Arc::new(frame(KIND_EVENT, pong.as_bytes())), false);
                    }
                }
                Some("keyframe") => browser.shared.want_keyframe.store(true, Ordering::Relaxed),
                Some("resize") => {
                    let (w, h) = browser.clamp_size(v["w"].as_u64().unwrap_or(0), v["h"].as_u64().unwrap_or(0));
                    v["w"] = w.into();
                    v["h"] = h.into();
                    browser.send_input(&v);
                }
                Some(_) => {
                    if !self.uploads.handle(browser, &v) {
                        browser.send_input(&v);
                    }
                }
            }
        }
    }
}

struct Args {
    browser: Option<PathBuf>,
    fingerprint: Option<PathBuf>,
    listen: String,
    state: PathBuf,
    public_host: Option<String>,
    public_port: Option<u16>,
    token: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    max_log_mb: usize,
    max_browsers: usize,
    audio: bool,
    profile: Option<PathBuf>,
    url: Option<String>,
}

const USAGE: &str = "usage: facet-server --browser <browser-bin> [--fingerprint fp.json] [--listen 0.0.0.0:7878]
                  [--state /var/lib/facet] [--public-host HOST] [--public-port P] [--token T]
                  [--width W --height H] [--max-log-mb 512] [--max-browsers 4] [--no-audio] [--profile DIR] [URL]
       facet-server link [--state DIR]";

fn parse_args() -> (Option<String>, Args) {
    let mut args = std::env::args().skip(1).peekable();
    let command = args.peek().filter(|a| !a.starts_with('-')).filter(|a| *a == "link").cloned();
    if command.is_some() {
        args.next();
    }
    let mut a = Args {
        browser: None,
        fingerprint: None,
        listen: format!("0.0.0.0:{}", facet_proto::DEFAULT_PORT),
        state: PathBuf::from("/var/lib/facet"),
        public_host: None,
        public_port: None,
        token: std::env::var("FACET_TOKEN").ok().filter(|t| !t.is_empty()),
        width: None,
        height: None,
        max_log_mb: 512,
        max_browsers: std::env::var("FACET_MAX_BROWSERS").ok().and_then(|v| v.parse().ok()).unwrap_or(4),
        audio: true,
        profile: None,
        url: None,
    };
    while let Some(arg) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| die(&format!("{arg} needs a value")));
        match arg.as_str() {
            "--browser" => a.browser = Some(val().into()),
            "--fingerprint" | "--env-json" => a.fingerprint = Some(val().into()),
            "--listen" => a.listen = val(),
            "--state" => a.state = val().into(),
            "--public-host" => a.public_host = Some(val()),
            "--public-port" => a.public_port = Some(val().parse().unwrap_or_else(|_| die("--public-port"))),
            "--token" => a.token = Some(val()),
            "--width" => a.width = Some(val().parse().unwrap_or_else(|_| die("--width"))),
            "--height" => a.height = Some(val().parse().unwrap_or_else(|_| die("--height"))),
            "--max-log-mb" => a.max_log_mb = val().parse().unwrap_or_else(|_| die("--max-log-mb")),
            "--max-browsers" => a.max_browsers = val().parse().unwrap_or_else(|_| die("--max-browsers")),
            "--no-audio" => a.audio = false,
            "--profile" => a.profile = Some(val().into()),
            "-V" | "--version" => {
                println!("facet-server {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ if !arg.starts_with('-') => a.url = Some(arg),
            _ => die(&format!("unknown argument {arg}\n{USAGE}")),
        }
    }
    (command, a)
}

fn die(msg: &str) -> ! {
    eprintln!("facet-server: {msg}");
    std::process::exit(2);
}

fn main() {
    let (command, args) = parse_args();
    if command.is_none() {
        logbuf::capture();
    }
    if command.as_deref() == Some("link") {
        match std::fs::read_to_string(args.state.join("link.txt")) {
            Ok(l) => println!("{}", l.trim()),
            Err(e) => die(&format!("no link in {} ({e}); has the server run yet?", args.state.display())),
        }
        return;
    }
    let binary = args.browser.clone().unwrap_or_else(|| die(&format!("--browser is required\n{USAGE}")));
    std::fs::create_dir_all(&args.state).unwrap_or_else(|e| die(&format!("state dir {}: {e}", args.state.display())));

    let fixed_token = args.token.is_some();
    let token = args.token.clone().unwrap_or_else(|| {
        let path = args.state.join("token");
        match std::fs::read_to_string(&path) {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                let t = random_token();
                write_private(&path, t.as_bytes()).unwrap_or_else(|e| die(&format!("write {}: {e}", path.display())));
                t
            }
        }
    });
    let identity = tls::load_or_create(&args.state.join("tls")).unwrap_or_else(|e| die(&e.to_string()));

    let fp = match &args.fingerprint {
        Some(p) => profile::read_file(p).unwrap_or_else(|e| die(&format!("fingerprint {}: {e}", p.display()))),
        None => {
            eprintln!("facet-server: no --fingerprint given; the browser runs with its default (Linux) identity");
            profile::Fingerprint { env: HashMap::new(), prefs: serde_json::Map::new() }
        }
    };
    // The headless screen is the fingerprint's screen: popups are kept
    // inside it, and pages compare it with the window size.
    let fp_screen = profile::screen(&fp.env);
    let screen = (
        args.width.or(fp_screen.map(|s| s.0)).unwrap_or(1920),
        args.height.or(fp_screen.map(|s| s.1)).unwrap_or(1080),
    );
    eprintln!("facet-server {}: headless screen {}x{}", env!("CARGO_PKG_VERSION"), screen.0, screen.1);

    let default_cfg = browser::Config {
        binary: binary.clone(),
        profile: args.profile.clone().unwrap_or_else(|| args.state.join("profile")),
        run_dir: args.state.join("run").join(profile::DEFAULT_ID),
        downloads: args.state.join("downloads").join(profile::DEFAULT_ID),
        env: fp.env,
        prefs: fp.prefs,
        screen,
        start_url: args.url.clone(),
        pulse_server: None,
        profile_id: profile::DEFAULT_ID.into(),
        profile_name: "default".into(),
    };
    // Single-browser servers kept these directly in the state directory.
    for old in ["run", "downloads", "audio"] {
        let dir = args.state.join(old);
        if dir.join("wr.fifo").exists() || dir.join("pulse.sock").exists() || dir.join("facet.pa").exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    let generator = profile::Generator::new(&args.state, &binary);
    let browsers = Browsers::new(args.state.clone(), default_cfg, generator, args.audio, args.max_log_mb << 20, args.max_browsers);
    browsers.restore();
    exit_on_signal(browsers.clone());

    let listener = TcpListener::bind(&args.listen).unwrap_or_else(|e| die(&format!("listen on {}: {e}", args.listen)));
    // The port clients reach (differs behind NAT or a Docker port mapping).
    let port = args.public_port.or(listener.local_addr().ok().map(|a| a.port())).unwrap_or(facet_proto::DEFAULT_PORT);
    let host = args.public_host.clone().or_else(guess_public_host).unwrap_or_else(|| "SERVER-IP".into());
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
    let base = Link { token: String::new(), server: format!("{host}:{port}"), cert: identity.fingerprint.clone(), profile: None };
    let access = Arc::new(Access::new(token, fixed_token, args.state.clone(), base));
    eprintln!("facet-server: listening on {} (TLS), at most {} browsers", args.listen, browsers.max);
    eprintln!("facet-server: client link (keep it secret, it grants control of the browser):");
    eprintln!("    {}", access.main_link().to_url());
    let control = Arc::new(control::Control {
        stats: sysstats::Stats::start(browsers.clone(), &args.state),
        browsers: browsers.clone(),
        access: access.clone(),
        started: Instant::now(),
        transfers: profiledata::Transfers::new(args.state.join("xfer")),
    });

    let server = Arc::new(Server { browsers, control, uploads: files::Uploads::new(args.state.join("uploads")), access, tls: identity.config });
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let s = server.clone();
        thread::spawn(move || {
            if let Err(e) = s.serve(stream) {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    eprintln!("facet-server: connection: {e}");
                }
            }
        });
    }
}

/// A viewer's stream: a sequence of zstd frames. Live data goes through a
/// streaming encoder; sealed log segments (complete zstd frames) are copied
/// in between, which ends the current encoder frame first.
struct ViewWriter<W: Write> {
    enc: Option<zstd::stream::write::Encoder<'static, W>>,
    out: Option<W>,
}

impl<W: Write> ViewWriter<W> {
    fn new(w: W) -> std::io::Result<Self> {
        Ok(ViewWriter { enc: Some(zstd::stream::write::Encoder::new(w, 3)?), out: None })
    }

    fn raw(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.enc.is_none() {
            let w = self.out.take().expect("writer");
            self.enc = Some(zstd::stream::write::Encoder::new(w, 3)?);
        }
        self.enc.as_mut().unwrap().write_all(data)
    }

    fn sealed(&mut self, data: &[u8]) -> std::io::Result<()> {
        if let Some(e) = self.enc.take() {
            self.out = Some(e.finish()?);
        }
        self.out.as_mut().unwrap().write_all(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match (&mut self.enc, &mut self.out) {
            (Some(e), _) => e.flush(),
            (None, Some(w)) => w.flush(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn view_writer_mixes_frames() {
        let mut w = ViewWriter::new(Vec::new()).unwrap();
        w.raw(b"magic-").unwrap();
        w.flush().unwrap();
        w.sealed(&zstd::bulk::compress(b"sealed-one-", 3).unwrap()).unwrap();
        w.sealed(&zstd::bulk::compress(b"sealed-two-", 3).unwrap()).unwrap();
        w.raw(b"live").unwrap();
        w.flush().unwrap();
        let bytes = w.enc.take().unwrap().finish().unwrap();
        let mut d = zstd::stream::read::Decoder::new(&bytes[..]).unwrap();
        let mut s = String::new();
        d.read_to_string(&mut s).unwrap();
        assert_eq!(s, "magic-sealed-one-sealed-two-live");
    }
}
