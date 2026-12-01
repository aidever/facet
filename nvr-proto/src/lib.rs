/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Wire protocol between nvr-server and nvr-client.
//!
//! A client opens two TLS connections to the server, each starting with one
//! JSON hello line: `{"v": PROTOCOL, "token": "...", "role": "view" | "input"}`.
//!
//! - **view**: the server answers with a zstd stream of the recorder's
//!   `MAGIC` followed by frames `kind: u8, len: u32 LE, payload` (see the
//!   `KIND_*` constants). WebRender records and browser state events are
//!   replayed from the start of the browser's run, so a client that connects
//!   late gets the same picture; audio, files and one-off events are sent
//!   only to the clients connected at the time.
//! - **input**: the client sends one JSON object per line (mouse, keys, text,
//!   resize, clipboard, uploads, pings). The server never writes to it.

/// Bumped on any incompatible change of the hello, frames or events.
pub const PROTOCOL: u64 = 1;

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

pub mod video;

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

/// A parsed `nvr://TOKEN@HOST:PORT?cert=SHA256` connection link.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub token: String,
    /// `host:port` (IPv6 hosts in brackets).
    pub server: String,
    /// Lower-case hex SHA-256 of the server certificate (DER).
    pub cert: String,
}

impl Link {
    pub fn parse(s: &str) -> Option<Link> {
        let rest = s.trim().strip_prefix("nvr://")?;
        let (token, rest) = rest.split_once('@')?;
        let (server, query) = rest.split_once('?')?;
        let server = server.trim_end_matches('/');
        let cert = query.split('&').find_map(|kv| kv.strip_prefix("cert="))?.to_ascii_lowercase();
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
        })
    }

    pub fn to_url(&self) -> String {
        format!("nvr://{}@{}?cert={}", self.token, self.server, self.cert)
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
        let l = Link::parse(&format!("nvr://tok@1.2.3.4:7000?cert={cert}")).unwrap();
        assert_eq!(l.server, "1.2.3.4:7000");
        assert_eq!(l.token, "tok");
        assert_eq!(Link::parse(&l.to_url()), Some(l));
        let l = Link::parse(&format!("nvr://tok@example.com/?cert={}", cert.to_uppercase())).unwrap();
        assert_eq!(l.server, "example.com:7878");
        assert_eq!(l.cert, cert);
        assert!(Link::parse("nvr://tok@h:1?cert=zz").is_none());
        assert!(Link::parse("http://x").is_none());
    }
}
