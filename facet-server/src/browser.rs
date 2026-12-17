/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Runs the browser: starts it, restarts it when it exits or when asked to,
//! reads its recorder stream into the log and talks to its input server.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use facet_proto::{frame, KIND_EVENT, KIND_RECORD};

use crate::hub::Shared;

/// Recorder stream header (`webrender::nvr::MAGIC`); bumped by the gecko
/// patch whenever the record format changes.
/// Set in a record's length word: a video plane follows instead of a record
/// (`webrender::nvr::VIDEO_FLAG`).
const VIDEO_FLAG: u32 = 0x8000_0000;
/// Set in a length word: an input time follows (`webrender::nvr::INPUT_FLAG`),
/// a little-endian u64 of wall-clock ns: the newest input the page had
/// handled when it painted what the next record carries (see `Echo`).
const INPUT_FLAG: u32 = 0x4000_0000;

pub const MAGIC: &[u8; 8] = b"WRNVR\0\0\x03";

#[derive(Clone)]
pub struct Config {
    pub binary: PathBuf,
    pub profile: PathBuf,
    pub run_dir: PathBuf,
    pub downloads: PathBuf,
    pub env: HashMap<String, String>,
    pub prefs: serde_json::Map<String, serde_json::Value>,
    pub screen: (u32, u32),
    pub start_url: Option<String>,
    pub pulse_server: Option<String>,
    /// The profile (fingerprint) this browser runs as: `default` for the
    /// one given on the command line, else the id a client launched.
    pub profile_id: String,
    pub profile_name: String,
}

/// The current browser run, as far as clients are concerned.
pub struct Browser {
    pub shared: Arc<Shared>,
    /// Private workspace request/reply correlation, separate from view streams.
    pub mailbox: crate::workspace::Mailbox,
    pub streams: Mutex<crate::workspace_stream::Registry>,
    /// Line-oriented link to the input server inside the browser.
    input: Mutex<Option<TcpStream>>,
    restart: AtomicBool,
    /// Stopped by a client: no browser runs until the next launch.
    paused: AtomicBool,
    /// Closed for good: the supervisor ends.
    retired: AtomicBool,
    /// Process id of the running browser, 0 if none.
    pid: AtomicU32,
    run_started: Mutex<Option<Instant>>,
    /// What the next run starts with.
    cfg: Mutex<Config>,
    /// Called with every event the browser sends that is not part of the
    /// replayed state (downloads, clipboard, file picker, cursor).
    on_event: Box<dyn Fn(&Browser, serde_json::Value) + Send + Sync>,
    video: Arc<crate::video::Video>,
    /// The clients that number their input events (see `Echo`).
    echoes: Mutex<Vec<Weak<Echo>>>,
}

/// Which of a client's input events the pictures reflect, so it can measure
/// input to photon. The client numbers its input events ("q"); the server
/// notes when it handed each to the browser. Before a record, the recorder
/// says when the newest input event the page had handled before painting it
/// was made (Gecko's composition payloads: the paint that follows a handled
/// event). Every event handed over before that is reflected by the record.
#[derive(Default)]
pub struct Echo {
    /// (wall-clock ns handed to the browser, number), oldest first.
    injected: Mutex<VecDeque<(u64, u64)>>,
    /// The newest event number reflected so far; the viewer sends it on
    /// ahead of the record ({"t":"echo"}).
    pub reflected: AtomicU64,
    /// Per reflected event, in µs: handed over -> made in the browser (its
    /// input handling got to it), made -> its picture recorded. Logged
    /// every minute.
    stages: Mutex<(Vec<(u32, u32)>, Option<Instant>)>,
}

impl Echo {
    pub fn injected(&self, seq: u64) {
        let mut q = self.injected.lock().unwrap();
        q.push_back((wall_ns(), seq));
        // Events the page never painted after (nothing changed).
        while q.len() > 4096 {
            q.pop_front();
        }
    }

