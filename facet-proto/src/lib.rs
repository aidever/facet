/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Wire protocol between facet-server and facet-client.
//!
//! A client opens two TLS connections to the server, each starting with one
//! JSON hello line: `{"v": PROTOCOL, "token": "...", "role": "view" | "input",
//! "profile": "..."}`. A server runs one browser per launched profile;
//! `profile` picks one (default: the one launched last).
//!
//! - **view**: the server answers with a zstd stream of the recorder's
//!   `MAGIC` followed by frames `kind: u8, len: u32 LE, payload` (see the
//!   `KIND_*` constants). WebRender records and browser state events are
//!   replayed from the start of the browser's run, so a client that connects
//!   late gets the same picture; audio, files and one-off events are sent
//!   only to the clients connected at the time. The first event says what
//!   the token allows: `{"t":"access","access":"admin"|"use"|"view","profile":"..."}`.
//!   Browser events include `{"t":"caret","x","y","w","h"}` (the focused
//!   editable's caret in window device pixels, for the client's input
//!   method window; no rect: none) and `{"t":"clip","s":text,"html","png"}`
//!   (copied in the browser; `html` and `png` (base64) when there). The
//!   client's `clip` on the input connection has the same fields.
//! - **input**: the client sends one JSON object per line (mouse, keys, text,
//!   resize, clipboard, uploads, pings). The server never writes to it; a
//!   ping with an `"id"` is answered on the view stream with the event
//!   `{"t":"pong","id":...}` (to every viewer, ahead of the pictures it
//!   has not been sent yet), which clients use to show the latency. A
//!   viewer that falls behind is sent the newest picture instead of every
//!   one in between, so what it gets is never older than a round trip or
//!   so: the log frames it receives are not always the log's. With a view-only token only
//!   pings, keyframe requests and drawn reports are accepted.
//! - **sessions**: both hellos of a client may carry `"session": "<random
//!   id>"`, and the view hello `"caps": [...]`, which pair the connections:
//!   - `"drawn"`: the client reports on its input connection
//!     `{"t":"drawn","n":records,"busy":µs}`, the live records it has drawn
//!     and the time it had work to do (running totals); the server then
//!     keeps only as many pictures on the way as it can draw over a round
//!     trip and merges the rest.
//!   - `"xor"`: the server may send records as `KIND_RECORD_XOR`.
//!   - `"dup"`: the server may also send small pieces of the view stream
//!     as QUIC datagrams (see [`dup`]).
//!   - `"imgcache"`: the server may replace repeated `KIND_IMAGE` frames
//!     with 24-byte `KIND_IMAGE_REF` references (`key: u64 LE` + 16-byte
//!     truncated SHA-256 of the WebP bytes).
//!   - `"vdiff"`: the server may send variable-length record diffs as
//!     `KIND_RECORD_VDIFF` (suffix-aligned + prefix XOR against recent records).
//!   - `"qaudio"`: the server may send `KIND_AUDIO` Opus packets over QUIC
//!     datagrams with sequence numbers (enabling Opus in-band FEC/PLC without
//!     TCP head-of-line blocking).
//! - **input datagrams** (QUIC on the same port, UDP): see [`input`].
//!   - `"echo"`: the client numbers its input events (`"q"`, increasing);
//!     the view stream says which ones the pictures reflect with
//!     `{"t":"echo","q":n}`, sent ahead of the record that shows the page's
//!     answer to input up to `n`, so the client can measure input to photon.
//! - **control**: monitoring and management, see [`control`].

/// Bumped on any incompatible change of the hello, frames or events.
pub const PROTOCOL: u64 = 2;

