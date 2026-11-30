//! nvr-server: runs a headless Camoufox whose WebRender transactions are
//! recorded (gecko patch `webrender::nvr`) and streams them to nvr-client.
//!
//! nvr-server --browser <camoufox-bin> [--env-json env.json] [--listen 0.0.0.0:7878]
//!            [--token T | $NVR_TOKEN] [--width W --height H] [--profile DIR] [URL]
//!
//! Wire protocol (TCP):
//!   client -> server: one JSON line `{"token": "..."}`, then
//!                     one JSON line per input event (see nvr-input.cfg.js).
//!   server -> client: a zstd stream of `MAGIC` followed by frames
//!                     `kind: u8, len: u32 LE, payload`; kind 0 is a WebRender
//!                     record (bincode `webrender::nvr::Record`), kind 1 a JSON
//!                     event from the browser (e.g. `{"t":"title","s":"..."}`).
//!
//! A client that connects late gets the whole log from the start: display
//! lists are interned deltas, so every record is needed to rebuild the scene.
//! The connection is not encrypted; tunnel it (SSH, WireGuard) over untrusted
//! networks. The token only keeps strangers from driving the browser.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

const MAGIC: &[u8; 8] = b"WRNVR\0\0\x02";
const KIND_RECORD: u8 = 0;
const KIND_EVENT: u8 = 1;

#[derive(Default)]
struct Log {
    frames: Vec<Arc<Vec<u8>>>,
    bytes: usize,
    closed: bool,
}

struct Shared {
    log: Mutex<Log>,
    grew: Condvar,
    /// Line-oriented link to the input server inside the browser.
    input: Mutex<Option<TcpStream>>,
    token: String,
    /// Headless screen size; the browser window is kept inside it.
    screen: (u32, u32),
}

impl Shared {
    /// Window size a client asked for, kept between a usable minimum and
    /// the (fingerprint) screen: a real window is never larger than it.
    fn clamp_size(&self, w: u64, h: u64) -> (u64, u64) {
        let (sw, sh) = (self.screen.0 as u64, self.screen.1 as u64);
        (w.clamp(400.min(sw), sw), h.clamp(300.min(sh), sh))
    }

    fn push(&self, kind: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        let mut log = self.log.lock().unwrap();
        log.bytes += frame.len();
        log.frames.push(Arc::new(frame));
        self.grew.notify_all();
    }

    fn close(&self) {
        self.log.lock().unwrap().closed = true;
        self.grew.notify_all();
    }

    fn send_input(&self, line: &str) {
        let mut input = self.input.lock().unwrap();
        if let Some(stream) = input.as_mut() {
            if stream.write_all(line.as_bytes()).and_then(|_| stream.write_all(b"\n")).is_err() {
                eprintln!("nvr-server: input link lost");
                *input = None;
            }
        }
    }
}

/// JSON with every non-ASCII character escaped, so the browser side can read
/// it as a byte string.
fn ascii_json(v: &serde_json::Value) -> String {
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

fn random_token() -> String {
    let mut b = [0u8; 16];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("read /dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Reads the recorder's FIFO into the log.
fn record_reader(shared: Arc<Shared>, fifo: PathBuf) {
    // Blocks until the browser opens the pipe (on its first transaction).
    let file = File::open(&fifo).expect("open recorder FIFO");
    unsafe {
        // Bigger pipe buffer: fewer stalls of the browser's compositor thread.
        use std::os::fd::AsRawFd;
        libc::fcntl(file.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20);
    }
    let mut r = BufReader::with_capacity(1 << 20, file);
    let mut magic = [0u8; 8];
    if r.read_exact(&mut magic).is_err() || &magic != MAGIC {
        eprintln!("nvr-server: recorder stream has a different version; rebuild the browser and server together");
        std::process::exit(1);
    }
    eprintln!("nvr-server: browser is streaming");
    // Debugging aid: NVR_SERVER_DUMP=<file> keeps a copy for nvr-replay.
    let mut dump = std::env::var_os("NVR_SERVER_DUMP").map(|p| {
        let mut f = BufWriter::new(File::create(p).expect("create NVR_SERVER_DUMP"));
        f.write_all(MAGIC).unwrap();
        f
    });
    let mut n = 0u64;
    loop {
        let mut len = [0u8; 4];
        if r.read_exact(&mut len).is_err() {
            break;
        }
        let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
        if r.read_exact(&mut buf).is_err() {
            break;
        }
        if let Some(f) = dump.as_mut() {
            let _ = f.write_all(&len).and_then(|_| f.write_all(&buf)).and_then(|_| f.flush());
        }
        shared.push(KIND_RECORD, &buf);
        n += 1;
        if n % 1000 == 0 {
            let log = shared.log.lock().unwrap();
            eprintln!("nvr-server: {n} records, log {} MiB", log.bytes >> 20);
        }
    }
    eprintln!("nvr-server: recorder stream ended");
    shared.close();
}

/// Connects to the browser's input server and relays its events.
fn input_link(shared: Arc<Shared>, port: u16, token: String) {
    let stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) => thread::sleep(Duration::from_millis(250)),
        }
    };
    let _ = stream.set_nodelay(true);
    let mut w = stream.try_clone().unwrap();
    w.write_all(format!("{token}\n").as_bytes()).unwrap();
    *shared.input.lock().unwrap() = Some(w);
    eprintln!("nvr-server: input link up");
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        shared.push(KIND_EVENT, line.as_bytes());
    }
    eprintln!("nvr-server: input link closed");
    *shared.input.lock().unwrap() = None;
}

