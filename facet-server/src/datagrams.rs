/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Input events over QUIC datagrams (see `facet_proto::input`): a QUIC
//! endpoint on the listening port (UDP), and the order both copies of a
//! client's input events are applied in.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use facet_proto::input::{is_barrier, is_fast};

/// One input connection's events: applied once each, in order, whichever
/// way they came.
#[derive(Default)]
pub struct InputPath {
    order: Mutex<Order>,
    /// The input connection ended.
    closed: AtomicBool,
    /// Token of the input connection (a datagram hello must show the same).
    pub grant: String,
    /// Events applied from a datagram (before the input connection had them).
    pub early: AtomicU64,
    /// Where the events go.
    pub browser: Option<Arc<crate::browser::Browser>>,
}

#[derive(Default)]
pub struct Order {
    /// The newest numbered event applied (0: none yet; datagrams wait for
    /// the input connection's first one).
    last_q: u64,
    /// Barriers applied.
    barriers: u64,
}

impl InputPath {
    pub fn new(grant: &str, browser: Option<Arc<crate::browser::Browser>>) -> Self {
        InputPath { grant: grant.into(), browser, ..Default::default() }
    }

    /// The input connection's next message: whether to apply it (false: a
    /// datagram had it). Apply it before dropping the guard.
    pub fn from_connection(&self, v: &serde_json::Value) -> (bool, MutexGuard<'_, Order>) {
        let mut o = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let q = v["q"].as_u64();
        let t = v["t"].as_str();
        let apply = match q {
            Some(q) if t.is_some_and(is_fast) => {
                if q <= o.last_q {
                    false
                } else {
                    o.last_q = q;
                    true
                }
            }
            _ => {
                if is_barrier(t, q.is_some()) {
                    o.barriers += 1;
                }
                true
            }
        };
        (apply, o)
    }

    /// The events of a datagram that come next, in order (`apply` each);
    /// false once the input connection has ended.
    pub fn from_datagram(&self, data: &[u8], mut apply: impl FnMut(&serde_json::Value)) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(text) = std::str::from_utf8(data) else { return true };
        let mut o = self.order.lock().unwrap_or_else(|e| e.into_inner());
        if o.last_q == 0 {
            return true;
        }
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            let (Some(t), Some(q), Some(b)) = (v["t"].as_str(), v["q"].as_u64(), v["qb"].as_u64()) else { continue };
            if !is_fast(t) || q <= o.last_q {
                continue;
            }
            if q != o.last_q + 1 || b != o.barriers {
                // Something before it has not arrived: the connection brings it.
                break;
            }
            apply(&v);
            o.last_q = q;
            self.early.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// A client's QUIC connection, for copies of its view stream (see
/// `facet_proto::dup`).
#[derive(Default)]
pub struct Downlink {
    pub conn: Mutex<Option<quinn::Connection>>,
    /// Segments copied, and their datagram bytes.
    pub segments: AtomicU64,
    pub bytes: AtomicU64,
}

impl Downlink {
    /// Sends a compressed segment; false without a connection or room.
    /// - For small interactive echo segments (`repeat && parts <= 2`), each
    ///   fragment is transmitted twice to survive single-packet UDP loss.
    /// - For multi-fragment segments (`parts >= 3`), appends one XOR FEC parity
    ///   packet per group of 4 fragments so any single lost packet per group
    ///   recovers locally without waiting for TCP retransmit.
    pub fn send(&self, epoch: u32, segment: u32, data: &[u8], repeat: bool) -> bool {
        let Some(conn) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return false };
        let Some(max) = conn.max_datagram_size() else { return false };
        let parts = facet_proto::dup::fragments_with_fec(epoch, segment, data, max);
        if parts.is_empty() {
            return false;
        }
        let copies = if repeat && parts.len() <= 2 { 2 } else { 1 };
        for _ in 0..copies {
            for p in &parts {
                self.bytes.fetch_add(p.len() as u64, Ordering::Relaxed);
                if conn.send_datagram(p.clone().into()).is_err() {
                    return false;
                }
            }
        }
        self.segments.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Sends one Opus audio packet as a QUIC datagram with a 4-byte magic and
    /// monotonic sequence number (`[AUDIO_DGRAM_MAGIC, seq: u32 LE, opus...]`).
    /// Returns false if QUIC is not connected or the packet does not fit.
    pub fn send_audio(&self, seq: u32, opus: &[u8]) -> bool {
        let Some(conn) = self.conn.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return false };
        let Some(max) = conn.max_datagram_size() else { return false };
        let len = 8 + opus.len();
        if len > max {
            return false;
        }
        let mut buf = Vec::with_capacity(len);
        buf.extend_from_slice(&facet_proto::AUDIO_DGRAM_MAGIC);
        buf.extend_from_slice(&seq.to_le_bytes());
        buf.extend_from_slice(opus);
        if conn.send_datagram(buf.into()).is_err() {
            return false;
        }
        self.bytes.fetch_add(len as u64, Ordering::Relaxed);
        true
    }
}

/// Input connections that take datagrams, by session id.
pub type Paths = Mutex<HashMap<String, Arc<InputPath>>>;

/// What the endpoint needs from the server.
pub trait Host: Send + Sync + 'static {
    /// The token's id if it may send input.
    fn input_grant(&self, token: &str) -> Option<String>;
    fn paths(&self) -> &Paths;
    /// Applies a datagram's events of `session` (see `InputPath::from_datagram`).
    fn datagram(&self, session: &str, path: &InputPath, data: &[u8]) -> bool;
    /// The session's view stream may send copies on `conn`.
    fn attach(&self, session: &str, conn: &quinn::Connection);
}