    fn reflect(&self, input_ns: u64) {
        let mut q = self.injected.lock().unwrap();
        let mut newest = None;
        let mut newest_at = None;
        while let Some(&(at, seq)) = q.front() {
            if at > input_ns {
                break;
            }
            newest = Some(seq);
            newest_at = Some(at);
            q.pop_front();
        }
        let Some(seq) = newest else { return };
        self.reflected.fetch_max(seq, Ordering::SeqCst);
        drop(q);
        let now = wall_ns();
        let mut st = self.stages.lock().unwrap();
        let (v, since) = &mut *st;
        let since = *since.get_or_insert_with(Instant::now);
        if let Some(at) = newest_at {
            let us = |ns: u64| (ns / 1000).min(u32::MAX as u64) as u32;
            v.push((us(input_ns.saturating_sub(at)), us(now.saturating_sub(input_ns))));
        }
        if since.elapsed() >= Duration::from_secs(60) && !v.is_empty() {
            let pick = |f: fn(&(u32, u32)) -> u32| {
                let mut x: Vec<u32> = v.iter().map(f).collect();
                x.sort_unstable();
                let p = |q: f64| x[((x.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0;
                format!("median {:.1} ms, p95 {:.1} ms", p(0.5), p(0.95))
            };
            eprintln!(
                "facet-server: input handled by the browser after {}; its picture recorded after {} ({} pictures)",
                pick(|s| s.0),
                pick(|s| s.1),
                v.len()
            );
            v.clear();
            st.1 = Some(Instant::now());
        }
    }
}

fn wall_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

impl Browser {
    pub fn new(
        shared: Arc<Shared>,
        cfg: Config,
        on_event: Box<dyn Fn(&Browser, serde_json::Value) + Send + Sync>,
    ) -> Self {
        let video = crate::video::Video::new(shared.clone());
        Browser {
            shared,
            mailbox: Default::default(),
            streams:Default::default(),
            input: Mutex::new(None),
            restart: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            pid: AtomicU32::new(0),
            run_started: Mutex::new(None),
            cfg: Mutex::new(cfg),
            on_event,
            video,
            echoes: Mutex::new(Vec::new()),
        }
    }

    pub fn config(&self) -> Config {
        self.cfg.lock().unwrap().clone()
    }

    /// Starts a new run with `cfg` (another profile or fingerprint).
    pub fn reconfigure(&self, cfg: Config) {
        *self.cfg.lock().unwrap() = cfg;
        self.paused.store(false, Ordering::SeqCst);
        self.request_restart();
    }

    /// Stops the browser until the next `reconfigure` or `resume`.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.request_restart();
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Stops the browser for good (its sound and video threads end too).
    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        self.shared.close();
        self.pause();
    }

    /// For control `info` / `stats`.
    pub fn to_json(&self) -> serde_json::Value {
        let cfg = self.config();
        let hub = self.shared.lock();
        serde_json::json!({
            "state": if self.paused() { "stopped" } else if self.pid().is_some() { "running" } else { "starting" },
            "pid": self.pid(),
            "uptime": self.run_time().map(|d| d.as_secs()),
            "generation": hub.generation,
            "viewers": hub.viewers.len(),
            "log_bytes": hub.bytes,
            "profile": {"id": cfg.profile_id, "name": cfg.profile_name},
            "screen": [cfg.screen.0, cfg.screen.1],
        })
    }

    /// The running browser's process id.
    pub fn pid(&self) -> Option<u32> {
        Some(self.pid.load(Ordering::SeqCst)).filter(|&p| p != 0)
    }

    /// How long the current run has been going.
    pub fn run_time(&self) -> Option<Duration> {
        self.run_started.lock().unwrap().map(|t| t.elapsed())
    }

    pub fn screen(&self) -> (u32, u32) {
        self.cfg.lock().unwrap().screen
    }

    /// Whether it was handed to the browser.
    pub fn send_input(&self, v: &serde_json::Value) -> bool {
        if (v["t"] == "workspace") != crate::workspace::enabled() { return false; }
        let line = ascii_json(v);
        let mut input = self.input.lock().unwrap();
        if let Some(stream) = input.as_mut() {
            if stream.write_all(line.as_bytes()).and_then(|_| stream.write_all(b"\n")).is_err() {
                eprintln!("facet-server: input link lost");
                *input = None;
            } else {
                return true;
            }
        }
        false
    }

    /// A client that numbers its input events: their echoes go to it.
    pub fn watch_echo(&self) -> Arc<Echo> {
        let e = Arc::new(Echo::default());
        let mut list = self.echoes.lock().unwrap();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&e));
        e
    }

    fn reflect(&self, input_ns: u64) {
        for e in self.echoes.lock().unwrap().iter().filter_map(Weak::upgrade) {
            e.reflect(input_ns);
        }
    }

