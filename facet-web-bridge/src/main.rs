/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! `facet-web-bridge`: local HTTP control daemon that manages on-demand
//! `Xvfb + pulseaudio + facet-client + selkies` sessions for web viewing.
//!
//! ```text
//! facet-web-bridge [--listen 127.0.0.1:7879] [--token SECRET]
//!                  [--facet-client /usr/local/bin/facet-client]
//!                  [--selkies selkies] [--selkies-web-root DIR]
//!                  [--runtime-dir /run/facet-web-bridge]
//!                  [--cache-dir /var/cache/facet-web-bridge]
//!                  [--max-sessions 4] [--idle-timeout 300]
//! ```

mod session;

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::session::{CreateSessionReq, SessionManager};

const USAGE: &str = "\
facet-web-bridge — on-demand Linux facet-client + Selkies bridge

USAGE:
  facet-web-bridge [OPTIONS]

OPTIONS:
  --listen ADDR           Loopback address to bind (default: 127.0.0.1:7879)
  --token SECRET          Optional Bearer token required on all API calls
  --facet-client PATH     Path to facet-client binary (default: facet-client)
  --selkies PATH          Path to selkies binary (default: selkies)
  --selkies-web-root DIR  Optional Selkies static web root directory
  --xvfb PATH             Path to Xvfb binary (default: Xvfb)
  --pulseaudio PATH       Path to pulseaudio binary (default: pulseaudio)
  --runtime-dir DIR       Session runtime directory (default: /tmp/facet-web-bridge)
  --cache-dir DIR         Shared facet-client font cache dir (default: /var/cache/facet-web-bridge)
  --max-sessions N        Maximum concurrent web sessions (default: 4)
  --idle-timeout SECS     Default idle timeout in seconds (default: 300)
  -h, --help              Show this help
";

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

fn main() {
    let mut listen = env_or("FACET_BRIDGE_LISTEN", "127.0.0.1:7879");
    let mut token = std::env::var("FACET_BRIDGE_TOKEN").ok().filter(|s| !s.trim().is_empty());
    let mut facet_client_bin = env_or("FACET_CLIENT_BIN", "facet-client");
    let mut selkies_bin = env_or("SELKIES_BIN", "selkies");
    let mut selkies_web_root = std::env::var("SELKIES_WEB_ROOT").ok().filter(|s| !s.trim().is_empty());
    let mut xvfb_bin = env_or("XVFB_BIN", "Xvfb");
    let mut pulseaudio_bin = env_or("PULSEAUDIO_BIN", "pulseaudio");
    let mut runtime_dir = PathBuf::from(env_or("FACET_BRIDGE_RUNTIME_DIR", "/tmp/facet-web-bridge"));
    let mut cache_dir = PathBuf::from(env_or("FACET_BRIDGE_CACHE_DIR", "/var/cache/facet-web-bridge"));
    let mut max_sessions: usize = env_or("FACET_BRIDGE_MAX_SESSIONS", "4").parse().unwrap_or(4).max(1);
    let mut idle_timeout: u64 = env_or("FACET_BRIDGE_IDLE_TIMEOUT", "300").parse().unwrap_or(300).max(30);

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut next_val = || {
            args.next().unwrap_or_else(|| {
                eprintln!("missing value for {a}");
                std::process::exit(2);
            })
        };
        match a.as_str() {
            "--listen" => listen = next_val(),
            "--token" => token = Some(next_val()),
            "--facet-client" => facet_client_bin = next_val(),
            "--selkies" => selkies_bin = next_val(),
            "--selkies-web-root" => selkies_web_root = Some(next_val()),
            "--xvfb" => xvfb_bin = next_val(),
            "--pulseaudio" => pulseaudio_bin = next_val(),
            "--runtime-dir" => runtime_dir = PathBuf::from(next_val()),
            "--cache-dir" => cache_dir = PathBuf::from(next_val()),
            "--max-sessions" => {
                max_sessions = next_val().parse().unwrap_or(4).max(1);
            }
            "--idle-timeout" => {
                idle_timeout = next_val().parse().unwrap_or(300).max(30);
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return;
            }
            other => {
                eprintln!("unknown argument: {other}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }

    let cfg = session::BridgeConfig {
        facet_client_bin,
        selkies_bin,
        selkies_web_root,
        xvfb_bin,
        pulseaudio_bin,
        runtime_dir,
        cache_dir,
        max_sessions,
        default_idle_timeout_sec: idle_timeout,
    };
    let mgr = SessionManager::new(cfg);
    mgr.spawn_reaper();

    let server = Arc::new(Server::http(&listen).unwrap_or_else(|e| {
        eprintln!("facet-web-bridge: failed to bind {listen}: {e}");
        std::process::exit(1);
    }));
    // Graceful shutdown on SIGTERM / SIGINT: unblock the HTTP accept loop so
    // `mgr.shutdown_all()` cleans up all Xvfb/PulseAudio/facet-client/Selkies
    // process groups before exiting.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    {
        let srv = Arc::clone(&server);
        let _ = thread::Builder::new().name("bridge-signal".into()).spawn(move || {
            while !SHUTDOWN.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(100));
            }
            eprintln!("[facet-web-bridge] shutdown signal received; stopping sessions");
            srv.unblock();
        });
    }
    eprintln!(
        "[facet-web-bridge] listening on http://{listen} (max_sessions={max_sessions}, idle_timeout={idle_timeout}s)"
    );

    let token = Arc::new(token);
    for req in server.incoming_requests() {
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }
        let mgr = Arc::clone(&mgr);
        let token = Arc::clone(&token);
        thread::spawn(move || handle_request(req, &mgr, token.as_deref()));
    }
    mgr.shutdown_all();
}

