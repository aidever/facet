/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! A local HTTP API over a [`Manager`], for programs in any language (like
//! Clash's `external-controller`): `facet-client core`, or the manager app
//! with the API switched on. JSON in and out; every request needs
//! `Authorization: Bearer SECRET`.
//!
//! | method and path | body / query | answer |
//! |---|---|---|
//! | `GET /version` | | `{"version", "api"}` |
//! | `GET /servers` | | servers (address, no link) |
//! | `POST /servers` | `{"name", "link"}` | the server |
//! | `PATCH /servers/ID` | `{"name"?, "link"?, "notes"?}` | the server |
//! | `DELETE /servers/ID` | | |
//! | `GET /servers/ID/info` | | server and browser info |
//! | `GET /servers/ID/stats` | | CPU, memory, disk, network, browser, `rtt_ms` (round trip of this request) |
//! | `GET /servers/ID/ping` | | `{"rtt_ms"}` |
//! | `GET /servers/ID/history` | `?since=UNIX_MS` | 1 s samples, last 10 min |
//! | `GET /servers/ID/logs` | `?n=200` | log lines |
//! | `POST /servers/ID/restart`, `/stop`, `/start`, `/close` | `{"profile"?}` (default: the browser launched last) | |
//! | `POST /servers/ID/open-url` | `{"url", "profile"?}` | |
//! | `GET /servers/ID/tokens` | | the server's tokens with their links |
//! | `POST /servers/ID/tokens` | `{"name", "access": "use" \| "view", "profile"?}` | the new token and its link |
//! | `DELETE /servers/ID/tokens/TID` | | revokes it |
//! | `POST /servers/ID/rotate-token` | | a new main token (stored; viewers reopened) |
//! | `POST /servers/ID/check-proxy` | `{"proxy"}` | exit IP and location |
//! | `POST /servers/ID/generate` | `{"os", "proxy", "geoip", "locale"}` | a fingerprint (not stored) |
//! | `GET /servers/ID/remote-profiles` | | browser data directories on the server |
//! | `DELETE /servers/ID/remote-profiles/PID` | | deletes one |
//! | `POST /servers/ID/viewer` | `{"profile"?}` | opens a viewer window |
//! | `GET /profiles` | | profiles with a fingerprint summary |
//! | `POST /profiles` | a profile | the stored profile |
//! | `GET`, `PUT`, `PATCH`, `DELETE /profiles/ID` | | |
//! | `POST /profiles/generate` | `{"server", "name", "url", "os", "proxy", "geoip", "locale"}` | new profile |
//! | `POST /profiles/ID/launch` | `{"server"?, "viewer": true}` | viewer or null |
//! | `POST /profiles/ID/clone` | `{"name"?}` | the copy |
//! | `POST /profiles/ID/regenerate` | `{"server"?, "os", "proxy", "geoip", "locale"}` | the profile |
//! | `POST /profiles/import` | export, profile(s) or fingerprint; `?name=` | imported profiles |
//! | `GET /profiles/export` | `?ids=a,b` (default all) | export |
//! | `GET /profiles/ID/data` | | the local copy of its browser data (cookies, logins, storage...) or null, and `sync` (status) |
//! | `POST /profiles/ID/data/pull` | `{"server"?}` | copies the browser data from the server here (default: its server) |
//! | `POST /profiles/ID/data/push` | `{"server"?}` | sends the local copy to a server, replacing its data there |
//! | `POST /profiles/ID/data/export` | `{"path"}` | writes the local copy to a file on this computer |
//! | `POST /profiles/ID/data/import` | `{"path"}` | makes a file written by export the local copy |
//! | `DELETE /profiles/ID/data` | | deletes the local copies |
//! | `GET /sync` | | sync status per profile id |
//! | `POST /sync` | | copies the data of every launched profile now: `{"synced": n}` |
//! | `GET /viewers`, `DELETE /viewers/PID` | | |
//! | `GET`, `PUT /settings` | | |
//!
//! Errors: HTTP 4xx/5xx with `{"error": "...", "kind": "..."}`.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response};

use crate::control::GenerateOptions;
use crate::manager::Manager;
use crate::store::{Profile, Settings};
use crate::{Error, Result};

/// Bumped when routes change incompatibly.
pub const API_VERSION: u32 = 2;

pub struct Controller {
    server: Arc<tiny_http::Server>,
}

/// A running API (from [`spawn`]); [`Handle::stop`] ends it.
pub struct Handle {
    server: Arc<tiny_http::Server>,
    addr: String,
}

impl Handle {
    /// The address it listens on.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Stops listening (requests being handled still finish).
    pub fn stop(self) {}
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.server.unblock();
    }
}