    /// Asks the supervisor for a fresh browser run (the session is restored).
    pub fn request_restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
    }

    /// Window size a client asked for, kept between a usable minimum and the
    /// (fingerprint) screen: a real window is never larger than its screen.
    pub fn clamp_size(&self, w: u64, h: u64) -> (u64, u64) {
        let (sw, sh) = self.screen();
        let (sw, sh) = (sw as u64, sh as u64);
        (w.clamp(400.min(sw), sw), h.clamp(300.min(sh), sh))
    }
}

/// JSON with every non-ASCII character escaped, so the browser side can read
/// it as a byte string.
pub fn ascii_json(v: &serde_json::Value) -> String {
    let s = v.to_string();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{:04x}", u));
            }
        }
    }
    out
}

/// Preferences every run needs, on top of the fingerprint's.
fn facet_prefs(cfg: &Config) -> Vec<(&'static str, serde_json::Value)> {
    use serde_json::json;
    vec![
        // A remote browser is a long-lived session: restore the tabs after a
        // restart (crash, update, memory cap).
        ("browser.startup.page", json!(3)),
        ("browser.sessionstore.resume_from_crash", json!(true)),
        ("browser.sessionstore.max_resumed_crashes", json!(-1)),
        // Keep session cookies (and sessionStorage) across those restarts:
        // Camoufox sets 2, under which every restart signed the user out of
        // sites whose login lives in a session cookie (no "remember me").
        ("browser.sessionstore.privacy_level", json!(0)),
        // One window: links and scripts that open windows open tabs instead
        // (the client shows one window).
        ("browser.link.open_newwindow", json!(3)),
        ("browser.link.open_newwindow.restriction", json!(0)),
        // Downloads land in one directory and are passed on to the client.
        ("browser.download.dir", json!(cfg.downloads.to_string_lossy())),
        ("browser.download.folderList", json!(2)),
        ("browser.download.useDownloadDir", json!(true)),
        ("browser.download.always_ask_before_handling_new_types", json!(false)),
        ("browser.download.start_downloads_in_tmp_dir", json!(false)),
        ("browser.shell.checkDefaultBrowser", json!(false)),
        ("browser.tabs.warnOnClose", json!(false)),
        // Ctrl+Q would end the remote browser for everyone (it restarts).
        ("browser.quitShortcut.disabled", json!(true)),
        // Ctrl+W on the last tab would close the only window, which ends
        // the remote browser too (it restarts): leave an empty tab instead.
        // Closing the client's window is the local way to close it.
        ("browser.tabs.closeWindowWithLastTab", json!(false)),
        // The download panel is enough; the files go to the client anyway.
        ("browser.download.alwaysOpenPanel", json!(true)),
        // The client sets the scale per window; start at 1 (no stale value).
        ("layout.css.devPixelsPerPx", json!("-1.0")),
        // Pre-render a larger displayport around the viewport so fast local
        // scroll prediction on high-RTT links does not expose blank areas.
        ("apz.y_skate_size_multiplier", json!("4.0")),
        ("apz.y_stationary_size_multiplier", json!("3.5")),
        ("apz.x_skate_size_multiplier", json!("2.0")),
        ("apz.displayport_expiry_ms", json!(15000)),
        // Stop the browser from repainting and streaming a WebRender frame
        // every 500 ms solely to blink the text caret; the client blinks the
        // caret locally with zero network traffic (browser-UI only, invisible to pages).
        ("ui.caretBlinkTime", json!(0)),
    ]
}

