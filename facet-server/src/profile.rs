/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Profiles: a fingerprint (`{"env": {...}, "prefs": {...}}` as made by
//! `facet-fingerprint`), a proxy and a start page, run in a browser profile
//! directory of their own (`STATE/profiles/ID`). Clients keep their
//! profiles and send one when they launch it; the server starts the
//! launched ones again after a restart (`browsers`).

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::browser::Config;

/// The profile given on the command line (`--fingerprint`, `--profile`).
pub const DEFAULT_ID: &str = "default";

pub struct Fingerprint {
    pub env: HashMap<String, String>,
    pub prefs: Map<String, Value>,
}

const BASELINE_OVERRIDES_PREF: &str = "privacy.baselineFingerprintingProtection.overrides";
const CANVAS_PLACEHOLDER_TARGETS: &[&str] = &[
    "+CanvasImageExtractionPrompt",
    "+CanvasExtractionBeforeUserInputIsBlocked",
    "+CanvasExtractionFromThirdPartiesIsBlocked",
];

fn strip_canvas_placeholder_value(s: &str) -> Option<String> {
    let kept: Vec<&str> = s
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty() && !CANVAS_PLACEHOLDER_TARGETS.contains(t))
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join(","))
    }
}

/// Removes Camoufox's cross-OS canvas placeholder overrides (which return new
/// random pixels on every read) from both `prefs` and `CAMOU_PREFS_*` so
/// Firefox's native `EfficientCanvasRandomization` runs instead (with a
/// per-profile persisted seed via `MOZ_FACET_CANVAS_SEED`).
pub fn strip_canvas_placeholders(env: &mut HashMap<String, String>, prefs: &mut Map<String, Value>) {
    if let Some(s) = prefs.get(BASELINE_OVERRIDES_PREF).and_then(Value::as_str).map(str::to_owned) {
        match strip_canvas_placeholder_value(&s) {
            Some(kept) => {
                prefs.insert(BASELINE_OVERRIDES_PREF.into(), Value::String(kept));
            }
            None => {
                prefs.remove(BASELINE_OVERRIDES_PREF);
            }
        }
    }

    let mut chunks: Vec<String> = Vec::new();
    for i in 1.. {
        let key = format!("CAMOU_PREFS_{i}");
        if env.contains_key(&key) {
            chunks.push(key);
        } else {
            break;
        }
    }
    if chunks.is_empty() {
        return;
    }
    let joined: String = chunks.iter().filter_map(|k| env.get(k)).cloned().collect();
    let Ok(mut obj) = serde_json::from_str::<Map<String, Value>>(&joined) else {
        return;
    };
    let Some(s) = obj.get(BASELINE_OVERRIDES_PREF).and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    match strip_canvas_placeholder_value(&s) {
        Some(kept) => {
            obj.insert(BASELINE_OVERRIDES_PREF.into(), Value::String(kept));
        }
        None => {
            obj.remove(BASELINE_OVERRIDES_PREF);
        }
    }
    let Ok(serialized) = serde_json::to_string(&obj) else {
        return;
    };
    for k in &chunks {
        env.remove(k);
    }
    // Split into <=2047-byte chunks matching Camoufox's CAMOU_PREFS_N convention.
    const CHUNK_SIZE: usize = 2047;
    let bytes = serialized.as_bytes();
    let mut start = 0;
    let mut idx = 1;
    while start < bytes.len() {
        let mut end = (start + CHUNK_SIZE).min(bytes.len());
        while end > start && !serialized.is_char_boundary(end) {
            end -= 1;
        }
        env.insert(format!("CAMOU_PREFS_{idx}"), serialized[start..end].to_string());
        start = end;
        idx += 1;
    }
}

