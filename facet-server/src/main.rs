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

mod workspace;
mod workspace_stream;
mod access;
mod audio;
mod browser;
mod browsers;
mod compact;
mod control;
mod datagrams;
mod files;
mod hub;
mod images;
mod logbuf;
mod netinfo;
mod profile;
mod profiledata;
mod sysstats;
mod tls;
mod video;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use facet_proto::{frame, Link, KIND_AUDIO, KIND_EVENT, KIND_FONT, KIND_IMAGE, KIND_IMAGE_REF, KIND_RECORD, KIND_RECORD_VDIFF, KIND_RECORD_XOR, PROTOCOL};
use sha2::{Digest, Sha256};

use access::{Access, Grant, Level};
use browser::{Browser, MAGIC};
use browsers::Browsers;
use hub::{Frame, Out, Shared, Viewer};

/// A viewer that has received nothing for this long gets a ping, so NAT
/// routers keep the connection and the client knows the server is alive.
const PING_EVERY: Duration = Duration::from_secs(15);
/// Clients ping their input connection at the same rate.
const INPUT_TIMEOUT: Duration = Duration::from_secs(60);

/// A viewer whose oldest unsent log frame waited this long gets the newest
/// picture instead of every one in between (also without a rate measurement).
const COALESCE_AFTER: Duration = Duration::from_millis(45);
/// Merging also pays off when sending the backlog as is would take longer
/// than this at the measured rate.
const FRAME_BUDGET: Duration = Duration::from_millis(33);
/// About how much zstd shrinks log frames on the wire.
const WIRE_RATIO: usize = 4;
/// Initial, minimum, and maximum cap on estimated wire bytes of live records in
/// flight (adapted continuously from end-to-end `drawn` queue delay & throughput).
const IN_FLIGHT_BYTES_START: usize = 256 << 10;
const IN_FLIGHT_BYTES_MIN: usize = 64 << 10;
const IN_FLIGHT_BYTES_MAX: usize = 2 << 20;
/// Window over which baseline end-to-end `min_rtt` is tracked.
const MIN_RTT_WINDOW: Duration = Duration::from_secs(20);
/// Excess end-to-end delay above `min_rtt` that signals buffer/render queueing.
const QUEUE_DELAY_TARGET: Duration = Duration::from_millis(20);
/// Maximum low-priority download chunks (`64 KiB` each) sent per idle loop turn
/// so interactive clicks or pictures can preempt within a single small burst.
const FILE_CHUNKS_PER_TURN: usize = 2;

/// Defers low-priority download chunks while pictures or user input are active
/// so file transfers cannot cause head-of-line blocking on the view stream.
fn should_yield_files(has_pictures: bool, has_carry: bool, has_echo: bool, in_flight: u64, in_flight_bytes: usize, byte_cap: usize) -> bool {
    has_pictures || has_carry || has_echo || in_flight > 0 || in_flight_bytes >= byte_cap / 2
}
/// A joining viewer's replay longer than this many log frames is compacted
/// first, unless more than `REPLAY_MERGE_MAX` bytes are stored (then the
/// work would outweigh the wait; the background compaction keeps logs below
/// that most of the time).
const REPLAY_MERGE_MIN: usize = 16;
const REPLAY_MERGE_MAX: usize = 64 << 20;

/// A joining viewer's replay (stored log frames and sealed segments) as the
/// few frames that give the same picture.
fn compact_replay(log: &[Out]) -> std::io::Result<Vec<Vec<u8>>> {
    let mut c = compact::Compactor::default();
    for o in log {
        match o {
            Out::Raw(f) => c.frame(f)?,
            Out::Sealed(z) => c.frames(&zstd::decode_all(&z[..])?)?,
        }
    }
    Ok(c.finish())
}

/// Whether to merge `log` (what a live viewer is about to get) into the
/// newest state: it holds pictures that would be outdated on arrival.
fn should_coalesce(log: &[Out], lag: Option<Duration>, info: Option<&netinfo::TcpStats>, congested: bool) -> bool {
    let (mut records, mut bytes) = (0, 0);
    for o in log {
        match o {
            Out::Raw(f) => {
                records += (f[0] == KIND_RECORD) as usize;
                bytes += f.len();
            }
            Out::Sealed(_) => return false, // a joining viewer's replay
        }
    }
    if records < 2 {
        return false;
    }
    if congested {
        return true;
    }
    let Some(lag) = lag else { return false };
    lag >= COALESCE_AFTER
        || info.and_then(|i| netinfo::send_time(i, bytes / WIRE_RATIO)).is_some_and(|t| t > FRAME_BUDGET)
}

/// What a viewer's connection went through, logged once a minute when it
/// had to skip pictures or fell behind.
struct ViewStats {
    id: u64,
    since: Instant,
    merges: u32,
    records_in: usize,
    records_out: usize,
    cuts: usize,
    merge_time: Duration,
    max_lag: Duration,
    interrupted: u32,
    tcp: Option<netinfo::TcpStats>,
    /// Pictures that may be on the way (see `Credit`), last seen.
    credit: Option<u64>,
}

impl ViewStats {
    fn new(id: u64) -> Self {
        ViewStats {
            id,
            since: Instant::now(),
            merges: 0,
            records_in: 0,
            records_out: 0,
            cuts: 0,
            merge_time: Duration::ZERO,
            max_lag: Duration::ZERO,
            interrupted: 0,
            tcp: None,
            credit: None,
        }
    }

    fn coalesced(&mut self, records_in: usize, records_out: usize, cuts: usize, took: Duration) {
        self.merges += 1;
        self.records_in += records_in;
        self.records_out += records_out;
        self.cuts += cuts;
        self.merge_time = self.merge_time.max(took);
    }

    fn lag(&mut self, l: Duration) {
        self.max_lag = self.max_lag.max(l);
    }

    fn tcp(&mut self, i: &netinfo::TcpStats) {
        self.tcp = Some(*i);
    }

    fn interrupted(&mut self) {
        self.interrupted += 1;
    }

    fn maybe_log(&mut self) {
        if self.since.elapsed() < Duration::from_secs(60) {
            return;
        }
        if self.merges > 0 || self.max_lag >= COALESCE_AFTER {
            let tcp = self.tcp.map_or(String::new(), |t| {
                format!(
                    ", {:.1} Mbit/s{}, rtt {} ms (min {} ms)",
                    t.delivery_rate as f64 * 8.0 / 1e6,
                    if t.app_limited { " (app limited)" } else { "" },
                    t.rtt.as_millis(),
                    t.min_rtt.as_millis()
                )
            });
            let credit = self.credit.map_or(String::new(), |c| format!(", {c} pictures on the way at most"));
            eprintln!(
                "facet-server: viewer {}: max backlog {} ms; {} merges ({} records -> {}, {} tile cuts, slowest {} ms), {} interrupted writes{tcp}{credit}",
                self.id,
                self.max_lag.as_millis(),
                self.merges,
                self.records_in,
                self.records_out,
                self.cuts,
                self.merge_time.as_millis(),
                self.interrupted
            );
        }
        *self = ViewStats { tcp: self.tcp, ..ViewStats::new(self.id) };
    }
}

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

/// 32 hex digits (16-byte truncated SHA-256 for cached images).
fn parse_hash16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 {
        return None;
    }
    let mut h = [0u8; 16];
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
    /// Viewers that report what they have drawn or number their input, by
    /// the session id their view and input hellos share.
    sessions: std::sync::Mutex<HashMap<String, Arc<Session>>>,
    /// Input connections that also take events as QUIC datagrams.
    fast: datagrams::Paths,
}