impl Controller {
    /// Listens on `addr`. A secret is required: an empty one is refused
    /// (web pages could otherwise drive the API through the user's browser).
    pub fn bind(addr: &str, secret: &str) -> Result<(Controller, String)> {
        if secret.len() < 8 {
            return Err(Error::Invalid("the API secret must have at least 8 characters".into()));
        }
        let server = tiny_http::Server::http(addr).map_err(|e| Error::Io(std::io::Error::other(format!("listen on {addr}: {e}"))))?;
        let local = server.server_addr().to_ip().map(|a| a.to_string()).unwrap_or_else(|| addr.to_string());
        Ok((Controller { server: Arc::new(server) }, local))
    }

    /// Serves until the process ends (each request on its own thread).
    pub fn run(self, manager: Arc<Manager>, secret: String) {
        let secret = Arc::new(secret);
        for req in self.server.incoming_requests() {
            let (m, s) = (manager.clone(), secret.clone());
            std::thread::spawn(move || handle(req, &m, &s));
        }
    }
}

/// Binds and serves on a background thread. Dropping the handle stops it.
pub fn spawn(manager: Arc<Manager>, addr: &str, secret: &str) -> Result<Handle> {
    let (c, local) = Controller::bind(addr, secret)?;
    let server = c.server.clone();
    let secret = secret.to_string();
    std::thread::Builder::new().name("facet-controller".into()).spawn(move || c.run(manager, secret))?;
    Ok(Handle { server, addr: local })
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn handle(mut req: Request, m: &Manager, secret: &str) {
    let cors = [
        header("Access-Control-Allow-Origin", "*"),
        header("Access-Control-Allow-Headers", "Authorization, Content-Type"),
        header("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    ];
    let respond = |req: Request, status: u16, body: Value| {
        let mut r = Response::from_string(if body.is_null() && status == 204 { String::new() } else { body.to_string() })
            .with_status_code(status)
            .with_header(header("Content-Type", "application/json; charset=utf-8"));
        for h in &cors {
            r.add_header(h.clone());
        }
        let _ = req.respond(r);
    };
    if *req.method() == Method::Options {
        return respond(req, 204, Value::Null);
    }
    let auth = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().trim().to_string())
        .unwrap_or_default();
    let given = auth.strip_prefix("Bearer ").unwrap_or("").trim();
    if !ct_eq(given.as_bytes(), secret.as_bytes()) {
        return respond(req, 401, json!({"error": "missing or wrong Authorization: Bearer SECRET", "kind": "unauthorized"}));
    }
    let mut body = String::new();
    if req.as_reader().take(32 << 20).read_to_string(&mut body).is_err() {
        return respond(req, 400, json!({"error": "unreadable body", "kind": "invalid"}));
    }
    let body: Value = if body.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(e) => return respond(req, 400, json!({"error": format!("body is not JSON: {e}"), "kind": "invalid"})),
        }
    };
    let method = req.method().to_string();
    let result = call(m, &method, req.url(), &body);
    match result {
        Ok(v) => respond(req, 200, v),
        Err(e) => {
            let status = match &e {
                Error::NotFound(_) => 404,
                Error::Invalid(_) => 400,
                Error::Unsupported(_) => 501,
                Error::Timeout => 504,
                Error::Server(_) | Error::Disconnected | Error::Io(_) => 502,
            };
            respond(req, status, json!({"error": e.to_string(), "kind": e.kind()}))
        }
    }
}