fn serve_client(shared: Arc<Shared>, stream: TcpStream) -> std::io::Result<()> {
    let peer = stream.peer_addr()?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut hello = String::new();
    reader.read_line(&mut hello)?;
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap_or_default();
    let token = hello["token"].as_str().unwrap_or("");
    if !ct_eq(token.as_bytes(), shared.token.as_bytes()) {
        eprintln!("nvr-server: {peer}: bad token");
        return Ok(());
    }
    stream.set_read_timeout(None)?;
    eprintln!("nvr-server: {peer}: connected");
    if let (Some(w), Some(h)) = (hello["w"].as_u64(), hello["h"].as_u64()) {
        let (w, h) = shared.clamp_size(w, h);
        shared.send_input(&ascii_json(&serde_json::json!({"t": "resize", "w": w, "h": h})));
    }

    // Writer: the whole log, then whatever is appended to it.
    let writer_shared = shared.clone();
    let out = stream.try_clone()?;
    let writer = thread::spawn(move || -> std::io::Result<()> {
        let mut z = zstd::stream::write::Encoder::new(BufWriter::with_capacity(1 << 16, out), 3)?;
        z.write_all(MAGIC)?;
        let mut next = 0;
        loop {
            let batch: Vec<Arc<Vec<u8>>> = {
                let mut log = writer_shared.log.lock().unwrap();
                while next == log.frames.len() && !log.closed {
                    log = writer_shared.grew.wait(log).unwrap();
                }
                if next == log.frames.len() {
                    break;
                }
                log.frames[next..].to_vec()
            };
            next += batch.len();
            for f in &batch {
                z.write_all(f)?;
            }
            z.flush()?;
        }
        z.finish()?.flush()
    });

    // Reader: input events.
    for line in reader.lines() {
        // A client that crashes or closes with unread data resets the
        // connection; that must still reach the cleanup below.
        let Ok(line) = line else { break };
        match serde_json::from_str::<serde_json::Value>(&line) {
            Ok(mut v) if v.get("t").is_some() => {
                if v["t"] == "resize" {
                    let (w, h) = shared.clamp_size(v["w"].as_u64().unwrap_or(0), v["h"].as_u64().unwrap_or(0));
                    v["w"] = w.into();
                    v["h"] = h.into();
                }
                shared.send_input(&ascii_json(&v))
            }
            _ => eprintln!("nvr-server: {peer}: ignoring malformed input {line:?}"),
        }
    }
    eprintln!("nvr-server: {peer}: disconnected");
    // Keys the client still held (it crashed or was closed mid-shortcut)
    // must not stay down in the browser.
    shared.send_input(&ascii_json(&serde_json::json!({"t": "reset"})));
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = writer.join();
    Ok(())
}