impl Server {
    /// Records the client has drawn (a running total, also sent as a
    /// datagram): its view connection may send more (see `Credit`).
    fn note_drawn(&self, session: Option<&str>, v: &serde_json::Value, browser: &Browser) {
        let drawn = session.and_then(|s| self.sessions.lock().unwrap().get(s)?.drawn.clone());
        if let (Some(d), Some(n)) = (drawn, v["n"].as_u64()) {
            if let Some(b) = v["busy"].as_u64() {
                d.busy_us.fetch_max(b, Ordering::Relaxed);
            }
            d.records.fetch_max(n, Ordering::Relaxed);
            if let Some(shared)=session.and_then(|s|self.sessions.lock().unwrap().get(s).map(|s|s.shared.clone())){
                shared.notify();
            }else {browser.shared.notify();}
        }
    }
}

impl datagrams::Host for Server {
    fn input_grant(&self, token: &str) -> Option<String> {
        if workspace::enabled(){return None;}
        self.access.check(token).filter(|g| g.level != Level::View).map(|g| g.id.clone())
    }

    fn paths(&self) -> &datagrams::Paths {
        &self.fast
    }

    fn attach(&self, session: &str, conn: &quinn::Connection) {
        if let Some(s) = self.sessions.lock().unwrap().get(session) {
            *s.down.conn.lock().unwrap() = Some(conn.clone());
        }
    }

    fn datagram(&self, session: &str, path: &datagrams::InputPath, data: &[u8]) -> bool {
        let Some(browser) = &path.browser else { return false };
        // Drawn reports (running totals) count whenever they come.
        if !data.contains(&b'\n') {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) {
                if v["t"] == "drawn" {
                    self.note_drawn(Some(session), &v, browser);
                    return true;
                }
            }
        }
        path.from_datagram(data, |v| {
            if browser.send_input(v) {
                if let Some(q) = v["q"].as_u64() {
                    let echo = self.sessions.lock().unwrap().get(session).and_then(|s| s.echo.clone());
                    if let Some(e) = echo {
                        e.injected(q);
                    }
                }
            }
        })
    }
}

/// What a client's input connection tells its view connection.
struct Session {
    /// Records drawn so far (see `Credit`), if the client reports them.
    drawn: Option<Arc<Drawn>>,
    /// Its input events the pictures reflect, if it numbers them.
    echo: Option<Arc<browser::Echo>>,
    /// Its QUIC connection, for copies of the view stream.
    down: Arc<datagrams::Downlink>,
    /// Whether the client window is currently visible (minimized/occluded
    /// windows pause picture/video streaming and coalesce on wake).
    visible: Arc<std::sync::atomic::AtomicBool>,
    shared:Arc<Shared>,
}

/// A client session id from a hello (random, chosen by the client).
fn session_id(hello: &serde_json::Value) -> Option<String> {
    hello["session"].as_str().filter(|s| !s.is_empty() && s.len() <= 64).map(str::to_owned)
}

/// What a viewer reports it has drawn (running totals).
#[derive(Default)]
struct Drawn {
    records: AtomicU64,
    /// Time it spent drawing them (µs), if it says.
    busy_us: AtomicU64,
}

/// Records a viewer that reports what it has drawn may have on the way
/// (sent, not drawn yet): as many as it can draw over a round trip, no
/// more. Pictures beyond that wait on the server, where they are merged
/// into the newest one, instead of in socket buffers, where they only age.
///
/// What it can draw: records per second of drawing (busy) time, which it
/// reports; else records drawn per second, which on a page that changes
/// less than the viewer could draw is too little (pictures that answer
/// input then wait a round trip for room).
struct Credit {
    drawn: Arc<Drawn>,
    /// Records the viewer can draw per second (moving average) and the
    /// last sample.
    rate: f64,
    at: Instant,
    seen: u64,
    seen_busy: u64,
}

impl Credit {
    const MIN: u64 = 2;
    const MAX: u64 = 12;

    fn new(drawn: Arc<Drawn>) -> Self {
        Credit { drawn, rate: 0.0, at: Instant::now(), seen: 0, seen_busy: 0 }
    }

    fn drawn(&self) -> u64 {
        self.drawn.records.load(Ordering::Relaxed)
    }

    /// How many records may be on the way at round trip time `rtt`.
    fn limit(&mut self, rtt: Duration) -> u64 {
        let (now, d, busy) = (Instant::now(), self.drawn(), self.drawn.busy_us.load(Ordering::Relaxed));
        let dt = now.duration_since(self.at).as_secs_f64();
        if dt >= 0.25 {
            let n = d.saturating_sub(self.seen) as f64;
            let r = if busy == 0 {
                Some(n / dt)
            } else if n > 0.0 {
                // At most what fits in the time that passed.
                Some(n / (busy.saturating_sub(self.seen_busy) as f64 / 1e6).clamp(1e-3, dt))
            } else {
                None // nothing drawn: nothing learned
            };
            if let Some(r) = r {
                self.rate = if self.seen == 0 {
                    r
                } else if r < self.rate {
                    0.2 * self.rate + 0.8 * r
                } else {
                    0.7 * self.rate + 0.3 * r
                };
            }
            (self.at, self.seen, self.seen_busy) = (now, d, busy);
        }
        ((self.rate * rtt.as_secs_f64() * 1.25).ceil() as u64 + 1).clamp(Self::MIN, Self::MAX)
    }
}

/// Closed-loop end-to-end flow controller driven by `drawn` acknowledgements.
/// Measures real end-to-end RTT (including proxy buffers and client rendering),
/// derives baseline `min_rtt` and `queue_delay`, and continuously adapts the
/// in-flight wire-byte cap without hardcoded LAN/WAN thresholds.
struct InFlightBytes {
    entries: VecDeque<(u64, usize, Instant)>,
    total: usize,
    pending: usize,
    cap: usize,
    min_rtt: Option<(Duration, Instant)>,
    e2e_rtt: Option<Duration>,
    queue_delay: Duration,
    bw_bps: f64,
    bw_start: Option<Instant>,
    bw_bytes: usize,
}

impl Default for InFlightBytes {
    fn default() -> Self {
        InFlightBytes {
            entries: VecDeque::new(),
            total: 0,
            pending: 0,
            cap: IN_FLIGHT_BYTES_START,
            min_rtt: None,
            e2e_rtt: None,
            queue_delay: Duration::ZERO,
            bw_bps: 0.0,
            bw_start: None,
            bw_bytes: 0,
        }
    }
}

impl InFlightBytes {
    fn ack(&mut self, drawn: u64) {
        self.ack_at(drawn, Instant::now());
    }