/// One API request without HTTP (`method` like `"GET"`, `url` like
/// `/servers/ID/history?since=0`): what an embedding app (e.g. a webview
/// UI) uses to get the same API in-process.
pub fn call(m: &Manager, method: &str, url: &str, body: &Value) -> Result<Value> {
    let method: Method = method.to_ascii_uppercase().parse().map_err(|_| Error::Invalid(format!("bad method {method}")))?;
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let q = |k: &str| -> Option<String> {
        query.split('&').find_map(|kv| {
            let (a, b) = kv.split_once('=').unwrap_or((kv, ""));
            (a == k).then(|| percent_decode(b))
        })
    };
    let seg: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    route(m, &method, &seg, body, &q)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        match (hex, b[i]) {
            (Some(x), _) => {
                out.push(x);
                i += 3;
                continue;
            }
            (None, b'+') => out.push(b' '),
            (None, c) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn to<T: serde::Serialize>(v: T) -> Result<Value> {
    Ok(serde_json::to_value(v)?)
}

fn gen_opts(body: &Value) -> Result<GenerateOptions> {
    let mut o: GenerateOptions = serde_json::from_value(body.clone())?;
    if o.os.is_empty() {
        o.os = "windows".into();
    }
    Ok(o)
}

/// A profile for lists: the fingerprint replaced by its summary, with its
/// local data copy.
fn listed(m: &Manager, p: &Profile) -> Value {
    let mut v = serde_json::to_value(p).unwrap_or_default();
    if let Value::Object(o) = &mut v {
        o.remove("fingerprint");
        o.insert("summary".into(), serde_json::to_value(p.summary()).unwrap_or_default());
        o.insert("data".into(), serde_json::to_value(m.store().data(&p.id).ok().flatten()).unwrap_or_default());
    }
    v
}

fn merge(base: &mut Value, patch: &Value) {
    if let (Value::Object(b), Value::Object(p)) = (base, patch) {
        for (k, v) in p {
            b.insert(k.clone(), v.clone());
        }
    }
}

/// The `profile` a request is about (none: the browser launched last).
fn prof(body: &Value) -> Option<&str> {
    body["profile"].as_str().filter(|p| !p.is_empty())
}

fn route(m: &Manager, method: &Method, seg: &[&str], body: &Value, q: &dyn Fn(&str) -> Option<String>) -> Result<Value> {
    use Method::*;
    let st = m.store();
    let s = |k: &str| body[k].as_str().unwrap_or("").to_string();
    match (method, seg) {
        (Get, ["version"]) => Ok(json!({"version": env!("CARGO_PKG_VERSION"), "api": API_VERSION})),

        (Get, ["servers"]) => Ok(Value::Array(
            st.servers()?
                .iter()
                .map(|x| json!({"id": x.id, "name": x.name, "address": x.address(), "notes": x.notes, "added": x.added}))
                .collect(),
        )),
        (Post, ["servers"]) => {
            let x = st.add_server(&s("name"), &s("link"))?;
            Ok(json!({"id": x.id, "name": x.name, "address": x.address()}))
        }
        (Patch, ["servers", id]) => {
            let mut x = st.server(id)?;
            if let Some(v) = body["name"].as_str() {
                x.name = v.to_string();
            }
            if let Some(v) = body["notes"].as_str() {
                x.notes = v.to_string();
            }
            if let Some(v) = body["link"].as_str() {
                x.link = v.trim().to_string();
                m.disconnect(id);
            }
            let x = st.update_server(&x)?;
            Ok(json!({"id": x.id, "name": x.name, "address": x.address()}))
        }
        (Delete, ["servers", id]) => m.remove_server(id).map(|_| json!({})),
        (Get, ["servers", id, "info"]) => to(m.control(id)?.info()?),
        (Get, ["servers", id, "stats"]) => to(m.control(id)?.stats()?),
        (Get, ["servers", id, "ping"]) => Ok(json!({"rtt_ms": m.control(id)?.ping()?.as_secs_f64() * 1000.0})),
        (Get, ["servers", id, "history"]) => {
            to(m.control(id)?.history(q("since").and_then(|v| v.parse().ok()).unwrap_or(0))?)
        }
        (Get, ["servers", id, "logs"]) => to(m.control(id)?.logs(q("n").and_then(|v| v.parse().ok()).unwrap_or(200))?),
        (Post, ["servers", id, "restart"]) => m.control(id)?.restart(prof(body)).map(|_| json!({})),
        (Post, ["servers", id, "stop"]) => m.control(id)?.stop(prof(body)).map(|_| json!({})),
        (Post, ["servers", id, "start"]) => m.control(id)?.start(prof(body)).map(|_| json!({})),
        (Post, ["servers", id, "close"]) => m.control(id)?.close(prof(body)).map(|_| json!({})),
        (Post, ["servers", id, "open-url"]) => m.control(id)?.open_url(&s("url"), prof(body)).map(|_| json!({})),
        (Get, ["servers", id, "tokens"]) => to(m.control(id)?.tokens()?),
        (Post, ["servers", id, "tokens"]) => to(m.control(id)?.create_token(&s("name"), &s("access"), prof(body))?),
        (Delete, ["servers", id, "tokens", tid]) => m.control(id)?.revoke_token(tid).map(|_| json!({})),
        (Post, ["servers", id, "rotate-token"]) => {
            let x = m.rotate_token(id)?;
            Ok(json!({"id": x.id, "name": x.name, "address": x.address()}))
        }
        (Post, ["servers", id, "check-proxy"]) => to(m.control(id)?.check_proxy(&s("proxy"))?),
        (Post, ["servers", id, "generate"]) => to(m.control(id)?.generate(&gen_opts(body)?)?),
        (Get, ["servers", id, "remote-profiles"]) => to(m.control(id)?.profiles()?),
        (Delete, ["servers", id, "remote-profiles", pid]) => m.control(id)?.delete_profile(pid).map(|_| json!({})),
        (Post, ["servers", id, "viewer"]) => to(m.open_viewer(id, prof(body))?),

        (Get, ["profiles"]) => Ok(Value::Array(st.profiles()?.iter().map(|p| listed(m, p)).collect())),
        (Post, ["profiles"]) => {
            let mut p: Profile = serde_json::from_value(body.clone())?;
            p.id = String::new();
            to(st.save_profile(&p)?)
        }
        (Post, ["profiles", "generate"]) => {
            let server = s("server");
            let server = if server.is_empty() {
                match st.servers()?.as_slice() {
                    [one] => one.id.clone(),
                    _ => return Err(Error::Invalid("give \"server\"".into())),
                }
            } else {
                server
            };
            to(m.generate_profile(&server, &gen_opts(body)?, &s("name"), &s("url"))?)
        }
        (Post, ["profiles", "import"]) => to(st.import(body, &q("name").unwrap_or_default())?),
        (Get, ["profiles", "export"]) => {
            let ids: Vec<String> = q("ids").map(|v| v.split(',').filter(|x| !x.is_empty()).map(str::to_owned).collect()).unwrap_or_default();
            st.export_profiles(&ids)
        }
        (Get, ["profiles", id]) => to(st.profile(id)?),
        (Put, ["profiles", id]) => {
            st.profile(id)?;
            let mut p: Profile = serde_json::from_value(body.clone())?;
            p.id = id.to_string();
            to(st.save_profile(&p)?)
        }
        (Patch, ["profiles", id]) => {
            let mut v = serde_json::to_value(st.profile(id)?)?;
            merge(&mut v, body);
            let mut p: Profile = serde_json::from_value(v)?;
            p.id = id.to_string();
            to(st.save_profile(&p)?)
        }
        (Delete, ["profiles", id]) => st.delete_profile(id).map(|_| json!({})),
        (Post, ["profiles", id, "clone"]) => to(st.clone_profile(id, body["name"].as_str())?),
        (Post, ["profiles", id, "launch"]) => {
            let server = body["server"].as_str();
            to(m.launch(id, server, body["viewer"].as_bool().unwrap_or(true))?)
        }
        (Post, ["profiles", id, "regenerate"]) => to(m.regenerate(id, body["server"].as_str(), &gen_opts(body)?)?),

        (Get, ["profiles", id, "data"]) => {
            st.profile(id)?;
            Ok(json!({"data": st.data(id)?, "sync": m.sync_status().get(*id)}))
        }
        (Post, ["profiles", id, "data", "pull"]) => to(m.pull_data(id, body["server"].as_str().filter(|s| !s.is_empty()))?),
        (Post, ["profiles", id, "data", "push"]) => {
            m.push_data(id, body["server"].as_str().filter(|s| !s.is_empty())).map(|_| json!({}))
        }
        (Delete, ["profiles", id, "data"]) => st.delete_data(id).map(|_| json!({})),
        (Post, ["profiles", id, "data", "export"]) => {
            let path = body["path"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| Error::Invalid("path is required".into()))?;
            to(st.export_data(id, Path::new(path))?)
        }
        (Post, ["profiles", id, "data", "import"]) => {
            let path = body["path"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| Error::Invalid("path is required".into()))?;
            to(st.import_data(id, Path::new(path))?)
        }
        (Get, ["sync"]) => to(m.sync_status()),
        (Post, ["sync"]) => Ok(json!({"synced": m.auto_sync_once(true)})),

        (Get, ["viewers"]) => to(m.viewers()),
        (Delete, ["viewers", pid]) => m.close_viewer(pid.parse().map_err(|_| Error::Invalid("bad pid".into()))?).map(|_| json!({})),

        (Get, ["settings"]) => to(st.settings()?),
        (Put, ["settings"]) => {
            let s: Settings = serde_json::from_value(body.clone())?;
            st.save_settings(&s)?;
            to(s)
        }
        _ => Err(Error::NotFound(format!("no route {method} /{}", seg.join("/")))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode() {
        assert_eq!(percent_decode("a%2Cb+c%"), "a,b c%");
        assert_eq!(percent_decode("%e4%b8%ad"), "中");
    }
}
