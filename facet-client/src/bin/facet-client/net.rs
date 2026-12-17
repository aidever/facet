/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! TLS connections to facet-server (see `facet_sdk::conn`).

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use facet_proto::{input, Link};

pub use facet_sdk::conn::{Tls, CERT_MISMATCH};

/// Opens a connection in `role` ("view" or "input") and sends the hello.
/// Both connections of a session carry its id; the view says it reports
/// the records it has drawn (on the input connection), so the server keeps
/// pictures it has not sent yet where it can merge them, and that it numbers
/// its input events, so the server says which ones pictures reflect, and
/// that it takes records as the XOR with recent ones and copies of small
/// pieces of the view stream as datagrams.
pub fn connect(
    link: &Link,
    role: &str,
    read_timeout: Option<Duration>,
    fonts: &[String],
    images: &[String],
    session: &str,
    resume: Option<(u64, usize)>,
) -> io::Result<Tls> {
    let mut extra = serde_json::json!({ "session": session });
    if role == "view" {
        extra["caps"] = if link.workspace.is_some() {
            serde_json::json!(["drawn", "xor", "vdiff", "imgcache", "resume"])
        } else {
            serde_json::json!(["drawn", "echo", "xor", "vdiff", "dup", "imgcache", "qaudio", "resume"])
        };
        if let Some((gen, pos)) = resume {
            extra["resume"] = serde_json::json!({"gen": gen, "pos": pos});
        }
    }
    if !fonts.is_empty() {
        extra["fonts"] = serde_json::json!(fonts);
    }
    if !images.is_empty() {
        extra["images"] = serde_json::json!(images);
    }
    facet_sdk::conn::connect(link, role, &format!("facet-client {}", env!("CARGO_PKG_VERSION")), read_timeout, extra)
}

/// Background TCP writer queue: decouples the UI thread from TLS encryption
/// and socket backpressure, and batches bursts into a single write+flush.
struct TxQueue {
    state: Mutex<TxState>,
    wake: Condvar,
}

struct TxState {
    lines: VecDeque<String>,
    open: bool,
}

impl TxQueue {
    fn new() -> Arc<Self> {
        Arc::new(TxQueue {
            state: Mutex::new(TxState { lines: VecDeque::with_capacity(64), open: true }),
            wake: Condvar::new(),
        })
    }

    fn push(&self, line: String) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.open {
            return false;
        }
        s.lines.push_back(line);
        self.wake.notify_one();
        true
    }

    fn close(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.open = false;
        self.wake.notify_all();
    }
}

/// The input connection, shared by everything that sends to the browser,
/// and its QUIC datagrams (see `facet_proto::input`). Writes are queued to a
/// dedicated writer thread so the UI thread never blocks on TLS/TCP I/O.
#[derive(Default)]
pub struct Outbox {
    tx: Mutex<Option<Arc<TxQueue>>>,
    connected: Arc<AtomicU64>,
    fast: Mutex<Fast>,
    /// Bumped with each input connection (datagrams join the current one).
    generation: Arc<AtomicU64>,
}

#[derive(Default)]
struct Fast {
    // Cumulative render credit belongs to the view session, not its input socket.
    drawn: Option<String>,
    conn: Option<quinn::Connection>,
    /// Fast events sent lately: repeated in each datagram.
    recent: VecDeque<(Instant, String)>,
    /// Barriers sent on the input connection.
    barriers: u64,
}

impl Outbox {
    pub fn set(&self, tls: Option<Tls>) {
        self.install(tls, None);
    }

    pub fn rebind(&self, tls: Tls, alive: &AtomicBool) -> bool {
        self.install(Some(tls), Some(alive))
    }