    fn ack_at(&mut self, drawn: u64, now: Instant) {
        let mut acked_bytes = 0usize;
        let mut sample_rtt: Option<Duration> = None;
        while let Some(&(seq, bytes, sent_at)) = self.entries.front() {
            if seq <= drawn {
                self.entries.pop_front();
                self.total = self.total.saturating_sub(bytes);
                acked_bytes = acked_bytes.saturating_add(bytes);
                sample_rtt = Some(now.saturating_duration_since(sent_at));
            } else {
                break;
            }
        }
        let Some(srtt) = sample_rtt else { return };

        // Windowed minimum end-to-end RTT tracks the unloaded path + render floor.
        let min_rtt = match self.min_rtt {
            Some((cur, at)) if srtt > cur && now.saturating_duration_since(at) < MIN_RTT_WINDOW => cur,
            _ => {
                self.min_rtt = Some((srtt, now));
                srtt
            }
        };

        self.e2e_rtt = Some(match self.e2e_rtt {
            Some(prev) => Duration::from_secs_f64(0.7 * prev.as_secs_f64() + 0.3 * srtt.as_secs_f64()),
            None => srtt,
        });
        self.queue_delay = srtt.saturating_sub(min_rtt);

        // Delivery rate over short intervals (only used to help scale up BDP when clear).
        if acked_bytes > 0 {
            let start = *self.bw_start.get_or_insert(now);
            self.bw_bytes = self.bw_bytes.saturating_add(acked_bytes);
            let dt = now.saturating_duration_since(start).as_secs_f64();
            if dt >= 0.15 {
                let sample_bw = self.bw_bytes as f64 / dt;
                self.bw_bps = if self.bw_bps == 0.0 {
                    sample_bw
                } else if sample_bw < self.bw_bps {
                    0.3 * self.bw_bps + 0.7 * sample_bw
                } else {
                    0.7 * self.bw_bps + 0.3 * sample_bw
                };
                self.bw_start = Some(now);
                self.bw_bytes = 0;
            }
        }

        // Adapt in-flight byte cap: contract rapidly when queue_delay exceeds target,
        // otherwise grow gently so fast/uncongested links are never artificially capped.
        if self.queue_delay > QUEUE_DELAY_TARGET {
            let excess_ms = (self.queue_delay - QUEUE_DELAY_TARGET).as_secs_f64() * 1000.0;
            let scale = (1.0 / (1.0 + excess_ms / 40.0)).clamp(0.4, 0.92);
            self.cap = ((self.cap as f64 * scale) as usize).clamp(IN_FLIGHT_BYTES_MIN, IN_FLIGHT_BYTES_MAX);
        } else {
            let bdp_target = if self.bw_bps > 0.0 {
                (self.bw_bps * min_rtt.as_secs_f64() * 2.0) as usize
            } else {
                0
            };
            let grow = ((self.cap as f64 * 1.12) as usize).max(bdp_target);
            self.cap = grow.clamp(IN_FLIGHT_BYTES_MIN, IN_FLIGHT_BYTES_MAX);
        }
    }

    fn note_aux(&mut self, wire_bytes: usize) {
        self.pending = self.pending.saturating_add(wire_bytes);
    }

    fn note_record(&mut self, seq: u64, wire_bytes: usize) {
        self.note_record_at(seq, wire_bytes, Instant::now());
    }

    fn note_record_at(&mut self, seq: u64, wire_bytes: usize, now: Instant) {
        let bytes = self.pending.saturating_add(wire_bytes.max(1));
        self.pending = 0;
        self.entries.push_back((seq, bytes, now));
        self.total = self.total.saturating_add(bytes);
    }

    fn cap(&self) -> usize {
        self.cap
    }

    fn e2e_rtt(&self) -> Option<Duration> {
        self.e2e_rtt
    }

    fn is_congested(&self) -> bool {
        self.queue_delay > QUEUE_DELAY_TARGET
    }

    /// Never blocks when nothing is in flight so a single huge frame cannot stall.
    fn exceeded(&self, cap: usize) -> bool {
        !self.entries.is_empty() && self.total >= cap
    }