/// Writes `user.js`, which Firefox applies at every start.
fn write_user_js(cfg: &Config) -> std::io::Result<()> {
    let mut s = String::from("// Written by facet-server at every browser start; edits are lost.\n");
    let mut seen = std::collections::HashSet::new();
    for (k, v) in facet_prefs(cfg) {
        seen.insert(k.to_string());
        s.push_str(&format!("user_pref({}, {});\n", serde_json::Value::from(k), v));
    }
    for (k, v) in &cfg.prefs {
        if !seen.contains(k) {
            s.push_str(&format!("user_pref({}, {});\n", serde_json::Value::from(k.as_str()), v));
        }
    }
    std::fs::write(cfg.profile.join("user.js"), s)
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("read /dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Reads `<profile>/facet-canvas-seed`, creating a random 128-bit hex seed on
/// first start so Firefox's `EfficientCanvasRandomization` stays deterministic
/// across restarts for this profile while remaining distinct across profiles.
fn load_or_create_canvas_seed(profile: &Path) -> std::io::Result<String> {
    let path = profile.join("facet-canvas-seed");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let seed = random_hex(16);
    std::fs::write(&path, format!("{seed}\n"))?;
    Ok(seed)
}

fn start(cfg: &Config, fifo: &Path, input_port: u16, input_token: &str) -> std::io::Result<Child> {
    std::fs::create_dir_all(&cfg.profile)?;
    std::fs::create_dir_all(&cfg.downloads)?;
    let mut cfg = cfg.clone();
    crate::profile::strip_canvas_placeholders(&mut cfg.env, &mut cfg.prefs);
    let canvas_seed = load_or_create_canvas_seed(&cfg.profile)?;
    write_user_js(&cfg)?;
    let mut cmd = Command::new(&cfg.binary);
    crate::die_with_server(&mut cmd);
    cmd.arg("--headless").arg("--no-remote").arg("-profile").arg(&cfg.profile);
    // The start page only for a new profile; afterwards the session is restored.
    if let Some(u) = &cfg.start_url {
        if !cfg.profile.join("sessionstore.jsonlz4").exists() && !cfg.profile.join("sessionstore-backups").exists() {
            cmd.arg(u);
        }
    }
    cmd.envs(&cfg.env)
        .env("MOZ_FACET_CANVAS_SEED", &canvas_seed)
        .env("MOZ_HEADLESS_WIDTH", cfg.screen.0.to_string())
        .env("MOZ_HEADLESS_HEIGHT", cfg.screen.1.to_string())
        .env("MOZ_NVR_PIPE", fifo)
        .env("MOZ_NVR_INPUT_PORT", input_port.to_string())
        .env("MOZ_NVR_INPUT_TOKEN", input_token)
        .env("MOZ_CRASHREPORTER_DISABLE", "1")
        .env_remove("MOZ_NVR_DUMP_DIR")
        .stdin(Stdio::null());
    match &cfg.pulse_server {
        Some(s) => cmd.env("PULSE_SERVER", s),
        None => cmd.env_remove("PULSE_SERVER"),
    };
    if crate::workspace::enabled() {
        cmd.env("FACET_WORKSPACES","1");
        cmd.env("FACET_WORKSPACE_AUDIO", if cfg.pulse_server.is_some() { "1" } else { "0" });
    } else {
        cmd.env_remove("FACET_WORKSPACES");
    }
    cmd.spawn()
}

/// Runs the browser until it is retired: restarts it when it exits (with
/// back-off when it keeps crashing) or when a restart is requested.
pub fn supervise(browser: Arc<Browser>) {
    let mut generation = 0u64;
    let mut delay = Duration::from_secs(1);
    loop {
        if browser.paused() {
            // Viewers of the stopped run reconnect and wait for the next.
            generation += 1;
            browser.shared.new_generation(generation);
            browser.streams.lock().unwrap().reset(generation);
            *browser.input.lock().unwrap() = None;
            if browser.retired.load(Ordering::SeqCst) {
                return;
            }
            eprintln!("facet-server: browser stopped");
            while browser.paused() && !browser.retired.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(200));
            }
            if browser.retired.load(Ordering::SeqCst) {
                return;
            }
        }
        let cfg = browser.config();
        generation += 1;
        browser.restart.store(false, Ordering::SeqCst);
        browser.shared.new_generation(generation);
        browser.streams.lock().unwrap().reset(generation);
        *browser.input.lock().unwrap() = None;

        let _ = std::fs::remove_dir_all(&cfg.run_dir);
        std::fs::create_dir_all(&cfg.run_dir).expect("create run dir");
        let fifo = cfg.run_dir.join("wr.fifo");
        let ok = Command::new("mkfifo").arg("-m").arg("600").arg(&fifo).status().map(|s| s.success());
        assert!(matches!(ok, Ok(true)), "mkfifo failed");
        let input_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let input_token = random_hex(16);

        let started = Instant::now();
        let mut child = match start(&cfg, &fifo, input_port, &input_token) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("facet-server: cannot start the browser {}: {e}", cfg.binary.display());
                backoff(&browser, delay);
                delay = (delay * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        eprintln!(
            "facet-server: browser run {generation} started (pid {}, profile {} \"{}\")",
            child.id(),
            cfg.profile_id,
            cfg.profile_name
        );
        browser.pid.store(child.id(), Ordering::SeqCst);
        *browser.run_started.lock().unwrap() = Some(started);
        {
            let b = browser.clone();
            let f = fifo.clone();
            thread::spawn(move || record_reader(b, generation, f));
            let b = browser.clone();
            thread::spawn(move || input_link(b, generation, input_port, input_token));
        }

        let status = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break Some(status);
            }
            if browser.restart.load(Ordering::SeqCst) {
                break None;
            }
            thread::sleep(Duration::from_millis(200));
        };
        match status {
            Some(s) => eprintln!("facet-server: browser exited ({s})"),
            None => {
                eprintln!("facet-server: {} the browser", if browser.paused() { "stopping" } else { "restarting" });
                stop(&mut child, &browser);
            }
        }
        browser.pid.store(0, Ordering::SeqCst);
        *browser.run_started.lock().unwrap() = None;
        // A reader still blocked opening the FIFO (browser died before its
        // first frame) is released by opening the write end once.
        let _ = std::fs::OpenOptions::new().write(true).custom_flags_nonblock().open(&fifo);
        if status.is_some() && started.elapsed() < Duration::from_secs(30) {
            backoff(&browser, delay);
            delay = (delay * 2).min(Duration::from_secs(60));
        } else {
            delay = Duration::from_secs(1);
        }
    }
}