/// A bincode `webrender::nvr::Record`.
pub const KIND_RECORD: u8 = 0;
/// A JSON event, e.g. `{"t":"title","s":"..."}`.
pub const KIND_EVENT: u8 = 1;
/// One Opus packet: 20 ms of 48 kHz stereo.
pub const KIND_AUDIO: u8 = 2;
/// Part of a downloaded file: `id: u32 LE, op: u8, data` (see `FILE_*`).
pub const KIND_FILE: u8 = 3;
/// One video frame: a [`video::VideoHeader`] followed by H.264 (Annex B).
/// Sent only to connected clients; each stream starts with an IDR frame.
pub const KIND_VIDEO: u8 = 4;
/// An image of the next record, WebP encoded: `key: u64 LE` (namespace <<
/// 32 | key), then the WebP file. The record carries that image with empty
/// data (BGRA8, tight rows); the client decodes this into it.
pub const KIND_IMAGE: u8 = 5;
/// A font file the next records use: `id: u64 LE` (the record's font blob
/// id), then the file's SHA-256 (32 bytes). Records carry no font bytes.
pub const KIND_FONT: u8 = 6;
/// A font file: its SHA-256 (32 bytes), then the file. Sent once per
/// connection before the `KIND_FONT` frames that need it, and only for
/// files the client did not list as cached in its view hello
/// (`"fonts": [hex SHA-256, ...]`).
pub const KIND_FONT_DATA: u8 = 7;
/// A record as the byte-wise XOR with one the client received shortly
/// before: `back: u8` (1: the record just before, up to
/// [`xor::HISTORY`]), then the XOR (as long as both records). Only for
/// viewers whose hello has the cap `"xor"`. A page that animates changes
/// numbers in place, so most of the XOR is zeros, which compress far better
/// than the record itself.
pub const KIND_RECORD_XOR: u8 = 8;
/// A reference to an image the client already received on this connection:
/// `key: u64 LE`, then the first 16 bytes of SHA-256 of the WebP bytes.
/// Only for viewers whose hello has the cap `"imgcache"`.
pub const KIND_IMAGE_REF: u8 = 9;
/// A variable-length record diff against a recent record in [`xor::History`]:
/// `[back: u8, suffix_len: u32 LE, xor_prefix_len: u32 LE, xor_prefix..., extra_mid...]`.
/// Only for viewers whose hello has the cap `"vdiff"`.
pub const KIND_RECORD_VDIFF: u8 = 10;

/// 4-byte magic prefix for QUIC audio datagrams: `[AUDIO_DGRAM_MAGIC, seq: u32 LE, opus...]`.
pub const AUDIO_DGRAM_MAGIC: [u8; 4] = *b"FAUD";

pub mod dup;
pub mod input;
pub mod video;
pub mod xor;