/// `screen.width` / `screen.height` from Camoufox's config, which is split
/// over `CAMOU_CONFIG_1`, `CAMOU_CONFIG_2`, ...
fn fingerprint_screen(env: &HashMap<String, String>) -> Option<(u32, u32)> {
    let mut json = String::new();
    for i in 1.. {
        match env.get(&format!("CAMOU_CONFIG_{i}")) {
            Some(part) => json.push_str(part),
            None => break,
        }
    }
    let v: serde_json::Value = serde_json::from_str(&json).ok()?;
    Some((v["screen.width"].as_u64()? as u32, v["screen.height"].as_u64()? as u32))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut browser = None;
    let mut env_json = None;
    let mut listen = "0.0.0.0:7878".to_string();
    let mut token = std::env::var("NVR_TOKEN").ok();
    let (mut width, mut height) = (None::<u32>, None::<u32>);
    let mut profile = None;
    let mut url = None;
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--browser" => browser = Some(val()),
            "--env-json" => env_json = Some(val()),
            "--listen" => listen = val(),
            "--token" => token = Some(val()),
            "--width" => width = Some(val().parse().expect("--width")),
            "--height" => height = Some(val().parse().expect("--height")),
            "--profile" => profile = Some(val()),
            "-h" | "--help" => {
                println!("usage: nvr-server --browser <camoufox-bin> [--env-json env.json] [--listen ADDR] [--token T] [--width W --height H] [--profile DIR] [URL]");
                return;
            }
            _ if !a.starts_with('-') => url = Some(a),
            _ => panic!("unknown argument {a}"),
        }
    }
    let browser = browser.expect("--browser <path to camoufox-bin> is required");
    let token = token.unwrap_or_else(|| {
        let t = random_token();
        eprintln!("nvr-server: client token: {t}");
        t
    });

    let run_dir = std::env::temp_dir().join(format!("nvr-server-{}", std::process::id()));
    std::fs::create_dir_all(&run_dir).unwrap();
    let fifo = run_dir.join("wr.fifo");
    let ok = Command::new("mkfifo").arg("-m").arg("600").arg(&fifo).status().map(|s| s.success());
    assert!(matches!(ok, Ok(true)), "mkfifo failed");
    let profile = profile.map(PathBuf::from).unwrap_or_else(|| run_dir.join("profile"));
    std::fs::create_dir_all(&profile).unwrap();
    let input_port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let input_token = random_token();

    let mut env: HashMap<String, String> = HashMap::new();
    if let Some(path) = env_json {
        let v: serde_json::Value = serde_json::from_reader(File::open(&path).expect("open --env-json")).expect("parse --env-json");
        let map = v.get("env").unwrap_or(&v).as_object().expect("--env-json: object of env vars");
        for (k, v) in map {
            env.insert(k.clone(), v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()));
        }
    }
    // The headless screen should be the fingerprint's screen: popups are
    // kept inside it, and pages can compare it with window sizes.
    let fp_screen = fingerprint_screen(&env);
    let width = width.or(fp_screen.map(|s| s.0)).unwrap_or(1920);
    let height = height.or(fp_screen.map(|s| s.1)).unwrap_or(1080);
    eprintln!("nvr-server: headless screen {width}x{height}");
    let shared = Arc::new(Shared {
        log: Mutex::new(Log::default()),
        grew: Condvar::new(),
        input: Mutex::new(None),
        token,
        screen: (width, height),
    });
    let mut cmd = Command::new(&browser);
    cmd.arg("--headless").arg("--no-remote").arg("-profile").arg(&profile);
    if let Some(u) = &url {
        cmd.arg(u);
    }
    cmd.envs(&env)
        .env("MOZ_HEADLESS_WIDTH", width.to_string())
        .env("MOZ_HEADLESS_HEIGHT", height.to_string())
        .env("MOZ_NVR_PIPE", &fifo)
        .env("MOZ_NVR_INPUT_PORT", input_port.to_string())
        .env("MOZ_NVR_INPUT_TOKEN", &input_token)
        .env("MOZ_CRASHREPORTER_DISABLE", "1")
        .env_remove("MOZ_NVR_DUMP_DIR")
        .stdin(Stdio::null());
    let mut child = cmd.spawn().expect("start browser");
    eprintln!("nvr-server: browser pid {}", child.id());

    {
        let s = shared.clone();
        thread::spawn(move || record_reader(s, fifo));
        let s = shared.clone();
        thread::spawn(move || input_link(s, input_port, input_token));
    }
    {
        let run_dir = run_dir.clone();
        thread::spawn(move || {
            let status = child.wait();
            eprintln!("nvr-server: browser exited: {status:?}");
            let _ = std::fs::remove_dir_all(&run_dir);
            std::process::exit(0);
        });
    }

    let listener = TcpListener::bind(&listen).unwrap_or_else(|e| panic!("listen on {listen}: {e}"));
    eprintln!("nvr-server: listening on {listen}");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let s = shared.clone();
        thread::spawn(move || {
            if let Err(e) = serve_client(s, stream) {
                eprintln!("nvr-server: client error: {e}");
            }
        });
    }
}