    fn total(&self) -> usize {
        self.total
    }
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
        netinfo::enable_bbr(tcp.as_raw_fd());
        netinfo::set_quickack(tcp.as_raw_fd());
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
        let workspace_id=hello["workspace"].as_str().or(grant.workspace.as_deref());
        if workspace::enabled() && hello["role"] != "control" {
            if workspace_id.is_none() || (grant.level!=Level::Admin && grant.workspace.as_deref()!=workspace_id) {
                return if hello["role"]=="view"{view_error(tls,"A workspace-scoped link is required.")}else{Ok(())};
            }
        }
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
                let workspace_stream=if workspace::enabled() {
                    match browser.streams.lock().unwrap().get(workspace_id.unwrap()) {
                        Some(stream)=>Some(stream),
                        None=>return view_error(tls,"The workspace rendering surface is not ready."),
                    }
                } else {None};
                if workspace_stream.is_some() {
                    browser.send_input(&serde_json::json!({"t":"workspace", "wake":workspace_id}));
                }
                // Font files the client has cached (see KIND_FONT_DATA).
                let have: HashSet<[u8; 32]> = hello["fonts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|h| parse_hash(h.as_str()?))
                    .collect();
                // Image hashes the client has cached on disk (see KIND_IMAGE_REF).
                let have_images: Vec<[u8; 16]> = hello["images"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|h| parse_hash16(h.as_str()?))
                    .take(IMG_CACHE_CAP)
                    .collect();
                // A client that reports what it has drawn gets flow control;
                // one that numbers its input events, their echoes.
                let cap = |name: &str| (!workspace::enabled() || !matches!(name,"echo"|"dup"|"qaudio")) && hello["caps"].as_array().is_some_and(|c| c.iter().any(|c| c == name));
                let resume = hello["resume"]
                    .as_object()
                    .and_then(|r| Some((r.get("gen")?.as_u64()?, r.get("pos")?.as_u64()? as usize)));
                let session = session_id(&hello).filter(|_| cap("drawn") || cap("echo")).map(|id| {
                    if let Some(ws)=workspace_id.filter(|_|workspace::enabled()) {
                        serde_json::json!([grant.id,browser.config().profile_id,ws,id]).to_string()
                    }else{id}
                });
                let mut drawn = None;
                let mut echo = None;
                let mut down: Option<Arc<datagrams::Downlink>> = None;
                let visible = Arc::new(std::sync::atomic::AtomicBool::new(true));
                if let Some(s) = &session {
                    drawn = cap("drawn").then(|| Arc::new(Drawn::default()));
                    echo = cap("echo").then(|| browser.watch_echo());
                    down = (cap("dup") || cap("qaudio")).then(Default::default);
                    let entry = Arc::new(Session {
                        drawn: drawn.clone(),
                        echo: echo.clone(),
                        down: down.clone().unwrap_or_default(),
                        visible: visible.clone(),
                        shared:workspace_stream.as_ref().map_or_else(||browser.shared.clone(),|s|s.shared.clone()),
                    });
                    self.sessions.lock().unwrap().insert(s.clone(), entry);
                }
                let r = self.serve_view(
                    &browser,
                    &grant,
                    tls,
                    have,
                    have_images,
                    drawn.map(Credit::new),
                    echo,
                    visible,
                    cap("xor"),
                    cap("vdiff"),
                    cap("imgcache"),
                    cap("dup"),
                    cap("qaudio"),
                    cap("resume"),
                    resume,
                    down.clone(),
                    workspace_stream.clone(),
                );
                if let Some(d) = &down {
                    let n = d.segments.load(Ordering::Relaxed);
                    if n > 0 {
                        eprintln!("facet-server: {peer}: {n} small pieces also sent as datagrams ({} KiB)", d.bytes.load(Ordering::Relaxed) >> 10);
                    }
                }
                if let Some(s) = &session {
                    self.sessions.lock().unwrap().remove(s);
                }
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
                if workspace::enabled(){
                    return self.serve_workspace_input(&browser,&grant,tls,workspace_id.unwrap(),session_id(&hello));
                }
                self.serve_input(&browser, &grant, tls, session_id(&hello));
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

    fn serve_workspace_input(&self,browser:&Arc<Browser>,grant:&Grant,tls:Tls,ws:&str,session:Option<String>)->std::io::Result<()>{
        let Some(stream)=browser.streams.lock().unwrap().get(ws) else{return Ok(())};
        let session=session.map(|id|serde_json::json!([grant.id,browser.config().profile_id,ws,id]).to_string());
        let key=random_token();
        let epoch={
            let mut inputs=stream.inputs.lock().unwrap();
            let epoch=stream.epoch.load(Ordering::SeqCst);
            inputs.insert(key.clone(),tls.sock.try_clone()?);epoch
        };
        if stream.epoch.load(Ordering::SeqCst)!=epoch || stream.shared.closed(){
            stream.inputs.lock().unwrap().remove(&key);return Ok(());
        }
        let result=(||{
            for line in BufReader::new(tls).lines(){
                let Ok(line)=line else{break};
                if line.len()>65536{break;}
                let Ok(event)=serde_json::from_str::<serde_json::Value>(&line) else{continue};
                match event["t"].as_str(){
                    Some("drawn")=>self.note_drawn(session.as_deref(),&event,browser),
                    Some("vis")=>{
                        if let Some(s)=session.as_ref().and_then(|s|self.sessions.lock().unwrap().get(s).cloned()){
                            let on=event["on"].as_bool().unwrap_or(true);
                            s.visible.store(on,Ordering::SeqCst);
                            if on {stream.shared.want_keyframe.store(true,Ordering::SeqCst);stream.shared.notify();}
                        }
                    }
                    Some("keyframe")=>{stream.shared.want_keyframe.store(true,Ordering::SeqCst);stream.shared.notify();}
                    Some("ping")=>stream.shared.broadcast(Arc::new(frame(KIND_EVENT,serde_json::json!({"t":"pong","id":event["id"]}).to_string().as_bytes())),false),
                    Some("mm"|"md"|"mu"|"wh"|"kd"|"ku"|"text"|"preedit"|"reset") if grant.level!=Level::View &&
                        !stream.shared.closed() && stream.human.load(Ordering::SeqCst) && stream.epoch.load(Ordering::SeqCst)==epoch=>{
                        browser.send_input(&serde_json::json!({"t":"workspace","rid":"input","body":{"op":"input","ws":ws,"epoch":epoch,"event":event}}));
                    }
                    _=>{}
                }
                if stream.shared.closed() || stream.epoch.load(Ordering::SeqCst)!=epoch{break;}
            }
            Ok(())
        })();
        stream.inputs.lock().unwrap().remove(&key);
        if grant.level!=Level::View && stream.human.load(Ordering::SeqCst)&&stream.epoch.load(Ordering::SeqCst)==epoch{
            browser.send_input(&serde_json::json!({"t":"workspace","rid":"input","body":{"op":"input","ws":ws,"epoch":epoch,"event":{"t":"reset"}}}));
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn serve_view(
        &self,
        browser: &Browser,
        grant: &Grant,
        tls: Tls,
        mut sent_fonts: HashSet<[u8; 32]>,
        have_images: Vec<[u8; 16]>,
        mut credit: Option<Credit>,
        echo: Option<Arc<browser::Echo>>,
        visible: Arc<std::sync::atomic::AtomicBool>,
        xor: bool,
        vdiff: bool,
        imgcache: bool,
        dup: bool,
        qaudio: bool,
        resume_cap: bool,
        resume: Option<(u64, usize)>,
        down: Option<Arc<datagrams::Downlink>>,
        workspace_stream:Option<Arc<workspace_stream::Stream>>,
    ) -> std::io::Result<()> {
        let workspace_shared=workspace_stream.as_ref().map(|s|s.shared.clone());
        let shared = workspace_shared.as_ref().unwrap_or(&browser.shared);
        let mut hub = shared.lock();
        if hub.truncated && workspace_shared.is_some(){
            drop(hub);
            return view_error(tls,"Workspace replay exceeded its resource budget.");
        }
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
        let can_resume = resume.and_then(|(g, p)| {
            (g == hub.generation
                && (workspace_shared.is_none() || p >= hub.tail_base)
                && p >= hub.base
                && p <= hub.end()
                && (p >= hub.tail_base || hub.segments.iter().any(|s| s.start == p)))
            .then_some(p)
        });
        let resumed = can_resume.is_some();
        let mut next = can_resume.unwrap_or(hub.base);
        if resumed {
            eprintln!(
                "facet-server: viewer {id}: incremental resume at pos {next} (head {}, {} frames behind)",
                hub.end(),
                hub.end().saturating_sub(next)
            );
        }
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

        let fd = tls.sock.as_raw_fd();
        let mut lowat = netinfo::LOWAT_START;
        netinfo::set_notsent_lowat(fd, lowat);
        let coalesce = std::env::var_os("FACET_NO_COALESCE").is_none();
        let mut stats = ViewStats::new(id);

        let result = (|| -> std::io::Result<()> {
            let mut w = ViewWriter::new(BufWriter::with_capacity(1 << 16, tls))?
                .with_xor(xor, vdiff)
                .with_imgcache(imgcache, &have_images);
            w.raw(MAGIC)?;
            if dup {
                if let Some(d) = down.clone() {
                    w.segments(d);
                }
            }
            let audio_down = if qaudio { down } else { None };
            let mut audio_seq = 0u32;
            let access = serde_json::json!({"t": "access", "access": grant.level.name(), "profile": browser.config().profile_id});
            w.raw(&frame(KIND_EVENT, access.to_string().as_bytes()))?;
            if let Some(stream)=&workspace_stream {
                let state=serde_json::json!({"t":"workspace-control","human":stream.human.load(Ordering::SeqCst),"epoch":stream.epoch.load(Ordering::SeqCst)});
                w.raw(&frame(KIND_EVENT,state.to_string().as_bytes()))?;
            }
            if resumed {
                let ev = serde_json::json!({"t": "resumed", "gen": generation, "pos": next}).to_string();
                w.raw(&frame(KIND_EVENT, ev.as_bytes()))?;
                w.copy_segments(true);
            } else {
                // The client renders nothing between "replay" and "live": the
                // first batch below is the whole stored log, i.e. the past.
                w.raw(&frame(KIND_EVENT, br#"{"t":"replay"}"#))?;
            }
            for f in font_data.drain(..) {
                w.raw(&f)?;
            }
            w.flush()?;
            let ping = Arc::new(frame(KIND_EVENT, br#"{"t":"ping"}"#));
            let mut live_sent = resumed;
            let mut synced_pos = next;
            // Log frames of the last round that were not written because
            // newer ones came in: merged with those (see below).
            let mut carry: Vec<Frame> = Vec::new();
            // Live records written to this viewer (its drawn reports count
            // the records after "live" the same way).
            let mut sent_records = 0u64;
            let mut in_flight_bytes = InFlightBytes::default();
            let mut rtt = Duration::from_millis(50);
            let mut echo_sent = 0u64;
            loop {
                let mut first: Vec<Frame> = Vec::new();
                let mut log: Vec<Out> = Vec::new();
                let mut media: Vec<Frame> = Vec::new();
                let mut files: Vec<Frame> = Vec::new();
                let lag;
                {
                    let mut hub = shared.lock();
                    let deadline = Instant::now() + PING_EVERY;
                    loop {
                        if shared.closed() || hub.generation != generation || hub.viewers.get(&id).is_some_and(|v|v.needs_replay) {
                            return Ok(()); // the browser restarted; the client reconnects
                        }
                        let from = next;
                        let is_visible = visible.load(Ordering::Relaxed);
                        // Live, with enough on the way (or minimized/occluded):
                        // pictures wait here and are coalesced into one delta on wake.
                        // EXCEPT when a new user-input echo is ready — allow a
                        // small +2 burst so clicks/keystrokes never stall behind
                        // an animation's credit window on high-RTT links.
                        let has_echo = is_visible && echo.as_ref().is_some_and(|e| e.reflected.load(Ordering::SeqCst) > echo_sent);
                        if let Some(c) = credit.as_ref() {
                            in_flight_bytes.ack(c.drawn());
                        }
                        let in_flight = credit.as_ref().map_or(0, |c| sent_records.saturating_sub(c.drawn()));
                        let eff_rtt = in_flight_bytes.e2e_rtt().unwrap_or(rtt);
                        let limit = credit.as_mut().map(|c| c.limit(eff_rtt));
                        let eff_limit = limit.map(|l| if has_echo { l + 2 } else { l });
                        let base_cap = in_flight_bytes.cap();
                        let byte_cap = if has_echo { (base_cap * 2).min(IN_FLIGHT_BYTES_MAX) } else { base_cap };
                        let bytes_held = credit.is_some() && in_flight_bytes.exceeded(byte_cap);
                        let held = live_sent
                            && (!is_visible
                                || bytes_held
                                || eff_limit.is_some_and(|limit| in_flight >= limit));
                        stats.credit = limit;
                        if !held {
                            match hub.read_for(id, next, &mut log) {
                                Some(end) => next = end,
                                None => {
                                    eprintln!("facet-server: viewer {id} fell behind the replay log; disconnecting");
                                    return Ok(());
                                }
                            }
                        }
                        let mut files_deferred = false;
                        let yield_files = !live_sent
                            || should_yield_files(!log.is_empty(), !carry.is_empty(), has_echo, in_flight, in_flight_bytes.total(), base_cap);
                        if let Some(v) = hub.viewers.get_mut(&id) {
                            v.next = next;
                            first.extend(v.queue.drain(..));
                            // Read after the log: an input the records just
                            // read reflect goes out ahead of them.
                            if let Some(e) = &echo {
                                let r = e.reflected.load(Ordering::SeqCst);
                                if r > echo_sent {
                                    echo_sent = r;
                                    let ev = serde_json::json!({"t": "echo", "q": r}).to_string();
                                    first.push(Arc::new(frame(KIND_EVENT, ev.as_bytes())));
                                }
                            }
                            media.extend(v.live.drain(..));
                            if is_visible {
                                media.extend(v.video.drain(..));
                            } else {
                                v.video.clear();
                                v.video_synced.clear();
                            }
                            if !v.files.is_empty() {
                                if yield_files {
                                    files_deferred = true;
                                } else {
                                    for _ in 0..FILE_CHUNKS_PER_TURN {
                                        if let Some(f) = v.files.pop_front() {
                                            files.push(f);
                                        } else {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if !log.is_empty() || !first.is_empty() || !media.is_empty() || !files.is_empty() || (!carry.is_empty() && !held) {
                            lag = if carry.is_empty() { hub.lag(from) } else { Some(COALESCE_AFTER) };
                            break;
                        }
                        if Instant::now() >= deadline {
                            first.push(ping.clone());
                            lag = None;
                            break;
                        }
                        // Held or deferring file chunks: drawn reports wake this up
                        // (and a short timeout ensures files resume promptly once idle).
                        let wait = if held {
                            Duration::from_millis(100)
                        } else if files_deferred {
                            Duration::from_millis(50)
                        } else {
                            deadline - Instant::now()
                        };
                        hub = shared.wait(hub, wait.min(deadline - Instant::now()));
                    }
                }
                if !files.is_empty() {
                    shared.notify();
                }
                if !carry.is_empty() {
                    let mut all: Vec<Out> = carry.drain(..).map(Out::Raw).collect();
                    all.append(&mut log);
                    log = all;
                }

                // Joining: the past as the few records that give the current
                // picture, not every transaction since the browser started
                // (which the client would have to apply one by one).
                let stored: usize = log.iter().map(|o| match o {
                    Out::Raw(f) | Out::Sealed(f) => f.len(),
                }).sum();
                if coalesce && !live_sent && log.len() > REPLAY_MERGE_MIN && stored <= REPLAY_MERGE_MAX {
                    let t = Instant::now();
                    match compact_replay(&log) {
                        Ok(frames) => {
                            eprintln!(
                                "facet-server: viewer {id}: replay of {} log frames ({} KiB stored) sent as {} in {} ms",
                                log.len(),
                                stored >> 10,
                                frames.len(),
                                t.elapsed().as_millis()
                            );
                            log = frames.into_iter().map(|f| Out::Raw(Arc::new(f))).collect();
                        }
                        Err(e) => eprintln!("facet-server: viewer {id}: compacting its replay: {e}"),
                    }
                }
                // Behind: send the newest picture instead of every one in between.
                let info = netinfo::tcp_info(fd);
                let congested = in_flight_bytes.is_congested() || in_flight_bytes.total() >= in_flight_bytes.cap() / 2;
                if coalesce && live_sent && should_coalesce(&log, lag, info.as_ref(), congested) {
                    let t = Instant::now();
                    let raw: Vec<&Frame> = log.iter().filter_map(|o| if let Out::Raw(f) = o { Some(f) } else { None }).collect();
                    let mut c = compact::Compactor::delta();
                    match raw.iter().try_for_each(|f| c.frame(f)) {
                        Ok(()) => {
                            let records = c.records_in;
                            let cuts = c.cuts;
                            let merged = c.finish();
                            stats.coalesced(records, merged.iter().filter(|f| f[0] == KIND_RECORD).count(), cuts, t.elapsed());
                            log = merged.into_iter().map(|f| Out::Raw(Arc::new(f))).collect();
                        }
                        Err(e) => eprintln!("facet-server: viewer {id}: merging its backlog: {e}"),
                    }
                }
                if let Some(l) = lag {
                    stats.lag(l);
                }
                if let Some(i) = &info {
                    stats.tcp(i);
                    if !i.rtt.is_zero() {
                        rtt = i.rtt;
                    }
                    if let Some(v) = netinfo::lowat_for(i) {
                        if v.abs_diff(lowat) > lowat / 4 {
                            lowat = v;
                            netinfo::set_notsent_lowat(fd, lowat);
                        }
                    }
                }
                // Font files the log's KIND_FONT frames announce, before them.
                let mut fonts: HashMap<usize, ([u8; 32], Frame)> = HashMap::new();
                {
                    let hub = shared.lock();
                    for (i, o) in log.iter().enumerate() {
                        if let Out::Raw(f) = o {
                            if f[0] == KIND_FONT && f.len() >= 45 {
                                let h: [u8; 32] = f[13..45].try_into().unwrap();
                                if !sent_fonts.contains(&h) {
                                    if let Some(d) = hub.fonts.get(&h) {
                                        sent_fonts.insert(h);
                                        fonts.insert(i, (h, d.clone()));
                                    }
                                }
                            }
                        }
                    }
                }

                // Pongs and one-off events first: flush right away before
                // compressing/writing pictures so RTT probes never sit behind
                // heavy records.
                if !first.is_empty() {
                    for f in &first {
                        w.raw(f)?;
                    }
                    if !log.is_empty() || !media.is_empty() || !files.is_empty() {
                        w.flush()?;
                    }
                }
                let mut log = log.into_iter().enumerate().peekable();
                while let Some((i, o)) = log.next() {
                    if let Some((_, d)) = fonts.remove(&i) {
                        w.raw(&d)?;
                        if live_sent {
                            in_flight_bytes.note_aux(d.len() / WIRE_RATIO);
                        }
                    }
                    let record = match &o {
                        Out::Raw(f) => {
                            let wire_bytes = w.frame(f)?;
                            // Live records only: the client counts from "live" on.
                            if live_sent {
                                if f[0] == KIND_RECORD {
                                    sent_records += 1;
                                    in_flight_bytes.note_record(sent_records, wire_bytes);
                                } else {
                                    in_flight_bytes.note_aux(wire_bytes);
                                }
                            }
                            f[0] == KIND_RECORD
                        }
                        Out::Sealed(z) => {
                            w.sealed(z)?;
                            false
                        }
                    };
                    // Live, at a record boundary, with more to write: when the
                    // log has moved on meanwhile, the rest is merged with it
                    // instead of being sent as is.
                    if record && live_sent && coalesce && log.peek().is_some() && shared.lock().end() > next {
                        carry = log
                            .by_ref()
                            .filter_map(|(_, o)| if let Out::Raw(f) = o { Some(f) } else { None })
                            .collect();
                        // Their font files go out with them next round.
                        for (h, _) in fonts.drain().map(|(_, v)| v) {
                            sent_fonts.remove(&h);
                        }
                        stats.interrupted();
                        break;
                    }
                }
                for f in &media {
                    if f.len() > 5 && f[0] == KIND_AUDIO {
                        if let Some(d) = &audio_down {
                            if d.send_audio(audio_seq, &f[5..]) {
                                audio_seq = audio_seq.wrapping_add(1);
                                continue;
                            }
                        }
                    }
                    w.raw(f)?;
                }
                if !live_sent {
                    live_sent = true;
                    let ev = serde_json::json!({"t": "live", "gen": generation, "pos": next}).to_string();
                    w.raw(&frame(KIND_EVENT, ev.as_bytes()))?;
                    synced_pos = next;
                    // The past is not worth copying; the present is.
                    w.copy_segments(true);
                } else if resume_cap && carry.is_empty() && next != synced_pos {
                    let ev = serde_json::json!({"t": "sync", "gen": generation, "pos": next}).to_string();
                    w.raw(&frame(KIND_EVENT, ev.as_bytes()))?;
                    synced_pos = next;
                }
                for f in &files {
                    w.raw(f)?;
                }
                w.flush()?;
                stats.maybe_log();
                // Viewers' queues shrank: a waiting file transfer may go on.
                shared.notify();
            }
        })();
        shared.lock().viewers.remove(&id);
        shared.notify();
        result
    }

    fn serve_input(&self, browser: &Arc<Browser>, grant: &Grant, tls: Tls, session: Option<String>) {
        let level = grant.level;
        // The view connection's `Echo`, looked up on the first numbered event
        // (the view connection registers it; it may come up second).
        let mut echo: Option<Arc<browser::Echo>> = None;
        // The same events may also come as datagrams (see `datagrams`).
        let path = session.as_ref().filter(|_| level != Level::View).map(|s| {
            let p = Arc::new(datagrams::InputPath::new(&grant.id, Some(browser.clone())));
            self.fast.lock().unwrap().insert(s.clone(), p.clone());
            p
        });
        for line in BufReader::new(tls).lines() {
            // A client that crashes resets the connection; that must still
            // reach the cleanup in the caller.
            let Ok(line) = line else { break };
            let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            // Applied in order with the datagrams' copies, once.
            let _order = match &path {
                Some(p) => match p.from_connection(&v) {
                    (true, g) => Some(g),
                    (false, _) => continue,
                },
                None => None,
            };
            match v["t"].as_str() {
                None => {}
                // Watch-only tokens: latency probes, keyframes, drawn, visibility only.
                Some(t) if level == Level::View && !matches!(t, "ping" | "keyframe" | "drawn" | "vis") => {}
                Some("drawn") => self.note_drawn(session.as_deref(), &v, browser),
                Some("vis") => {
                    let on = v["on"].as_bool().unwrap_or(true);
                    if let Some(vis) = session.as_deref().and_then(|s| self.sessions.lock().unwrap().get(s)?.visible.clone().into()) {
                        let was = vis.swap(on, Ordering::Relaxed);
                        if on && !was {
                            browser.shared.want_keyframe.store(true, Ordering::Relaxed);
                            browser.shared.notify();
                        }
                    }
                }
                Some("ping") => {
                    // Latency probe: answered on the view stream ahead of
                    // the pictures still to be sent.
                    if let Some(id) = v["id"].as_u64() {
                        // With the server's clock, so the client can tell how
                        // old the pictures it shows are (records carry it too).
                        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
                        let pong = serde_json::json!({"t": "pong", "id": id, "ts": ts}).to_string();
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
                    if !self.uploads.handle(browser, &v) && browser.send_input(&v) {
                        // A numbered input event: note when the browser got it.
                        if let Some(q) = v["q"].as_u64() {
                            if echo.is_none() {
                                echo = session.as_ref().and_then(|s| self.sessions.lock().unwrap().get(s)?.echo.clone());
                            }
                            if let Some(e) = &echo {
                                e.injected(q);
                            }
                        }
                    }
                }
            }
        }
        if let (Some(p), Some(s)) = (&path, &session) {
            p.close();
            let mut fast = self.fast.lock().unwrap();
            if fast.get(s).is_some_and(|q| Arc::ptr_eq(p, q)) {
                fast.remove(s);
            }
            drop(fast);
            let early = p.early.load(Ordering::Relaxed);
            if early > 0 {
                eprintln!("facet-server: input: {early} events arrived first as datagrams");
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
    workspaces: bool,
    audio: bool,
    profile: Option<PathBuf>,
    url: Option<String>,
}

const USAGE: &str = "usage: facet-server --browser <browser-bin> [--fingerprint fp.json] [--listen 0.0.0.0:7878]
                  [--state /var/lib/facet] [--public-host HOST] [--public-port P] [--token T]
                  [--width W --height H] [--max-log-mb 512] [--max-browsers 4] [--no-audio] [--workspaces] [--profile DIR] [URL]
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
        workspaces: false,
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
            "--workspaces" => { a.workspaces = true; }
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
    workspace::configure(args.workspaces);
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
    let base = Link { token: String::new(), server: format!("{host}:{port}"), cert: identity.fingerprint.clone(), profile: None, workspace:None };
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

    let server = Arc::new(Server {
        browsers,
        control,
        uploads: files::Uploads::new(args.state.join("uploads")),
        access,
        tls: identity.config,
        sessions: Default::default(),
        fast: Default::default(),
    });
    // Input events also as QUIC datagrams, on the same port (UDP).
    if std::env::var_os("FACET_NO_QUIC").is_none() {
        let addr = listener.local_addr().unwrap_or_else(|e| die(&format!("listen address: {e}")));
        match datagrams::start(addr, server.tls.clone(), server.clone()) {
            Ok(()) => eprintln!("facet-server: listening on {addr} (QUIC, UDP) for input datagrams"),
            Err(e) => eprintln!("facet-server: no input datagrams: {e}"),
        }
    }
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
/// zstd window of the view stream (64 MiB; see `ViewWriter::encoder`).
const VIEW_WINDOW_LOG: u32 = 26;

/// Per-viewer LRU of WebP image hashes already sent on this connection so
/// repeated images (tab switches, scroll-back, avatars) go out as 24-byte
/// `KIND_IMAGE_REF` frames instead of full WebP blobs.
const IMG_CACHE_CAP: usize = 2048;

#[derive(Default)]
struct ImgCache {
    seen: HashSet<[u8; 16]>,
    order: VecDeque<[u8; 16]>,
}

impl ImgCache {
    /// Returns true if `hash` was already sent (and refreshes its recency).
    fn check_or_insert(&mut self, hash: [u8; 16]) -> bool {
        if self.seen.contains(&hash) {
            if let Some(pos) = self.order.iter().position(|h| h == &hash) {
                self.order.remove(pos);
            }
            self.order.push_back(hash);
            return true;
        }
        self.seen.insert(hash);
        self.order.push_back(hash);
        while self.order.len() > IMG_CACHE_CAP {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        false
    }
}

struct ViewWriter<W: Write> {
    enc: Option<zstd::stream::write::Encoder<'static, W>>,
    out: Option<W>,
    /// The viewer takes `KIND_RECORD_XOR`: the records it has.
    xor: Option<facet_proto::xor::History>,
    /// Also allow variable-length `KIND_RECORD_VDIFF` frames.
    vdiff: bool,
    /// The viewer takes `KIND_IMAGE_REF`: the image hashes it has.
    imgcache: Option<ImgCache>,
    /// Copies of small segments as datagrams (see `facet_proto::dup`).
    seg: Option<Segmenter>,
}

/// Cuts the view stream into segments and copies the small ones (and those
/// answering input) to the client's QUIC connection.
struct Segmenter {
    down: Arc<datagrams::Downlink>,
    copy: bool,
    epoch: u32,
    n: u32,
    cur: facet_proto::dup::SegmentBytes,
    prev: facet_proto::dup::SegmentBytes,
    /// The segment carries an input echo: the page's answer to input.
    echo: bool,
}

/// Copied segments: at most this big compressed, or this when they answer input.
const COPY_MAX: usize = 8 << 10;
const COPY_ECHO_MAX: usize = 32 << 10;

impl Segmenter {
    fn note(&mut self, frame: &[u8]) {
        let Some(&kind) = frame.first() else { return };
        self.cur.push(frame);
        if kind == KIND_EVENT && frame.windows(10).any(|w| w == br#""t":"echo""#) {
            self.echo = true;
        }
        if !facet_proto::dup::ends_segment(kind) {
            return;
        }
        if self.copy && self.cur.whole() {
            let max = if self.echo { COPY_ECHO_MAX } else { COPY_MAX };
            let dict = self.prev.dict();
            // Level 1 is ~2.5x faster on the send hot-path with nearly identical ratio on small segments.
            let c = if dict.is_empty() {
                zstd::bulk::compress(&self.cur.bytes, 1).ok()
            } else {
                zstd::bulk::Compressor::with_dictionary(1, dict).and_then(|mut c| c.compress(&self.cur.bytes)).ok()
            };
            if let Some(c) = c.filter(|c| c.len() <= max) {
                self.down.send(self.epoch, self.n, &c, self.echo);
            }
        }
        self.prev = std::mem::take(&mut self.cur);
        self.n = self.n.wrapping_add(1);
        self.echo = false;
    }
}

impl<W: Write> ViewWriter<W> {
    fn new(w: W) -> std::io::Result<Self> {
        Ok(ViewWriter { enc: Some(Self::encoder(w)?), out: None, xor: None, vdiff: false, imgcache: None, seg: None })
    }

    /// Counts segments from here on (after `MAGIC`), copying them to `down`
    /// once `copy_segments`.
    fn segments(&mut self, down: Arc<datagrams::Downlink>) {
        self.seg = Some(Segmenter {
            down,
            copy: false,
            epoch: 0,
            n: 0,
            cur: Default::default(),
            prev: Default::default(),
            echo: false,
        });
    }

    fn copy_segments(&mut self, on: bool) {
        if let Some(s) = &mut self.seg {
            s.copy = on;
        }
    }

    /// Sends records as the XOR (or variable-length diff) with a recent one where that pays.
    fn with_xor(mut self, on: bool, vdiff: bool) -> Self {
        self.xor = (on || vdiff).then(Default::default);
        self.vdiff = vdiff;
        self
    }

    /// Sends repeated `KIND_IMAGE` frames as 24-byte `KIND_IMAGE_REF` references,
    /// pre-seeded with hashes the client already holds on disk.
    fn with_imgcache(mut self, on: bool, initial: &[[u8; 16]]) -> Self {
        self.imgcache = on.then(|| {
            let mut c = ImgCache::default();
            for &h in initial {
                c.check_or_insert(h);
            }
            c
        });
        self
    }

    /// Writes one log frame: a record possibly as `KIND_RECORD_XOR` or
    /// `KIND_RECORD_VDIFF`, or a repeated image as `KIND_IMAGE_REF`.
    /// Returns estimated wire bytes written for in-flight byte budgeting.
    fn frame(&mut self, f: &[u8]) -> std::io::Result<usize> {
        if let Some(cache) = &mut self.imgcache {
            if f.len() > 13 && f[0] == KIND_IMAGE {
                let digest = Sha256::digest(&f[13..]);
                let mut hash = [0u8; 16];
                hash.copy_from_slice(&digest[..16]);
                if cache.check_or_insert(hash) {
                    let mut p = [0u8; 24];
                    p[..8].copy_from_slice(&f[5..13]);
                    p[8..24].copy_from_slice(&hash);
                    self.raw(&frame(KIND_IMAGE_REF, &p))?;
                    return Ok(29);
                }
            }
        }
        if let Some(h) = &mut self.xor {
            if f.len() >= 5 && f[0] == KIND_RECORD {
                match h.encode_best(&f[5..], self.vdiff) {
                    Some(facet_proto::xor::Encoded::Xor(back, x)) => {
                        let mut out = Vec::with_capacity(x.len() + 6);
                        out.push(KIND_RECORD_XOR);
                        out.extend_from_slice(&(x.len() as u32 + 1).to_le_bytes());
                        out.push(back);
                        out.extend_from_slice(&x);
                        self.raw(&out)?;
                        return Ok((out.len() / WIRE_RATIO).max(1));
                    }
                    Some(facet_proto::xor::Encoded::Vdiff(v)) => {
                        self.raw(&frame(KIND_RECORD_VDIFF, &v))?;
                        return Ok((v.len() / WIRE_RATIO).max(1));
                    }
                    None => {}
                }
            }
        }
        self.raw(f)?;
        if f.first() == Some(&KIND_IMAGE) {
            Ok(f.len())
        } else {
            Ok((f.len() / WIRE_RATIO).max(1))
        }
    }

    /// Level 1 with a long window: a page's next display list is mostly the
    /// previous one, which a 2 MiB default window loses for large pages.
    /// Level 1 + LDM preserves cross-frame matching while cutting per-frame
    /// CPU compression latency by ~2.5-3x on interactive streams.
    /// Decoders accept windows up to 2^27 by default, so every client can
    /// read this.
    fn encoder(w: W) -> std::io::Result<zstd::stream::write::Encoder<'static, W>> {
        let mut e = zstd::stream::write::Encoder::new(w, 1)?;
        e.window_log(VIEW_WINDOW_LOG)?;
        e.long_distance_matching(true)?;
        Ok(e)
    }

    fn raw(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.enc.is_none() {
            let w = self.out.take().expect("writer");
            self.enc = Some(Self::encoder(w)?);
        }
        self.enc.as_mut().unwrap().write_all(data)?;
        if let Some(s) = &mut self.seg {
            s.note(data);
        }
        Ok(())
    }

    fn sealed(&mut self, data: &[u8]) -> std::io::Result<()> {
        // Records the viewer gets from here are not seen by `frame`.
        if let Some(h) = &mut self.xor {
            h.clear();
        }
        if let Some(e) = self.enc.take() {
            self.out = Some(e.finish()?);
        }
        self.out.as_mut().unwrap().write_all(data)?;
        // The client sees frames this writer does not: a new epoch.
        if let Some(mut s) = self.seg.take() {
            s.epoch = s.epoch.wrapping_add(1);
            s.n = 0;
            s.cur.clear();
            s.prev.clear();
            s.echo = false;
            let e = s.epoch;
            self.raw(&frame(KIND_EVENT, format!(r#"{{"t":"epoch","e":{e}}}"#).as_bytes()))?;
            self.seg = Some(s);
        }
        Ok(())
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

    /// The next display list of a large page is found in the previous one,
    /// and a decoder with default limits (as clients use) reads the stream.
    #[test]
    fn long_window_reaches_the_previous_picture() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let block: Vec<u8> = (0..8 << 20)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let mut w = ViewWriter::new(Vec::new()).unwrap();
        w.raw(&block).unwrap();
        w.flush().unwrap();
        w.raw(&block).unwrap();
        w.flush().unwrap();
        let bytes = w.enc.take().unwrap().finish().unwrap();
        assert!(bytes.len() < block.len() + block.len() / 10, "{} bytes for two copies of {}", bytes.len(), block.len());
        let mut out = Vec::new();
        zstd::stream::read::Decoder::new(&bytes[..]).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), 2 * block.len());
        assert!(out[block.len()..] == block[..]);
    }

    #[test]
    fn credit_covers_a_round_trip_of_drawing() {
        let drawn = Arc::new(Drawn::default());
        let mut c = Credit::new(drawn.clone());
        // Nothing measured yet: the minimum.
        assert_eq!(c.limit(Duration::from_millis(150)), Credit::MIN);
        // 20 records/s drawn over a 150 ms round trip: ~4 + 1 on the way.
        c.at -= Duration::from_secs(1);
        drawn.records.store(20, Ordering::Relaxed);
        assert_eq!(c.limit(Duration::from_millis(150)), (20.0f64 * 0.150 * 1.25).ceil() as u64 + 1);
        // A slow client keeps few on the way; a huge round trip is capped.
        c.rate = 2.0;
        assert_eq!(c.limit(Duration::from_millis(100)), Credit::MIN);
        c.rate = 1000.0;
        assert_eq!(c.limit(Duration::from_secs(1)), Credit::MAX);
    }

    #[test]
    fn credit_follows_what_the_viewer_could_draw() {
        let drawn = Arc::new(Drawn::default());
        let mut c = Credit::new(drawn.clone());
        // 12 records/s drawn, 10 ms each: it could draw 100/s.
        c.at -= Duration::from_secs(1);
        drawn.records.store(12, Ordering::Relaxed);
        drawn.busy_us.store(120_000, Ordering::Relaxed);
        assert_eq!(c.limit(Duration::from_millis(30)), (100.0f64 * 0.030 * 1.25).ceil() as u64 + 1);
        // Busy all the time: rate drops sharply (fast decrease).
        c.at -= Duration::from_secs(1);
        drawn.records.store(42, Ordering::Relaxed);
        drawn.busy_us.store(1_120_000, Ordering::Relaxed);
        c.limit(Duration::from_millis(150));
        assert!((c.rate - (0.2 * 100.0 + 0.8 * 30.0)).abs() < 1.0, "{}", c.rate);
    }

    fn rec(n: usize) -> Out {
        Out::Raw(Arc::new(frame(KIND_RECORD, &vec![0u8; n])))
    }

    #[test]
    fn coalescing_decision() {
        let ms = Duration::from_millis;
        let two = [rec(10), rec(10)];
        // One record: nothing to merge; a replay: never; no lag: not behind.
        assert!(!should_coalesce(&[rec(10)], Some(ms(500)), None, false));
        assert!(!should_coalesce(&[Out::Sealed(Arc::new(vec![])), rec(1), rec(1)], Some(ms(500)), None, false));
        assert!(!should_coalesce(&two, None, None, false));
        // Congestion coalesces immediately even before lag threshold.
        assert!(should_coalesce(&two, Some(ms(5)), None, true));
        assert!(should_coalesce(&two, None, None, true));
        // Behind by time.
        assert!(!should_coalesce(&two, Some(ms(5)), None, false));
        assert!(should_coalesce(&two, Some(ms(100)), None, false));
        // Behind by what the link can carry: 4 MB raw ~ 1 MB on the wire,
        // 1 s at 1 MB/s; fine at 1 GB/s; no verdict from an app-limited rate.
        let big = [rec(2 << 20), rec(2 << 20)];
        let slow = netinfo::TcpStats { delivery_rate: 1 << 20, ..Default::default() };
        let fast = netinfo::TcpStats { delivery_rate: 1 << 30, ..Default::default() };
        let idle = netinfo::TcpStats { app_limited: true, ..slow };
        assert!(should_coalesce(&big, Some(ms(5)), Some(&slow), false));
        assert!(!should_coalesce(&big, Some(ms(5)), Some(&fast), false));
        assert!(!should_coalesce(&big, Some(ms(5)), Some(&idle), false));
    }

    #[test]
    fn files_yield_when_pictures_or_input_are_active() {
        let cap = 256 << 10;
        assert!(!should_yield_files(false, false, false, 0, 0, cap));
        assert!(should_yield_files(true, false, false, 0, 0, cap));
        assert!(should_yield_files(false, true, false, 0, 0, cap));
        assert!(should_yield_files(false, false, true, 0, 0, cap));
        assert!(should_yield_files(false, false, false, 1, 0, cap));
        assert!(should_yield_files(false, false, false, 0, cap / 2, cap));
        assert!(!should_yield_files(false, false, false, 0, cap / 2 - 1, cap));
    }

    #[test]
    fn in_flight_bytes_adapts_to_queue_delay() {
        let mut b = InFlightBytes::default();
        let t0 = Instant::now();
        let start_cap = b.cap();
        assert_eq!(start_cap, IN_FLIGHT_BYTES_START);
        assert!(!b.exceeded(start_cap));

        // Healthy low queue-delay acks grow the cap above the initial 256 KiB.
        b.note_aux(200 << 10);
        b.note_record_at(1, 100 << 10, t0);
        assert_eq!(b.total(), 300 << 10);
        assert!(b.exceeded(start_cap));
        b.ack_at(1, t0 + Duration::from_millis(10));
        assert_eq!(b.total(), 0);
        assert!(!b.is_congested());
        let grown = b.cap();
        assert!(grown > start_cap, "expected cap to grow when uncongested: {grown} <= {start_cap}");
        assert_eq!(b.e2e_rtt(), Some(Duration::from_millis(10)));

        // Sudden queue delay spike (+90 ms above 10 ms baseline) contracts the cap rapidly.
        let t1 = t0 + Duration::from_millis(20);
        b.note_record_at(2, 64 << 10, t1);
        b.ack_at(2, t1 + Duration::from_millis(100));
        assert!(b.is_congested());
        assert!(b.cap() < grown, "expected cap to contract on queue delay: {} >= {grown}", b.cap());
        assert!(b.cap() >= IN_FLIGHT_BYTES_MIN);

        // Once queue delay clears, congestion flag resets and cap recovers.
        let t2 = t1 + Duration::from_millis(110);
        let contracted = b.cap();
        b.note_record_at(3, 64 << 10, t2);
        b.ack_at(3, t2 + Duration::from_millis(12));
        assert!(!b.is_congested());
        assert!(b.cap() > contracted);
    }

    #[test]
    fn imgcache_deduplicates_repeated_images() {
        let mut w = ViewWriter::new(Vec::new()).unwrap().with_imgcache(true, &[]);
        let mut img1 = 42u64.to_le_bytes().to_vec();
        img1.extend_from_slice(&[0xAB; 256]);
        let mut img2 = 99u64.to_le_bytes().to_vec();
        img2.extend_from_slice(&[0xAB; 256]);
        w.frame(&frame(KIND_IMAGE, &img1)).unwrap();
        w.frame(&frame(KIND_IMAGE, &img2)).unwrap();
        let bytes = w.enc.take().unwrap().finish().unwrap();
        let mut out = Vec::new();
        zstd::stream::read::Decoder::new(&bytes[..]).unwrap().read_to_end(&mut out).unwrap();
        // First frame is full KIND_IMAGE (5 + 264 bytes), second is KIND_IMAGE_REF (5 + 24 bytes).
        assert_eq!(out[0], KIND_IMAGE);
        let len1 = u32::from_le_bytes(out[1..5].try_into().unwrap()) as usize;
        assert_eq!(len1, 8 + 256);
        let off2 = 5 + len1;
        assert_eq!(out[off2], KIND_IMAGE_REF);
        let len2 = u32::from_le_bytes(out[off2 + 1..off2 + 5].try_into().unwrap()) as usize;
        assert_eq!(len2, 24);
        assert_eq!(u64::from_le_bytes(out[off2 + 5..off2 + 13].try_into().unwrap()), 99);
    }
}
