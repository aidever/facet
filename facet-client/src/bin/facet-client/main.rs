/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! facet-client: shows a remote Camoufox served by facet-server.
//!
//! ```text
//! facet-client [facet://TOKEN@HOST:PORT?cert=...] [--width W --height H] [--title LABEL] [--set KEY=VALUE]
//! facet-client core [--dir DIR] [--controller ADDR] [--secret S]     local HTTP API, see `headless`
//! ```
//!
//! Without a link on the command line the link comes from `facet-client.ini`
//! (see `config`); on first start a link in the clipboard is offered.
//!
//! The browser is drawn locally by WebRender (SWGL) from the transaction
//! stream; input, clipboard and uploads go back as JSON lines; the browser's
//! sound, cursor and downloads come with the stream. The remote browser
//! window follows the client window's size (inside the fingerprint's
//! screen), so the page is shown 1:1 and sharp. Lost connections are
//! re-established automatically.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod audio;
mod clip;
mod merge;
mod config;
mod diag;
mod files;
mod fontcache;
mod headless;
mod hud;
mod imgcache;
mod local_os;
mod net;
mod predict;
mod video;

use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Read};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::rc::Rc;
use std::time::{Duration, Instant};

use diag::log;
use net::Outbox;
use facet::webrender::api::DocumentId;
use facet::gpu::{Gpu, GpuTarget};
use facet::{EngineMsg, Frame, Session};
use facet_proto::{Link, AUDIO_DGRAM_MAGIC, KIND_AUDIO, KIND_EVENT, KIND_FILE, KIND_FONT, KIND_FONT_DATA, KIND_IMAGE, KIND_IMAGE_REF, KIND_RECORD, KIND_RECORD_VDIFF, KIND_RECORD_XOR, KIND_VIDEO};
use serde_json::json;
use sha2::{Digest, Sha256};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Icon, UserAttentionType, Window, WindowId};

const APP: &str = "Facet";
/// `--title`: shown after the page title (e.g. the server's name).
static LABEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// The current connection's engine (wheel turns go there for local scrolling).
static ENGINE: Mutex<Option<mpsc::Sender<EngineMsg>>> = Mutex::new(None);
/// Live cross-border optimization counters displayed in the performance HUD.
static IMG_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static IMG_CACHE_TOTAL: AtomicU64 = AtomicU64::new(0);
static DUP_WINS: AtomicU64 = AtomicU64::new(0);

/// Local instant zoom preview while waiting for the server's crisp re-render.
#[derive(Clone, Copy)]
struct ZoomPreview {
    factor: f64,
    anchor: (f64, f64),
    target_q: u64,
    since: Instant,
}

/// When the GPU draws the window itself, from the engine thread (see
/// `Session::compose`): the window's size, where the picture sits in it.
struct Screen {
    presents: AtomicBool,
    /// Width << 32 | height, physical pixels.
    size: AtomicU64,
    placement: Mutex<Placement>,
    /// Typing drawn before the page shows it (see `predict`).
    overlay: Mutex<Option<facet::Overlay>>,
    /// Window-space HUD overlays (connecting card, toasts, stats panel).
    hud: Mutex<Vec<facet::Overlay>>,
    /// Local instant zoom transform (cleared once `built_echo >= target_q`).
    zoom: Mutex<Option<ZoomPreview>>,
    /// While actively resizing the window, keep the old frame anchored at (0,0)
    /// 1:1 until the server's new-size frame arrives (prevents center-scale jitter).
    resizing_until: Mutex<Option<Instant>>,
}

static SCREEN: Screen = Screen {
    presents: AtomicBool::new(false),
    size: AtomicU64::new(0),
    placement: Mutex::new(Placement { scale: 1.0, ox: 0.0, oy: 0.0 }),
    overlay: Mutex::new(None),
    hud: Mutex::new(Vec::new()),
    zoom: Mutex::new(None),
    resizing_until: Mutex::new(None),
};

impl Screen {
    fn set_size(&self, s: PhysicalSize<u32>) {
        self.size.store((s.width as u64) << 32 | s.height as u64, Ordering::SeqCst);
    }
    fn size(&self) -> (u32, u32) {
        let v = self.size.load(Ordering::SeqCst);
        ((v >> 32) as u32, v as u32)
    }
    /// Asks the engine to draw the window again.
    fn repaint(&self) {
        if let Some(tx) = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send(EngineMsg::Repaint);
        }
    }
    /// Applies an immediate local zoom multiplier anchored at window pixel `anchor`.
    fn nudge_zoom(&self, mul: f64, anchor: (f64, f64), target_q: u64) {
        let mut slot = self.zoom.lock().unwrap_or_else(|e| e.into_inner());
        let factor = slot.map_or(1.0, |z| z.factor) * mul;
        *slot = Some(ZoomPreview {
            factor: factor.clamp(0.5, 2.5),
            anchor,
            target_q,
            since: Instant::now(),
        });
    }
    /// Returns the active local zoom preview, expiring stale previews after 900 ms.
    fn active_zoom(&self) -> Option<ZoomPreview> {
        let mut slot = self.zoom.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(z) = *slot {
            if z.since.elapsed() > Duration::from_millis(900) {
                *slot = None;
                return None;
            }
            return Some(z);
        }
        None
    }
    /// Clears the local zoom preview once the server's frame reflects `target_q`.
    fn settle_zoom(&self, built_echo: u64) {
        let mut slot = self.zoom.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(z) = *slot {
            if (built_echo > 0 && built_echo >= z.target_q) || z.since.elapsed() > Duration::from_millis(900) {
                *slot = None;
            }
        }
    }
    fn mark_resizing(&self, dur: Duration) {
        *self.resizing_until.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + dur);
    }
    fn clear_resizing(&self) {
        *self.resizing_until.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    fn is_resizing(&self) -> bool {
        let mut slot = self.resizing_until.lock().unwrap_or_else(|e| e.into_inner());
        match *slot {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                *slot = None;
                false
            }
            None => false,
        }
    }
}
/// macOS: Command acts as Control in the (Windows-identity) browser, so the
/// usual shortcuts (Cmd+C, Cmd+T, ...) do what a Mac user expects.
const MAC: bool = cfg!(target_os = "macos");
/// The server pings every 15 s; this much silence means the link is dead.
const VIEW_TIMEOUT: Duration = Duration::from_secs(45);

/// Records the record-gate thread may hand the engine ahead of what it has
/// drawn (a record counts until WebRender has built its frame and the
/// engine has drawn it). Beyond that, only the record-gate pauses; the `net`
/// thread keeps draining `pong`, `echo`, `cursor`, `caret`, `audio`, and
/// `video` with zero head-of-line blocking.
const MAX_PENDING_RECORDS: usize = 4;
/// A document whose frame does not come this long after its records (in
/// case WebRender built one frame for several) no longer holds them back.
const BUILD_STALL: Duration = Duration::from_millis(250);

/// A random number for session ids: std's random hash keys, mixed with the time.
fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.write_u32(std::process::id());
    h.finish()
}

/// Records handed to the engine and not yet drawn (see `MAX_PENDING_RECORDS`).
#[derive(Default)]
struct Backlog {
    records: Mutex<usize>,
    drawn: Condvar,
}

impl Backlog {
    /// Waits while the engine is too far behind; false once `alive` ends.
    fn wait_for_room(&self, alive: &AtomicBool) -> bool {
        let mut n = self.records.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= MAX_PENDING_RECORDS {
            if !alive.load(Ordering::Relaxed) {
                return false;
            }
            n = self.drawn.wait_timeout(n, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    fn handed(&self) {
        *self.records.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    }

    fn drawn(&self, n: usize) {
        let mut r = self.records.lock().unwrap_or_else(|e| e.into_inner());
        *r = r.saturating_sub(n);
        self.drawn.notify_all();
    }
}
/// Input pings carry an id the server answers on the view stream (servers
/// before 1.3.1 do not), measuring the latency shown in the title.
const PING_EVERY: Duration = Duration::from_secs(2);

enum UserEvent {
    Frame,
    /// The GPU presented a picture (`SCREEN`): no redraw needed.
    Presented,
    Title(String),
    Connected,
    /// The server is replaying the session's past (true) or has caught up.
    Loading(bool),
    Disconnected(String),
    Fatal(String),
    Clip(clip::Contents),
    Cursor(u32),
    /// Visible enabled menuitem rects `(x, y, w, h)` in browser device pixels
    /// for open `<select>` dropdowns and context menus (0 ms local hover).
    MenuItems(Vec<(i32, i32, i32, i32)>),
    /// Where the focused editable's caret is in the browser window (device
    /// pixels: x, y, w, h), or None when nothing editable has focus.
    Caret(Option<(f64, f64, f64, f64)>, Option<predict::Style>, Option<predict::Line>),
    Pick(serde_json::Value),
    Fullscreen(bool),
    DownloadProgress { name: String, received: u64, total: u64, bps: u64 },
    Downloaded { path: PathBuf, size: u64 },
    RevealDownload(String),
    UploadProgress { files: usize, sent: u64, total: u64 },
    Notify { title: String, body: String },
    ExternalUrl(String),
    /// Measured round trip (input -> server -> view stream), or None when
    /// unknown (disconnected).
    Latency(Option<Duration>),
    /// How old the pictures shown lately were (median), see `PictureAges`.
    PictureAge(Duration),
    /// What the link's token allows: admin, use or view (watch only).
    Access(String),
}

fn fail(msg: String) -> ! {
    log(&format!("error: {msg}"));
    diag::message_box(&msg);
    std::process::exit(1);
}

/// How a connection ended.
enum End {
    /// Try again.
    Retry(String),
    /// The server rejected the client before streaming (wrong token).
    Rejected,
    /// Retrying cannot help (certificate mismatch, protocol version).
    Fatal(String),
}

/// The `gpu` setting: `auto` (the GPU unless its driver renders in
/// software), `on`, `off` (SWGL).
#[derive(Clone, Copy, PartialEq, Debug)]
enum GpuMode {
    Auto,
    On,
    Off,
}

/// The GPU context for the renderers, made on this (the engine) thread;
/// None: SWGL.
fn start_gpu(mode: GpuMode, target: Option<GpuTarget>) -> Option<Rc<Gpu>> {
    if mode == GpuMode::Off {
        log("rendering: SWGL (gpu = off)");
        return None;
    }
    let Some(target) = target else {
        log("rendering: SWGL (no window handles for a GPU context)");
        return None;
    };
    match Gpu::new(target) {
        Ok(g) if mode == GpuMode::Auto && g.is_software() => {
            log(&format!("rendering: SWGL (the GPU driver renders in software: {}; gpu = on uses it anyway)", g.renderer));
            None
        }
        Ok(g) => {
            let how = if g.presents() { "drawing the window directly" } else { "pictures read back" };
            log(&format!("rendering: GPU, {} ({}), {how}", g.renderer, g.version));
            Some(Rc::new(g))
        }
        Err(e) => {
            log(&format!("rendering: SWGL (no GPU context: {e})"));
            None
        }
    }
}

/// Persistent renderer state kept across reconnects so transient cross-border
/// drops can resume incrementally (`"resume"` cap) without a full replay.
struct ResumeCtx {
    tx: mpsc::Sender<EngineMsg>,
    rx: mpsc::Receiver<EngineMsg>,
    session: Session,
    frames: HashMap<DocumentId, Frame>,
    popups: Vec<(i32, i32, i32, i32)>,
    popup_docs: Vec<Option<DocumentId>>,
    popup_hints: Vec<Option<DocumentId>>,
    main_document:Option<DocumentId>,
    resume_pos: Option<(u64, usize)>,
}

impl ResumeCtx {
    fn new(gpu: Option<Rc<Gpu>>) -> Self {
        let (tx, rx) = mpsc::channel::<EngineMsg>();
        let session = Session::with_gpu(tx.clone(), gpu);
        ResumeCtx {
            tx,
            rx,
            session,
            frames: HashMap::new(),
            popups: Vec::new(),
            popup_docs: Vec::new(),
            popup_hints:Vec::new(),
            main_document:None,
            resume_pos: None,
        }
    }

    fn drain_stale(&self) {
        while self.rx.try_recv().is_ok() {}
    }
}

/// Keeps the client connected: connects, streams until the connection
/// ends, and reconnects with back-off. Runs the WebRender engine, so it
/// needs a large stack.
fn connection(
    link: Link,
    outbox: Arc<Outbox>,
    proxy: EventLoopProxy<UserEvent>,
    latest: Arc<Mutex<Option<Frame>>>,
    audio: Option<Arc<audio::Audio>>,
    gpu: (GpuMode, Option<GpuTarget>),
) {
    let gpu = start_gpu(gpu.0, gpu.1);
    let mut ctx = ResumeCtx::new(gpu.clone());
    let mut delay = Duration::from_secs(1);
    let mut rejected = 0;
    loop {
        let started = Instant::now();
        let end = session(&link, &outbox, &proxy, &latest, audio.clone(), gpu.clone(), &mut ctx);
        outbox.set(None);
        let why = match end {
            End::Fatal(msg) => {
                let _ = proxy.send_event(UserEvent::Fatal(msg));
                return;
            }
            End::Rejected => {
                rejected += 1;
                if rejected >= 3 {
                    let _ = proxy.send_event(UserEvent::Fatal(
                        "The server does not accept this client's link (wrong token).\n\n\
                         Get the current link with  facet-server link  on the server and update link = … in facet-client.ini."
                            .into(),
                    ));
                    return;
                }
                "the server refused the link".to_string()
            }
            End::Retry(why) => {
                rejected = 0;
                why
            }
        };
        if started.elapsed() > Duration::from_secs(30) {
            delay = Duration::from_secs(1);
        }
        log(&format!("disconnected: {why}; reconnecting in {}s", delay.as_secs()));
        let _ = proxy.send_event(UserEvent::Disconnected(why));
        thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(15));
    }
}

/// What the network thread merges (see `merge`).
enum Incoming {
    /// A frame from the view connection.
    Frame(u8, Vec<u8>),
    /// A copied segment: epoch, number, compressed bytes.
    Copy(u32, u32, Vec<u8>),
    /// The view connection ended.
    End(std::io::Result<()>),
}

/// Latency probes in flight: ids unique to this process (pongs go to every
/// viewer of the server), sent times.
struct Pings {
    base: u64,
    sent: Mutex<VecDeque<(u64, Instant)>>,
    next: AtomicU64,
    /// The server answers probes (1.3.1 and later).
    answers: AtomicBool,
}

impl Default for Pings {
    fn default() -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        // Below 2^53, so the ids survive JSON tools that use doubles.
        let base = (((nanos as u64) ^ ((std::process::id() as u64) << 7)) & 0xF_FFFF) << 32;
        Pings { base, sent: Mutex::new(VecDeque::new()), next: AtomicU64::new(0), answers: AtomicBool::new(false) }
    }
}

impl Pings {
    fn start(&self) -> u64 {
        let id = self.base | (self.next.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF);
        let mut q = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= 16 {
            q.pop_front();
        }
        q.push_back((id, Instant::now()));
        id
    }

    fn answered(&self, id: u64) -> Option<Duration> {
        let mut q = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        let i = q.iter().position(|&(x, _)| x == id)?;
        let at = q[i].1;
        q.drain(..=i);
        self.answers.store(true, Ordering::Relaxed);
        Some(at.elapsed())
    }

    /// How long the oldest unanswered probe has waited, if the server
    /// answers probes.
    fn overdue(&self) -> Option<Duration> {
        if !self.answers.load(Ordering::Relaxed) {
            return None;
        }
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).front().map(|&(_, at)| at.elapsed())
    }
}