/// The control connection (`"role": "control"`, any `"v"`): requests and
/// replies, one JSON object per line each way, on the same TLS port.
///
/// A request is `{"t": COMMAND, "id": ANY, ...}`; its reply repeats `"id"`
/// and has `"ok": true` plus the fields below, or `"ok": false, "error":
/// "..."`. Requests are handled concurrently, so replies can come in another
/// order. Send something at least every two minutes (`ping`).
///
/// | `t` | request fields | reply fields |
/// |---|---|---|
/// | `ping` | | |
/// | `info` | | `version`, `protocol`, `control`, `hostname`, `os`, `kernel`, `cpu_model`, `cores`, `generator` (bool: can make fingerprints), `server_uptime`, `browser` |
/// | `stats` | | `t` (Unix ms), `cpu`, `browser_cpu` (% of the machine), `mem_used`, `mem_total`, `browser_rss`, `net_rx`, `net_tx` (bytes/s), `disk_used`, `disk_total`, `load` [3], `cores`, `uptime`, `server_uptime`, `browser` |
/// | `history` | `since` (Unix ms) | `samples`: the 1 s samples of the last 10 minutes (fields as `stats`, without the totals) |
/// | `launch` | `profile`: `{"id", "name", "fingerprint": {"env", "prefs"}, "proxy", "url"}` | — starts a browser for that profile next to the others (own profile directory per id; `"id": "default"` is the server's command-line profile), or restarts its browser with the new settings |
/// | `stop` / `start` / `restart` | `profile` (id; default: the last launched) | — `stop` keeps the browser listed (stopped) |
/// | `close` | `profile` | — stops that browser and removes it from the list |
/// | `generate` | `os` (windows, macos, linux), `proxy`, `geoip` (bool), `locale` | `fingerprint` |
/// | `check_proxy` | `proxy` (empty: none) | `ip`, `country`, `region`, `city`, `org`, `timezone`, `loc`, `latency_ms` |
/// | `profiles` | | `profiles`: `[{"id", "size", "modified", "active"}]`, the profile directories on the server |
/// | `delete_profile` | `profile` (its id) | |
/// | `data_export` | `profile` | `xfer`, `size`, `sha256`, `files`: a snapshot (tar, zstd) of the profile's browser data (cookies, logins, storage, history, tabs; no caches), also of a running browser |
/// | `data_read` | `xfer`, `offset`, `len` (at most 1 MiB) | `data` (base64), `len` |
/// | `data_done` | `xfer` | — drops the snapshot (unused ones go after 15 minutes) |
/// | `data_import` | `profile`, `size`, `sha256` | `xfer`, `chunk` (largest `data_write`) |
/// | `data_write` | `xfer`, `offset`, `data` (base64) | — chunks may come in any order and at once |
/// | `data_commit` | `xfer` | `files` — checks the archive and replaces the profile's browser data with it; its browser is stopped meanwhile and started again |
/// | `logs` | `n` | `lines`: `[[unix ms, text], ...]` |
/// | `open_url` | `url`, `profile` | |
/// | `tokens` | | `tokens`: `[{"id", "name", "access", "profile", "created", "link"}]` (the main token is `"id": "main"`) |
/// | `create_token` | `name`, `access` (`use`: view and operate; `view`: watch only), `profile` (optional: only that browser) | `token` (as in `tokens`) |
/// | `revoke_token` | `token` (its id) | — its connections are closed |
/// | `rotate_token` | | `link`: the new main link; every connection made with the old one is closed (this one after the reply) |
///
/// `browser` is `{"state": "running" | "starting" | "stopped", "pid", "uptime", "generation", "viewers", "log_bytes", "profile": {"id", "name"}, "screen": [w, h], "cpu", "rss"}`
/// (the browser launched last); `info` and `stats` also have `browsers`, all of them, and `max_browsers`.
/// Only the main token (access `admin`) may open a control connection.
pub mod control {}

/// Version of the control commands; servers without the control role close
/// the connection after the hello.
pub const CONTROL_VERSION: u64 = 3;

/// `data` is JSON `{"name": "...", "size": n}`.
pub const FILE_BEGIN: u8 = 0;
pub const FILE_DATA: u8 = 1;
pub const FILE_END: u8 = 2;

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
/// Samples per channel in one packet (20 ms).
pub const AUDIO_FRAME: usize = 960;

/// Default TCP port.
pub const DEFAULT_PORT: u16 = 7878;

/// A parsed `facet://TOKEN@HOST:PORT?cert=SHA256[&profile=ID][&workspace=ID]` connection link.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub token: String,
    /// `host:port` (IPv6 hosts in brackets).
    pub server: String,
    /// Lower-case hex SHA-256 of the server certificate (DER).
    pub cert: String,
    /// The browser (profile id) to show; none: the one launched last.
    pub profile: Option<String>,
    /// The workspace id to view/operate; none: the browser's main window.
    pub workspace: Option<String>,
}

/// Profile ids: 1 to 64 letters, digits, `-` and `_`.
pub fn valid_profile_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Link {
    pub fn parse(s: &str) -> Option<Link> {
        let rest = s.trim().strip_prefix("facet://")?;
        let (token, rest) = rest.split_once('@')?;
        let (server, query) = rest.split_once('?')?;
        let server = server.trim_end_matches('/');
        let cert = query.split('&').find_map(|kv| kv.strip_prefix("cert="))?.to_ascii_lowercase();
        let profile = query.split('&').find_map(|kv| kv.strip_prefix("profile="));
        if profile.is_some_and(|p| !valid_profile_id(p)) {
            return None;
        }
        let workspace = query.split('&').find_map(|kv| kv.strip_prefix("workspace="));
        if workspace.is_some_and(|w| !valid_profile_id(w)) {
            return None;
        }
        let ok = !token.is_empty()
            && !server.is_empty()
            && cert.len() == 64
            && cert.bytes().all(|b| b.is_ascii_hexdigit());
        ok.then(|| Link {
            token: token.to_string(),
            server: if server.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) && !server.ends_with(']') {
                server.to_string()
            } else {
                format!("{server}:{DEFAULT_PORT}")
            },
            cert,
            profile: profile.map(str::to_owned),
            workspace: workspace.map(str::to_owned),
        })
    }

    pub fn to_url(&self) -> String {
        let mut s = format!("facet://{}@{}?cert={}", self.token, self.server, self.cert);
        if let Some(p) = &self.profile {
            s.push_str("&profile=");
            s.push_str(p);
        }
        if let Some(w) = &self.workspace {
            s.push_str("&workspace=");
            s.push_str(w);
        }
        s
    }

    /// The same link for another browser (profile id; none: the last launched).
    pub fn with_profile(&self, profile: Option<&str>) -> Link {
        Link { profile: profile.map(str::to_owned), ..self.clone() }
    }
}

