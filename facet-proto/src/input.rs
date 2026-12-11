/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Input events over QUIC datagrams, beside the input connection.
//!
//! A lost TCP packet holds up every input event behind it for a round trip
//! or more. So the client also sends its pointer and key events ([`is_fast`],
//! numbered with `"q"`) as QUIC datagrams on the server's port (UDP), each
//! datagram repeating the events of the last [`REPEAT_MS`]: a lost one is
//! covered by the next. The server applies each event once, from whichever
//! copy arrives first, in order.
//!
//! The QUIC connection (TLS 1.3 with the same pinned certificate, no ALPN)
//! starts with one unidirectional stream holding the hello line `{"v",
//! "token", "role": "datagrams", "session"}`: the session id of an input
//! connection, whose events the datagrams carry. Datagrams are event lines
//! (JSON, `\n` separated, oldest first) exactly as sent on that connection.
//!
//! Other messages (clipboard, resize, ...) must not be overtaken: they are
//! barriers ([`is_barrier`]), and each fast event carries `"qb"`, the number
//! of barriers sent on the input connection before it. A datagram event is
//! applied only when it is the next number and every barrier before it was.
//!
//! A datagram may also be a single `drawn` report (running totals, so its
//! copies count in any order).

/// Datagram events are repeated for this long.
pub const REPEAT_MS: u64 = 300;

/// Events that may also travel as datagrams (when numbered).
pub fn is_fast(t: &str) -> bool {
    matches!(t, "mm" | "md" | "mu" | "wh" | "kd" | "ku" | "text")
}

/// Messages a datagram event must not overtake: everything the server acts
/// on except fast events and reports (pings, drawn, keyframe, visibility).
pub fn is_barrier(t: Option<&str>, numbered: bool) -> bool {
    match t {
        None => false,
        Some("drawn" | "ping" | "keyframe" | "vis") => false,
        Some(t) => !(numbered && is_fast(t)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barriers() {
        assert!(is_barrier(Some("clip"), false));
        assert!(is_barrier(Some("resize"), false));
        assert!(is_barrier(Some("kd"), false));
        assert!(!is_barrier(Some("kd"), true));
        assert!(!is_barrier(Some("drawn"), false));
        assert!(!is_barrier(None, false));
    }
}