    fn install(&self, tls: Option<Tls>, alive: Option<&AtomicBool>) -> bool {
        let mut f = self.fast.lock().unwrap_or_else(|e| e.into_inner());
        // Serialize with session teardown. A slow dial from an old session
        // must never replace the current session's input queue.
        if alive.is_some_and(|a| !a.load(Ordering::Acquire)) {
            return false;
        }
        if let Some(c) = f.conn.take() {
            c.close(0u32.into(), b"");
        }
        let drawn = if alive.is_some() { f.drawn.take() } else { None };
        *f = Fast { drawn, ..Default::default() };
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let mut tx_slot = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = tx_slot.take() {
            old.close();
        }
        match tls {
            Some(mut tls) => {
                let q = TxQueue::new();
                if let Some(line) = &f.drawn {
                    q.push(line.clone());
                }
                *tx_slot = Some(q.clone());
                self.connected.store(gen, Ordering::Release);
                let connected = self.connected.clone();
                // The input server never sends application data. Detect FIN
                // independently of writes so takeover cannot hide behind idle pings.
                if let Ok(mut incoming)=tls.sock.try_clone() {
                    let (q, connected) = (q.clone(), connected.clone());
                    let _=std::thread::Builder::new().name(format!("input-rx-{gen}")).spawn(move || {
                        use std::io::Read;
                        let mut bytes=[0;512];
                        loop {match incoming.read(&mut bytes){Ok(0)|Err(_)=>break,Ok(_)=>{}}}
                        let _ = connected.compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Acquire);
                        q.close();
                    });
                }
                let _ = std::thread::Builder::new().name(format!("input-tx-{gen}")).spawn(move || {
                    let mut batch = Vec::with_capacity(4096);
                    loop {
                        batch.clear();
                        {
                            let mut s = q.state.lock().unwrap_or_else(|e| e.into_inner());
                            while s.lines.is_empty() && s.open {
                                s = q.wake.wait(s).unwrap_or_else(|e| e.into_inner());
                            }
                            if s.lines.is_empty() && !s.open {
                                break;
                            }
                            while let Some(line) = s.lines.pop_front() {
                                batch.extend_from_slice(line.as_bytes());
                                batch.push(b'\n');
                                if batch.len() >= 32 * 1024 {
                                    break;
                                }
                            }
                        }
                        if tls.write_all(&batch).and_then(|_| tls.flush()).is_err() {
                            q.close();
                            let _ = connected.compare_exchange(gen, 0, Ordering::AcqRel, Ordering::Acquire);
                            tls.conn.send_close_notify();
                            let _ = tls.sock.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                    }
                    tls.conn.send_close_notify();
                    let _ = tls.sock.shutdown(std::net::Shutdown::Both);
                });
            }
            None => {
                self.connected.store(0, Ordering::Release);
            }
        }
        true
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Datagrams for the input connection of `generation` (if still current).
    pub fn set_datagrams(&self, generation: u64, conn: quinn::Connection) -> bool {
        let mut f = self.fast.lock().unwrap_or_else(|e| e.into_inner());
        if generation != self.generation() || !self.connected() {
            conn.close(0u32.into(), b"");
            return false;
        }
        f.conn = Some(conn);
        true
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire) != 0
    }

    pub fn has_datagrams(&self) -> bool {
        self.fast.lock().unwrap_or_else(|e| e.into_inner()).conn.is_some()
    }

    /// Sends one message; false if there is no connection.
    pub fn send(&self, v: &serde_json::Value) -> bool {
        if !self.connected() {
            return false;
        }
        // Held throughout: barriers are counted in the order sent.
        let mut f = self.fast.lock().unwrap_or_else(|e| e.into_inner());
        let t = v["t"].as_str();
        let numbered = v.get("q").is_some();
        let fast = numbered && t.is_some_and(input::is_fast);
        let line = if fast {
            let mut v = v.clone();
            v["qb"] = f.barriers.into();
            v.to_string()
        } else {
            if input::is_barrier(t, numbered) {
                f.barriers += 1;
            }
            v.to_string()
        };
        let critical = fast && matches!(t, Some("md" | "mu" | "kd" | "ku" | "text"));
        self.enqueue(&mut f, line, fast, critical, t == Some("drawn"))
    }