/// Serves QUIC on `addr` (UDP) in the background.
pub fn start(addr: SocketAddr, tls: Arc<rustls::ServerConfig>, host: Arc<dyn Host>) -> Result<(), String> {
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(|e| format!("QUIC TLS: {e}"))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.initial_rtt(Duration::from_millis(160));
    transport.datagram_receive_buffer_size(Some(256 << 10));
    transport.datagram_send_buffer_size(512 << 10);
    transport.max_concurrent_bidi_streams(0u32.into());
    transport.max_concurrent_uni_streams(1u32.into());
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    config.transport_config(Arc::new(transport));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("quic")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let endpoint = rt.block_on(async { quinn::Endpoint::server(config, addr) }).map_err(|e| format!("UDP {addr}: {e}"))?;
    std::thread::Builder::new()
        .name("quic".into())
        .spawn(move || {
            rt.block_on(async move {
                while let Some(incoming) = endpoint.accept().await {
                    let host = host.clone();
                    tokio::spawn(async move {
                        if let Err(e) = serve(incoming, host).await {
                            eprintln!("facet-server: input datagrams: {e}");
                        }
                    });
                }
            })
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn serve(incoming: quinn::Incoming, host: Arc<dyn Host>) -> Result<(), String> {
    let conn = incoming.await.map_err(|e| e.to_string())?;
    let peer = conn.remote_address();
    let hello = tokio::time::timeout(Duration::from_secs(15), async {
        let mut s = conn.accept_uni().await.map_err(|e| e.to_string())?;
        s.read_to_end(64 << 10).await.map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "no hello".to_string())??;
    let hello: serde_json::Value = serde_json::from_slice(&hello).unwrap_or_default();
    let refuse = |why: &str| {
        conn.close(1u32.into(), why.as_bytes());
        Err(format!("{peer}: {why}"))
    };
    if hello["role"] != "datagrams" || hello["v"].as_u64() != Some(facet_proto::PROTOCOL) {
        return refuse("not a datagram hello");
    }
    let Some(grant) = host.input_grant(hello["token"].as_str().unwrap_or("")) else { return refuse("bad token") };
    let session = hello["session"].as_str().unwrap_or("").to_owned();
    // The input connection may come up a moment later.
    let mut path = None;
    for _ in 0..100 {
        path = host.paths().lock().unwrap().get(&session).cloned();
        if path.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(path) = path.filter(|p| p.grant == grant) else { return refuse("no such input connection") };
    eprintln!("facet-server: {peer}: input datagrams on");
    host.attach(&session, &conn);
    loop {
        match conn.read_datagram().await {
            Ok(d) => {
                if !host.datagram(&session, &path, &d) {
                    conn.close(0u32.into(), b"input connection closed");
                    return Ok(());
                }
            }
            Err(quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::LocallyClosed) => return Ok(()),
            Err(quinn::ConnectionError::TimedOut) => return Ok(()),
            Err(e) => return Err(format!("{peer}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dgram(events: &[serde_json::Value]) -> Vec<u8> {
        events.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n").into_bytes()
    }

    #[test]
    fn each_event_applies_once_in_order() {
        let p = InputPath::new("t", None);
        let mut applied = Vec::new();
        // Datagrams wait for the connection's first numbered event.
        p.from_datagram(&dgram(&[json!({"t":"mm","q":1,"qb":1})]), |v| applied.push(v["q"].as_u64().unwrap()));
        assert!(applied.is_empty());
        assert!(p.from_connection(&json!({"t":"reset"})).0);
        assert!(p.from_connection(&json!({"t":"mm","q":1,"qb":1})).0);
        // 2 and 3 arrive by datagram first (3 repeated with 2).
        p.from_datagram(&dgram(&[json!({"t":"mm","q":2,"qb":1})]), |v| applied.push(v["q"].as_u64().unwrap()));
        p.from_datagram(&dgram(&[json!({"t":"mm","q":2,"qb":1}), json!({"t":"kd","q":3,"qb":1})]), |v| applied.push(v["q"].as_u64().unwrap()));
        assert_eq!(applied, [2, 3]);
        assert!(!p.from_connection(&json!({"t":"mm","q":2,"qb":1})).0);
        assert!(!p.from_connection(&json!({"t":"kd","q":3,"qb":1})).0);
        // A clipboard message comes before key 4 on the connection: the
        // datagram must not overtake it.
        p.from_datagram(&dgram(&[json!({"t":"kd","q":4,"qb":2})]), |v| applied.push(v["q"].as_u64().unwrap()));
        assert_eq!(applied, [2, 3]);
        assert!(p.from_connection(&json!({"t":"clip","s":"x"})).0);
        p.from_datagram(&dgram(&[json!({"t":"kd","q":4,"qb":2})]), |v| applied.push(v["q"].as_u64().unwrap()));
        assert_eq!(applied, [2, 3, 4]);
        // A gap: 6 waits for 5.
        p.from_datagram(&dgram(&[json!({"t":"mm","q":6,"qb":2})]), |v| applied.push(v["q"].as_u64().unwrap()));
        assert_eq!(applied, [2, 3, 4]);
        assert!(p.from_connection(&json!({"t":"mm","q":5,"qb":2})).0);
        // Reports are not barriers.
        assert!(p.from_connection(&json!({"t":"drawn","n":3})).0);
        p.from_datagram(&dgram(&[json!({"t":"mm","q":6,"qb":2})]), |v| applied.push(v["q"].as_u64().unwrap()));
        assert_eq!(applied, [2, 3, 4, 6]);
        // Events keep their own fields (a mouse event's button is "b").
        let mut got = None;
        p.from_datagram(&dgram(&[json!({"t":"md","q":7,"qb":2,"b":2})]), |v| got = v["b"].as_u64());
        assert_eq!(got, Some(2));
        p.close();
        assert!(!p.from_datagram(b"", |_| {}));
    }
}