/// `{"env": {...}, "prefs": {...}}`, or a plain object of environment
/// variables (older files).
pub fn parse(v: &Value) -> Fingerprint {
    let env_obj = v.get("env").unwrap_or(v).as_object().cloned().unwrap_or_default();
    let mut env = env_obj
        .into_iter()
        .filter(|(k, _)| k != "prefs")
        .map(|(k, v)| (k, v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())))
        .collect();
    let mut prefs = v.get("prefs").and_then(|p| p.as_object()).cloned().unwrap_or_default();
    strip_canvas_placeholders(&mut env, &mut prefs);
    Fingerprint { env, prefs }
}

pub fn read_file(path: &Path) -> Result<Fingerprint, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(parse(&v))
}

/// Camoufox's configuration, which is split over `CAMOU_CONFIG_1`,
/// `CAMOU_CONFIG_2`, ...
pub fn camou_config(env: &HashMap<String, String>) -> Option<Value> {
    let mut json = String::new();
    for i in 1.. {
        match env.get(&format!("CAMOU_CONFIG_{i}")) {
            Some(part) => json.push_str(part),
            None => break,
        }
    }
    serde_json::from_str(&json).ok()
}

pub fn screen(env: &HashMap<String, String>) -> Option<(u32, u32)> {
    let v = camou_config(env)?;
    Some((v["screen.width"].as_u64()? as u32, v["screen.height"].as_u64()? as u32))
}

/// The operating system a fingerprint presents: windows, macos or linux.
pub fn os(env: &HashMap<String, String>) -> &'static str {
    if let Some(name) = env.get("FONTCONFIG_FILE").and_then(|p| Path::new(p).file_name()?.to_str().map(str::to_owned)) {
        for os in ["windows", "macos", "linux"] {
            if name == format!("fonts-{os}.conf") {
                return os;
            }
        }
    }
    let ua = camou_config(env).and_then(|v| v["navigator.userAgent"].as_str().map(str::to_owned)).unwrap_or_default();
    if ua.contains("Windows") {
        "windows"
    } else if ua.contains("Macintosh") || ua.contains("Mac OS") {
        "macos"
    } else {
        "linux"
    }
}