    /// Zero-`Value` fast path for high-frequency pointer/wheel/key events.
    /// `json_without_closing_brace` must be a valid JSON object missing only
    /// its trailing `}` (e.g. `{"t":"mm","x":1.0,"y":2.0,...,"q":7}`).
    pub fn send_fast_raw(&self, mut json_without_closing_brace: String, fast: bool, barrier: bool) -> bool {
        if !self.connected() {
            return false;
        }
        let critical = fast
            && (json_without_closing_brace.starts_with(r#"{"t":"md""#)
                || json_without_closing_brace.starts_with(r#"{"t":"mu""#));
        let mut f = self.fast.lock().unwrap_or_else(|e| e.into_inner());
        if fast {
            use std::fmt::Write as _;
            let _ = write!(json_without_closing_brace, ",\"qb\":{}}}", f.barriers);
        } else {
            if barrier {
                f.barriers += 1;
            }
            json_without_closing_brace.push('}');
        }
        self.enqueue(&mut f, json_without_closing_brace, fast, critical, false)
    }

    /// Zero-`Value` path for `drawn` flow-control updates.
    pub fn send_drawn(&self, n: u64, busy_us: u64) -> bool {
        let mut f = self.fast.lock().unwrap_or_else(|e| e.into_inner());
        let line = format!("{{\"t\":\"drawn\",\"n\":{n},\"busy\":{busy_us}}}");
        f.drawn = Some(line.clone());
        self.connected() && self.enqueue(&mut f, line, false, false, true)
    }

    fn enqueue(&self, f: &mut Fast, line: String, fast: bool, critical: bool, is_drawn: bool) -> bool {
        let q = self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(q) = q else { return false };
        if fast {
            if !q.push(line.clone()) {
                return false;
            }
            f.datagram(line, critical);
        } else if is_drawn {
            if !q.push(line.clone()) {
                return false;
            }
            // Running totals: a copy that comes first does no harm.
            if let Some(c) = &f.conn {
                let _ = c.send_datagram(bytes::Bytes::from(line));
            }
        } else if !q.push(line) {
            return false;
        }
        true
    }
}

impl Fast {
    /// Sends `line` with the fast events of the last `REPEAT_MS` that fit.
    /// Discrete critical inputs (clicks, keystrokes) are sent twice on UDP so
    /// a single cross-border lost packet does not stall behind TCP retransmit.
    fn datagram(&mut self, line: String, critical: bool) {
        let Some(conn) = &self.conn else { return };
        let Some(max) = conn.max_datagram_size() else { return };
        let now = Instant::now();
        self.recent.push_back((now, line));
        while self.recent.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_millis(input::REPEAT_MS)) {
            self.recent.pop_front();
        }
        // Newest first, as many as fit; then oldest first on the wire.
        let mut size = 0;
        let mut n = 0;
        for (_, l) in self.recent.iter().rev() {
            if size + l.len() + 1 > max {
                break;
            }
            size += l.len() + 1;
            n += 1;
        }
        if n == 0 {
            return;
        }
        let lines: Vec<&str> = self.recent.iter().skip(self.recent.len() - n).map(|(_, l)| l.as_str()).collect();
        let payload = bytes::Bytes::from(lines.join("\n"));
        let copies = if critical { 2 } else { 1 };
        for _ in 0..copies {
            if let Err(e) = conn.send_datagram(payload.clone()) {
                if !matches!(e, quinn::SendDatagramError::TooLarge) {
                    self.conn = None;
                }
                break;
            }
        }
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("quic")
            .enable_all()
            .build()
            .expect("QUIC runtime")
    })
}

/// Hands each datagram the server sends on `conn` to `f` (in the
/// background, until the connection closes).
pub fn receive(conn: quinn::Connection, mut f: impl FnMut(&[u8]) + Send + 'static) {
    runtime().spawn(async move {
        while let Ok(d) = conn.read_datagram().await {
            f(&d);
        }
    });
}

/// A QUIC connection for the input datagrams of session `session` (see
/// `facet_proto::input`); fails fast where UDP does not get through.
/// Workspace connections skip QUIC datagrams so input stays on the
/// workspace-scoped TCP channel and never attaches to global browser input.
pub fn datagrams(link: &Link, session: &str) -> io::Result<quinn::Connection> {
    if link.workspace.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "QUIC datagrams disabled for workspace connections",
        ));
    }
    use std::net::ToSocketAddrs;
    let addr = link
        .server
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other(format!("{} has no address", link.server)))?;
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(facet_sdk::conn::tls_config(link)).map_err(io::Error::other)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.initial_rtt(Duration::from_millis(160));
    transport.datagram_receive_buffer_size(Some(512 << 10));
    transport.datagram_send_buffer_size(256 << 10);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    config.transport_config(Arc::new(transport));
    let mut hello = serde_json::json!({
        "v": facet_proto::PROTOCOL,
        "token": link.token,
        "role": "datagrams",
        "session": session,
    });
    if let Some(p) = &link.profile {
        hello["profile"] = p.as_str().into();
    }
    runtime().block_on(async move {
        let local: std::net::SocketAddr = if addr.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
        let mut endpoint = quinn::Endpoint::client(local)?;
        endpoint.set_default_client_config(config);
        let connecting = endpoint.connect(addr, "facet-server").map_err(io::Error::other)?;
        let conn = tokio::time::timeout(Duration::from_secs(5), connecting)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no QUIC answer (UDP blocked?)"))?
            .map_err(io::Error::other)?;
        let mut s = conn.open_uni().await.map_err(io::Error::other)?;
        s.write_all(format!("{hello}\n").as_bytes()).await.map_err(io::Error::other)?;
        s.finish().map_err(io::Error::other)?;
        Ok(conn)
    })
}