fn session(
    link: &Link,
    outbox: &Arc<Outbox>,
    proxy: &EventLoopProxy<UserEvent>,
    latest: &Arc<Mutex<Option<Frame>>>,
    audio: Option<Arc<audio::Audio>>,
    gpu: Option<Rc<Gpu>>,
    ctx: &mut ResumeCtx,
) -> End {
    let classify = |e: std::io::Error| {
        let s = e.to_string();
        if s.contains(net::CERT_MISMATCH) {
            End::Fatal(format!(
                "{s}.\n\nEither the server was reinstalled (get the new link with  facet-server link), \
                 or someone is intercepting the connection."
            ))
        } else {
            End::Retry(s)
        }
    };
    ctx.drain_stale();
    log(&format!("connecting to {}", link.server));
    IMG_CACHE_HITS.store(0, Ordering::Relaxed);
    IMG_CACHE_TOTAL.store(0, Ordering::Relaxed);
    DUP_WINS.store(0, Ordering::Relaxed);
    let mut fonts = fontcache::FontCache::open();
    let disk_images = imgcache::DiskImageCache::open();
    let session_id = format!("{:016x}", rand_u64());
    // Dial the input TCP+TLS connection in parallel with the view connection +
    // magic handshake so cross-border connects/reconnects save ~2 RTT (~400 ms).
    let input_handle = {
        let link = link.clone();
        let sid = session_id.clone();
        thread::spawn(move || net::connect(&link, "input", None, &[], &[], &sid, None))
    };
    let view = match net::connect(link, "view", Some(VIEW_TIMEOUT), &fonts.listed(), &disk_images.listed(), &session_id, ctx.resume_pos) {
        Ok(v) => v,
        Err(e) => return classify(e),
    };
    let view_sock = match view.sock.try_clone() {
        Ok(s) => s,
        Err(e) => return End::Retry(e.to_string()),
    };
    let mut z = match zstd::stream::read::Decoder::new(BufReader::with_capacity(1 << 16, view)) {
        Ok(z) => z,
        Err(e) => return End::Retry(e.to_string()),
    };
    if let Err(e) = facet::read_magic(&mut z) {
        return match e.kind() {
            std::io::ErrorKind::InvalidData => End::Fatal(e.to_string()),
            std::io::ErrorKind::UnexpectedEof => End::Rejected,
            _ => classify(e),
        };
    }
    let input = match input_handle.join() {
        Ok(Ok(i)) => i,
        Ok(Err(e)) => return classify(e),
        Err(_) => return End::Retry("input connect thread panicked".into()),
    };
    outbox.set(Some(input));
    // Nothing is held down yet, whatever an earlier connection left.
    outbox.send(&json!({"t": "reset"}));
    log("connected");
    // The view stream's frames from TCP and, on the QUIC connection, copies
    // of its small pieces (see `merge`). Bounded: a busy client stops
    // reading, which slows the server down.
    let (ftx, frx) = mpsc::sync_channel::<Incoming>(256);
    // Pointer and key events also as QUIC datagrams, where UDP gets through.
    if std::env::var_os("FACET_NO_QUIC").is_none() {
        let (link, outbox, session_id, generation) = (link.clone(), outbox.clone(), session_id.clone(), outbox.generation());
        let ftx = ftx.clone();
        let audio_q = audio.clone();
        thread::spawn(move || match net::datagrams(&link, &session_id) {
            Ok(c) => {
                if outbox.set_datagrams(generation, c.clone()) {
                    log("input datagrams: on (QUIC)");
                    let mut parts = facet_proto::dup::Reassembly::default();
                    net::receive(c, move |d| {
                        if d.len() > 8 && d[..4] == AUDIO_DGRAM_MAGIC {
                            if let Some(a) = &audio_q {
                                let seq = u32::from_le_bytes(d[4..8].try_into().unwrap());
                                a.push_seq(seq, d[8..].to_vec());
                            }
                            return;
                        }
                        if let Some((e, n, data)) = parts.add(d) {
                            let _ = ftx.try_send(Incoming::Copy(e, n, data));
                        }
                    });
                }
            }
            Err(e) => log(&format!("input datagrams: off ({e}); input goes over TCP only")),
        });
    }
    let _ = proxy.send_event(UserEvent::Connected);

    // Pings keep NAT mappings and show the server this client is alive; a
    // workspace handoff closes only input. Keep the renderer and view alive.
    let alive = Arc::new(AtomicBool::new(true));
    let pings = Arc::new(Pings::default());
    {
        let (alive1, outbox1) = (alive.clone(), outbox.clone());
        let sock = view_sock.try_clone().ok();
        let workspace = link.workspace.as_ref().map(|_| (link.clone(), session_id.clone()));
        thread::spawn(move || {
            let (alive, outbox) = (alive1, outbox1);
            while alive.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(if workspace.is_some() { 100 } else { 500 }));
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                if !outbox.connected() {
                    if let Some((link, sid)) = &workspace {
                        match net::connect(link, "input", None, &[], &[], sid, None) {
                            Ok(input) => {
                                if !outbox.rebind(input, &alive) {
                                    return;
                                }
                                log("workspace input rebound");
                                continue;
                            }
                            Err(e) => {
                                log(&format!("workspace input reconnect failed: {e}"));
                                thread::sleep(Duration::from_secs(1));
                                continue;
                            }
                        }
                    }
                    if let Some(s) = &sock {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                    return;
                }
            }
        });
        let (alive2, outbox2, pings2, proxy2) = (alive.clone(), outbox.clone(), pings.clone(), proxy.clone());
        thread::spawn(move || {
            let (alive, outbox, pings) = (alive2, outbox2, pings2);
            let mut next = Instant::now();
            while alive.load(Ordering::Relaxed) {
                if Instant::now() >= next {
                    next = Instant::now() + PING_EVERY;
                    // A stalled link shows as a growing latency.
                    if let Some(d) = pings.overdue().filter(|d| *d > PING_EVERY) {
                        let _ = proxy2.send_event(UserEvent::Latency(Some(d)));
                    }
                    let id = pings.start();
                    outbox.send(&json!({"t": "ping", "id": id}));
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
    }

    // TCP frames into the merge.
    thread::Builder::new()
        .name("view".into())
        .spawn(move || {
            let r = (|| -> std::io::Result<()> {
                loop {
                    let mut kind = [0u8; 1];
                    if let Err(e) = z.read_exact(&mut kind) {
                        return match e.kind() {
                            std::io::ErrorKind::UnexpectedEof => Ok(()),
                            _ => Err(e),
                        };
                    }
                    let Some(payload) = facet::read_chunk(&mut z)? else { return Ok(()) };
                    if ftx.send(Incoming::Frame(kind[0], payload)).is_err() {
                        return Ok(());
                    }
                }
            })();
            let _ = ftx.send(Incoming::End(r));
        })
        .unwrap_or_else(|e| fail(format!("view thread: {e}")));
    let tx = ctx.tx.clone();
    let backlog = Arc::new(Backlog::default());
    *ENGINE.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
    let fatal: Arc<Mutex<Option<String>>> = Arc::default();
    // Dedicated video decoding thread: keeps OpenH264 decode off the net
    // thread so audio, cursor, caret and page records are never stalled by video.
    let (vtx, vrx) = mpsc::sync_channel::<Vec<u8>>(8);
    let video_thread = {
        let (tx, outbox) = (tx.clone(), outbox.clone());
        thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                let mut videos = video::Videos::default();
                while let Ok(payload) = vrx.recv() {
                    if let Some(planes) = videos.handle(&payload, || {
                        outbox.send(&json!({"t": "keyframe"}));
                    }) {
                        if tx.send(EngineMsg::Video(planes)).is_err() {
                            break;
                        }
                    }
                }
            })
            .unwrap_or_else(|e| fail(format!("video thread: {e}")))
    };
    // Background font indexer for typing prediction: avoids blocking first
    // paint on parsing 30+ MB of TTF/TTC tables.
    let (font_tx, font_rx) = mpsc::channel::<Arc<Vec<u8>>>();
    thread::Builder::new()
        .name("font-index".into())
        .spawn(move || {
            while let Ok(data) = font_rx.recv() {
                predict::note_font(&data);
            }
        })
        .unwrap_or_else(|e| fail(format!("font-index thread: {e}")));
    // Separate record-gating thread: applies `Backlog` backpressure ONLY to
    // `Record`s (with their preceding `Image`/`Font`/`echo`/`replay`/`live`
    // kept in strict order), so `net` never blocks `pong`, `cursor`, `caret`,
    // `audio`, `video`, or `INPUT_TIMES.echoed` behind slow frames.
    let (rtx, rrx) = mpsc::sync_channel::<EngineMsg>(128);
    let gate_thread = {
        let (tx, backlog, alive) = (tx.clone(), backlog.clone(), alive.clone());
        thread::Builder::new()
            .name("record-gate".into())
            .spawn(move || {
                while let Ok(msg) = rrx.recv() {
                    if matches!(msg, EngineMsg::Record(_)) {
                        if !backlog.wait_for_room(&alive) {
                            break;
                        }
                        backlog.handed();
                    }
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            })
            .unwrap_or_else(|e| fail(format!("record-gate thread: {e}")))
    };
    let net_thread = {
        let (tx, rtx, proxy, fatal, outbox, pings) = (tx.clone(), rtx, proxy.clone(), fatal.clone(), outbox.clone(), pings.clone());
        thread::Builder::new()
            .name("net".into())
            .spawn(move || {
                let mut downloads = files::Downloads::default();
                let mut last_kf_req = Instant::now() - Duration::from_secs(10);
                let result = (|| -> std::io::Result<()> {
                    // The records received lately (see KIND_RECORD_XOR).
                    let mut records = facet_proto::xor::History::default();
                    let mut merge = merge::Merge::default();
                    let mut copies_noted = 0;
                    // Decoded BGRA pixel LRU for `KIND_IMAGE_REF` (cap > server's 512).
                    const IMG_CACHE_CAP: usize = 576;
                    let mut img_cache: HashMap<[u8; 16], Arc<Vec<u8>>> = HashMap::new();
                    let mut img_order: VecDeque<[u8; 16]> = VecDeque::new();
                    let mut grant_access="view".to_owned();
                    let mut workspace_human=true;
                    // Parallel WebP decode pool: multi-image page loads decode across
                    // CPU cores without blocking `pong`, `echo`, cursor, audio, or video.
                    type ImgJob = (Vec<u8>, mpsc::SyncSender<Option<Arc<Vec<u8>>>>);
                    let (img_job_tx, img_job_rx) = mpsc::channel::<ImgJob>();
                    let img_job_rx = Arc::new(Mutex::new(img_job_rx));
                    let workers = thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 4);
                    for i in 0..workers {
                        let rx = img_job_rx.clone();
                        let _ = thread::Builder::new().name(format!("webp-dec-{i}")).spawn(move || {
                            loop {
                                let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                                let Ok((webp, reply)) = job else { break };
                                let px = facet::decode_webp_bgra(&webp).map(Arc::new);
                                let _ = reply.send(px);
                            }
                        });
                    }
                    let mut pending_imgs: VecDeque<(u64, [u8; 16], mpsc::Receiver<Option<Arc<Vec<u8>>>>)> = VecDeque::new();
                    let cache_put = |cache: &mut HashMap<[u8; 16], Arc<Vec<u8>>>, order: &mut VecDeque<[u8; 16]>, hash: [u8; 16], px: Arc<Vec<u8>>| {
                        if !cache.contains_key(&hash) {
                            order.push_back(hash);
                        }
                        cache.insert(hash, px);
                        while order.len() > IMG_CACHE_CAP {
                            if let Some(old) = order.pop_front() {
                                cache.remove(&old);
                            }
                        }
                    };
                    loop {
                        let frames = match frx.recv() {
                            Ok(Incoming::Frame(k, p)) => merge.tcp(k, p),
                            Ok(Incoming::Copy(e, n, d)) => merge.copy(e, n, d),
                            Ok(Incoming::End(r)) => return r,
                            Err(_) => return Ok(()),
                        };
                        if merge.from_copies > copies_noted {
                            if copies_noted == 0 {
                                log("view: a datagram copy arrived before TCP (lost or late packets)");
                            }
                            DUP_WINS.store(merge.from_copies, Ordering::Relaxed);
                        }
                        copies_noted = merge.from_copies;
                        for (kind, payload) in frames {
                            let msg = match kind {
                                KIND_RECORD => {
                                    while let Some((key, hash, rx)) = pending_imgs.pop_front() {
                                        match rx.recv().ok().flatten() {
                                            Some(px) => {
                                                cache_put(&mut img_cache, &mut img_order, hash, px.clone());
                                                if rtx.send(EngineMsg::Image(key, px)).is_err() {
                                                    return Ok(());
                                                }
                                            }
                                            None => log(&format!("image {key:x}: undecodable WebP")),
                                        }
                                    }
                                    let rec = facet::decode_record(&payload)?;
                                    records.push(payload);
                                    EngineMsg::Record(rec)
                                }
                                KIND_RECORD_XOR => {
                                    while let Some((key, hash, rx)) = pending_imgs.pop_front() {
                                        match rx.recv().ok().flatten() {
                                            Some(px) => {
                                                cache_put(&mut img_cache, &mut img_order, hash, px.clone());
                                                if rtx.send(EngineMsg::Image(key, px)).is_err() {
                                                    return Ok(());
                                                }
                                            }
                                            None => log(&format!("image {key:x}: undecodable WebP")),
                                        }
                                    }
                                    match records.decode(&payload) {
                                        Some(p) => EngineMsg::Record(facet::decode_record(&p)?),
                                        None => {
                                            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "record XOR without its base"))
                                        }
                                    }
                                }
                                KIND_RECORD_VDIFF => {
                                    while let Some((key, hash, rx)) = pending_imgs.pop_front() {
                                        match rx.recv().ok().flatten() {
                                            Some(px) => {
                                                cache_put(&mut img_cache, &mut img_order, hash, px.clone());
                                                if rtx.send(EngineMsg::Image(key, px)).is_err() {
                                                    return Ok(());
                                                }
                                            }
                                            None => log(&format!("image {key:x}: undecodable WebP")),
                                        }
                                    }
                                    match records.decode_vdiff(&payload) {
                                        Some(p) => EngineMsg::Record(facet::decode_record(&p)?),
                                        None => {
                                            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "record vdiff without its base"))
                                        }
                                    }
                                }
                                KIND_IMAGE if payload.len() > 8 => {
                                    IMG_CACHE_TOTAL.fetch_add(1, Ordering::Relaxed);
                                    let key = u64::from_le_bytes(payload[..8].try_into().unwrap());
                                    let digest = Sha256::digest(&payload[8..]);
                                    let mut hash = [0u8; 16];
                                    hash.copy_from_slice(&digest[..16]);
                                    if let Some(px) = img_cache.get(&hash).cloned() {
                                        IMG_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
                                        EngineMsg::Image(key, px)
                                    } else {
                                        let webp = payload[8..].to_vec();
                                        disk_images.store_async(hash, webp.clone());
                                        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                                        if img_job_tx.send((webp, reply_tx)).is_ok() {
                                            pending_imgs.push_back((key, hash, reply_rx));
                                        }
                                        continue;
                                    }
                                }
                                KIND_IMAGE_REF if payload.len() == 24 => {
                                    IMG_CACHE_TOTAL.fetch_add(1, Ordering::Relaxed);
                                    let key = u64::from_le_bytes(payload[..8].try_into().unwrap());
                                    let hash: [u8; 16] = payload[8..24].try_into().unwrap();
                                    if !img_cache.contains_key(&hash) {
                                        while let Some((pk, ph, rx)) = pending_imgs.pop_front() {
                                            match rx.recv().ok().flatten() {
                                                Some(px) => {
                                                    cache_put(&mut img_cache, &mut img_order, ph, px.clone());
                                                    if rtx.send(EngineMsg::Image(pk, px)).is_err() {
                                                        return Ok(());
                                                    }
                                                }
                                                None => log(&format!("image {pk:x}: undecodable WebP")),
                                            }
                                        }
                                    }
                                    match img_cache.get(&hash) {
                                        Some(px) => {
                                            IMG_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
                                            if let Some(pos) = img_order.iter().position(|h| h == &hash) {
                                                img_order.remove(pos);
                                                img_order.push_back(hash);
                                            }
                                            EngineMsg::Image(key, px.clone())
                                        }
                                        None => {
                                            // Cross-session disk cache hit: decode asynchronously on worker pool.
                                            if let Some(webp) = disk_images.get(&hash) {
                                                IMG_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
                                                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                                                if img_job_tx.send((webp, reply_tx)).is_ok() {
                                                    pending_imgs.push_back((key, hash, reply_rx));
                                                }
                                            } else {
                                                log(&format!("image ref {key:x}: cache miss"));
                                            }
                                            continue;
                                        }
                                    }
                                }
                                KIND_FONT_DATA if payload.len() > 32 => {
                                    let hash: [u8; 32] = payload[..32].try_into().unwrap();
                                    fonts.store(hash, payload[32..].to_vec());
                                    continue;
                                }
                                KIND_FONT if payload.len() >= 40 => {
                                    let id = u64::from_le_bytes(payload[..8].try_into().unwrap());
                                    let hash: [u8; 32] = payload[8..40].try_into().unwrap();
                                    match fonts.get(&hash) {
                                        Some(data) => {
                                            let _ = font_tx.send(data.clone());
                                            EngineMsg::Font(id, data)
                                        }
                                        None => {
                                            log(&format!("font {id}: not cached and not sent by the server"));
                                            continue;
                                        }
                                    }
                                }
                                KIND_EVENT => {
                                    let v: serde_json::Value = serde_json::from_slice(&payload).unwrap_or_default();
                                    let ev = match v["t"].as_str().unwrap_or("") {
                                        "workspace-main" | "title" | "popups" | "log" | "replay" | "resumed" | "live" | "sync" | "echo" => {
                                            if let Some(q) = v["q"].as_u64().filter(|_| v["t"] == "echo") {
                                                INPUT_TIMES.echoed(q);
                                            }
                                            EngineMsg::Event(String::from_utf8_lossy(&payload).into_owned())
                                        }
                                        "clip" => {
                                            let _ = proxy.send_event(UserEvent::Clip(clip::from_json(&v)));
                                            continue;
                                        }
                                        "cursor" => {
                                            let _ = proxy.send_event(UserEvent::Cursor(v["c"].as_u64().unwrap_or(0) as u32));
                                            continue;
                                        }
                                        "menu-items" => {
                                            let items = v["items"]
                                                .as_array()
                                                .map(|arr| {
                                                    arr.iter()
                                                        .filter_map(|it| {
                                                            let a = it.as_array()?;
                                                            Some((
                                                                a.first()?.as_i64()? as i32,
                                                                a.get(1)?.as_i64()? as i32,
                                                                a.get(2)?.as_i64()? as i32,
                                                                a.get(3)?.as_i64()? as i32,
                                                            ))
                                                        })
                                                        .collect()
                                                })
                                                .unwrap_or_default();
                                            let _ = proxy.send_event(UserEvent::MenuItems(items));
                                            continue;
                                        }
                                        "caret" => {
                                            let n = |k: &str| v[k].as_f64();
                                            let rect = n("x").zip(n("y")).zip(n("w").zip(n("h"))).map(|((x, y), (w, h))| (x, y, w, h));
let _ = proxy.send_event(UserEvent::Caret(rect, predict::style(&v), predict::line(&v)));
                                            continue;
                                        }
                                        "pick" => {
                                            let _ = proxy.send_event(UserEvent::Pick(v));
                                            continue;
                                        }
                                        "notify" => {
                                            let title = v["title"].as_str().unwrap_or("").to_owned();
                                            let body = v["body"].as_str().unwrap_or("").to_owned();
                                            let _ = proxy.send_event(UserEvent::Notify { title, body });
                                            continue;
                                        }
                                        "external-url" => {
                                            if let Some(url) = v["url"].as_str() {
                                                let _ = proxy.send_event(UserEvent::ExternalUrl(url.to_owned()));
                                            }
                                            continue;
                                        }
                                        "reveal-download" => {
                                            if let Some(name) = v["name"].as_str() {
                                                let _ = proxy.send_event(UserEvent::RevealDownload(name.to_owned()));
                                            }
                                            continue;
                                        }
                                        "fullscreen" => {
                                            let _ = proxy.send_event(UserEvent::Fullscreen(v["on"].as_bool().unwrap_or(false)));
                                            continue;
                                        }
                                        "access" => {
                                            grant_access=v["access"].as_str().unwrap_or("view").to_owned();
                                            let effective=if !workspace_human || grant_access=="view" {"view"}else{&grant_access};
                                            let _ = proxy.send_event(UserEvent::Access(effective.into()));
                                            continue;
                                        }
                                        "workspace-control" => {
                                            workspace_human=v["human"].as_bool().unwrap_or(false);
                                            let effective=if !workspace_human || grant_access=="view" {"view"}else{&grant_access};
                                            let _ = proxy.send_event(UserEvent::Access(effective.into()));
                                            continue;
                                        }
                                        "pong" => {
                                            if let Some(rtt) = v["id"].as_u64().and_then(|id| pings.answered(id)) {
                                                facet::RTT_MS.store(rtt.as_millis() as u64, Ordering::Relaxed);
                                                if let Some(ts) = v["ts"].as_u64() {
                                                    clock_sample(ts, rtt);
                                                }
                                                let _ = proxy.send_event(UserEvent::Latency(Some(rtt)));
                                            }
                                            continue;
                                        }
                                        "error" => {
                                            *fatal.lock().unwrap() = Some(v["s"].as_str().unwrap_or("server error").into());
                                            return Ok(());
                                        }
                                        _ => continue, // "ping" and events of newer servers
                                    };
                                    ev
                                }
                                KIND_AUDIO => {
                                    if let Some(a) = &audio {
                                        a.push(payload);
                                    }
                                    continue;
                                }
                                KIND_VIDEO => {
                                    if let Err(mpsc::TrySendError::Full(_)) = vtx.try_send(payload) {
                                        // Decoder fell behind: drop frame instead of stalling the view stream,
                                        // and ask for a fresh keyframe at most once per second.
                                        if last_kf_req.elapsed() > Duration::from_secs(1) {
                                            last_kf_req = Instant::now();
                                            outbox.send(&json!({"t": "keyframe"}));
                                        }
                                    }
                                    continue;
                                }
                                KIND_FILE => {
                                    match downloads.handle(&payload) {
                                        Some(files::DownloadEvent::Progress { name, received, total, bps }) => {
                                            let _ = proxy.send_event(UserEvent::DownloadProgress { name, received, total, bps });
                                        }
                                        Some(files::DownloadEvent::Done { path, size }) => {
                                            let _ = proxy.send_event(UserEvent::Downloaded { path, size });
                                        }
                                        None => {}
                                    }
                                    continue;
                                }
                                _ => continue,
                            };
                            if rtx.send(msg).is_err() {
                                return Ok(());
                            }
                        }
                    }
                })();
                let _ = tx.send(EngineMsg::Closed(result.err().map(|e| e.to_string())));
            })
            .unwrap_or_else(|e| fail(format!("network thread: {e}")))
    };
    let why = engine(ctx, proxy, latest, &backlog, outbox, gpu);
    alive.store(false, Ordering::Release);
    backlog.drawn(0);
    let _ = view_sock.shutdown(std::net::Shutdown::Both);
    let _ = net_thread.join();
    let _ = gate_thread.join();
    let _ = video_thread.join();
    ctx.drain_stale();
    if let Some(msg) = fatal.lock().unwrap().take() {
        return End::Fatal(msg);
    }
    End::Retry(why)
}