/// Frame header + payload.
pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + payload.len());
    f.push(kind);
    f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    f.extend_from_slice(payload);
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_round_trip() {
        let cert = "ab".repeat(32);
        let l = Link::parse(&format!("facet://tok@1.2.3.4:7000?cert={cert}")).unwrap();
        assert_eq!(l.server, "1.2.3.4:7000");
        assert_eq!(l.token, "tok");
        assert_eq!(l.workspace, None);
        assert_eq!(Link::parse(&l.to_url()), Some(l));
        let l = Link::parse(&format!("facet://tok@example.com/?cert={}", cert.to_uppercase())).unwrap();
        assert_eq!(l.server, "example.com:7878");
        assert_eq!(l.cert, cert);
        assert_eq!(l.workspace, None);
        assert!(Link::parse("facet://tok@h:1?cert=zz").is_none());
        let l = Link::parse(&format!("facet://tok@h:1?cert={cert}&profile=a-1")).unwrap();
        assert_eq!(l.profile.as_deref(), Some("a-1"));
        assert_eq!(l.workspace, None);
        assert_eq!(Link::parse(&l.to_url()), Some(l.clone()));
        assert_eq!(l.with_profile(None).to_url(), format!("facet://tok@h:1?cert={cert}"));
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&profile=../x")).is_none());
        assert!(Link::parse("http://x").is_none());
    }

    #[test]
    fn link_workspace_round_trip() {
        let cert = "ab".repeat(32);
        let ws = "550e8400-e29b-41d4-a716-446655440000";
        let l = Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace={ws}")).unwrap();
        assert_eq!(l.profile, None);
        assert_eq!(l.workspace.as_deref(), Some(ws));
        assert_eq!(l.to_url(), format!("facet://tok@h:1?cert={cert}&workspace={ws}"));
        assert_eq!(Link::parse(&l.to_url()), Some(l));

        let l = Link::parse(&format!("facet://tok@h:1?cert={cert}&profile=a-1&workspace=ws_01")).unwrap();
        assert_eq!(l.profile.as_deref(), Some("a-1"));
        assert_eq!(l.workspace.as_deref(), Some("ws_01"));
        assert_eq!(l.to_url(), format!("facet://tok@h:1?cert={cert}&profile=a-1&workspace=ws_01"));
        assert_eq!(Link::parse(&l.to_url()), Some(l.clone()));
        assert_eq!(l.with_profile(None).to_url(), format!("facet://tok@h:1?cert={cert}&workspace=ws_01"));

        let swapped = Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace=ws_01&profile=a-1")).unwrap();
        assert_eq!(swapped, l);

        let max_id = "a".repeat(64);
        let l = Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace={max_id}")).unwrap();
        assert_eq!(l.workspace.as_deref(), Some(max_id.as_str()));
        assert_eq!(Link::parse(&l.to_url()), Some(l));
    }

    #[test]
    fn link_invalid_workspace() {
        let cert = "ab".repeat(32);
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace=")).is_none());
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace=../x")).is_none());
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace=a/b")).is_none());
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace=a.b")).is_none());
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace=ws%201")).is_none());
        let too_long = "a".repeat(65);
        assert!(Link::parse(&format!("facet://tok@h:1?cert={cert}&workspace={too_long}")).is_none());
    }
}
