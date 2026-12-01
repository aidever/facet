/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! TLS connections to facet-server (see `facet_sdk::conn`).

use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Duration;

use facet_proto::Link;

pub use facet_sdk::conn::{Tls, CERT_MISMATCH};

/// Opens a connection in `role` ("view" or "input") and sends the hello.
pub fn connect(link: &Link, role: &str, read_timeout: Option<Duration>, fonts: &[String]) -> io::Result<Tls> {
    let extra = if fonts.is_empty() { serde_json::json!({}) } else { serde_json::json!({ "fonts": fonts }) };
    facet_sdk::conn::connect(link, role, &format!("facet-client {}", env!("CARGO_PKG_VERSION")), read_timeout, extra)
}

/// The input connection, shared by everything that sends to the browser.
/// Writes after the connection broke are dropped.
#[derive(Default)]
pub struct Outbox(Mutex<Option<Tls>>);

impl Outbox {
    pub fn set(&self, tls: Option<Tls>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = tls;
    }

    pub fn connected(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Sends one message; false if there is no connection.
    pub fn send(&self, v: &serde_json::Value) -> bool {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tls) = g.as_mut() else { return false };
        let line = format!("{v}\n");
        if tls.write_all(line.as_bytes()).and_then(|_| tls.flush()).is_err() {
            if let Some(mut t) = g.take() {
                t.conn.send_close_notify();
                let _ = t.sock.shutdown(std::net::Shutdown::Both);
            }
            return false;
        }
        true
    }
}