/// Waits before starting again after a failure; a restart request (e.g. a
/// client launching another profile) ends the wait.
fn backoff(browser: &Browser, delay: Duration) {
    let end = Instant::now() + delay;
    while Instant::now() < end && !browser.restart.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(200));
    }
}

trait NonBlock {
    fn custom_flags_nonblock(&mut self) -> &mut Self;
}

impl NonBlock for std::fs::OpenOptions {
    fn custom_flags_nonblock(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.custom_flags(libc::O_NONBLOCK)
    }
}

/// Request a normal dedicated-runtime shutdown, with SIGTERM / SIGKILL fallback.
fn stop(child: &mut Child, browser: &Browser) {
    // Ask Firefox to close normally so sessionstore includes recent windows.
    // SIGTERM alone can leave the most recent session checkpoint behind.
    if crate::workspace::enabled() {
        let result=browser.mailbox.request(&serde_json::json!({"op":"shutdown"}),|v|browser.send_input(v));
        if result.is_ok() {
            let deadline=Instant::now()+Duration::from_secs(5);
            while Instant::now()<deadline {
                if matches!(child.try_wait(),Ok(Some(_))){return;}
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads the recorder's FIFO into the log of run `generation`.
fn record_reader(browser: Arc<Browser>, generation: u64, fifo: PathBuf) {
    // Blocks until the browser opens the pipe (on its first transaction).
    let Ok(file) = File::open(&fifo) else { return };
    unsafe {
        // Bigger pipe buffer: fewer stalls of the browser's compositor thread.
        use std::os::fd::AsRawFd;
        libc::fcntl(file.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20);
    }
    let mut r = BufReader::with_capacity(1 << 20, file);
    let mut magic = [0u8; 8];
    if r.read_exact(&mut magic).is_err() {
        return;
    }
    if &magic != MAGIC {
        eprintln!("facet-server: the browser's recorder has a different format; install the browser and server from the same release");
        std::process::exit(1);
    }
    eprintln!("facet-server: browser is streaming");
    // Debugging aid: FACET_SERVER_DUMP=<file> keeps a copy for facet-replay.
    let mut dump = std::env::var_os("FACET_SERVER_DUMP").map(|p| {
        let mut f = BufWriter::new(File::create(p).expect("create FACET_SERVER_DUMP"));
        f.write_all(MAGIC).unwrap();
        f
    });
    let mut n = 0u64;
    let mut refiner = crate::images::Refiner::spawn(browser.shared.clone(), generation);
    loop {
        let mut len = [0u8; 4];
        if r.read_exact(&mut len).is_err() {
            break;
        }
        let word = u32::from_le_bytes(len);
        if word & INPUT_FLAG != 0 {
            let mut t = [0u8; 8];
            if word & !INPUT_FLAG != 8 || r.read_exact(&mut t).is_err() {
                break;
            }
            // Before the record is logged, so its viewers see the echo first.
            browser.reflect(u64::from_le_bytes(t));
            continue;
        }
        let mut buf = vec![0u8; (word & !VIDEO_FLAG) as usize];
        if r.read_exact(&mut buf).is_err() {
            break;
        }
        if word & VIDEO_FLAG != 0 {
            if crate::workspace::enabled(){browser.streams.lock().unwrap().video(generation,buf);}
            else {browser.video.push(generation, &buf);}
            continue;
        }
        if let Some(f) = dump.as_mut() {
            let _ = f.write_all(&len).and_then(|_| f.write_all(&buf)).and_then(|_| f.flush());
        }
        if crate::workspace::enabled(){
            crate::workspace_stream::Registry::ingest(&browser.streams, generation, &buf);
            continue;
        }
        let r = match crate::images::rewrite(&buf) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("facet-server: undecodable record ({e}); passed on as is");
                crate::images::Rewritten {
                    frames: vec![frame(KIND_RECORD, &buf)],
                    fonts: Vec::new(),
                    deferred: Vec::new(),
                    touched_keys: Vec::new(),
                    deleted_keys: Vec::new(),
                }
            }
        };
        for (hash, data) in &r.fonts {
            browser.shared.add_font(generation, *hash, data.clone());
        }
        refiner.log_and_enqueue(&browser.shared, generation, r);
        browser.shared.maybe_compact(generation);
        n += 1;
        if n % 5000 == 0 {
            eprintln!("facet-server: {n} records, log {} MiB stored (compressed)", browser.shared.lock().bytes >> 20);
        }
    }
}

/// Events that describe the browser's current state are replayed to late
/// joiners; everything else only goes to the clients connected now.
fn replayed(t: &str) -> bool {
    matches!(t, "title" | "popups")
}

/// Connects to the browser's input server and relays its events.
fn input_link(browser: Arc<Browser>, generation: u64, port: u16, token: String) {
    let stream = loop {
        if browser.shared.lock().generation != generation {
            return;
        }
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) => thread::sleep(Duration::from_millis(250)),
        }
    };
    let _ = stream.set_nodelay(true);
    let mut w = stream.try_clone().unwrap();
    if w.write_all(format!("{token}\n").as_bytes()).is_err() {
        return;
    }
    *browser.input.lock().unwrap() = Some(w);
    eprintln!("facet-server: input link up");
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if browser.shared.lock().generation != generation {
            break;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let t = v["t"].as_str().unwrap_or("");
        if t == "workspace-reply" {
            browser.mailbox.receive(v);
        } else if t=="workspace-audio" && crate::workspace::enabled() {
            if let Some(ws) = v["ws"].as_str() {
                let stream = browser.streams.lock().unwrap().get(ws);
                if let Some(stream) = stream { stream.audio(&v); }
            }
        } else if t=="workspace-surfaces" {
            browser.streams.lock().unwrap().manifest(generation,v);
        } else if t=="workspace-closed" {
            if let Some(ws)=v["ws"].as_str(){browser.streams.lock().unwrap().remove(ws);}
        } else if crate::workspace::enabled() {
            // No global events, clipboard or file broadcasts in dedicated mode.
            continue;
        } else if t == "log" {
            eprintln!("facet-server: browser: {}", v["s"].as_str().unwrap_or(""));
        } else if replayed(t) {
            browser.shared.log(generation, frame(KIND_EVENT, line.as_bytes()));
        } else {
            (browser.on_event)(&browser, v);
        }
    }
    eprintln!("facet-server: input link closed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_reflects_the_input_handed_over_before_the_paint() {
        let e = Echo::default();
        e.injected.lock().unwrap().extend([(100, 1), (200, 2), (300, 3)]);
        // A paint after input made at 250 (the browser got event 2 at 200).
        e.reflect(250);
        assert_eq!(e.reflected.load(Ordering::SeqCst), 2);
        // An older input time never moves it back.
        e.reflect(150);
        assert_eq!(e.reflected.load(Ordering::SeqCst), 2);
        e.reflect(300);
        assert_eq!(e.reflected.load(Ordering::SeqCst), 3);
        assert!(e.injected.lock().unwrap().is_empty());
    }
}