fn parse_document(v:&serde_json::Value)->Option<DocumentId>{
    let ns=u32::try_from(v.get(0)?.as_u64()?).ok()?;
    let id=u32::try_from(v.get(1)?.as_u64()?).ok()?;
    Some(DocumentId::new(facet::webrender::api::IdNamespace(ns),id))
}

/// Applies records to the WebRender session and publishes composed frames
/// (window plus popups). Returns why the stream ended.
fn engine(
    ctx: &mut ResumeCtx,
    proxy: &EventLoopProxy<UserEvent>,
    latest: &Arc<Mutex<Option<Frame>>>,
    backlog: &Backlog,
    outbox: &Outbox,
    gpu: Option<Rc<Gpu>>,
) -> String {
    let ResumeCtx { tx: ctx_tx, rx, session, frames, popups, popup_docs, popup_hints, main_document, resume_pos } = ctx;
    // Live records drawn (a running total), reported to the server, which
    // keeps only a round trip's worth of pictures on the way.
    let mut drawn_live = 0u64;
    let mut reported = 0u64;
    // Time with work to do (not idle waiting for pictures with none being
    // built), reported with them: the server keeps as many pictures on the
    // way as this client could draw over a round trip.
    let started = Instant::now();
    let mut idle = Duration::ZERO;
    let mut records = 0usize;
    // Records applied whose frame WebRender has not built yet, per
    // document (with when that document last made progress), and records
    // drawn in the last round, given back to the record-gate thread.
    let mut building: HashMap<DocumentId, (VecDeque<(u64, u64, Instant)>, Instant)> = HashMap::new();
    let mut released = 0usize;
    let mut first_frame = frames.is_empty();
    // The GPU draws the window from here; else the window thread shows `latest`.
    let presents = session.presents();
    SCREEN.presents.store(presents, Ordering::SeqCst);
    let mut compose_failed = false;
    let mut last_view = None;
    let mut dirty = Vec::new();
    // Between the server's "replay" and "live": the records are the session's
    // past. They are applied but not drawn, so the client gets to the present
    // as fast as the data arrives and shows no outdated pictures.
    let mut catching_up = false;
    // True once a live record has been applied since the last server `sync`
    // checkpoint; if the link drops mid-batch before `sync`, we fall back to
    // a clean full replay on reconnect instead of risking duplicate keys.
    let mut dirty_since_sync = false;
    // Video statistics, logged every 10 s while video plays.
    let (mut video_in, mut shown, mut stats_at) = (0u32, 0u32, Instant::now());
    // Recording time of the newest record whose frame is built, and how old
    // the pictures were when shown (records carry the browser's wall clock).
    let mut built_timing: Option<(u64, Instant, Instant)> = None;
    let mut ages = PictureAges::default();
    // The newest input event the server says the next record reflects, and
    // the newest one a built frame reflects (shown with it, see `InputTimes`).
    let mut echo = 0u64;
    let mut built_echo = 0u64;
    loop {
        for (q, since) in building.values_mut() {
            if !q.is_empty() && since.elapsed() >= BUILD_STALL {
                released += q.len();
                drawn_live += q.len() as u64;
                q.clear();
            }
        }
        // The last round is drawn: the network thread may read on, the
        // server may send more.
        if released > 0 {
            backlog.drawn(released);
            released = 0;
        }
        if drawn_live != reported {
            reported = drawn_live;
            let busy = started.elapsed().saturating_sub(idle);
            outbox.send_drawn(drawn_live, busy.as_micros().max(1) as u64);
        }
        let waiting = building.values().any(|(q, _)| !q.is_empty());
        let first = if session.scroll_active() || waiting {
            let timeout = if session.scroll_animating() {
                Duration::from_millis(8)
            } else if session.scroll_active() {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(50)
            };
            match rx.recv_timeout(timeout) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if session.scroll_active() {
                        session.scroll_tick();
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return "engine stopped".into(),
            }
        } else {
            let t = Instant::now();
            let Ok(m) = rx.recv() else { return "engine stopped".into() };
            idle += t.elapsed();
            m
        };
        if session.scroll_active() {
            session.scroll_tick();
        }
        // Apply everything that is already queued before rendering, so a burst
        // of records costs one frame instead of one per record. Keep the batch
        // window tight in live mode (4 ms) so local wheel/typing/video frames
        // are never held up for 30 ms.
        let mut msg = Some(first);
        let mut changed = false;
        let drain_budget = if catching_up { Duration::from_millis(50) } else { Duration::from_millis(4) };
        let deadline = Instant::now() + drain_budget;
        let mut urgent = false;
        let mut pending_video: HashMap<u64, Arc<Vec<u8>>> = HashMap::new();
        while let Some(m) = msg.take() {
            match m {
                EngineMsg::Record(rec) => {
                    records += 1;
                    // The past (replay) is applied as fast as it comes.
                    if catching_up {
                        released += 1;
                    } else {
                        dirty_since_sync = true;
                        if rec.generate_frame {
                            let now = Instant::now();
                            let b = building.entry(rec.document_id).or_insert_with(|| (VecDeque::new(), now));
                            if b.0.is_empty() {
                                b.1 = now;
                            }
                            b.0.push_back((rec.time_ns, std::mem::take(&mut echo), now));
                        } else {
                            released += 1;
                            drawn_live += 1;
                        }
                    }
                    if records == 1 {
                        log("first record received");
                    }
                    session.apply(rec)
                }
                EngineMsg::FrameReady(doc, ready_at) => {
                    if let Some((q, since)) = building.get_mut(&doc) {
                        // WebRender may coalesce multiple `generate_frame`
                        // transactions sent in a burst into a single
                        // `new_frame_ready`: retire every entry sent before
                        // `ready_at` (or at least the oldest one).
                        let mut popped = 0;
                        while q.front().is_some_and(|&(_, _, sent_at)| sent_at <= ready_at || popped == 0) {
                            let (t, e, sent_at) = q.pop_front().unwrap();
                            released += 1;
                            drawn_live += 1;
                            built_timing = Some(match built_timing {
                                Some((bt, bs, br)) if bt >= t => (bt, bs, br),
                                _ => (t, sent_at, ready_at),
                            });
                            built_echo = built_echo.max(e);
                            popped += 1;
                        }
                        if !q.is_empty() {
                            *since = Instant::now();
                        }
                    }
                    if !dirty.contains(&doc) {
                        dirty.push(doc);
                    }
                }
                EngineMsg::Wheel(dx, dy, mode) => {
                    if !catching_up {
                        session.wheel(dx, dy, mode);
                        urgent = true;
                    }
                }
                EngineMsg::KeyScroll(dy) => {
                    if !catching_up {
                        session.key_scroll(dy);
                        urgent = true;
                    }
                }
                EngineMsg::Repaint => {
                    changed |= presents;
                    urgent = true;
                }
                EngineMsg::Screenshot(reply) => {
                    let snap = session.main_doc().and_then(|d| session.snapshot(d));
                    let _ = reply.send(snap);
                }
                EngineMsg::Image(key, px) => session.image(key, px),
                EngineMsg::Font(id, data) => session.font(id, data),
                EngineMsg::Video(planes) => {
                    video_in += 1;
                    // Coalesce bursty video frames in the same batch: only upload the latest
                    // decoded plane per image key to avoid redundant GPU texture uploads.
                    for (k, px) in planes {
                        pending_video.insert(k, px);
                    }
                }
                EngineMsg::Event(line) => {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                    match v["t"].as_str() {
                        Some("title") => {
                            let _ = proxy.send_event(UserEvent::Title(v["s"].as_str().unwrap_or("").to_owned()));
                        }
                        Some("log") => log(&format!("browser: {}", v["s"].as_str().unwrap_or(""))),
                        // The next record reflects input up to this number.
                        Some("echo") if !catching_up => echo = echo.max(v["q"].as_u64().unwrap_or(0)),
                        Some("replay") => {
                            if session.records > 0 {
                                *session = Session::with_gpu(ctx_tx.clone(), gpu.clone());
                                frames.clear();
                                popups.clear();
                                popup_docs.clear();
                                popup_hints.clear();
                                *main_document=None;
                                building.clear();
                                dirty.clear();
                                last_view = None;
                                first_frame = true;
                            }
                            *resume_pos = None;
                            dirty_since_sync = false;
                            catching_up = true;
                            let _ = proxy.send_event(UserEvent::Loading(true));
                        }
                        Some("resumed") => {
                            catching_up = false;
                            dirty_since_sync = false;
                            first_frame = false;
                            if let (Some(g), Some(p)) = (v["gen"].as_u64(), v["pos"].as_u64()) {
                                *resume_pos = Some((g, p as usize));
                                log(&format!("resumed incrementally at gen {g} pos {p}"));
                            }
                            let _ = proxy.send_event(UserEvent::Loading(false));
                        }
                        Some("live") => {
                            catching_up = false;
                            dirty_since_sync = false;
                            if let (Some(g), Some(p)) = (v["gen"].as_u64(), v["pos"].as_u64()) {
                                *resume_pos = Some((g, p as usize));
                            }
                            log(&format!("caught up after {records} records"));
                            let _ = proxy.send_event(UserEvent::Loading(false));
                            // Draw every document's current frame now.
                            for doc in session.docs() {
                                if !dirty.contains(&doc) {
                                    dirty.push(doc);
                                }
                            }
                            changed = true;
                        }
                        Some("sync") => {
                            dirty_since_sync = false;
                            if let (Some(g), Some(p)) = (v["gen"].as_u64(), v["pos"].as_u64()) {
                                *resume_pos = Some((g, p as usize));
                            }
                        }
                        Some("workspace-main")=>{
                            *main_document=parse_document(&v["doc"]);
                            changed=true;
                        }
                        Some("popups") => {
                            *popup_hints=v["list"].as_array().map(|a|a.iter().map(|p|parse_document(&p["doc"])).collect()).unwrap_or_default();
                            let n = |p: &serde_json::Value, k: &str| p[k].as_f64().unwrap_or(0.0) as i32;
                            *popups = v["list"]
                                .as_array()
                                .map(|l| l.iter().map(|p| (n(p, "x"), n(p, "y"), n(p, "w"), n(p, "h"))).collect())
                                .unwrap_or_default();
                            changed = true;
                        }
                        _ => {}
                    }
                }
                EngineMsg::Closed(err) => {
                    if dirty_since_sync || catching_up {
                        *resume_pos = None;
                    }
                    return err.unwrap_or_else(|| "the server closed the connection".into());
                }
            }
            if (!urgent || catching_up) && Instant::now() < deadline {
                msg = rx.try_recv().ok();
            }
        }
        if !pending_video.is_empty() {
            session.video(pending_video.drain().collect());
        }
        let main = main_document.or_else(||session.main_doc());
        if let Some(main) = main {
            let view = session.view(main).map(|r| r.size());
            if view != last_view {
                last_view = view;
                SCREEN.clear_resizing();
                if let Some(v) = view {
                    log(&format!("browser view {}x{}", v.width, v.height));
                }
            }
        }
        // Match popups to documents (a popup's document may show up after
        // the browser reports it, so this is redone every round).
        let mut assigned: Vec<Option<DocumentId>> = Vec::new();
        for (i,&(_, _, w, h)) in popups.iter().enumerate() {
            let taken: Vec<DocumentId> = assigned.iter().flatten().copied().collect();
            let hint=popup_hints.get(i).copied().flatten();
            assigned.push(if main_document.is_some(){hint}else{hint.or_else(||session.find_popup_doc(w,h,&taken))});
        }
        if assigned != *popup_docs {
            for doc in assigned.iter().flatten() {
                if !popup_docs.contains(&Some(*doc)) && !dirty.contains(doc) {
                    dirty.push(*doc);
                }
            }
            *popup_docs = assigned;
            changed = true;
        }
        for doc in dirty.drain(..) {
            let wanted = !catching_up && (Some(doc) == main || popup_docs.contains(&Some(doc)));
            if let Some(frame) = session.frame_ready(doc, wanted) {
                frames.insert(doc, frame);
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        let base = main.and_then(|m| frames.get(&m));
        if built_echo > 0 {
            SCREEN.settle_zoom(built_echo);
        }
        if presents {
            let (w, h) = SCREEN.size();
            let resizing = SCREEN.is_resizing();
            let place = match base {
                Some(b) => Placement::fit_for((w as usize, h as usize), (b.width as usize, b.height as usize), resizing),
                None => Placement { scale: 1.0, ox: 0.0, oy: 0.0 },
            };
            let draw_place = match SCREEN.active_zoom() {
                Some(z) => place.with_zoom(z),
                None => place,
            };
            let layers: Vec<(DocumentId, i32, i32)> = popups
                .iter()
                .zip(popup_docs.iter())
                .filter_map(|(&(x, y, _, _), d)| d.filter(|d| frames.contains_key(d)).map(|d| (d, x, y)))
                .collect();
            let shown_doc = main.filter(|_| base.is_some());
            let p = facet::Place { scale: draw_place.scale, ox: draw_place.ox, oy: draw_place.oy };
            let overlay = SCREEN.overlay.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let hud = SCREEN.hud.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Err(e) = session.compose(w, h, BACKGROUND, shown_doc, p, &layers, overlay.as_ref(), &hud) {
                if !std::mem::replace(&mut compose_failed, true) {
                    log(&format!("presenting failed: {e}"));
                }
            }
            *SCREEN.placement.lock().unwrap_or_else(|e| e.into_inner()) = place;
        }
        let Some(base) = base else { continue };
        if first_frame {
            first_frame = false;
            log(&format!("first frame rendered: {}x{} after {records} records", base.width, base.height));
        }
        if !presents {
            let has_popups = popups.iter().zip(popup_docs.iter()).any(|(_, doc)| doc.is_some_and(|d| frames.contains_key(&d)));
            let out = if has_popups {
                let mut out = base.clone();
                for (&(x, y, _, _), doc) in popups.iter().zip(popup_docs.iter()) {
                    if let Some(f) = doc.and_then(|d| frames.get(&d)) {
                        overlay(&mut out, f, x, y);
                    }
                }
                out
            } else {
                // Zero-copy Arc clone: avoids copying 8-20 MB of pixels every frame.
                base.clone()
            };
            *latest.lock().unwrap() = Some(out);
        }
        if built_echo != 0 {
            INPUT_TIMES.shown.fetch_max(std::mem::take(&mut built_echo), Ordering::SeqCst);
        }
        let _ = proxy.send_event(if presents { UserEvent::Presented } else { UserEvent::Frame });
        shown += 1;
        if let Some((t, recv_at, ready_at)) = built_timing.take() {
            ages.add(t, recv_at, ready_at);
            if let Some(age) = ages.report() {
                let _ = proxy.send_event(UserEvent::PictureAge(age));
            }
        }
        let secs = stats_at.elapsed().as_secs_f32();
        if secs >= 10.0 {
            if video_in > 0 {
                log(&format!("video: {:.1} frames/s received, {:.1} frames/s shown", video_in as f32 / secs, shown as f32 / secs));
            }
            (video_in, shown, stats_at) = (0, 0, Instant::now());
        }
    }
}

/// Input to photon: when each numbered input event was sent, and the
/// newest one the latest published picture reflects (the server echoes the
/// numbers its records reflect, see `facet-server`'s `Echo`). Measured when
/// the window shows that picture; all on this computer's clock.
struct InputTimes {
    /// (number, sent, when the server's echo of it arrived, is_hover_move).
    sent: Mutex<VecDeque<(u64, Instant, Option<Instant>, bool)>>,
    next: AtomicU64,
    shown: AtomicU64,
}

static INPUT_TIMES: InputTimes =
    InputTimes { sent: Mutex::new(VecDeque::new()), next: AtomicU64::new(1), shown: AtomicU64::new(0) };

impl InputTimes {
    /// A number for an input event sent now (`hover` = pointer move with no
    /// button held, which often produces no repaint on static areas).
    fn sent(&self, hover: bool) -> u64 {
        let q = self.next.fetch_add(1, Ordering::Relaxed);
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        sent.push_back((q, Instant::now(), None, hover));
        // Events no picture reflected (nothing changed on the page).
        while sent.len() > 4096 || sent.front().is_some_and(|(_, t, _, _)| t.elapsed() > Duration::from_secs(10)) {
            sent.pop_front();
        }
        q
    }

    /// The server says the next pictures reflect input up to `q` (the echo
    /// travels ahead of them).
    fn echoed(&self, q: u64) {
        let now = Instant::now();
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        for (n, _, e, _) in sent.iter_mut() {
            if *n > q {
                break;
            }
            e.get_or_insert(now);
        }
    }

    /// The window has just shown the newest picture: for each input event
    /// it newly reflects, how long ago it was sent, and how much of that
    /// was before its echo arrived.
    fn presented(&self, out: &mut Vec<(Duration, Duration)>) {
        let shown = self.shown.swap(0, Ordering::SeqCst);
        if shown == 0 {
            return;
        }
        let now = Instant::now();
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        // Idle hover moves over static parts of a page produce no repaint;
        // when a later click/key/hover finally paints, only count the newest
        // hover move (plus all non-hover events) instead of stale idle moves.
        let mut last_hover: Option<(Duration, Duration)> = None;
        while let Some(&(q, t, e, hover)) = sent.front() {
            if q > shown {
                break;
            }
            let sample = (now - t, e.map_or(now, |e| e.min(now)) - t);
            if hover {
                last_hover = Some(sample);
            } else {
                out.push(sample);
            }
            sent.pop_front();
        }
        if let Some(h) = last_hover {
            out.push(h);
        }
    }
}

/// Input-to-photon samples: the median of the last 5 s goes to the title,
/// percentiles of each minute to the log.
#[derive(Default)]
struct InputLatency {
    recent: VecDeque<(Instant, Duration)>,
    /// (total, until the echo arrived) in ms.
    minute: Vec<(u32, u32)>,
    since: Option<Instant>,
}

impl InputLatency {
    const WINDOW: Duration = Duration::from_secs(5);

    fn add(&mut self, samples: &[(Duration, Duration)]) {
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        let ms = |d: Duration| d.as_millis().min(u32::MAX as u128) as u32;
        for &(d, echo) in samples {
            self.recent.push_back((now, d));
            self.minute.push((ms(d), ms(echo)));
        }
        if since.elapsed() >= Duration::from_secs(60) && !self.minute.is_empty() {
            let pick = |mut v: Vec<u32>| {
                v.sort_unstable();
                move |f: f64| v[((v.len() - 1) as f64 * f).round() as usize]
            };
            let total = pick(self.minute.iter().map(|m| m.0).collect());
            let echo = pick(self.minute.iter().map(|m| m.1).collect());
            let after = pick(self.minute.iter().map(|m| m.0 - m.1).collect());
            log(&format!(
                "input to photon over {} input events: median {} ms, p95 {} ms, p99 {} ms \
                 (to the echo: median {} ms, p95 {} ms; echo to shown: median {} ms, p95 {} ms)",
                self.minute.len(),
                total(0.5),
                total(0.95),
                total(0.99),
                echo(0.5),
                echo(0.95),
                after(0.5),
                after(0.95)
            ));
            self.minute.clear();
            self.since = Some(now);
        }
    }

    /// The median of the last few seconds, if there was input.
    fn current(&mut self) -> Option<Duration> {
        while self.recent.front().is_some_and(|(t, _)| t.elapsed() > Self::WINDOW) {
            self.recent.pop_front();
        }
        let mut v: Vec<Duration> = self.recent.iter().map(|(_, d)| *d).collect();
        v.sort_unstable();
        v.get(v.len() / 2).copied()
    }
}

/// The server's wall clock minus ours (ns), from the pong with the shortest
/// round trip so far (its timestamp is then known best), and that round trip.
static CLOCK_OFFSET_NS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CLOCK_RTT_US: AtomicU64 = AtomicU64::new(u64::MAX);

fn wall_ns() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128)
}