/// Profile ids name directories.
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Firefox settings for `url` (`http://HOST:PORT`, `socks5://HOST:PORT`);
/// see `facet-fingerprint`.
pub fn proxy_prefs(url: &str) -> Result<Map<String, Value>, String> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let scheme = scheme.to_ascii_lowercase();
    let (auth, hostport) = match rest.trim_end_matches('/').rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, rest.trim_end_matches('/')),
    };
    let (host, port) = hostport.rsplit_once(':').ok_or_else(|| format!("proxy needs HOST:PORT: {url}"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port: u16 = port.parse().map_err(|_| format!("bad proxy port in {url}"))?;
    if host.is_empty() || port == 0 {
        return Err(format!("proxy needs HOST:PORT: {url}"));
    }
    let mut p = Map::new();
    p.insert("network.proxy.type".into(), json!(1));
    p.insert("network.proxy.no_proxies_on".into(), json!(""));
    p.insert("network.proxy.allow_hijacking_localhost".into(), json!(true));
    if scheme.starts_with("socks") {
        if auth.is_some_and(|a| a.contains(':')) {
            return Err("Firefox cannot log in to SOCKS5 proxies; use an HTTP proxy or an IP-authorized one".into());
        }
        p.insert("network.proxy.socks".into(), json!(host));
        p.insert("network.proxy.socks_port".into(), json!(port));
        p.insert("network.proxy.socks_version".into(), json!(if scheme == "socks4" { 4 } else { 5 }));
        p.insert("network.proxy.socks_remote_dns".into(), json!(true));
    } else if scheme == "http" || scheme == "https" {
        for kind in ["http", "ssl"] {
            p.insert(format!("network.proxy.{kind}"), json!(host));
            p.insert(format!("network.proxy.{kind}_port"), json!(port));
        }
        p.insert("signon.autologin.proxy".into(), json!(true));
    } else {
        return Err(format!("unsupported proxy scheme {scheme}"));
    }
    p.insert("media.peerconnection.ice.proxy_only_if_behind_proxy".into(), json!(true));
    p.insert("media.peerconnection.ice.default_address_only".into(), json!(true));
    Ok(p)
}

/// Runs `facet-fingerprint` (installed by install.sh and in the Docker image).
pub struct Generator {
    cmd: Option<PathBuf>,
    browser: PathBuf,
    /// Where generated font configurations are kept.
    pub fonts_dir: PathBuf,
}

impl Generator {
    pub fn new(state: &Path, browser: &Path) -> Generator {
        let cmd = std::env::var_os("FACET_FINGERPRINT")
            .map(PathBuf::from)
            .into_iter()
            .chain([PathBuf::from("/usr/local/bin/facet-fingerprint")])
            .chain(std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).map(|d| d.join("facet-fingerprint")).collect::<Vec<_>>()))
            .find(|p| p.is_file());
        let fonts_dir = state.join("fonts");
        let _ = std::fs::create_dir_all(&fonts_dir);
        Generator { cmd, browser: browser.to_path_buf(), fonts_dir }
    }

    pub fn available(&self) -> bool {
        self.cmd.is_some()
    }

    /// A new fingerprint. `proxy` (and `geoip`) make the time zone, locale
    /// and location match the proxy's address.
    pub fn generate(&self, os: &str, proxy: Option<&str>, geoip: bool, locale: Option<&str>) -> Result<Value, String> {
        let cmd = self.cmd.as_ref().ok_or("facet-fingerprint is not installed on the server (run install.sh)")?;
        if !["windows", "macos", "linux"].contains(&os) {
            return Err(format!("unknown os {os}"));
        }
        let out = self.fonts_dir.join(format!("gen-{}-{}.json", std::process::id(), crate::random_token()));
        let mut c = Command::new(cmd);
        c.arg("--os").arg(os).arg(format!("--browser={}", self.browser.display()));
        if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
            proxy_prefs(p)?;
            c.arg(format!("--proxy={}", p.trim()));
        }
        if geoip {
            c.arg("--geoip");
        }
        if let Some(l) = locale.filter(|l| !l.is_empty()) {
            if !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b',') {
                return Err(format!("bad locale {l}"));
            }
            c.arg(format!("--locale={l}"));
        }
        c.arg(format!("--out={}", out.display()));
        let result = run(&mut c, Duration::from_secs(180)).map_err(|e| {
            if e.contains("fpgen") || e.contains("FpgenModel") {
                "the fingerprint data model is not set up on the server: run install.sh again as root".to_string()
            } else {
                e
            }
        });
        let text = std::fs::read_to_string(&out);
        let _ = std::fs::remove_file(&out);
        result?;
        serde_json::from_str(&text.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }

    /// `fonts-OS.conf`, made on first use.
    fn fontconfig(&self, os: &str) -> Option<PathBuf> {
        let path = self.fonts_dir.join(format!("fonts-{os}.conf"));
        if path.is_file() {
            return Some(path);
        }
        // Made by install.sh next to the command-line fingerprint.
        let etc = Path::new("/etc/facet").join(format!("fonts-{os}.conf"));
        if etc.is_file() {
            return Some(etc);
        }
        eprintln!("facet-server: making the font configuration for {os}");
        match self.generate(os, None, false, None) {
            Ok(_) if path.is_file() => Some(path),
            Ok(_) => None,
            Err(e) => {
                eprintln!("facet-server: cannot make the font configuration for {os}: {e}");
                None
            }
        }
    }
}