fn handle_request(mut req: Request, mgr: &Arc<SessionManager>, expected_token: Option<&str>) {
    if let Some(secret) = expected_token {
        let ok = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .and_then(|h| h.value.as_str().strip_prefix("Bearer ").or_else(|| h.value.as_str().strip_prefix("bearer ")))
            .is_some_and(|t| constant_time_eq(t.trim().as_bytes(), secret.as_bytes()));
        if !ok {
            reply_json(req, 401, json!({ "error": "UNAUTHENTICATED" }));
            return;
        }
    }

    let method = req.method().clone();
    let raw_url = req.url().to_string();
    let path = raw_url.split('?').next().unwrap_or("/");
    let segments: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    match (&method, segments.as_slice()) {
        (Method::Get, ["health"]) => {
            let deps = mgr.deps_status();
            let sessions = mgr.list();
            reply_json(
                req,
                200,
                json!({
                    "ok": deps.ready,
                    "version": env!("CARGO_PKG_VERSION"),
                    "sessions": sessions.len(),
                    "max_sessions": mgr.max_sessions(),
                    "deps": deps,
                }),
            );
        }
        (Method::Get, ["sessions"]) => {
            reply_json(req, 200, json!({ "sessions": mgr.list() }));
        }
        (Method::Post, ["sessions"]) => {
            let mut body = String::new();
            if req.as_reader().take(64 * 1024).read_to_string(&mut body).is_err() {
                reply_json(req, 400, json!({ "error": "INVALID_BODY" }));
                return;
            }
            let parsed: CreateSessionReq = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(e) => {
                    reply_json(req, 400, json!({ "error": "INVALID_JSON", "message": e.to_string() }));
                    return;
                }
            };
            match mgr.create_or_reuse(parsed) {
                Ok(view) => reply_json(req, 200, serde_json::to_value(view).unwrap_or_else(|_| json!({}))),
                Err((status, code, msg)) => reply_json(req, status, json!({ "error": code, "message": msg })),
            }
        }
        (Method::Get, ["sessions", key]) => match mgr.get_and_touch(key) {
            Some(view) => reply_json(req, 200, serde_json::to_value(view).unwrap_or_else(|_| json!({}))),
            None => reply_json(req, 404, json!({ "error": "WEB_SESSION_INACTIVE", "active": false })),
        },
        (Method::Post, ["sessions", key, "touch"]) => {
            if mgr.touch(key) {
                reply_json(req, 200, json!({ "ok": true }))
            } else {
                reply_json(req, 404, json!({ "error": "WEB_SESSION_INACTIVE" }))
            }
        }
        (Method::Delete, ["sessions", key]) => {
            let existed = mgr.delete(key);
            reply_json(req, 200, json!({ "ok": true, "stopped": existed }))
        }
        _ => reply_json(req, 404, json!({ "error": "NOT_FOUND" })),
    }
}

fn reply_json(req: Request, status: u16, value: Value) {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..]).unwrap();
    let resp = Response::from_data(body).with_status_code(status).with_header(header);
    let _ = req.respond(resp);
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