/// A pong stamped `server_ns` by the server came back after `rtt`: the
/// server stamped it about half a round trip ago.
fn clock_sample(server_ns: u64, rtt: Duration) {
    let rtt_us = rtt.as_micros() as u64;
    // Slightly worse samples still count, so the estimate follows drift.
    if rtt_us <= CLOCK_RTT_US.load(Ordering::Relaxed).saturating_add(5_000) {
        let offset = server_ns as i128 - (wall_ns() - rtt.as_nanos() as i128 / 2);
        CLOCK_OFFSET_NS.store(offset.clamp(i64::MIN as i128, i64::MAX as i128) as i64, Ordering::Relaxed);
        CLOCK_RTT_US.fetch_min(rtt_us, Ordering::Relaxed);
    }
}

/// How old new pictures are when shown: from the browser recording them
/// (its wall clock, corrected by `CLOCK_OFFSET_NS`) to this client
/// publishing them. Logged every 30 s; the median of the last half second
/// goes to the title.
#[derive(Default)]
struct PictureAges {
    ms: Vec<u32>,
    arrive_ms: Vec<u32>,
    build_ms: Vec<u32>,
    present_ms: Vec<u32>,
    since: Option<Instant>,
    recent: Vec<u32>,
    reported: Option<Instant>,
}

impl PictureAges {
    /// The median age of the pictures since the last report, every 0.5 s.
    fn report(&mut self) -> Option<Duration> {
        let at = *self.reported.get_or_insert_with(Instant::now);
        if at.elapsed() < Duration::from_millis(500) || self.recent.is_empty() {
            return None;
        }
        self.reported = Some(Instant::now());
        self.recent.sort_unstable();
        let m = self.recent[self.recent.len() / 2];
        self.recent.clear();
        Some(Duration::from_millis(m as u64))
    }

    fn add(&mut self, recorded_ns: u64, recv_at: Instant, ready_at: Instant) {
        let now = Instant::now();
        let server_now = wall_ns() + CLOCK_OFFSET_NS.load(Ordering::Relaxed) as i128;
        let since = *self.since.get_or_insert_with(Instant::now);
        let total_ms = ((server_now - recorded_ns as i128).max(0) / 1_000_000).min(u32::MAX as i128) as u32;
        let build = ready_at.saturating_duration_since(recv_at).as_millis().min(u32::MAX as u128) as u32;
        let present = now.saturating_duration_since(ready_at).as_millis().min(u32::MAX as u128) as u32;
        let arrive = total_ms.saturating_sub(build.saturating_add(present));
        self.ms.push(total_ms);
        self.arrive_ms.push(arrive);
        self.build_ms.push(build);
        self.present_ms.push(present);
        self.recent.push(total_ms);
        let secs = since.elapsed().as_secs_f64();
        if secs >= 15.0 {
            self.ms.sort_unstable();
            self.arrive_ms.sort_unstable();
            self.build_ms.sort_unstable();
            self.present_ms.sort_unstable();
            let n = self.ms.len();
            let mid = n / 2;
            log(&format!(
                "picture age over {n} pictures ({:.1}/s): median {} ms (arrive {} + build {} + present {} ms), p95 {} ms, max {} ms",
                n as f64 / secs,
                self.ms[mid],
                self.arrive_ms[mid],
                self.build_ms[mid],
                self.present_ms[mid],
                self.ms[(n * 95 / 100).min(n - 1)],
                self.ms[n - 1]
            ));
            self.ms.clear();
            self.arrive_ms.clear();
            self.build_ms.clear();
            self.present_ms.clear();
            self.since = None;
        }
    }
}

/// Draws `top` over `base` with its top-left corner at (x, y), clipped.
fn overlay(base: &mut Frame, top: &Frame, x: i32, y: i32) {
    let (bw, bh) = (base.width as i32, base.height as i32);
    let (tw, th) = (top.width as i32, top.height as i32);
    let (x0, y0) = (x.max(0), y.max(0));
    let (x1, y1) = ((x + tw).min(bw), (y + th).min(bh));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let dst_pixels = Arc::make_mut(&mut base.pixels);
    for by in y0..y1 {
        let ty = by - y;
        let src = &top.pixels[(ty * tw + (x0 - x)) as usize..(ty * tw + (x1 - x)) as usize];
        dst_pixels[(by * bw + x0) as usize..(by * bw + x1) as usize].copy_from_slice(src);
    }
}

struct Input {
    outbox: Arc<Outbox>,
    pos: PhysicalPosition<f64>,
    modifiers: ModifiersState,
    buttons: u32,
    last_click: Option<(Instant, PhysicalPosition<f64>, u32, u32)>,
    last_key_text: Option<(Instant, String)>,
    placement: Placement,
    /// Device pixels per CSS pixel of the browser (the client's scale
    /// factor with `hidpi`, else 1).
    dpr: f64,
    /// Keys the browser has seen go down and not up: code -> key.
    held: HashMap<String, String>,
    /// Keyboard diagnostics written to the log so far (capped).
    key_notes: u32,
    /// The token only allows watching: nothing is sent.
    view_only: bool,
}

impl Input {
    /// Sends an input event; its number if it is numbered (see `InputTimes`).
    fn send(&mut self, mut v: serde_json::Value) -> Option<u64> {
        if self.view_only {
            return None;
        }
        // Input the page sees is numbered, to measure input to photon.
        if matches!(v["t"].as_str(), Some("mm" | "md" | "mu" | "wh" | "kd" | "ku" | "text")) && self.outbox.connected() {
            let hover = v["t"].as_str() == Some("mm") && self.buttons == 0;
            v["q"] = INPUT_TIMES.sent(hover).into();
        }
        self.outbox.send(&v);
        v["q"].as_u64()
    }

    fn mods(&self) -> u32 {
        let m = self.modifiers;
        let (ctrl, meta) = if MAC { (m.control_key() || m.super_key(), false) } else { (m.control_key(), m.super_key()) };
        (m.alt_key() as u32) | (ctrl as u32) << 1 | (m.shift_key() as u32) << 2 | (meta as u32) << 3
    }

    /// Window position -> browser window position (CSS pixels).
    fn remote_pos(&self) -> (f64, f64) {
        let p = self.placement;
        let s = p.scale * self.dpr;
        (((self.pos.x - p.ox) / s).max(0.0), ((self.pos.y - p.oy) / s).max(0.0))
    }

    fn mouse(&mut self, t: &str, button: u32, clicks: u32) {
        if self.view_only || !self.outbox.connected() {
            return;
        }
        let ((x, y), m, bs) = (self.remote_pos(), self.mods(), self.buttons);
        let q = INPUT_TIMES.sent(t == "mm" && bs == 0);
        let fast = facet_proto::input::is_fast(t);
        let barrier = !fast && facet_proto::input::is_barrier(Some(t), true);
        let raw = format!("{{\"t\":\"{t}\",\"x\":{x},\"y\":{y},\"b\":{button},\"c\":{clicks},\"m\":{m},\"bs\":{bs},\"q\":{q}");
        self.outbox.send_fast_raw(raw, fast, barrier);
    }

    fn wheel(&mut self, dx: f64, dy: f64, mode: usize) -> Option<u64> {
        if self.view_only || !self.outbox.connected() {
            return None;
        }
        // On macOS, Cmd+scroll is not a browser zoom gesture; only an actual
        // Ctrl key should set the zoom modifier bit on wheel events.
        let mut m = self.mods();
        if MAC && self.modifiers.super_key() && !self.modifiers.control_key() {
            m &= !2;
        }
        let (x, y) = self.remote_pos();
        let q = INPUT_TIMES.sent(false);
        let fast = facet_proto::input::is_fast("wh");
        let barrier = !fast && facet_proto::input::is_barrier(Some("wh"), true);
        let raw = format!("{{\"t\":\"wh\",\"x\":{x},\"y\":{y},\"dx\":{dx},\"dy\":{dy},\"mode\":{mode},\"m\":{m},\"q\":{q}");
        self.outbox.send_fast_raw(raw, fast, barrier).then_some(q)
    }

    /// Logs keyboard events that explain stuck or missing keys, without
    /// recording what is typed: modifier and named keys, synthetic events,
    /// focus changes and input-method commit lengths.
    fn key_note(&mut self, s: impl FnOnce() -> String) {
        if self.key_notes < 300 {
            self.key_notes += 1;
            log(&format!("input: {}", s()));
        }
    }

    /// The window lost focus: whatever is still held will never see its
    /// release here (Alt+Tab, Win key, a dialog), so release it in the
    /// browser now. Modifiers go up "quietly" so a lone Alt release does not
    /// toggle the browser's menu bar.
    fn release_all(&mut self) {
        let held: Vec<(String, String)> = self.held.drain().collect();
        if !held.is_empty() {
            self.key_note(|| format!("focus lost: releasing {:?}", held.iter().map(|(c, _)| c).collect::<Vec<_>>()));
        }
        for (code, key) in held {
            self.send(json!({"t": "ku", "key": key, "code": code, "rep": false, "quiet": true}));
        }
        for (b, bit) in [(0, 1), (2, 2), (1, 4), (3, 8), (4, 16)] {
            if self.buttons & bit != 0 {
                self.buttons &= !bit;
                self.mouse("mu", b, 1);
            }
        }
        self.modifiers = ModifiersState::empty();
    }
}

/// DOM `code` from winit's physical key (names mostly coincide).
fn dom_code(key: PhysicalKey) -> String {
    match key {
        PhysicalKey::Code(c) => {
            let s = format!("{c:?}");
            s.replace("Super", "Meta")
        }
        PhysicalKey::Unidentified(_) => String::new(),
    }
}

/// The text field edit a key press makes, if it is one `predict` draws:
/// typing, and deleting or moving by a character without modifiers.
fn edit_op(event: &winit::event::KeyEvent, m: ModifiersState) -> Option<predict::Op> {
    use predict::Op;
    if m.control_key() || m.alt_key() || m.super_key() {
        return None;
    }
    match &event.logical_key {
        Key::Character(_) | Key::Named(NamedKey::Space) => {
            let t = event.text.as_ref()?;
            (!t.is_empty() && !t.chars().any(char::is_control)).then(|| Op::Insert(t.to_string()))
        }
        Key::Named(k) if !m.shift_key() => match k {
            NamedKey::Backspace => Some(Op::Backspace),
            NamedKey::Delete => Some(Op::Delete),
            NamedKey::ArrowLeft => Some(Op::Left),
            NamedKey::ArrowRight => Some(Op::Right),
            NamedKey::Home => Some(Op::Home),
            NamedKey::End => Some(Op::End),
            _ => None,
        },
        _ => None,
    }
}

/// Text typed by a key event whose key does not produce that text: on
/// Windows, characters injected as Unicode (VK_PACKET: phone remote-desktop
/// apps, on-screen keyboards, some IMEs and automation tools) come with a
/// physical key made up from the character code, so `,` arrives as KeyZ,
/// `?` as F5, `、` as Escape. Such an event is forwarded as text; sending its
/// key would type the wrong character or press a function key.
fn injected_text(event: &winit::event::KeyEvent, m: ModifiersState) -> Option<String> {
    if m.control_key() || m.super_key() {
        return None;
    }
    let text = event.text.as_ref()?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    // Non-ASCII printable characters (e.g. Chinese punctuation from macOS/Linux IMEs)
    // must go through `commitCompositionWith` (`{"t":"text"}`), because Gecko's
    // headless TextInputProcessor.keydown drops non-ASCII characters.
    if !text.is_ascii() || dom_key(&event.logical_key) != text.as_str() {
        return Some(text.to_string());
    }
    None
}