/// Runs `c`, killing it after `timeout`; the error carries its last
/// message.
fn run(c: &mut Command, timeout: Duration) -> Result<(), String> {
    let mut child = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let end = Instant::now() + timeout;
    let status = loop {
        if let Ok(Some(s)) = child.try_wait() {
            break Some(s);
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let err = reader.join().unwrap_or_default();
    match status {
        Some(s) if s.success() => Ok(()),
        Some(_) => Err(err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim().to_string()),
        None => Err("timed out".into()),
    }
}

/// Only what a fingerprint needs: a client cannot set arbitrary
/// environment variables (LD_PRELOAD ...) or browser settings that load
/// code.
fn sanitize(fp: Fingerprint, gen: &Generator) -> Fingerprint {
    let os = os(&fp.env);
    let mut env = HashMap::new();
    for (k, v) in fp.env {
        if k.starts_with("CAMOU_") && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || k == "TZ" {
            env.insert(k, v);
        } else if k == "FONTCONFIG_FILE" {
            // A path on the server that made it; use this server's own.
            match gen.fontconfig(os) {
                Some(p) => {
                    env.insert(k, p.to_string_lossy().into_owned());
                }
                None => eprintln!("facet-server: no font configuration for {os}; the browser shows this server's fonts"),
            }
        } else {
            eprintln!("facet-server: fingerprint variable {k} ignored");
        }
    }
    if !env.contains_key("FONTCONFIG_FILE") && env.keys().any(|k| k.starts_with("CAMOU_CONFIG")) {
        if let Some(p) = gen.fontconfig(os) {
            env.insert("FONTCONFIG_FILE".into(), p.to_string_lossy().into_owned());
        }
    }
    let prefs = fp
        .prefs
        .into_iter()
        .filter(|(k, v)| {
            let ok = !k.starts_with("general.config.")
                && !k.starts_with("autoadmin.")
                && !k.contains(['"', '\n', '\\'])
                && (v.is_boolean() || v.is_number() || v.is_string());
            if !ok {
                eprintln!("facet-server: fingerprint setting {k} ignored");
            }
            ok
        })
        .collect();
    Fingerprint { env, prefs }
}

/// The browser configuration for a profile a client launched:
/// `{"id", "name", "fingerprint": {...}, "proxy": "...", "url": "..."}`.
pub fn config_for(base: &Config, state: &Path, gen: &Generator, p: &Value) -> Result<Config, String> {
    let id = p["id"].as_str().unwrap_or("");
    if !valid_id(id) {
        return Err(format!("bad profile id {id:?} (letters, digits, - and _)"));
    }
    let fp = p.get("fingerprint").filter(|f| f.is_object()).ok_or("the profile has no fingerprint")?;
    let mut fp = sanitize(parse(fp), gen);
    if let Some(proxy) = p["proxy"].as_str().filter(|s| !s.trim().is_empty()) {
        fp.prefs.extend(proxy_prefs(proxy)?);
    } else {
        // A fingerprint made with a proxy carries its settings; an empty
        // proxy field means none.
        fp.prefs.retain(|k, _| !k.starts_with("network.proxy.") && k != "signon.autologin.proxy");
    }
    let screen = screen(&fp.env).unwrap_or((1920, 1080));
    let mut cfg = base.clone();
    cfg.profile = profile_dir(state, base, id);
    cfg.env = fp.env;
    cfg.prefs = fp.prefs;
    cfg.screen = (screen.0.clamp(640, 7680), screen.1.clamp(480, 4320));
    cfg.start_url = p["url"].as_str().filter(|u| !u.is_empty()).map(str::to_owned).or(base.start_url.clone());
    cfg.profile_id = id.to_string();
    cfg.profile_name = p["name"].as_str().unwrap_or(id).chars().take(100).collect();
    Ok(cfg)
}

pub fn profile_dir(state: &Path, default: &Config, id: &str) -> PathBuf {
    if id == DEFAULT_ID {
        default.profile.clone()
    } else {
        state.join("profiles").join(id)
    }
}

/// Where servers before 2.1 kept the profile launched last.
pub fn load_active(state: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(state.join("active.json")).ok()?).ok()
}

pub fn clear_active(state: &Path) {
    let _ = std::fs::remove_file(state.join("active.json"));
}

fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// The browser profile directories on this server.
pub fn list(state: &Path, default: &Config, active: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut add = |id: &str, dir: &Path| {
        if !dir.is_dir() {
            return;
        }
        let modified = std::fs::metadata(dir.join("prefs.js"))
            .or_else(|_| std::fs::metadata(dir))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        out.push(json!({"id": id, "size": dir_size(dir), "modified": modified, "active": id == active}));
    };
    add(DEFAULT_ID, &default.profile);
    if let Ok(rd) = std::fs::read_dir(state.join("profiles")) {
        for e in rd.flatten() {
            if let Some(id) = e.file_name().to_str().filter(|i| valid_id(i)) {
                add(id, &e.path());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies() {
        let p = proxy_prefs("socks5://1.2.3.4:1080").unwrap();
        assert_eq!(p["network.proxy.socks"], "1.2.3.4");
        assert_eq!(p["network.proxy.socks_port"], 1080);
        assert_eq!(p["network.proxy.socks_version"], 5);
        let p = proxy_prefs("http://u:p@proxy.example:8080/").unwrap();
        assert_eq!(p["network.proxy.http"], "proxy.example");
        assert_eq!(p["network.proxy.ssl_port"], 8080);
        let p = proxy_prefs("[::1]:3128").unwrap();
        assert_eq!(p["network.proxy.http"], "::1");
        assert!(proxy_prefs("socks5://u:p@h:1").is_err());
        assert!(proxy_prefs("ftp://h:1").is_err());
        assert!(proxy_prefs("h").is_err());
    }

    #[test]
    fn sanitizes() {
        let gen = Generator { cmd: None, browser: "/x".into(), fonts_dir: "/nonexistent".into() };
        let fp = parse(&json!({
            "env": {"CAMOU_CONFIG_1": "{\"screen.width\": 1440, \"screen.height\": 900}", "LD_PRELOAD": "/tmp/x.so", "FONTCONFIG_FILE": "/root/x/fonts-windows.conf"},
            "prefs": {"a.b": 1, "general.config.filename": "x.cfg", "c": {"x": 1}, "d\"": true},
        }));
        let fp = sanitize(fp, &gen);
        // FONTCONFIG_FILE is this machine's own, if it has one (/etc/facet).
        let mut keys: Vec<_> = fp.env.keys().filter(|k| *k != "FONTCONFIG_FILE").collect();
        keys.sort();
        assert_eq!(keys, vec!["CAMOU_CONFIG_1"]);
        assert!(fp.env.get("FONTCONFIG_FILE").is_none_or(|p| !p.starts_with("/root/x")));
        assert_eq!(fp.prefs.keys().collect::<Vec<_>>(), vec!["a.b"]);
        assert_eq!(screen(&fp.env), Some((1440, 900)));
        assert!(valid_id("a-B_9") && !valid_id("../x") && !valid_id(""));
    }

    #[test]
    fn strips_canvas_placeholders() {
        let fp = parse(&json!({
            "env": {
                "CAMOU_PREFS_1": "{\"privacy.baselineFingerprintingProtection.overrides\":\"+CanvasImageExtractionPrompt,+CanvasExtractionBeforeUserInputIsBlocked,+CanvasExtractionFromThirdPartiesIsBlocked\",\"webgl.force-enabled\":true}"
            },
            "prefs": {
                "privacy.baselineFingerprintingProtection.overrides": "+CanvasImageExtractionPrompt,+CanvasExtractionBeforeUserInputIsBlocked,+CanvasExtractionFromThirdPartiesIsBlocked,-SomeOtherTarget",
                "a.b": 1
            }
        }));
        assert_eq!(
            fp.prefs.get(BASELINE_OVERRIDES_PREF),
            Some(&json!("-SomeOtherTarget"))
        );
        let cp: Value = serde_json::from_str(&fp.env["CAMOU_PREFS_1"]).unwrap();
        assert!(cp.get(BASELINE_OVERRIDES_PREF).is_none());
        assert_eq!(cp["webgl.force-enabled"], json!(true));
    }
}
