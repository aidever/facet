//! nvr-client: shows a remote Camoufox served by nvr-server.
//!
//! nvr-client <host:port> [--token T | $NVR_TOKEN] [--width 1280 --height 800]
//!
//! Without <host:port> the server and token are read from `nvr-client.ini`
//! next to the executable (`server = host:port`, `token = ...`), so the client
//! can be started by double-clicking it. Progress and errors go to
//! `nvr-client.log` next to the executable; on Windows fatal errors are also
//! shown in a message box (the GUI build has no console).
//!
//! The client starts maximized and the remote browser window follows the
//! client window's size, so the browser is always shown 1:1 (sharp). The
//! size is kept inside the fingerprint's screen; a larger client window shows
//! a border. F11 toggles borderless fullscreen; `fullscreen = yes` in the ini
//! starts that way. `cleartype = no` keeps grayscale text.
//!
//! The browser is drawn locally by WebRender (SWGL) from the transaction
//! stream; mouse, wheel and keyboard input go back to the server as JSON lines.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::num::NonZeroU32;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nvr::webrender::api::DocumentId;
use nvr::{EngineMsg, Frame, Session, KIND_EVENT, KIND_RECORD};
use serde_json::json;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

enum UserEvent {
    Frame,
    Title(String),
    /// The browser window's size; the local window follows it.
    ViewSize(u32, u32),
    Closed(String),
}

/// Diagnostics: a log file next to the executable, a panic hook and (on
/// Windows) a crash handler, so failures are never silent in the GUI build.
mod diag {
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    static LOG: Mutex<Option<std::fs::File>> = Mutex::new(None);
    static START: OnceLock<Instant> = OnceLock::new();

    pub fn log_path() -> Option<std::path::PathBuf> {
        std::env::current_exe().ok().map(|e| e.with_extension("log"))
    }

    pub fn init() {
        START.get_or_init(Instant::now);
        if let Some(f) = log_path().and_then(|p| std::fs::File::create(p).ok()) {
            *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
        }
        std::panic::set_hook(Box::new(|info| {
            let name = std::thread::current().name().unwrap_or("unnamed").to_owned();
            let msg = format!("crash: panic in thread '{name}': {info}");
            log(&msg);
            log(&std::backtrace::Backtrace::force_capture().to_string());
            message_box(&msg);
            std::process::exit(101);
        }));
        #[cfg(windows)]
        win::install_crash_handler();
        log(&format!(
            "nvr-client {} ({} {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }

    pub fn log(s: &str) {
        let t = START.get().map_or(0.0, |s| s.elapsed().as_secs_f64());
        eprintln!("nvr-client: {s}");
        let mut g = LOG.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "[{t:8.2}] {s}");
            let _ = f.flush();
        }
    }

    pub fn message_box(msg: &str) {
        #[cfg(windows)]
        win::message_box(msg);
        #[cfg(not(windows))]
        let _ = msg;
    }

    #[cfg(windows)]
    mod win {
        use windows_sys::Win32::System::Diagnostics::Debug::{SetUnhandledExceptionFilter, EXCEPTION_POINTERS};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

        pub fn message_box(msg: &str) {
            let mut text = msg.to_owned();
            if let Some(p) = super::log_path() {
                text += &format!("\n\nLog: {}", p.display());
            }
            let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
            let (text, title) = (w(&text), w("NVR browser"));
            unsafe {
                MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
            }
        }

        unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
            let rec = unsafe { &*(*info).ExceptionRecord };
            let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
            let addr = rec.ExceptionAddress as usize;
            let what = match rec.ExceptionCode as u32 {
                0xC0000005 => "access violation",
                0xC00000FD => "stack overflow",
                0xC000001D => "illegal instruction (CPU lacks a required instruction set?)",
                0xC0000409 => "stack buffer overrun / fail-fast",
                _ => "unhandled exception",
            };
            let msg = format!(
                "crash: {what} (code 0x{:08X}) at 0x{addr:X} (exe+0x{:X})",
                rec.ExceptionCode as u32,
                addr.wrapping_sub(base)
            );
            super::log(&msg);
            message_box(&msg);
            0 // EXCEPTION_CONTINUE_SEARCH
        }

        pub fn install_crash_handler() {
            unsafe {
                SetUnhandledExceptionFilter(Some(on_crash));
            }
        }
    }
}
use diag::log;

fn fail(msg: String) -> ! {
    log(&format!("error: {msg}"));
    diag::message_box(&msg);
    std::process::exit(1);
}