/// Normalizes `KeyA`..`KeyZ` to ASCII letter key names when Ctrl/Cmd is held
/// so shortcuts like Ctrl+Z / Cmd+Z work reliably even under non-Latin IMEs.
fn shortcut_letter(code: &str, shift: bool) -> Option<String> {
    let rest = code.strip_prefix("Key")?;
    if rest.len() == 1 {
        let ch = rest.as_bytes()[0];
        if ch.is_ascii_uppercase() {
            let out = if shift { ch as char } else { (ch as char).to_ascii_lowercase() };
            return Some(out.to_string());
        }
    }
    None
}

/// DOM `key` from winit's logical key.
fn dom_key(key: &Key) -> String {
    match key {
        Key::Character(s) => s.to_string(),
        Key::Named(NamedKey::Space) => " ".into(),
        Key::Named(NamedKey::Super) => "Meta".into(),
        Key::Named(n) => format!("{n:?}"),
        Key::Dead(_) => "Dead".into(),
        Key::Unidentified(_) => "Unidentified".into(),
    }
}

/// The system cursor for Gecko's `nsCursor` (widget/nsIWidget.h order);
/// `None` hides the cursor.
fn cursor_icon(c: u32) -> Option<CursorIcon> {
    use CursorIcon::*;
    Some(match c {
        1 => Wait,
        2 => Text,
        3 => Pointer,
        4 => NResize,
        5 => SResize,
        6 => WResize,
        7 => EResize,
        8 => NwResize,
        9 => SeResize,
        10 => NeResize,
        11 => SwResize,
        12 => Crosshair,
        13 => Move,
        14 => Help,
        15 => Copy,
        16 => Alias,
        17 => ContextMenu,
        18 => Cell,
        19 => Grab,
        20 => Grabbing,
        21 => Progress,
        22 => ZoomIn,
        23 => ZoomOut,
        24 => NotAllowed,
        25 => ColResize,
        26 => RowResize,
        27 => NoDrop,
        28 => VerticalText,
        29 => AllScroll,
        30 => NeswResize,
        31 => NwseResize,
        32 => NsResize,
        33 => EwResize,
        34 => return None,
        _ => Default,
    })
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    link: Option<Link>,
    latest: Arc<Mutex<Option<Frame>>>,
    input: Input,
    initial: (u32, u32),
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    /// Last size passed to `surface.resize` (avoids redundant OS resize calls every frame).
    surface_size: (u32, u32),
    /// Last cursor shape applied to the window.
    last_cursor: Option<u32>,
    /// Cached downscale tables + scratch row for `blit` when `scale < 1.0`.
    scale_cache: Option<ScaleCache>,
    /// Start in borderless fullscreen instead of a maximized window.
    start_fullscreen: bool,
    /// `--width/--height` given: start with that window size, not maximized.
    sized: bool,
    hidpi: bool,
    audio: bool,
    gpu: GpuMode,
    /// Window size not yet sent to the browser, and when it was last changed.
    pending_resize: Option<(PhysicalSize<u32>, Instant)>,
    /// Size (CSS pixels) and scale (percent) last sent to the browser.
    sent_size: Option<(u32, u32, u32)>,
    /// Until this time, maximize again if the window manager undoes it
    /// (Wine restores a window maximized before it was mapped).
    keep_maximized: Option<Instant>,
    clipboard: Option<arboard::Clipboard>,
    /// The clipboard text both sides are known to have.
    last_clip: clip::Seen,
    /// The page asked for fullscreen (so leaving it ends ours).
    page_fullscreen: bool,
    page_title: String,
    status: Option<String>,
    /// Show the latency in the title (`latency = no` turns it off).
    show_latency: bool,
    latency: Option<Duration>,
    latency_log: LatencyLog,
    /// How old the pictures shown lately were, and when that was measured.
    picture_age: Option<(Duration, Instant)>,
    /// The browser's caret (see `UserEvent::Caret`) and where the input
    /// method's candidate window was last put (window pixels).
    caret: Option<(f64, f64, f64, f64)>,
    caret_notes: u32,
    /// Typing drawn before the page shows it.
    typing: predict::Typing,
    /// The last typing overlay handed to the screen.
    typing_overlay: Option<facet::Overlay>,
    ime_area: Option<(i32, i32, u32, u32)>,
    /// Input to photon (see `InputTimes`), and the samples' scratch space.
    input_latency: InputLatency,
    presented: Vec<(Duration, Duration)>,
    /// What the title shows of it, and when that was last checked.
    input_shown: Option<String>,
    input_checked: Option<Instant>,
    /// Shared handle to the audio player (for instant client-side mute).
    audio_ctl: Option<Arc<audio::Audio>>,
    /// Server host:port shown on the connecting card.
    server_addr: String,
    /// True once at least one browser frame has been presented.
    has_frame: bool,
    /// True after a disconnect so the next connect shows a brief toast.
    was_disconnected: bool,
    /// In-window HUD overlays (connecting card, toasts, live stats panel).
    hud: hud::Hud,
    /// Maps original downloaded filenames to their saved local paths.
    downloaded_files: HashMap<String, PathBuf>,
    hud_layers: Vec<facet::Overlay>,
    fps: u32,
    last_hud_refresh: Option<Instant>,
    /// High-rate mouse move coalescing (1000 Hz mice -> <= ~166 Hz on wire,
    /// with 0 ms delay on the first move after idle).
    last_move_sent: Option<Instant>,
    pending_move: bool,
    /// Local text-selection drag anchor (window physical pixels) while left
    /// button is held over an I-beam cursor.
    select_drag: Option<(f64, f64)>,
    selection_overlay: Option<facet::Overlay>,
    /// Batch of desktop files dropped onto the window (flushed after 50 ms so
    /// multi-file drops merge into a single upload & drop event).
    dropped_files: Vec<PathBuf>,
    drop_at: Option<Instant>,
    /// Visible enabled menuitem rects (browser device pixels) for open `<select>`
    /// dropdowns and context menus, enabling 0 ms local hover highlight.
    menu_items: Vec<(i32, i32, i32, i32)>,
    menu_hover_overlay: Option<facet::Overlay>,
    /// Window visibility tracking (minimized / occluded -> pause server frame push).
    minimized: bool,
    occluded: bool,
    last_vis: bool,
    focused: bool,
    /// True when the cursor is hovering an interactive HUD button.
    hud_pointer: bool,
}

/// Minimum interval between consecutive `mm` events during rapid pointer
/// sweeps (first move after idle still goes out immediately).
const MOUSE_COALESCE: Duration = Duration::from_millis(6);

