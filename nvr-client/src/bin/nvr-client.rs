//! nvr-client: shows a remote Camoufox served by nvr-server.
//!
//! nvr-client <host:port> [--token T | $NVR_TOKEN] [--width 1280 --height 800]
//!
//! The window starts at --width x --height and then takes the browser's size
//! (limited to the monitor); smaller windows show the browser scaled down.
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
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{Window, WindowId};

enum UserEvent {
    Frame,
    Title(String),
    /// The browser window's size; the local window follows it.
    ViewSize(u32, u32),
    Closed(String),
}

fn fail(msg: String) -> ! {
    eprintln!("nvr-client: {msg}");
    #[cfg(windows)]
    {
        // No console in the windows subsystem: leave a trace next to the exe.
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::fs::write(exe.with_extension("log"), &msg);
        }
    }
    std::process::exit(1);
}

/// Network reader + WebRender engine. Returns when the stream ends.
fn engine(stream: TcpStream, proxy: EventLoopProxy<UserEvent>, latest: Arc<Mutex<Option<Frame>>>) {
    let (tx, rx) = mpsc::channel::<EngineMsg>();
    {
        let tx = tx.clone();
        thread::spawn(move || {
            let result = (|| -> std::io::Result<()> {
                let mut z = zstd::stream::read::Decoder::new(BufReader::with_capacity(1 << 16, stream))?;
                nvr::read_magic(&mut z).map_err(|e| match e.kind() {
                    std::io::ErrorKind::InvalidData => e,
                    _ => std::io::Error::new(e.kind(), format!("the server closed the connection (wrong token?): {e}")),
                })?;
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
    }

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
                EngineMsg::Record(rec) => session.apply(rec),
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
                        Some("log") => eprintln!("nvr: browser: {}", v["s"].as_str().unwrap_or("")),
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
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("NVR browser")
            .with_inner_size(PhysicalSize::new(self.initial.0, self.initial.1));
        let window = Arc::new(el.create_window(attrs).unwrap_or_else(|e| fail(format!("window: {e}"))));
        window.set_ime_allowed(true);
        let ctx = softbuffer::Context::new(window.clone()).unwrap_or_else(|e| fail(format!("softbuffer: {e}")));
        self.surface = Some(softbuffer::Surface::new(&ctx, window.clone()).unwrap_or_else(|e| fail(format!("surface: {e}"))));
        self.window = Some(window);
        let stream = self.stream.take().unwrap();
        let (proxy, latest) = (self.proxy.clone(), self.latest.clone());
        thread::spawn(move || engine(stream, proxy, latest));
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        let Some(window) = self.window.clone() else { return };
        match event {
            UserEvent::Frame => window.request_redraw(),
            UserEvent::Title(t) => window.set_title(&if t.is_empty() { "NVR browser".into() } else { t }),
            UserEvent::ViewSize(w, h) => {
                let first = self.view.is_none();
                self.view = Some((w, h));
                if first {
                    // Show the browser 1:1 if it fits on this monitor.
                    let (mut cw, mut ch) = (w, h);
                    if let Some(m) = window.current_monitor() {
                        let ms = m.size();
                        let s = (ms.width as f64 * 0.9 / w as f64).min(ms.height as f64 * 0.85 / h as f64).min(1.0);
                        cw = (w as f64 * s) as u32;
                        ch = (h as f64 * s) as u32;
                    }
                    let _ = window.request_inner_size(PhysicalSize::new(cw, ch));
                }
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
            WindowEvent::Resized(_) => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.present(),
            WindowEvent::ModifiersChanged(m) => self.input.modifiers = m.state(),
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
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                let down = event.state == ElementState::Pressed;
                if down {
                    if let Some(text) = &event.text {
                        self.input.last_key_text = Some((Instant::now(), text.to_string()));
                    }
                }
                self.input.send(json!({
                    "t": if down { "kd" } else { "ku" },
                    "key": dom_key(&event.logical_key),
                    "code": dom_code(event.physical_key),
                    "rep": event.repeat,
                }));
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                // Some platforms report plain typing both as a key and as a
                // commit; the key event already typed it.
                let dup = matches!(&self.input.last_key_text,
                    Some((t, s)) if *s == text && t.elapsed() < Duration::from_millis(100));
                if !dup && !text.is_empty() {
                    self.input.send(json!({"t": "text", "s": text}));
                }
            }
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

/// Copies `f` into `buf` (window-sized) at `p`, bilinear when scaled down.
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
    // Per-column source positions and weights.
    let cols: Vec<(usize, usize, u32)> = (0..dw)
        .map(|x| {
            let sx = ((x as f64 + 0.5) / p.scale - 0.5).clamp(0.0, (fw - 1) as f64);
            let x0 = sx.floor() as usize;
            (x0, (x0 + 1).min(fw - 1), ((sx - x0 as f64) * 256.0) as u32)
        })
        .collect();
    let lerp = |a: u32, b: u32, t: u32| -> u32 {
        let rb = ((a & 0xff00ff) * (256 - t) + (b & 0xff00ff) * t) >> 8 & 0xff00ff;
        let g = ((a & 0x00ff00) * (256 - t) + (b & 0x00ff00) * t) >> 8 & 0x00ff00;
        rb | g
    };
    for y in 0..dh.min(h - oy) {
        let sy = ((y as f64 + 0.5) / p.scale - 0.5).clamp(0.0, (fh - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(fh - 1);
        let ty = ((sy - y0 as f64) * 256.0) as u32;
        let (r0, r1) = (&f.pixels[y0 * fw..(y0 + 1) * fw], &f.pixels[y1 * fw..(y1 + 1) * fw]);
        let row = &mut buf[(oy + y) * w + ox..(oy + y) * w + ox + dw.min(w - ox)];
        for (d, &(x0, x1, tx)) in row.iter_mut().zip(&cols) {
            *d = lerp(lerp(r0[x0], r0[x1], tx), lerp(r1[x0], r1[x1], tx), ty);
        }
    }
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
    let mut args = std::env::args().skip(1);
    let mut addr = None;
    let mut token = std::env::var("NVR_TOKEN").ok();
    let (mut width, mut height) = (1280u32, 800u32);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| fail(format!("{a} needs a value")));
        match a.as_str() {
            "--token" => token = Some(val()),
            "--width" => width = val().parse().unwrap_or_else(|_| fail("--width".into())),
            "--height" => height = val().parse().unwrap_or_else(|_| fail("--height".into())),
            "-h" | "--help" => {
                println!("usage: nvr-client <host:port> [--token T | $NVR_TOKEN] [--width W --height H]");
                return;
            }
            _ if !a.starts_with('-') => addr = Some(a),
            _ => fail(format!("unknown argument {a}")),
        }
    }
    let addr = addr.unwrap_or_else(|| fail("usage: nvr-client <host:port> [--token T] [--width W --height H]".into()));
    let token = token.unwrap_or_else(|| fail("a token is required (--token or NVR_TOKEN)".into()));

    let stream = TcpStream::connect(&addr).unwrap_or_else(|e| fail(format!("connect {addr}: {e}")));
    let _ = stream.set_nodelay(true);
    let mut out = stream.try_clone().unwrap();
    // The browser's window size is part of its fingerprint, so the client
    // scales the picture instead of asking the browser to resize.
    let hello = json!({"token": token}).to_string() + "\n";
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
        },
        initial: (width, height),
        window: None,
        surface: None,
        view: None,
    };
    event_loop.run_app(&mut app).unwrap_or_else(|e| fail(format!("{e}")));
}