/// Settings from nvr-client.ini next to the exe (`key = value`, keys in
/// lower case): `server`, `token`, `fullscreen`, `cleartype`.
fn read_ini() -> HashMap<String, String> {
    let mut ini = HashMap::new();
    let Some(path) = std::env::current_exe().ok().map(|e| e.with_file_name("nvr-client.ini")) else {
        return ini;
    };
    let Ok(text) = std::fs::read_to_string(&path) else { return ini };
    log(&format!("reading {}", path.display()));
    for line in text.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            ini.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    ini
}

/// `no`/`off`/`false`/`0` -> false, anything else -> true.
fn ini_flag(ini: &HashMap<String, String>, key: &str, default: bool) -> bool {
    ini.get(key).map_or(default, |v| !matches!(v.to_ascii_lowercase().as_str(), "no" | "off" | "false" | "0"))
}

/// Network reader + WebRender engine. Returns when the stream ends.
fn engine(stream: TcpStream, proxy: EventLoopProxy<UserEvent>, latest: Arc<Mutex<Option<Frame>>>) {
    let (tx, rx) = mpsc::channel::<EngineMsg>();
    {
        let tx = tx.clone();
        let reader = thread::Builder::new().name("net".into()).spawn(move || {
            let result = (|| -> std::io::Result<()> {
                let mut z = zstd::stream::read::Decoder::new(BufReader::with_capacity(1 << 16, stream))?;
                nvr::read_magic(&mut z).map_err(|e| match e.kind() {
                    std::io::ErrorKind::InvalidData => e,
                    _ => std::io::Error::new(e.kind(), format!("the server closed the connection (wrong token?): {e}")),
                })?;
                log("stream accepted by the server");
                loop {
                    let mut kind = [0u8; 1];
                    if z.read_exact(&mut kind).is_err() {
                        return Ok(());
                    }
                    let Some(payload) = nvr::read_chunk(&mut z)? else { return Ok(()) };
                    let msg = match kind[0] {
                        KIND_RECORD => EngineMsg::Record(nvr::decode_record(&payload)?),
                        KIND_EVENT => EngineMsg::Event(String::from_utf8_lossy(&payload).into_owned()),
                        _ => continue,
                    };
                    if tx.send(msg).is_err() {
                        return Ok(());
                    }
                }
            })();
            let _ = tx.send(EngineMsg::Closed(result.err().map(|e| e.to_string())));
        });
        if let Err(e) = reader {
            fail(format!("network thread: {e}"));
        }
    }
    let mut records = 0usize;
    let mut first_frame = true;

    let mut session = Session::new(tx);
    let mut last_view = None;
    let mut dirty = Vec::new();
    // Open popups as reported by the browser: (x, y, w, h) in window pixels.
    let mut popups: Vec<(i32, i32, i32, i32)> = Vec::new();
    let mut popup_docs: Vec<Option<DocumentId>> = Vec::new();
    let mut frames: HashMap<DocumentId, Frame> = HashMap::new();
    loop {
        let Ok(first) = rx.recv() else { return };
        // Apply everything that is already queued before rendering, so a burst
        // of records costs one frame instead of one per record.
        let mut msg = Some(first);
        let mut changed = false;
        let deadline = Instant::now() + Duration::from_millis(30);
        while let Some(m) = msg.take() {
            match m {
                EngineMsg::Record(rec) => {
                    records += 1;
                    if records == 1 {
                        log("first record received");
                    }
                    session.apply(rec)
                }
                EngineMsg::FrameReady(doc) => {
                    if !dirty.contains(&doc) {
                        dirty.push(doc);
                    }
                }
                EngineMsg::Event(line) => {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                    match v["t"].as_str() {
                        Some("title") => {
                            let _ = proxy.send_event(UserEvent::Title(v["s"].as_str().unwrap_or("").to_owned()));
                        }
                        Some("log") => log(&format!("browser: {}", v["s"].as_str().unwrap_or(""))),
                        Some("popups") => {
                            let n = |p: &serde_json::Value, k: &str| p[k].as_f64().unwrap_or(0.0) as i32;
                            popups = v["list"]
                                .as_array()
                                .map(|l| l.iter().map(|p| (n(p, "x"), n(p, "y"), n(p, "w"), n(p, "h"))).collect())
                                .unwrap_or_default();
                            changed = true;
                        }
                        _ => {}
                    }
                }
                EngineMsg::Closed(err) => {
                    let _ = proxy.send_event(UserEvent::Closed(err.unwrap_or_else(|| "server closed the connection".into())));
                    return;
                }
            }
            if Instant::now() < deadline {
                msg = rx.try_recv().ok();
            }
        }
        let main = session.main_doc();
        if let Some(main) = main {
            let view = session.view(main).map(|r| r.size());
            if view != last_view {
                last_view = view;
                if let Some(v) = view {
                    log(&format!("browser view {}x{}", v.width, v.height));
                    let _ = proxy.send_event(UserEvent::ViewSize(v.width as u32, v.height as u32));
                }
            }
        }
        // Match popups to documents (a popup's document may show up after
        // the browser reports it, so this is redone every round).
        let mut assigned: Vec<Option<DocumentId>> = Vec::new();
        for &(_, _, w, h) in &popups {
            let taken: Vec<DocumentId> = assigned.iter().flatten().copied().collect();
            assigned.push(session.find_popup_doc(w, h, &taken));
        }
        if assigned != popup_docs || changed {
            if std::env::var_os("NVR_DEBUG").is_some() {
                eprintln!("nvr: popups {popups:?} -> {assigned:?}; views {:?}", session.debug_views());
            }
        }
        if assigned != popup_docs {
            for doc in assigned.iter().flatten() {
                if !popup_docs.contains(&Some(*doc)) && !dirty.contains(doc) {
                    dirty.push(*doc);
                }
            }
            popup_docs = assigned;
            changed = true;
        }
        for doc in dirty.drain(..) {
            let wanted = Some(doc) == main || popup_docs.contains(&Some(doc));
            if let Some(frame) = session.frame_ready(doc, wanted) {
                frames.insert(doc, frame);
                changed = true;
            }
        }
        if !changed {
            continue;
        }
        let Some(base) = main.and_then(|m| frames.get(&m)) else { continue };
        let mut out = base.clone();
        for (&(x, y, _, _), doc) in popups.iter().zip(&popup_docs) {
            if let Some(f) = doc.and_then(|d| frames.get(&d)) {
                overlay(&mut out, f, x, y);
            }
        }
        if first_frame {
            first_frame = false;
            log(&format!("first frame rendered: {}x{} after {records} records", out.width, out.height));
        }
        *latest.lock().unwrap() = Some(out);
        let _ = proxy.send_event(UserEvent::Frame);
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
    for by in y0..y1 {
        let ty = by - y;
        let src = &top.pixels[(ty * tw + (x0 - x)) as usize..(ty * tw + (x1 - x)) as usize];
        base.pixels[(by * bw + x0) as usize..(by * bw + x1) as usize].copy_from_slice(src);
    }
}

struct Input {
    out: TcpStream,
    pos: PhysicalPosition<f64>,
    modifiers: ModifiersState,
    buttons: u32,
    last_click: Option<(Instant, PhysicalPosition<f64>, u32, u32)>,
    last_key_text: Option<(Instant, String)>,
    placement: Placement,
    /// Keys the browser has seen go down and not up: code -> key.
    held: HashMap<String, String>,
    /// Keyboard diagnostics written to the log so far (capped).
    key_notes: u32,
}

impl Input {
    fn send(&mut self, v: serde_json::Value) {
        let mut line = v.to_string();
        line.push('\n');
        let _ = self.out.write_all(line.as_bytes());
    }

    fn mods(&self) -> u32 {
        let m = self.modifiers;
        (m.alt_key() as u32) | (m.control_key() as u32) << 1 | (m.shift_key() as u32) << 2 | (m.super_key() as u32) << 3
    }

    /// Window position -> browser window position.
    fn remote_pos(&self) -> (f64, f64) {
        let p = self.placement;
        (((self.pos.x - p.ox) / p.scale).max(0.0), ((self.pos.y - p.oy) / p.scale).max(0.0))
    }

    fn mouse(&mut self, t: &str, button: u32, clicks: u32) {
        let ((x, y), m, bs) = (self.remote_pos(), self.mods(), self.buttons);
        self.send(json!({"t": t, "x": x, "y": y, "b": button, "c": clicks, "m": m, "bs": bs}));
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

struct App {
    proxy: EventLoopProxy<UserEvent>,
    stream: Option<TcpStream>,
    latest: Arc<Mutex<Option<Frame>>>,
    input: Input,
    initial: (u32, u32),
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    view: Option<(u32, u32)>,
    /// Start in borderless fullscreen instead of a maximized window.
    start_fullscreen: bool,
    /// `--width/--height` given: start with that window size, not maximized.
    sized: bool,
    /// Window size not yet sent to the browser, and when it was last changed.
    pending_resize: Option<(PhysicalSize<u32>, Instant)>,
    /// Size last sent to the browser.
    sent_size: Option<PhysicalSize<u32>>,
    /// Until this time, maximize again if the window manager undoes it
    /// (Wine restores a window maximized before it was mapped).
    keep_maximized: Option<Instant>,
}

/// How long the window size must settle before the browser follows it.
/// Each browser resize relayouts and resends the whole scene.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);

impl App {
    fn window_resized(&mut self, size: PhysicalSize<u32>) {
        // Minimized windows report 0x0; keep the browser as it is.
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.pending_resize = Some((size, Instant::now()));
    }

    /// Sends a settled window size to the browser (the server keeps it
    /// inside the fingerprint's screen).
    fn flush_resize(&mut self, el: &ActiveEventLoop) {
        let Some((size, at)) = self.pending_resize else { return };
        let due = at + RESIZE_SETTLE;
        if Instant::now() < due {
            el.set_control_flow(ControlFlow::WaitUntil(due));
            return;
        }
        self.pending_resize = None;
        el.set_control_flow(ControlFlow::Wait);
        if self.sent_size != Some(size) {
            self.sent_size = Some(size);
            log(&format!("browser window -> {}x{}", size.width, size.height));
            self.input.send(json!({"t": "resize", "w": size.width, "h": size.height}));
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        self.flush_resize(el);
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
        let mut attrs = Window::default_attributes().with_title("NVR browser").with_inner_size(size);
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
        self.window = Some(window);
        let stream = self.stream.take().unwrap();
        let (proxy, latest) = (self.proxy.clone(), self.latest.clone());
        // WebRender/SWGL use deep stacks; Windows threads default to 1-2 MB.
        thread::Builder::new()
            .name("engine".into())
            .stack_size(64 << 20)
            .spawn(move || engine(stream, proxy, latest))
            .unwrap_or_else(|e| fail(format!("engine thread: {e}")));
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        let Some(window) = self.window.clone() else { return };
        match event {
            UserEvent::Frame => window.request_redraw(),
            UserEvent::Title(t) => window.set_title(&if t.is_empty() { "NVR browser".into() } else { t }),
            UserEvent::ViewSize(w, h) => {
                self.view = Some((w, h));
                window.request_redraw();
            }
            UserEvent::Closed(why) => {
                el.exit();
                fail(why);
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(size) => {
                if let (Some(until), Some(w)) = (self.keep_maximized, &self.window) {
                    if Instant::now() < until && !w.is_maximized() {
                        self.keep_maximized = None;
                        log("window was restored by the window manager; maximizing again");
                        w.set_maximized(true);
                    }
                }
                self.window_resized(size);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.present(),
            WindowEvent::ModifiersChanged(m) => self.input.modifiers = m.state(),
            WindowEvent::Focused(focused) => {
                self.input.key_note(|| format!("window {}", if focused { "focused" } else { "lost focus" }));
                if !focused {
                    self.input.release_all();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.input.pos = position;
                self.input.mouse("mm", 0, 0);
            }
            WindowEvent::MouseInput { state, button, .. } => {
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
                    let clicks = self.input.last_click.map_or(1, |c| c.3);
                    self.input.mouse("mu", b, clicks);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy, mode) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x as f64 * 3.0, -y as f64 * 3.0, 1),
                    MouseScrollDelta::PixelDelta(p) => (-p.x, -p.y, 0),
                };
                let ((x, y), m) = (self.input.remote_pos(), self.input.mods());
                self.input.send(json!({"t": "wh", "x": x, "y": y, "dx": dx, "dy": dy, "mode": mode, "m": m}));
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                if event.logical_key == Key::Named(NamedKey::F11) =>
            {
                // F11 is the client's own fullscreen toggle (the browser
                // follows the new window size like any other resize).
                if event.state == ElementState::Pressed && !event.repeat {
                    if let Some(w) = &self.window {
                        let full = w.fullscreen().is_some();
                        w.set_fullscreen(if full { None } else { Some(Fullscreen::Borderless(None)) });
                        log(&format!("fullscreen {}", if full { "off" } else { "on" }));
                    }
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                let down = event.state == ElementState::Pressed;
                let key = dom_key(&event.logical_key);
                let code = dom_code(event.physical_key);
                let id = if code.is_empty() { key.clone() } else { code.clone() };
                if matches!(event.logical_key, Key::Named(_)) || is_synthetic {
                    self.input.key_note(|| {
                        format!("key {} {key} ({code}){}{}", if down { "down" } else { "up" },
                            if event.repeat { " repeat" } else { "" }, if is_synthetic { " synthetic" } else { "" })
                    });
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
                self.input.send(json!({
                    "t": if down { "kd" } else { "ku" },
                    "key": key,
                    "code": code,
                    "rep": event.repeat,
                }));
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                // Some platforms report plain typing both as a key and as a
                // commit; the key event already typed it.
                let dup = matches!(&self.input.last_key_text,
                    Some((t, s)) if *s == text && t.elapsed() < Duration::from_millis(100));
                self.input.key_note(|| format!("ime commit of {} chars{}", text.chars().count(), if dup { " (duplicate of a key, skipped)" } else { "" }));
                if !dup && !text.is_empty() {
                    self.input.send(json!({"t": "text", "s": text}));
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
        let scale = (win.0 as f64 / frame.0 as f64).min(win.1 as f64 / frame.1 as f64).min(1.0);
        let ox = ((win.0 as f64 - frame.0 as f64 * scale) / 2.0).max(0.0).floor();
        let oy = ((win.1 as f64 - frame.1 as f64 * scale) / 2.0).max(0.0).floor();
        Placement { scale, ox, oy }
    }
}

const BACKGROUND: u32 = 0x0020_2124;

/// Copies `f` into `buf` (window-sized) at `p`, area-averaged when scaled down.
fn blit(buf: &mut [u32], w: usize, h: usize, f: &Frame, p: Placement) {
    buf.fill(BACKGROUND);
    let (fw, fh) = (f.width as usize, f.height as usize);
    let dw = ((fw as f64 * p.scale).round() as usize).min(w);
    let dh = ((fh as f64 * p.scale).round() as usize).min(h);
    let (ox, oy) = (p.ox as usize, p.oy as usize);
    if p.scale >= 1.0 {
        for y in 0..dh.min(h - oy) {
            let n = dw.min(w - ox);
            buf[(oy + y) * w + ox..(oy + y) * w + ox + n].copy_from_slice(&f.pixels[y * fw..y * fw + n]);
        }
        return;
    }
    // Area-averaging downscale: every destination pixel is the weighted mean
    // of the source pixels it covers. Bilinear sampling skips source pixels
    // when shrinking, which makes text jagged and blurry.
    let cols = spans(fw, dw, p.scale);
    let rows = spans(fh, dh, p.scale);
    let n = dw.min(w - ox);
    let mut acc = vec![[0f32; 3]; n];
    for (y, row_spans) in rows.iter().enumerate().take(h - oy) {
        acc.iter_mut().for_each(|a| *a = [0.0; 3]);
        for &(sy, wy) in row_spans {
            let src = &f.pixels[sy * fw..(sy + 1) * fw];
            for (a, col_spans) in acc.iter_mut().zip(&cols) {
                let (mut r, mut g, mut b) = (0f32, 0f32, 0f32);
                for &(sx, wx) in col_spans {
                    let px = src[sx];
                    r += ((px >> 16) & 0xff) as f32 * wx;
                    g += ((px >> 8) & 0xff) as f32 * wx;
                    b += (px & 0xff) as f32 * wx;
                }
                a[0] += r * wy;
                a[1] += g * wy;
                a[2] += b * wy;
            }
        }
        let out = &mut buf[(oy + y) * w + ox..(oy + y) * w + ox + n];
        for (d, a) in out.iter_mut().zip(&acc) {
            let c = |v: f32| (v + 0.5).clamp(0.0, 255.0) as u32;
            *d = c(a[0]) << 16 | c(a[1]) << 8 | c(a[2]);
        }
    }
}

/// For each of `dst` output pixels, the source pixels it covers and their
/// weights (summing to 1) when `src` pixels are shrunk by `scale` (< 1).
fn spans(src: usize, dst: usize, scale: f64) -> Vec<Vec<(usize, f32)>> {
    (0..dst)
        .map(|i| {
            let (a, b) = ((i as f64 / scale).min(src as f64), ((i + 1) as f64 / scale).min(src as f64));
            let mut v = Vec::new();
            let mut j = a.floor() as usize;
            while (j as f64) < b && j < src {
                let cover = b.min(j as f64 + 1.0) - a.max(j as f64);
                if cover > 0.0 {
                    v.push((j, (cover / (b - a)) as f32));
                }
                j += 1;
            }
            if v.is_empty() {
                v.push((src.saturating_sub(1).min(a as usize), 1.0));
            }
            v
        })
        .collect()
}

impl App {
    fn present(&mut self) {
        let (Some(window), Some(surface)) = (&self.window, &mut self.surface) else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else { return };
        let (w, h) = (size.width as usize, size.height as usize);
        let latest = self.latest.lock().unwrap();
        match latest.as_ref() {
            Some(f) => {
                let p = Placement::fit((w, h), (f.width as usize, f.height as usize));
                self.input.placement = p;
                blit(&mut buf, w, h, f, p);
            }
            None => buf.fill(BACKGROUND),
        }
        drop(latest);
        let _ = buf.present();
    }
}

fn main() {
    diag::init();
    nvr::set_logger(|s| log(s));
    let mut args = std::env::args().skip(1);
    let mut addr = None;
    let mut token = std::env::var("NVR_TOKEN").ok();
    let (mut width, mut height) = (1280u32, 800u32);
    let mut sized = false;
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| fail(format!("{a} needs a value")));
        match a.as_str() {
            "--token" => token = Some(val()),
            "--width" => (width, sized) = (val().parse().unwrap_or_else(|_| fail("--width".into())), true),
            "--height" => (height, sized) = (val().parse().unwrap_or_else(|_| fail("--height".into())), true),
            "-h" | "--help" => {
                println!("usage: nvr-client <host:port> [--token T | $NVR_TOKEN] [--width W --height H]");
                return;
            }
            _ if !a.starts_with('-') => addr = Some(a),
            _ => fail(format!("unknown argument {a}")),
        }
    }
    let ini = read_ini();
    if addr.is_none() {
        addr = ini.get("server").cloned();
        token = token.or_else(|| ini.get("token").cloned());
    }
    let start_fullscreen = ini_flag(&ini, "fullscreen", false);
    let cleartype = ini_flag(&ini, "cleartype", cfg!(windows));
    nvr::set_subpixel_text(cleartype);
    log(&format!("settings: fullscreen {start_fullscreen}, cleartype {cleartype}"));
    let addr = addr.unwrap_or_else(|| {
        fail(
            "No server given.\n\nCreate nvr-client.ini next to nvr-client.exe with:\n\n\
             server = HOST:PORT\ntoken = YOUR_TOKEN\n\n\
             or run: nvr-client.exe HOST:PORT --token YOUR_TOKEN"
                .into(),
        )
    });
    let token = token.unwrap_or_else(|| fail("A token is required (token = ... in nvr-client.ini, --token, or NVR_TOKEN).".into()));
    log(&format!("connecting to {addr}"));

    let stream = TcpStream::connect(&addr).unwrap_or_else(|e| fail(format!("Cannot connect to {addr}: {e}")));
    log("connected");
    let _ = stream.set_nodelay(true);
    let mut out = stream.try_clone().unwrap();
    // "reset": nothing is held down yet, whatever an earlier session left.
    let hello = json!({"token": token}).to_string() + "\n" + &json!({"t": "reset"}).to_string() + "\n";
    out.write_all(hello.as_bytes()).unwrap_or_else(|e| fail(format!("send hello: {e}")));

    let event_loop = EventLoop::<UserEvent>::with_user_event().build().unwrap_or_else(|e| fail(format!("event loop: {e}")));
    let mut app = App {
        proxy: event_loop.create_proxy(),
        stream: Some(stream),
        latest: Arc::new(Mutex::new(None)),
        input: Input {
            out,
            pos: PhysicalPosition::new(0.0, 0.0),
            modifiers: ModifiersState::empty(),
            buttons: 0,
            last_click: None,
            last_key_text: None,
            placement: Placement { scale: 1.0, ox: 0.0, oy: 0.0 },
            held: HashMap::new(),
            key_notes: 0,
        },
        initial: (width, height),
        window: None,
        surface: None,
        view: None,
        start_fullscreen,
        sized,
        pending_resize: None,
        sent_size: None,
        keep_maximized: None,
    };
    event_loop.run_app(&mut app).unwrap_or_else(|e| fail(format!("{e}")));
}