/// Decodes the embedded Facet PNG icon for the native window titlebar/taskbar.
fn load_window_icon() -> Option<Icon> {
    static BYTES: &[u8] = include_bytes!("../../../../facet-manager/icons/64x64.png");
    let mut dec = png::Decoder::new(BYTES);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data.chunks_exact(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        _ => return None,
    };
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

fn fmt_latency(d: Duration) -> String {
    let ms = d.as_millis();
    if ms >= 1000 {
        format!("{:.1} s", d.as_secs_f64())
    } else {
        format!("{ms} ms")
    }
}

/// Logs a summary of the measured latencies once a minute.
#[derive(Default)]
struct LatencyLog {
    ms: Vec<u32>,
    since: Option<Instant>,
}

impl LatencyLog {
    fn add(&mut self, d: Duration) {
        let since = *self.since.get_or_insert_with(Instant::now);
        self.ms.push(d.as_millis().min(u32::MAX as u128) as u32);
        if since.elapsed() >= Duration::from_secs(60) {
            self.ms.sort_unstable();
            let n = self.ms.len();
            log(&format!(
                "latency over {n} probes: min {} ms, median {} ms, max {} ms",
                self.ms[0],
                self.ms[n / 2],
                self.ms[n - 1]
            ));
            self.ms.clear();
            self.since = Some(Instant::now());
        }
    }
}

/// How long the window size must settle before the browser follows it.
/// Each browser resize relayouts and resends the whole scene.
const RESIZE_SETTLE: Duration = Duration::from_millis(80);

impl App {
    fn window_resized(&mut self, size: PhysicalSize<u32>) {
        if self.link.as_ref().is_some_and(|l|l.workspace.is_some()){return;}
        // Minimized windows report 0x0; keep the browser as it is.
        if size.width == 0 || size.height == 0 {
            return;
        }
        SCREEN.mark_resizing(Duration::from_millis(650));
        self.pending_resize = Some((size, Instant::now()));
    }

    /// Sends a settled window size to the browser (the server keeps it
    /// inside the fingerprint's screen); returns the next deadline if waiting.
    fn flush_resize(&mut self) -> Option<Instant> {
        let (size, at) = self.pending_resize?;
        let due = at + RESIZE_SETTLE;
        if Instant::now() < due {
            return Some(due);
        }
        if !self.input.outbox.connected() {
            return None; // sent once connected
        }
        self.pending_resize = None;
        let dpr = self.input.dpr;
        let (w, h) = ((size.width as f64 / dpr).round() as u32, (size.height as f64 / dpr).round() as u32);
        let sent = (w, h, (dpr * 100.0).round() as u32);
        if self.sent_size != Some(sent) {
            self.sent_size = Some(sent);
            log(&format!("browser window -> {w}x{h} at scale {dpr}"));
            self.input.send(json!({"t": "resize", "w": w, "h": h, "scale": dpr}));
        }
        None
    }

    /// Sends any coalesced pointer move immediately (called before clicks,
    /// wheels, keys, or when `MOUSE_COALESCE` elapses).
    fn flush_mouse_move(&mut self) {
        if self.pending_move {
            self.pending_move = false;
            self.last_move_sent = Some(Instant::now());
            self.input.mouse("mm", 0, 0);
        }
    }

    /// Rebuilds the window-space HUD overlays and triggers a repaint if they
    /// changed.
    fn sync_hud(&mut self) {
        let Some(window) = &self.window else { return };
        let size = window.inner_size();
        let img_total = IMG_CACHE_TOTAL.load(Ordering::Relaxed);
        let img_hit_pct = (img_total > 0).then(|| {
            ((IMG_CACHE_HITS.load(Ordering::Relaxed) * 100) / img_total).min(100) as u8
        });
        let info = hud::Telemetry {
            rtt_ms: self.latency.map(|d| d.as_millis() as u32),
            input_ms: self.input_latency.current().map(|d| d.as_millis() as u32),
            picture_age_ms: self.picture_age.map(|(d, _)| d.as_millis() as u32),
            fps: self.fps,
            gpu: SCREEN.presents.load(Ordering::Relaxed),
            quic: self.input.outbox.has_datagrams(),
            muted: self.audio_ctl.as_ref().is_some_and(|a| a.is_muted()),
            view_only: self.input.view_only,
            has_frame: self.has_frame,
            status: self.status.clone(),
            server: self.server_addr.clone(),
            img_hit_pct,
            dup_wins: DUP_WINS.load(Ordering::Relaxed),
        };
        let layers = self.hud.render(size.width, size.height, window.scale_factor(), &info);
        self.last_hud_refresh = Some(Instant::now());
        if layers != self.hud_layers {
            self.hud_layers = layers;
            self.push_window_overlays();
        }
    }

    /// Pushes window-space overlays (local selection & menu hover highlights
    /// underneath HUD cards/toasts) to the GPU compositor or schedules a SWGL redraw.
    fn push_window_overlays(&self) {
        let mut combined = Vec::with_capacity(
            self.hud_layers.len()
                + usize::from(self.selection_overlay.is_some())
                + usize::from(self.menu_hover_overlay.is_some()),
        );
        if let Some(sel) = &self.selection_overlay {
            combined.push(sel.clone());
        }
        if let Some(mh) = &self.menu_hover_overlay {
            combined.push(mh.clone());
        }
        combined.extend(self.hud_layers.iter().cloned());
        *SCREEN.hud.lock().unwrap_or_else(|e| e.into_inner()) = combined;
        if SCREEN.presents.load(Ordering::SeqCst) {
            SCREEN.repaint();
        } else if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Highlights the hovered `<select>` option or context-menu item locally
    /// in <= 1 frame while preserving full WebRender CJK/font fidelity underneath.
    fn update_menu_hover(&mut self, pos: PhysicalPosition<f64>) {
        if self.menu_items.is_empty() {
            if self.menu_hover_overlay.take().is_some() {
                self.push_window_overlays();
            }
            return;
        }
        let p = self.input.placement;
        let rx = (pos.x - p.ox) / p.scale.max(1e-6);
        let ry = (pos.y - p.oy) / p.scale.max(1e-6);
        let hit = self
            .menu_items
            .iter()
            .rev()
            .copied()
            .find(|&(x, y, w, h)| rx >= x as f64 && rx < (x + w) as f64 && ry >= y as f64 && ry < (y + h) as f64);
        let next = hit.and_then(|(x, y, w, h)| {
            let wx = (p.ox + x as f64 * p.scale).round() as i32;
            let wy = (p.oy + y as f64 * p.scale).round() as i32;
            let ww = (w as f64 * p.scale).round().max(1.0) as u32;
            let wh = (h as f64 * p.scale).round().max(1.0) as u32;
            if ww < 2 || wh < 2 || (ww as usize) * (wh as usize) > 1_000_000 {
                return None;
            }
            // Translucent premultiplied blue hover highlight: rgba(59, 130, 246, 52).
            const HOVER_PX: u32 = 0x340c_1a32;
            Some(facet::Overlay { x: wx, y: wy, w: ww, h: wh, pixels: vec![HOVER_PX; (ww * wh) as usize] })
        });
        if self.menu_hover_overlay != next {
            self.menu_hover_overlay = next;
            self.push_window_overlays();
        }
    }

    /// Updates the instant local text-selection highlight while dragging over
    /// an I-beam cursor; cleared immediately on mouse release or focus loss.
    fn update_selection_preview(&mut self, pos: PhysicalPosition<f64>) {
        let Some((ax, ay)) = self.select_drag else { return };
        let dx = pos.x - ax;
        let dy = pos.y - ay;
        if dx * dx + dy * dy < 16.0 {
            if self.selection_overlay.take().is_some() {
                self.push_window_overlays();
            }
            return;
        }
        let line_h = (22.0 * self.input.dpr).round().max(16.0);
        let (x0, x1) = (ax.min(pos.x).floor() as i32, ax.max(pos.x).ceil() as i32);
        let (y0, y1) = if dy.abs() <= line_h * 0.8 {
            ((ay - line_h * 0.5).floor() as i32, (ay + line_h * 0.5).ceil() as i32)
        } else {
            (ay.min(pos.y).floor() as i32, ay.max(pos.y).ceil() as i32)
        };
        let (win_w, win_h) = self
            .window
            .as_ref()
            .map_or((1920i32, 1080i32), |w| {
                let s = w.inner_size();
                (s.width as i32, s.height as i32)
            });
        let cx0 = x0.clamp(0, win_w);
        let cy0 = y0.clamp(0, win_h);
        let cx1 = x1.clamp(0, win_w);
        let cy1 = y1.clamp(0, win_h);
        let w = (cx1 - cx0).max(0) as u32;
        let h = (cy1 - cy0).max(0) as u32;
        if w < 2 || h < 2 || (w as usize) * (h as usize) > 4_000_000 {
            return;
        }
        // Translucent premultiplied blue highlight: rgba(59, 130, 246, 68).
        const SEL_PX: u32 = 0x4410_2342;
        let ov = facet::Overlay { x: cx0, y: cy0, w, h, pixels: vec![SEL_PX; (w * h) as usize] };
        if self.selection_overlay.as_ref() != Some(&ov) {
            self.selection_overlay = Some(ov);
            self.push_window_overlays();
        }
    }

    fn clear_selection_preview(&mut self) {
        self.select_drag = None;
        if self.selection_overlay.take().is_some() {
            self.push_window_overlays();
        }
    }

    /// Notifies the server when the window becomes hidden (minimized/occluded)
    /// or visible again so background windows consume zero bandwidth/CPU.
    fn sync_visibility(&mut self) {
        let vis = !self.minimized && !self.occluded;
        if vis != self.last_vis {
            self.last_vis = vis;
            self.input.outbox.send(&json!({"t": "vis", "on": vis}));
            log(&format!("window visibility -> {}", if vis { "visible" } else { "hidden (paused)" }));
        }
    }

    /// Copies the latest rendered browser frame to the local clipboard.
    fn copy_screenshot(&mut self) {
        let Some(cb) = self.clipboard.as_mut() else {
            self.hud.show_toast("Clipboard unavailable", hud::Tone::Warn, Duration::from_secs(2));
            self.sync_hud();
            return;
        };
        let mut frame = self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if frame.is_none() && SCREEN.presents.load(Ordering::Relaxed) {
            if let Some(tx) = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().cloned() {
                let (reply_tx, reply_rx) = mpsc::channel();
                if tx.send(EngineMsg::Screenshot(reply_tx)).is_ok() {
                    frame = reply_rx.recv_timeout(Duration::from_millis(500)).ok().flatten();
                }
            }
        }
        let Some(f) = frame else {
            self.hud.show_toast("No frame available to capture", hud::Tone::Info, Duration::from_secs(2));
            self.sync_hud();
            return;
        };
        let mut rgba = Vec::with_capacity(f.pixels.len() * 4);
        for &px in f.pixels.iter() {
            rgba.push(((px >> 16) & 0xff) as u8);
            rgba.push(((px >> 8) & 0xff) as u8);
            rgba.push((px & 0xff) as u8);
            rgba.push(255);
        }
        let img = arboard::ImageData { width: f.width as usize, height: f.height as usize, bytes: std::borrow::Cow::Owned(rgba) };
        match cb.set_image(img) {
            Ok(()) => self.hud.show_toast("Screenshot copied to clipboard", hud::Tone::Good, Duration::from_secs(2)),
            Err(e) => {
                log(&format!("screenshot clipboard: {e}"));
                self.hud.show_toast("Screenshot failed", hud::Tone::Warn, Duration::from_secs(2));
            }
        }
        self.sync_hud();
    }

    /// "picture N ms" when pictures arrive noticeably later than a round
    /// trip (the page draws more than the link or this computer can take,
    /// and pictures in between are skipped), else nothing.
    fn picture_text(&self) -> Option<String> {
        let (age, _) = self.picture_age?;
        let rtt = self.latency.unwrap_or_default();
        (age > rtt + Duration::from_millis(100)).then(|| format!("picture {}", fmt_latency(age)))
    }

    fn update_title(&self) {
        let Some(w) = &self.window else { return };
        let page = if self.page_title.is_empty() { APP } else { &self.page_title };
        let labelled;
        let page = match LABEL.get() {
            Some(l) => {
                labelled = format!("{page} · {l}");
                labelled.as_str()
            }
            None => page,
        };
        let ro;
        let page = if self.input.view_only {
            ro = format!("{page} · view only");
            ro.as_str()
        } else {
            page
        };
        let muted_str;
        let page = if self.audio_ctl.as_ref().is_some_and(|a| a.is_muted()) {
            muted_str = format!("{page} · muted");
            muted_str.as_str()
        } else {
            page
        };
        let ms;
        let page = match self.latency.filter(|_| self.show_latency) {
            Some(d) => {
                ms = match self.input_shown.clone().or_else(|| self.picture_text()) {
                    Some(p) => format!("{page} · {} · {p}", fmt_latency(d)),
                    None => format!("{page} · {}", fmt_latency(d)),
                };
                ms.as_str()
            }
            None => page,
        };
        match &self.status {
            Some(s) => w.set_title(&format!("{page} — {s}")),
            None => w.set_title(page),
        }
    }

    /// Local clipboard -> browser, when it changed (checked when the window
    /// gets focus, i.e. after the user copied something elsewhere).
    fn push_clipboard(&mut self) {
        let Some(cb) = self.clipboard.as_mut() else { return };
        if !self.input.outbox.connected() {
            return;
        }
        if let Some((contents, seen)) = clip::read(cb, &self.last_clip) {
            log(&format!("clipboard -> browser ({})", contents.describe()));
            self.input.send(clip::to_json(&contents));
            self.last_clip = seen;
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        let mut next: Option<Instant> = self.flush_resize();
        let mut push_deadline = |d: Instant| {
            next = Some(match next {
                Some(cur) => cur.min(d),
                None => d,
            });
        };
        if self.pending_move {
            let due = self.last_move_sent.map_or(now, |t| t + MOUSE_COALESCE);
            if now >= due {
                self.flush_mouse_move();
            } else {
                push_deadline(due);
            }
        }
        if let Some(at) = self.drop_at {
            let due = at + Duration::from_millis(50);
            if now >= due {
                self.drop_at = None;
                let files = std::mem::take(&mut self.dropped_files);
                if !files.is_empty() && !self.input.view_only && self.input.outbox.connected() {
                    let count = files.len();
                    let (x, y) = self.input.remote_pos();
                    let outbox = self.input.outbox.clone();
                    self.hud.show_toast(
                        format!("Uploading {count} dropped file{}", if count == 1 { "" } else { "s" }),
                        hud::Tone::Info,
                        Duration::from_secs(3),
                    );
                    self.sync_hud();
                    let proxy = self.proxy.clone();
                    thread::spawn(move || {
                        files::upload_dropped(outbox, files, x, y, move |count, sent, total| {
                            let _ = proxy.send_event(UserEvent::UploadProgress { files: count, sent, total });
                        });
                    });
                }
            } else {
                push_deadline(due);
            }
        }
        if self.hud.expire(now) || (self.hud.visible && self.last_hud_refresh.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(250))) {
            self.sync_hud();
        }
        if let Some(d) = self.hud.next_deadline() {
            push_deadline(d);
        }
        if self.hud.visible {
            push_deadline(now + Duration::from_millis(250));
        }
        // Client-driven local caret blink: zero server frames while idle in a text field.
        if let Some(d) = self.typing.next_blink_deadline(now) {
            self.show_typing();
            push_deadline(d);
        }
        match next {
            Some(d) => el.set_control_flow(ControlFlow::WaitUntil(d)),
            None => el.set_control_flow(ControlFlow::Wait),
        }
    }

    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Restored (unmaximized) size: --width/--height, or 80% of the screen.
        let size = match el.primary_monitor().map(|m| m.size()) {
            Some(m) if !self.sized => PhysicalSize::new(m.width * 4 / 5, m.height * 4 / 5),
            _ => PhysicalSize::new(self.initial.0, self.initial.1),
        };
        let mut attrs = Window::default_attributes().with_title(APP).with_inner_size(size);
        if let Some(icon) = load_window_icon() {
            attrs = attrs.with_window_icon(Some(icon));
        }
        if self.start_fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        } else if !self.sized {
            attrs = attrs.with_maximized(true);
        }
        let window = Arc::new(el.create_window(attrs).unwrap_or_else(|e| fail(format!("window: {e}"))));
        window.set_ime_allowed(true);
        if !self.start_fullscreen && !self.sized {
            // Some window managers ignore the creation-time attribute.
            window.set_maximized(true);
            self.keep_maximized = Some(Instant::now() + Duration::from_secs(2));
        }
        if self.hidpi {
            self.input.dpr = window.scale_factor();
        }
        log(&format!(
            "window created: inner {:?}, maximized {}, scale factor {}, monitor {:?}",
            window.inner_size(),
            window.is_maximized(),
            window.scale_factor(),
            window.current_monitor().map(|m| m.size())
        ));
        let ctx = softbuffer::Context::new(window.clone()).unwrap_or_else(|e| fail(format!("softbuffer: {e}")));
        self.surface = Some(softbuffer::Surface::new(&ctx, window.clone()).unwrap_or_else(|e| fail(format!("surface: {e}"))));
        self.window_resized(window.inner_size());
        self.window = Some(window.clone());
        self.status = Some("connecting…".into());
        self.update_title();
        let link = self.link.take().unwrap();
        let (outbox, proxy, latest) = (self.input.outbox.clone(), self.proxy.clone(), self.latest.clone());
        let audio = self.audio.then(|| Arc::new(audio::Audio::start()));
        self.audio_ctl = audio.clone();
        SCREEN.set_size(window.inner_size());
        self.sync_hud();
        let gpu = (self.gpu, self.gpu_target(&window));
        // WebRender/SWGL use deep stacks; Windows threads default to 1-2 MB.
        thread::Builder::new()
            .name("engine".into())
            .stack_size(64 << 20)
            .spawn(move || connection(link, outbox, proxy, latest, audio, gpu))
            .unwrap_or_else(|e| fail(format!("engine thread: {e}")));
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        let Some(window) = self.window.clone() else { return };
        match event {
            UserEvent::Frame => {
                if !self.has_frame {
                    self.has_frame = true;
                    self.sync_hud();
                }
                window.request_redraw();
            }
            UserEvent::Presented => {
                if !self.has_frame {
                    self.has_frame = true;
                    self.sync_hud();
                }
                self.input.placement = *SCREEN.placement.lock().unwrap_or_else(|e| e.into_inner());
                self.after_present();
            }
            UserEvent::Title(t) => {
                self.page_title = t;
                self.update_title();
            }
            UserEvent::Connected => {
                self.status = None;
                if std::mem::take(&mut self.was_disconnected) {
                    self.hud.show_toast("Reconnected", hud::Tone::Good, Duration::from_secs(2));
                }
                self.update_title();
                self.sync_hud();
                // A new browser run (or server) does not know our size.
                self.sent_size = None;
                self.window_resized(window.inner_size());
                if let Some((s, _)) = self.pending_resize {
                    self.pending_resize = Some((s, Instant::now() - RESIZE_SETTLE));
                }
                if window.has_focus() {
                    self.push_clipboard();
                }
            }
            UserEvent::Access(a) => {
                let view_only = a == "view";
                if view_only != self.input.view_only {
                    log(&format!("access: {a}"));
                    self.input.view_only = view_only;
                    if view_only {
                        self.hud.show_toast("View-only session", hud::Tone::Info, Duration::from_secs(3));
                    }
                    self.update_title();
                    self.sync_hud();
                }
            }
            UserEvent::Loading(on) => {
                self.status = on.then(|| "loading…".to_owned());
                self.update_title();
                self.sync_hud();
            }
            UserEvent::Latency(d) => {
                // Input stopped: its figure goes after a few seconds.
                self.refresh_input_latency(true);
                // Pictures stopped coming (a still page): no longer behind.
                if self.picture_age.is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(2)) {
                    self.picture_age = None;
                    self.update_title();
                }
                // Round to what is shown, so the title changes only when
                // the text does.
                let shown = |d: Option<Duration>| d.map(fmt_latency);
                if shown(d) != shown(self.latency) {
                    self.latency = d;
                    self.update_title();
                }
                if let Some(d) = d {
                    self.latency_log.add(d);
                    self.hud.note_sample(d.as_millis().min(u32::MAX as u128) as u32);
                }
                if self.hud.visible {
                    self.sync_hud();
                }
            }
            UserEvent::PictureAge(age) => {
                let before = self.picture_text();
                self.picture_age = Some((age, Instant::now()));
                if self.picture_text() != before {
                    self.update_title();
                }
            }
            UserEvent::Disconnected(why) => {
                self.latency = None;
                self.picture_age = None;
                self.was_disconnected = true;
                self.status = Some(format!("reconnecting… ({why})"));
                self.update_title();
                self.sync_hud();
                self.input.held.clear();
                self.input.buttons = 0;
            }
            UserEvent::Fatal(msg) => {
                el.exit();
                fail(msg);
            }
            UserEvent::Clip(contents) => {
                if let Some(cb) = self.clipboard.as_mut() {
                    match clip::write(cb, &contents) {
                        Ok(seen) => {
                            if contents.html.is_some() || contents.png.is_some() {
                                log(&format!("clipboard <- browser ({})", contents.describe()));
                            }
                            self.last_clip = seen;
                        }
                        Err(e) => log(&format!("clipboard: {e}")),
                    }
                }
            }
            UserEvent::Caret(rect, style, line) => {
                if rect.is_some() && self.caret.is_none() && self.caret_notes < 3 {
                    self.caret_notes += 1;
                    log(&format!("caret in a text field at {rect:?}: input method window follows it"));
                }
                self.caret = rect;
                self.typing.caret(rect, style, line);
                self.place_ime();
                self.show_typing();
            }
            UserEvent::Cursor(c) => {
                if self.last_cursor != Some(c) {
                    self.last_cursor = Some(c);
                    match cursor_icon(c) {
                        Some(icon) => {
                            window.set_cursor_visible(true);
                            window.set_cursor(icon);
                        }
                        None => window.set_cursor_visible(false),
                    }
                }
            }
            UserEvent::MenuItems(items) => {
                self.menu_items = items;
                self.update_menu_hover(self.input.pos);
            }
            // Someone else's file picker: only who operates the browser answers.
            UserEvent::Pick(_) if self.input.view_only => {}
            UserEvent::Pick(req) => {
                let outbox = self.input.outbox.clone();
                let win = self.window.clone();
                let proxy = self.proxy.clone();
                thread::spawn(move || {
                    files::pick_and_upload(outbox, req, win, move |count, sent, total| {
                        let _ = proxy.send_event(UserEvent::UploadProgress { files: count, sent, total });
                    });
                });
            }
            UserEvent::Fullscreen(on) => {
                if on && window.fullscreen().is_none() {
                    self.page_fullscreen = true;
                    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                } else if !on && self.page_fullscreen {
                    self.page_fullscreen = false;
                    window.set_fullscreen(None);
                }
            }
            UserEvent::UploadProgress { files, sent, total } => {
                let done = total > 0 && sent >= total;
                let msg = if done {
                    format!("Uploaded {files} file{}", if files == 1 { "" } else { "s" })
                } else if total > 0 {
                    let pct = ((sent * 100) / total).min(100);
                    format!("Uploading {files} file{} ({pct}%)", if files == 1 { "" } else { "s" })
                } else {
                    format!("Uploading {files} file{}", if files == 1 { "" } else { "s" })
                };
                self.hud.show_toast(
                    msg.clone(),
                    if done { hud::Tone::Good } else { hud::Tone::Info },
                    Duration::from_secs(2),
                );
                self.status = if done { None } else { Some(msg) };
                self.update_title();
                self.sync_hud();
            }
            UserEvent::Notify { title, body } => {
                local_os::notify(&title, &body);
                if !self.focused {
                    window.request_user_attention(Some(UserAttentionType::Informational));
                }
                let summary = if title.is_empty() { body } else if body.is_empty() { title } else { format!("{title}: {body}") };
                self.hud.show_toast(summary, hud::Tone::Info, Duration::from_secs(4));
                self.sync_hud();
            }
            UserEvent::ExternalUrl(url) => {
                if !self.input.view_only && local_os::open_external_url(&url) {
                    let scheme = url.split(':').next().unwrap_or("app");
                    self.hud.show_toast(format!("Opening {scheme}: link locally"), hud::Tone::Info, Duration::from_secs(3));
                    self.sync_hud();
                }
            }
            UserEvent::DownloadProgress { name, received, total, bps } => {
                let speed = if bps >= (1 << 20) {
                    format!(" {:.1} MB/s", bps as f64 / (1u64 << 20) as f64)
                } else if bps >= (1 << 10) {
                    format!(" {:.0} KB/s", bps as f64 / (1u64 << 10) as f64)
                } else {
                    String::new()
                };
                let msg = if total > 0 {
                    let pct = ((received * 100) / total).min(100);
                    format!("Downloading {name} ({pct}%{speed})")
                } else {
                    format!("Downloading {name} ({:.1} MB{speed})", received as f64 / (1024.0 * 1024.0))
                };
                // Show progress in the single top status pill + window title (not a second duplicate toast).
                self.status = Some(msg);
                self.update_title();
                self.sync_hud();
            }
            UserEvent::Downloaded { path, size } => {
                log(&format!("downloaded {}", path.display()));
                window.request_user_attention(Some(UserAttentionType::Informational));
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.downloaded_files.insert(name.clone(), path.clone());
                if !self.focused {
                    local_os::notify("Facet Download Complete", &name);
                }
                self.hud.show_download(path, size);
                // Clear any in-progress download status pill; the bottom-right card shows completion.
                if self.status.as_deref().is_some_and(|s| s.starts_with("Downloading ")) {
                    self.status = None;
                }
                self.update_title();
                self.sync_hud();
            }
            UserEvent::RevealDownload(name) => {
                let path = self
                    .downloaded_files
                    .get(&name)
                    .cloned()
                    .filter(|p| p.exists())
                    .unwrap_or_else(|| files::Downloads::find_downloaded(&name));
                local_os::reveal_in_folder(&path);
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(size) => {
                self.minimized = size.width == 0 || size.height == 0;
                self.sync_visibility();
                if let (Some(until), Some(w)) = (self.keep_maximized, &self.window) {
                    if Instant::now() < until && !w.is_maximized() {
                        self.keep_maximized = None;
                        log("window was restored by the window manager; maximizing again");
                        w.set_maximized(true);
                    }
                }
                self.window_resized(size);
                SCREEN.set_size(size);
                self.sync_hud();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                self.sync_visibility();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if self.hidpi {
                    self.input.dpr = scale_factor;
                    self.sent_size = None;
                    if let Some(w) = &self.window {
                        self.window_resized(w.inner_size());
                    }
                }
            }
            WindowEvent::RedrawRequested => self.present(),
            WindowEvent::ModifiersChanged(m) => self.input.modifiers = m.state(),
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.input.key_note(|| format!("window {}", if focused { "focused" } else { "lost focus" }));
                if focused {
                    self.push_clipboard();
                } else {
                    self.clear_selection_preview();
                    if self.menu_hover_overlay.take().is_some() {
                        self.push_window_overlays();
                    }
                    self.input.release_all();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.input.pos = position;
                let (over_hud, hud_changed) = self.hud.hover(position.x, position.y);
                if over_hud != self.hud_pointer {
                    self.hud_pointer = over_hud;
                    if let Some(w) = &self.window {
                        if over_hud {
                            w.set_cursor_visible(true);
                            w.set_cursor(CursorIcon::Pointer);
                        } else {
                            match self.last_cursor.and_then(cursor_icon) {
                                Some(icon) => {
                                    w.set_cursor_visible(true);
                                    w.set_cursor(icon);
                                }
                                None if self.last_cursor == Some(34) => w.set_cursor_visible(false),
                                None => {
                                    w.set_cursor_visible(true);
                                    w.set_cursor(CursorIcon::Default);
                                }
                            }
                        }
                    }
                }
                if hud_changed {
                    self.sync_hud();
                }
                if self.select_drag.is_some() && (self.input.buttons & 1) != 0 {
                    self.update_selection_preview(position);
                }
                self.update_menu_hover(position);
                let now = Instant::now();
                if self.last_move_sent.is_none_or(|t| now.saturating_duration_since(t) >= MOUSE_COALESCE) {
                    self.pending_move = false;
                    self.last_move_sent = Some(now);
                    self.input.mouse("mm", 0, 0);
                } else {
                    self.pending_move = true;
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pos = self.input.pos;
                if state == ElementState::Pressed && button == MouseButton::Left {
                    if let Some(action) = self.hud.hit_test(pos.x, pos.y) {
                        match action {
                            hud::HudAction::OpenDownload(path) => {
                                local_os::open_file(&path);
                                self.hud.dismiss_download();
                            }
                            hud::HudAction::RevealDownload(path) => {
                                local_os::reveal_in_folder(&path);
                                self.hud.dismiss_download();
                            }
                            hud::HudAction::DismissDownload => {
                                self.hud.dismiss_download();
                            }
                        }
                        self.hud_pointer = false;
                        self.sync_hud();
                        return;
                    }
                }
                self.flush_mouse_move();
                if state == ElementState::Pressed {
                    self.typing.unknown(None);
                    self.show_typing();
                    if !self.menu_items.is_empty() {
                        self.menu_items.clear();
                        if self.menu_hover_overlay.take().is_some() {
                            self.push_window_overlays();
                        }
                    }
                }
                let (b, bit) = match button {
                    MouseButton::Left => (0, 1),
                    MouseButton::Middle => (1, 4),
                    MouseButton::Right => (2, 2),
                    MouseButton::Back => (3, 8),
                    MouseButton::Forward => (4, 16),
                    MouseButton::Other(_) => return,
                };
                let now = Instant::now();
                let pos = self.input.pos;
                if state == ElementState::Pressed {
                    self.input.buttons |= bit;
                    if b == 0 && !self.input.view_only && matches!(self.last_cursor, Some(2 | 28)) {
                        self.select_drag = Some((pos.x, pos.y));
                    } else {
                        self.clear_selection_preview();
                    }
                    let clicks = match self.input.last_click {
                        Some((t, p, lb, n))
                            if lb == b && now - t < Duration::from_millis(500) && (p.x - pos.x).abs() < 4.0 && (p.y - pos.y).abs() < 4.0 =>
                        {
                            n % 3 + 1
                        }
                        _ => 1,
                    };
                    self.input.last_click = Some((now, pos, b, clicks));
                    self.input.mouse("md", b, clicks);
                } else {
                    self.input.buttons &= !bit;
                    if b == 0 {
                        self.clear_selection_preview();
                    }
                    let clicks = self.input.last_click.map_or(1, |c| c.3);
                    self.input.mouse("mu", b, clicks);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.flush_mouse_move();
                let (dx, dy, mode) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x as f64 * 3.0, -y as f64 * 3.0, 1),
                    MouseScrollDelta::PixelDelta(p) => (-p.x, -p.y, 0),
                };
                let zoom_wheel = self.input.modifiers.control_key();
                let q = self.input.wheel(dx, dy, mode);
                // Ctrl+wheel zooms (not Cmd+wheel on macOS); show an instant local
                // zoom preview around the cursor while waiting for the server frame.
                if !self.input.view_only && !zoom_wheel {
                    if let Some(tx) = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        let _ = tx.send(EngineMsg::Wheel(dx as f32, dy as f32, mode));
                    }
                } else if !self.input.view_only && dy != 0.0 {
                    if let Some(q) = q {
                        let mul = if mode == 1 {
                            if dy < 0.0 { 1.10 } else { 1.0 / 1.10 }
                        } else {
                            (-dy * 0.0025).exp()
                        };
                        SCREEN.nudge_zoom(mul, (self.input.pos.x, self.input.pos.y), q);
                        if SCREEN.presents.load(Ordering::SeqCst) {
                            SCREEN.repaint();
                        } else if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::PinchGesture { delta, .. } => {
                // Ignore tiny accidental two-finger jitter on macOS trackpads.
                if !self.input.view_only && delta.abs() >= 0.025 {
                    self.flush_mouse_move();
                    let (x, y) = self.input.remote_pos();
                    let m = self.input.mods() | 2; // Ctrl modifier for browser zoom
                    let dy = -delta * 120.0;
                    let q = INPUT_TIMES.sent(false);
                    let fast = facet_proto::input::is_fast("wh");
                    let barrier = !fast && facet_proto::input::is_barrier(Some("wh"), true);
                    let raw = format!("{{\"t\":\"wh\",\"x\":{x},\"y\":{y},\"dx\":0,\"dy\":{dy},\"mode\":0,\"m\":{m},\"q\":{q}");
                    if self.input.outbox.send_fast_raw(raw, fast, barrier) {
                        let mul = (1.0 + delta).clamp(0.5, 2.0);
                        SCREEN.nudge_zoom(mul, (self.input.pos.x, self.input.pos.y), q);
                        if SCREEN.presents.load(Ordering::SeqCst) {
                            SCREEN.repaint();
                        } else if let Some(w) = &self.window {
                            w.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                if injected_text(&event, self.input.modifiers).is_none()
                    && (event.logical_key == Key::Named(NamedKey::F11)
                        || (MAC && self.input.modifiers.super_key() && event.logical_key == Key::Character("q".into()))
                        || (self.input.modifiers.alt_key()
                            && if MAC { self.input.modifiers.super_key() } else { self.input.modifiers.control_key() }
                            && matches!(
                                dom_code(event.physical_key).as_str(),
                                "KeyH" | "KeyM" | "KeyS" | "KeyR" | "KeyO" | "KeyF"
                            ))) =>
            {
                if event.state != ElementState::Pressed || event.repeat {
                    return;
                }
                if event.logical_key == Key::Named(NamedKey::F11) {
                    // F11 is the client's own fullscreen toggle (the browser
                    // follows the new window size like any other resize).
                    if let Some(w) = &self.window {
                        let full = w.fullscreen().is_some();
                        w.set_fullscreen(if full { None } else { Some(Fullscreen::Borderless(None)) });
                        self.page_fullscreen = false;
                        log(&format!("fullscreen {}", if full { "off" } else { "on" }));
                        if !full {
                            self.hud.show_toast("Fullscreen (F11 to exit)", hud::Tone::Info, Duration::from_secs(2));
                            self.sync_hud();
                        }
                    }
                    return;
                }
                match dom_code(event.physical_key).as_str() {
                    "KeyH" => {
                        self.hud.toggle_stats();
                        self.sync_hud();
                    }
                    "KeyM" => {
                        if let Some(a) = &self.audio_ctl {
                            let muted = a.toggle_mute();
                            log(&format!("audio {}", if muted { "muted" } else { "unmuted" }));
                            self.hud.show_toast(
                                if muted { "Audio Muted" } else { "Audio Unmuted" },
                                if muted { hud::Tone::Warn } else { hud::Tone::Good },
                                Duration::from_secs(2),
                            );
                            self.update_title();
                            self.sync_hud();
                        } else {
                            self.hud.show_toast("Audio disabled", hud::Tone::Info, Duration::from_secs(2));
                            self.sync_hud();
                        }
                    }
                    "KeyS" => self.copy_screenshot(),
                    "KeyR" => {
                        log("manual reconnect requested (Ctrl/Cmd+Alt+R)");
                        self.hud.show_toast("Reconnecting...", hud::Tone::Info, Duration::from_secs(2));
                        self.sync_hud();
                        self.input.outbox.set(None);
                    }
                    "KeyO" => {
                        if let Some(path) = self.hud.last_download().map(PathBuf::from) {
                            local_os::open_file(&path);
                            self.hud.dismiss_download();
                            self.sync_hud();
                        } else {
                            self.hud.show_toast("No downloaded file yet", hud::Tone::Info, Duration::from_secs(2));
                            self.sync_hud();
                        }
                    }
                    "KeyF" => {
                        if let Some(path) = self.hud.last_download().map(PathBuf::from) {
                            local_os::reveal_in_folder(&path);
                            self.hud.dismiss_download();
                            self.sync_hud();
                        } else {
                            self.hud.show_toast("No downloaded file yet", hud::Tone::Info, Duration::from_secs(2));
                            self.sync_hud();
                        }
                    }
                    _ => el.exit(), // Cmd+Q quits the client, not the remote browser
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                let down = event.state == ElementState::Pressed;
                let mut key = dom_key(&event.logical_key);
                let mut code = dom_code(event.physical_key);
                if MAC && key == "Meta" {
                    key = "Control".into();
                    code = code.replace("Meta", "Control");
                }
                if self.input.modifiers.control_key() || (MAC && self.input.modifiers.super_key()) {
                    if let Some(letter) = shortcut_letter(&code, self.input.modifiers.shift_key()) {
                        key = letter;
                    }
                }
                let id = if code.is_empty() { key.clone() } else { code.clone() };
                // Paste: make sure the browser has the current local
                // clipboard first (focus changes are not always reported).
                let m = self.input.modifiers;
                let paste_mod = if MAC { m.super_key() } else { m.control_key() };
                if down
                    && !is_synthetic
                    && ((paste_mod && code == "KeyV") || (m.shift_key() && code == "Insert"))
                {
                    self.push_clipboard();
                }
                if matches!(event.logical_key, Key::Named(_)) || is_synthetic {
                    self.input.key_note(|| {
                        format!("key {} {key} ({code}){}{}", if down { "down" } else { "up" },
                            if event.repeat { " repeat" } else { "" }, if is_synthetic { " synthetic" } else { "" })
                    });
                }
                if !is_synthetic {
                    if let Some(text) = injected_text(&event, self.input.modifiers) {
                        // Typed as a character, not a key: send the text.
                        // (The release finds nothing held and is dropped.)
                        if down {
                            self.input.key_note(|| format!("injected character typed as text (key was {key}, {code})"));
                            self.input.last_key_text = Some((Instant::now(), text.clone()));
                            if let Some(q) = self.input.send(json!({"t": "text", "s": text})) {
                                self.typing.op(q, predict::Op::Insert(text));
                                self.show_typing();
                            }
                        }
                        return;
                    }
                }
                if is_synthetic {
                    // Windows reports keys held while the window gains focus
                    // as synthetic presses (ignored: they were pressed
                    // elsewhere), and releases on focus loss as synthetic
                    // releases (forwarded quietly; Focused(false) also
                    // releases everything).
                    if !down && self.input.held.remove(&id).is_some() {
                        self.input.send(json!({"t": "ku", "key": key, "code": code, "rep": false, "quiet": true}));
                    }
                    return;
                }
                if down {
                    if let Some(text) = &event.text {
                        self.input.last_key_text = Some((Instant::now(), text.to_string()));
                    }
                    self.input.held.insert(id, key.clone());
                } else if self.input.held.remove(&id).is_none() {
                    // Already released (focus loss) or pressed outside the
                    // window: the browser never saw it go down. A lone Alt
                    // release would turn on its menu bar's keyboard mode.
                    self.input.key_note(|| format!("key up {key} ({code}) not forwarded: not down in the browser"));
                    return;
                }
                let q = self.input.send(json!({
                    "t": if down { "kd" } else { "ku" },
                    "key": key,
                    "code": code,
                    "rep": event.repeat,
                    "m": self.input.mods(),
                }));
                if down {
                    // Typing and editing keys in a text field are drawn
                    // right away (see `predict`); other keys end the guesses.
                    // (Modifiers alone change nothing there.)
                    let modifier = matches!(&event.logical_key, Key::Named(
                        NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::AltGraph
                            | NamedKey::Super | NamedKey::Meta | NamedKey::Hyper | NamedKey::CapsLock
                            | NamedKey::NumLock | NamedKey::Fn | NamedKey::FnLock
                    ));
                    match (edit_op(&event, self.input.modifiers), q) {
                        (Some(op), Some(q)) => self.typing.op(q, op),
                        _ if modifier => {}
                        _ => self.typing.unknown(q),
                    }
                    // Local keyboard scroll prediction when no text field has focus
                    // and no Ctrl/Alt/Super modifier is held.
                    let m = self.input.modifiers;
                    if !self.input.view_only
                        && self.caret.is_none()
                        && !m.control_key()
                        && !m.alt_key()
                        && !m.super_key()
                    {
                        let page = self
                            .window
                            .as_ref()
                            .map_or(720.0, |w| (w.inner_size().height as f64 / self.input.dpr.max(0.5)) as f32)
                            * 0.85;
                        let dy = match &event.logical_key {
                            Key::Named(NamedKey::PageDown) if !m.shift_key() => Some(page),
                            Key::Named(NamedKey::PageUp) if !m.shift_key() => Some(-page),
                            Key::Named(NamedKey::Space) => Some(if m.shift_key() { -page } else { page }),
                            Key::Named(NamedKey::ArrowDown) if !m.shift_key() => Some(48.0),
                            Key::Named(NamedKey::ArrowUp) if !m.shift_key() => Some(-48.0),
                            _ => None,
                        };
                        if let Some(dy) = dy {
                            if let Some(tx) = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                                let _ = tx.send(EngineMsg::KeyScroll(dy));
                            }
                        }
                    }
                    self.show_typing();
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                // Some platforms report plain typing both as a key and as a
                // commit; the key event already typed it.
                let dup = matches!(&self.input.last_key_text,
                    Some((t, s)) if *s == text && t.elapsed() < Duration::from_millis(100));
                self.input.key_note(|| format!("ime commit of {} chars{}", text.chars().count(), if dup { " (duplicate of a key, skipped)" } else { "" }));
                if !dup && !text.is_empty() {
                    if let Some(q) = self.input.send(json!({"t": "text", "s": text})) {
                        self.typing.op(q, predict::Op::Insert(text));
                    }
                }
                self.typing.preedit(String::new());
                self.show_typing();
            }
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
                if self.link.as_ref().is_some_and(|link| link.workspace.is_some()) {
                    // Winit gives UTF-8 byte positions. Gecko expects UTF-16 units.
                    let caret = cursor.and_then(|(_, end)| text.get(..end))
                        .unwrap_or(&text).encode_utf16().count();
                    self.input.send(json!({"t":"preedit","s":text,"caret":caret}));
                } else {
                    self.typing.preedit(text);
                    self.show_typing();
                }
            }
            WindowEvent::HoveredFile(_) => {
                if !self.input.view_only {
                    self.hud.show_toast("Drop file(s) to upload to page", hud::Tone::Info, Duration::from_secs(2));
                    self.sync_hud();
                }
            }
            WindowEvent::HoveredFileCancelled => {
                self.sync_hud();
            }
            WindowEvent::DroppedFile(path) => {
                if !self.input.view_only {
                    self.dropped_files.push(path);
                    self.drop_at = Some(Instant::now());
                }
            }
            WindowEvent::Ime(Ime::Enabled) => self.input.key_note(|| "ime enabled".into()),
            WindowEvent::Ime(Ime::Disabled) => self.input.key_note(|| "ime disabled".into()),
            _ => {}
        }
    }
}

/// Where the remote frame sits in the window: `local = remote * scale + offset`.
#[derive(Clone, Copy)]
struct Placement {
    scale: f64,
    ox: f64,
    oy: f64,
}

impl Placement {
    fn fit(win: (usize, usize), frame: (usize, usize)) -> Self {
        if win.0 == 0 || win.1 == 0 || frame.0 == 0 || frame.1 == 0 {
            return Placement { scale: 1.0, ox: 0.0, oy: 0.0 };
        }
        let scale = (win.0 as f64 / frame.0 as f64).min(win.1 as f64 / frame.1 as f64);
        let ox = ((win.0 as f64 - frame.0 as f64 * scale) / 2.0).max(0.0).floor();
        let oy = ((win.1 as f64 - frame.1 as f64 * scale) / 2.0).max(0.0).floor();
        Placement { scale, ox, oy }
    }

    /// Keeps the old frame top-left anchored at 1:1 while the user is actively
    /// dragging the window border so the page does not jump/center-scale.
    fn fit_for(win: (usize, usize), frame: (usize, usize), resizing: bool) -> Self {
        if resizing && (win.0 != frame.0 || win.1 != frame.1) {
            Placement { scale: 1.0, ox: 0.0, oy: 0.0 }
        } else {
            Self::fit(win, frame)
        }
    }

    /// Applies an instant local zoom transform anchored at `z.anchor` (window pixels).
    fn with_zoom(self, z: ZoomPreview) -> Self {
        Placement {
            scale: self.scale * z.factor,
            ox: z.anchor.0 - (z.anchor.0 - self.ox) * z.factor,
            oy: z.anchor.1 - (z.anchor.1 - self.oy) * z.factor,
        }
    }
}

const BACKGROUND: u32 = 0x0020_2124;

/// Cached flattened fixed-point (Q16) area-averaging tables for downscaling.
struct ScaleCache {
    key: (usize, usize, usize, usize, u64),
    col_ranges: Vec<(u32, u32)>,
    col_entries: Vec<(u32, u32)>, // (src_x, weight_q16)
    row_ranges: Vec<(u32, u32)>,
    row_entries: Vec<(u32, u32)>, // (src_y, weight_q16)
    acc: Vec<[u32; 3]>,
}

impl ScaleCache {
    fn get_or_build(cache: &mut Option<Self>, fw: usize, fh: usize, dw: usize, dh: usize, scale: f64) -> &mut Self {
        let key = (fw, fh, dw, dh, scale.to_bits());
        if cache.as_ref().is_none_or(|c| c.key != key) {
            let (col_ranges, col_entries) = spans_q16(fw, dw, scale);
            let (row_ranges, row_entries) = spans_q16(fh, dh, scale);
            *cache = Some(ScaleCache {
                key,
                col_ranges,
                col_entries,
                row_ranges,
                row_entries,
                acc: vec![[0u32; 3]; dw],
            });
        }
        cache.as_mut().unwrap()
    }
}

/// Fills only the letterbox border strips around `(ox, oy, n, rows)` instead of
/// writing the entire framebuffer twice.
fn fill_letterbox(buf: &mut [u32], w: usize, h: usize, ox: usize, oy: usize, dw: usize, dh: usize) {
    let x1 = (ox + dw).min(w);
    let y1 = (oy + dh).min(h);
    if oy > 0 {
        buf[..oy * w].fill(BACKGROUND);
    }
    if y1 < h {
        buf[y1 * w..h * w].fill(BACKGROUND);
    }
    if ox > 0 || x1 < w {
        for y in oy..y1 {
            let row = &mut buf[y * w..(y + 1) * w];
            if ox > 0 {
                row[..ox].fill(BACKGROUND);
            }
            if x1 < w {
                row[x1..].fill(BACKGROUND);
            }
        }
    }
}

/// Copies `f` into `buf` (window-sized) at `p`, area-averaged when scaled down.
fn blit(buf: &mut [u32], w: usize, h: usize, f: &Frame, p: Placement, cache: &mut Option<ScaleCache>) {
    let (fw, fh) = (f.width as usize, f.height as usize);
    if p.scale > 1.0 || p.ox < 0.0 || p.oy < 0.0 {
        // Fast zoomed/panned blit (used during local instant zoom previews).
        let inv = 1.0 / p.scale.max(1e-6);
        let x_lut: Vec<Option<usize>> = (0..w)
            .map(|dx| {
                let sx = ((dx as f64 - p.ox) * inv).floor() as isize;
                (sx >= 0 && (sx as usize) < fw).then_some(sx as usize)
            })
            .collect();
        for dy in 0..h {
            let row = &mut buf[dy * w..(dy + 1) * w];
            let sy = ((dy as f64 - p.oy) * inv).floor() as isize;
            if sy < 0 || (sy as usize) >= fh {
                row.fill(BACKGROUND);
                continue;
            }
            let src = &f.pixels[sy as usize * fw..(sy as usize + 1) * fw];
            for (dst, &sx) in row.iter_mut().zip(&x_lut) {
                *dst = sx.map_or(BACKGROUND, |x| src[x]);
            }
        }
        return;
    }
    let dw = ((fw as f64 * p.scale).round() as usize).min(w);
    let dh = ((fh as f64 * p.scale).round() as usize).min(h);
    let (ox, oy) = (p.ox as usize, p.oy as usize);
    let vis_w = dw.min(w.saturating_sub(ox));
    let vis_h = dh.min(h.saturating_sub(oy));
    fill_letterbox(buf, w, h, ox, oy, vis_w, vis_h);
    if vis_w == 0 || vis_h == 0 {
        return;
    }
    if p.scale >= 1.0 {
        if ox == 0 && vis_w == w && fw == w {
            buf[oy * w..(oy + vis_h) * w].copy_from_slice(&f.pixels[..vis_h * fw]);
        } else {
            for y in 0..vis_h {
                buf[(oy + y) * w + ox..(oy + y) * w + ox + vis_w]
                    .copy_from_slice(&f.pixels[y * fw..y * fw + vis_w]);
            }
        }
        return;
    }
    // Cached fixed-point (Q16) area-averaging downscale: zero per-frame Vec
    // allocations and pure integer arithmetic.
    let sc = ScaleCache::get_or_build(cache, fw, fh, dw, dh, p.scale);
    let acc = &mut sc.acc[..vis_w];
    let col_ranges = &sc.col_ranges[..vis_w];
    let col_entries = &sc.col_entries;
    for y in 0..vis_h {
        for a in acc.iter_mut() {
            *a = [0, 0, 0];
        }
        let (rs, re) = sc.row_ranges[y];
        for &(sy, wy) in &sc.row_entries[rs as usize..re as usize] {
            let src = &f.pixels[sy as usize * fw..(sy as usize + 1) * fw];
            for (a, &(cs, ce)) in acc.iter_mut().zip(col_ranges) {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for &(sx, wx) in &col_entries[cs as usize..ce as usize] {
                    let px = src[sx as usize];
                    r += ((px >> 16) & 0xff) * wx;
                    g += ((px >> 8) & 0xff) * wx;
                    b += (px & 0xff) * wx;
                }
                // `r,g,b` are Q16 (max 255<<16); shift right by 8 before
                // multiplying by `wy` (Q16) so product fits in u32 (Q24).
                a[0] += (r >> 8) * wy;
                a[1] += (g >> 8) * wy;
                a[2] += (b >> 8) * wy;
            }
        }
        let out = &mut buf[(oy + y) * w + ox..(oy + y) * w + ox + vis_w];
        for (d, a) in out.iter_mut().zip(acc.iter()) {
            let r = ((a[0] + (1 << 23)) >> 24).min(255);
            let g = ((a[1] + (1 << 23)) >> 24).min(255);
            let b = ((a[2] + (1 << 23)) >> 24).min(255);
            *d = r << 16 | g << 8 | b;
        }
    }
}

/// Flattened Q16 fixed-point source spans for shrinking `src` pixels to `dst`.
fn spans_q16(src: usize, dst: usize, scale: f64) -> (Vec<(u32, u32)>, Vec<(u32, u32)>) {
    let mut ranges = Vec::with_capacity(dst);
    let mut entries = Vec::with_capacity(dst * 3);
    for i in 0..dst {
        let start = entries.len() as u32;
        let (a, b) = ((i as f64 / scale).min(src as f64), ((i + 1) as f64 / scale).min(src as f64));
        let span = b - a;
        let mut j = a.floor() as usize;
        let mut sum = 0u32;
        while (j as f64) < b && j < src {
            let cover = b.min(j as f64 + 1.0) - a.max(j as f64);
            if cover > 0.0 && span > 0.0 {
                let w = ((cover / span) * 65536.0).round() as u32;
                if w > 0 {
                    entries.push((j as u32, w));
                    sum += w;
                }
            }
            j += 1;
        }
        if entries.len() as u32 == start {
            entries.push((src.saturating_sub(1).min(a as usize) as u32, 65536));
        } else if sum != 65536 {
            // Adjust the last weight so weights sum to exactly 65536.
            let last = entries.last_mut().unwrap();
            if sum > 65536 {
                last.1 = last.1.saturating_sub(sum - 65536);
            } else {
                last.1 += 65536 - sum;
            }
        }
        ranges.push((start, entries.len() as u32));
    }
    (ranges, entries)
}

impl App {
    /// What the engine thread makes its GPU context with.
    /// What the engine thread makes its GPU context with.
    fn gpu_target(&self, window: &Window) -> Option<GpuTarget> {
        use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
        if self.gpu == GpuMode::Off {
            return None;
        }
        let display = window.display_handle().ok()?.as_raw();
        let window = window.window_handle().ok()?.as_raw();
        Some(GpuTarget { display, window })
    }

    fn present(&mut self) {
        if SCREEN.presents.load(Ordering::SeqCst) {
            // The engine draws the window.
            SCREEN.repaint();
            return;
        }
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if self.surface_size != (size.width, size.height) {
            if surface.resize(w, h).is_err() {
                return;
            }
            self.surface_size = (size.width, size.height);
        }
        let Ok(mut buf) = surface.buffer_mut() else { return };
        let (w, h) = (size.width as usize, size.height as usize);
        let latest = self.latest.lock().unwrap();
        match latest.as_ref() {
            Some(f) => {
                let p = Placement::fit_for((w, h), (f.width as usize, f.height as usize), SCREEN.is_resizing());
                self.input.placement = p;
                let draw_p = match SCREEN.active_zoom() {
                    Some(z) => p.with_zoom(z),
                    None => p,
                };
                blit(&mut buf, w, h, f, draw_p, &mut self.scale_cache);
                if let Some(o) = self.typing_overlay.as_ref().filter(|_| draw_p.scale == 1.0) {
                    predict::blend(&mut buf, w, h, o, draw_p.ox as i32 + o.x, draw_p.oy as i32 + o.y);
                }
            }
            None => buf.fill(BACKGROUND),
        }
        drop(latest);
        if let Some(sel) = &self.selection_overlay {
            predict::blend(&mut buf, w, h, sel, sel.x, sel.y);
        }
        if let Some(mh) = &self.menu_hover_overlay {
            predict::blend(&mut buf, w, h, mh, mh.x, mh.y);
        }
        for o in &self.hud_layers {
            predict::blend(&mut buf, w, h, o, o.x, o.y);
        }
        let _ = buf.present();
        self.after_present();
    }

    /// A picture is on the screen: input to photon, the input method.
    fn after_present(&mut self) {
        self.fps = self.hud.note_frame(Instant::now());
        // The picture may have moved or been scaled.
        self.place_ime();
        // Typing the page now shows needs no guess any more.
        if self.typing.presented(INPUT_TIMES.shown.load(Ordering::SeqCst)) {
            self.show_typing();
        }
        INPUT_TIMES.presented(&mut self.presented);
        if !self.presented.is_empty() {
            self.input_latency.add(&self.presented);
            self.presented.clear();
        }
        self.refresh_input_latency(false);
    }

    /// Redraws the typing guesses (see `predict`).
    fn show_typing(&mut self) {
        let overlay = self.typing.overlay();
        if overlay == self.typing_overlay {
            return;
        }
        self.typing_overlay = overlay.clone();
        *SCREEN.overlay.lock().unwrap_or_else(|e| e.into_inner()) = overlay;
        if SCREEN.presents.load(Ordering::SeqCst) {
            SCREEN.repaint();
        } else if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Puts the input method's candidate window at the browser's caret
    /// (below it, as with a local text field).
    fn place_ime(&mut self) {
        let Some(window) = &self.window else { return };
        let Some((x, y, w, h)) = self.caret else { return };
        let p = self.input.placement;
        let area = (
            (p.ox + x * p.scale).round() as i32,
            (p.oy + y * p.scale).round() as i32,
            (w * p.scale).round().max(1.0) as u32,
            (h * p.scale).round().max(1.0) as u32,
        );
        if self.ime_area != Some(area) {
            self.ime_area = Some(area);
            window.set_ime_cursor_area(
                winit::dpi::PhysicalPosition::new(area.0, area.1),
                winit::dpi::PhysicalSize::new(area.2, area.3),
            );
        }
    }

    /// Keeps the title's input-to-photon figure current (at most twice a
    /// second, or when `force`d).
    fn refresh_input_latency(&mut self, force: bool) {
        if !force && self.input_checked.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            return;
        }
        self.input_checked = Some(Instant::now());
        let text = self.input_latency.current().map(|d| format!("input {}", fmt_latency(d)));
        if text != self.input_shown {
            self.input_shown = text;
            self.update_title();
        }
    }
}

pub const USAGE: &str = "usage: facet-client [facet://TOKEN@HOST:PORT?cert=...] [--width W --height H]
                  [--title LABEL] [--set KEY=VALUE ...]
       facet-client core [--dir DIR] [--controller 127.0.0.1:9095] [--secret SECRET]

The link can also come from $FACET_LINK or facet-client.ini. --set overrides a
setting of facet-client.ini (fullscreen, cleartype, clipboard, audio, hidpi).
core runs the local HTTP API (no window) for other programs, see README.";

fn main() {
    diag::init();
    facet::set_logger(|s| log(s));
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("core") {
        args.next();
        return headless::run(args.collect());
    }
    let mut link_arg = std::env::var("FACET_LINK").ok().filter(|l| !l.is_empty());
    let mut overrides: Vec<(String, String)> = Vec::new();
    let (mut width, mut height) = (1280u32, 800u32);
    let mut sized = false;
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| fail(format!("{a} needs a value")));
        match a.as_str() {
            "--width" => (width, sized) = (val().parse().unwrap_or_else(|_| fail("--width".into())), true),
            "--height" => (height, sized) = (val().parse().unwrap_or_else(|_| fail("--height".into())), true),
            "--title" => {
                let _ = LABEL.set(val());
            }
            "--set" => {
                let kv = val();
                let (k, v) = kv.split_once('=').unwrap_or_else(|| fail(format!("--set needs KEY=VALUE: {kv}")));
                overrides.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
            "-V" | "--version" => {
                println!("facet-client {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "-h" | "--help" => {
                println!("{}", USAGE);
                return;
            }
            _ if a.starts_with("facet://") => link_arg = Some(a),
            // macOS passes -psn_... to apps started from Finder on old systems.
            _ if a.starts_with("-psn_") => {}
            _ => fail(format!("unknown argument {a}")),
        }
    }
    let mut cfg = config::Config::load();
    // Command-line settings win over the file (not saved).
    cfg.values.extend(overrides);
    let link = match link_arg {
        Some(l) => Link::parse(&l).unwrap_or_else(|| fail(format!("not a valid link: {l}"))),
        None => match cfg.link() {
            Some(Some(l)) => l,
            Some(None) => fail(format!(
                "The link in {} is not valid. Replace it with the line  facet-server link  prints.",
                cfg.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
            )),
            None => match config::first_run(&mut cfg) {
                Some(l) => l,
                None => std::process::exit(0),
            },
        },
    };
    let start_fullscreen = cfg.flag("fullscreen", false);
    let cleartype = cfg.flag("cleartype", cfg!(windows));
    let share_clipboard = cfg.flag("clipboard", true);
    let hidpi = cfg.flag("hidpi", true);
    let audio = cfg.flag("audio", true);
    let show_latency = cfg.flag("latency", true);
    let gpu = match cfg.get("gpu").as_deref() {
        Some("on" | "yes" | "true" | "1") => GpuMode::On,
        Some("off" | "no" | "false" | "0") => GpuMode::Off,
        _ => GpuMode::Auto,
    };
    facet::set_subpixel_text(cleartype);
    log(&format!(
        "settings: fullscreen {start_fullscreen}, cleartype {cleartype}, clipboard {share_clipboard}, hidpi {hidpi}, audio {audio}, latency {show_latency}, gpu {gpu:?}"
    ));

    let event_loop = EventLoop::<UserEvent>::with_user_event().build().unwrap_or_else(|e| fail(format!("event loop: {e}")));
    let clipboard = if share_clipboard {
        arboard::Clipboard::new().map_err(|e| log(&format!("clipboard unavailable: {e}"))).ok()
    } else {
        None
    };
    let server_addr = link.server.clone();
    let mut app = App {
        proxy: event_loop.create_proxy(),
        link: Some(link),
        latest: Arc::new(Mutex::new(None)),
        input: Input {
            outbox: Arc::new(Outbox::default()),
            pos: PhysicalPosition::new(0.0, 0.0),
            modifiers: ModifiersState::empty(),
            buttons: 0,
            last_click: None,
            last_key_text: None,
            placement: Placement { scale: 1.0, ox: 0.0, oy: 0.0 },
            dpr: 1.0,
            held: HashMap::new(),
            key_notes: 0,
            view_only: false,
        },
        initial: (width, height),
        window: None,
        surface: None,
        surface_size: (0, 0),
        last_cursor: None,
        scale_cache: None,
        start_fullscreen,
        sized,
        hidpi,
        audio,
        gpu,
        pending_resize: None,
        sent_size: None,
        keep_maximized: None,
        clipboard,
        last_clip: clip::Seen::default(),
        page_fullscreen: false,
        page_title: String::new(),
        status: None,
        show_latency,
        latency: None,
        picture_age: None,
        caret: None,
        caret_notes: 0,
        typing: predict::Typing::default(),
        typing_overlay: None,
        ime_area: None,
        input_latency: InputLatency::default(),
        presented: Vec::new(),
        input_shown: None,
        input_checked: None,
        latency_log: LatencyLog::default(),
        audio_ctl: None,
        server_addr,
        has_frame: false,
        was_disconnected: false,
        hud: hud::Hud::default(),
        downloaded_files: HashMap::new(),
        hud_layers: Vec::new(),
        fps: 0,
        last_hud_refresh: None,
        last_move_sent: None,
        pending_move: false,
        select_drag: None,
        selection_overlay: None,
        dropped_files: Vec::new(),
        drop_at: None,
        menu_items: Vec::new(),
        menu_hover_overlay: None,
        minimized: false,
        occluded: false,
        last_vis: true,
        focused: true,
        hud_pointer: false,
    };
    event_loop.run_app(&mut app).unwrap_or_else(|e| fail(format!("{e}")));
    // Network and audio threads must not keep the process alive.
    std::process::exit(0);
}

#[cfg(test)]
mod input_fix_tests {
    use super::*;

    #[test]
    fn shortcut_letter_normalizes_ctrl_keys() {
        assert_eq!(shortcut_letter("KeyZ", false).as_deref(), Some("z"));
        assert_eq!(shortcut_letter("KeyZ", true).as_deref(), Some("Z"));
        assert_eq!(shortcut_letter("KeyA", false).as_deref(), Some("a"));
        assert_eq!(shortcut_letter("Digit1", false), None);
        assert_eq!(shortcut_letter("Enter", false), None);
    }

    #[test]
    fn placement_fit_scales_to_fill_window() {
        let p = Placement::fit((2560, 1440), (1280, 720));
        assert!((p.scale - 2.0).abs() < 1e-6);
        assert_eq!(p.ox, 0.0);
        assert_eq!(p.oy, 0.0);
        let p2 = Placement::fit((1920, 1080), (1920, 1080));
        assert!((p2.scale - 1.0).abs() < 1e-6);
        let p3 = Placement::fit((1280, 720), (2560, 1440));
        assert!((p3.scale - 0.5).abs() < 1e-6);
    }
}
